//! Viewport reconciliation, deferred saves, lifecycle sweeps, terminal drain, and browser events for [`Cagents`].

use super::*;
use cosmic::app::Task;

/// Single in-flight lifecycle-sweep timer and passing-camera destination state
/// for [`Cagents`].
#[derive(Default)]
pub(super) struct SweepState {
    pub(super) deadline: Option<Instant>,
    pub(super) generation: u64,
    /// Where the camera was heading when the last sweep found cards on screen
    /// that it was only passing, which that sweep left cold. The camera
    /// coming to rest or heading elsewhere is then a reason to sweep again.
    pub(super) destination: Option<f32>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SweepElapsed {
    Ignored,
    Rearm { deadline: Instant, generation: u64 },
    Due,
}

impl SweepState {
    pub(super) fn arm(&mut self, deadline: Instant) -> u64 {
        self.deadline = Some(deadline);
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(super) fn check_elapsed(&mut self, generation: u64, now: Instant) -> SweepElapsed {
        if generation != self.generation {
            return SweepElapsed::Ignored;
        }
        let Some(deadline) = self.deadline else {
            return SweepElapsed::Ignored;
        };
        if !deadline.saturating_duration_since(now).is_zero() {
            let next_generation = self.arm(deadline);
            return SweepElapsed::Rearm {
                deadline,
                generation: next_generation,
            };
        }
        self.deadline = None;
        SweepElapsed::Due
    }

    pub(super) fn take_passing(&mut self, animating: bool, target: f32) -> bool {
        let due = self
            .destination
            .is_some_and(|destination| !animating || target != destination);
        if due {
            self.destination = None;
        }
        due
    }
}

impl Cagents {
    #[cfg(target_os = "linux")]
    pub(super) fn begin_browser_teardown(&mut self, mut handle: BrowserHandle) {
        let mut index = 0;
        while index < self.browser_teardowns.len() {
            if self.browser_teardowns[index].is_finished() {
                let finished = self.browser_teardowns.swap_remove(index);
                let _ = finished.join();
            } else {
                index += 1;
            }
        }

        handle.request_shutdown();
        match std::thread::Builder::new()
            .name("cagents-browser-reaper".into())
            .spawn(move || handle.shutdown())
        {
            Ok(join) => self.browser_teardowns.push(join),
            Err(error) => {
                // The failed spawn drops the closure and therefore the handle;
                // BrowserHandle::drop synchronously joins the worker. The
                // browser still stops, so there is nothing to tell the reader.
                tracing::warn!(%error, "could not start browser teardown worker");
            }
        }
    }

    pub(super) fn synchronize_workspace_scroll(&mut self) -> Task<Message> {
        let offset = self.workspace.camera().offset();
        self.workspace.record_programmatic_scroll(offset);
        workspace_widget::scroll_to(self.workspace_scroll_id.clone(), offset)
            .map(cosmic::Action::App)
    }

    pub(super) fn reorder_pane(&mut self, card: CardId, before: Option<CardId>) -> Task<Message> {
        if self.refuse_held_pane_layout(card) {
            return Task::none();
        }
        if self.workspace_inputs_blocked() {
            return Task::none();
        }
        let order: Vec<_> = self.workspace.order().collect();
        let Some(destination) = crate::reorder::destination(&order, card, before) else {
            return Task::none();
        };
        if order.get(destination) == Some(&card) {
            return Task::none();
        }
        // The shared layout diff can express this drop by moving a neighbor.
        // Claim the exact chat the person moved before publishing that diff.
        let generation = self.workspace_view_generation;
        if self.is_chat_card(card)
            && let Some(open) = self.open_automation_pane_for_input(card, || {
                automation_pane::Interaction::Reorder { before, generation }
            })
        {
            return open;
        }
        let Ok(update) = self.workspace.reorder(card, destination) else {
            return Task::none();
        };
        let order: Vec<_> = self.workspace.order().collect();
        // The workspace's slots take the strip's new order; the panes keep
        // theirs in their channels.
        if !self.slots_shown() {
            Self::reorder_durable_pane(Arc::make_mut(&mut self.durable), card, before, &order);
        }
        // Runtime objects and focus never move out of their ID-indexed maps.
        let viewport = self.apply_viewport(update, true, DurableChange::Content);
        // Focus did not change, so nothing above follows the active tab to
        // wherever the new order put it. Dragging some other tab leaves the
        // strip where the drag has it.
        if self.workspace.focused() == Some(card) {
            Task::batch([viewport, self.reveal_active_tab()])
        } else {
            viewport
        }
    }

    /// Moves `card` before `before`, or after the last pane of `order`, in
    /// the saved cards, and sorts the active channel by `order`.
    pub(super) fn reorder_durable_pane(
        durable: &mut WorkspaceState,
        card: CardId,
        before: Option<CardId>,
        order: &[CardId],
    ) {
        if let Some(source) = durable.cards.iter().position(|state| state.id == card) {
            let moved = durable.cards.remove(source);
            let insertion = before
                .and_then(|id| durable.cards.iter().position(|state| state.id == id))
                .or_else(|| {
                    order.iter().rev().find(|id| **id != card).and_then(|id| {
                        durable
                            .cards
                            .iter()
                            .position(|state| state.id == *id)
                            .map(|index| index + 1)
                    })
                })
                .unwrap_or(durable.cards.len());
            durable.cards.insert(insertion, moved);
        }
        if let Some(channel) = durable
            .channels
            .iter_mut()
            .find(|channel| Some(channel.id) == durable.active_channel)
        {
            channel.cards.sort_by_key(|id| {
                order
                    .iter()
                    .position(|candidate| candidate == id)
                    .unwrap_or(usize::MAX)
            });
        }
    }

    pub(super) fn apply_viewport(
        &mut self,
        update: ViewportUpdate,
        synchronize_scroll: bool,
        durable_change: DurableChange,
    ) -> Task<Message> {
        let previous_source_control = self.pane_inspectors.source_control();
        // A pane resized too narrow for its inspector closes it before it is
        // drawn squeezed.
        self.sync_pane_inspectors();
        let inspector_source_changed =
            self.pane_inspectors.source_control() != previous_source_control;
        let focused = self.workspace.focused();
        let offscreen_keyboard = &mut self.shared_views.automation_interaction.offscreen_keyboard;
        if *offscreen_keyboard != focused {
            *offscreen_keyboard = None;
        }
        // Focus moved by anything but the pointer entering a pane was chosen.
        if self
            .input_focus
            .hover_focus
            .is_some_and(|hover| Some(hover.card) != focused)
        {
            self.input_focus.hover_focus = None;
        }
        // Every focus move converges here, including tab cycling and closing a
        // pane. Also revoke ownership when the terminal runtime is replaced.
        self.reconcile_terminal_review_owner();
        self.reconcile_terminal_context();
        self.cancel_stale_pr_creations();
        // Focus is the only part of the viewport the workspace keeps; the
        // camera and what it exposes belong to this run.
        let focus_changed = self.durable.focused != focused;
        if focus_changed {
            Arc::make_mut(&mut self.durable).focused = focused;
        }
        if self
            .input_focus
            .arriving
            .is_some_and(|(card, _)| Some(card) != focused)
        {
            self.input_focus.arriving = None;
        }
        let mut tasks = Vec::new();
        if inspector_source_changed {
            self.sync_pull_request_inspector();
            tasks.push(self.rebind_source_control());
            tasks.push(self.refresh_git_interest());
        }
        // A pane just opened has the saved focus before it comes here, so
        // `focus_changed` misses it. One the pointer only passed over was
        // not chosen.
        if self.input_focus.hover_focus.is_none() {
            self.end_walk_away_from(focused);
        }
        if focus_changed {
            tasks.push(self.acknowledge_active_pane());
            if !self.sidebar_model.bots.is_empty() {
                self.sync_sidebar_bots();
            }
            if let Some(card) = focused
                && self.pane_inspectors.is_visible(card)
                && let Some(bot_id) = self.card_bot_id(card)
                && !self.bot_inspector.cache.contains_key(&bot_id)
            {
                tasks.push(self.ensure_bot_loaded(bot_id));
            }
        }
        if self.chrome_ui.tabs_focus != focused {
            self.chrome_ui.tabs_focus = focused;
            tasks.push(self.reveal_active_tab());
        }
        // Every focus move lands here, including those whose handlers return
        // early and so skip the check at the end of `update`.
        tasks.push(self.flush_settings_on_blur());
        let mut schedule_delayed_sweep = false;
        let mut reconcile_now = focus_changed;
        let mut rows_outdated = false;
        for transition in update.transitions {
            tracing::debug!(target: "cagents::pane_open", stage = "visibility", card = ?transition.id, to = ?transition.to);
            self.set_exposure(transition.id, transition.to.into());
            // A pane back in view is meant to stay loaded, so failing to
            // unload it while it was away no longer matters.
            if transition.to == VisibilityClass::Visible {
                self.resolve_notice(NoticeKey::PaneUnload(transition.id));
                tasks.push(self.look_at_automation_pane(transition.id));
            }
            // Whether an unreachable agent still runs can change while its
            // card is out of sight, so it is asked again whenever it is shown.
            if transition.to == VisibilityClass::Visible
                && let Some(source) = self
                    .unnamed_agent(transition.id)
                    .map(|blocked| blocked.source.clone())
            {
                tasks.push(self.ask_unnamed_agent_running(transition.id, source));
            }
            let browser_card = self
                .card_state(transition.id)
                .is_some_and(|card| matches!(&card.kind, CardKind::Browser(_)));
            if let Some(runtime) = self.cards.get_mut(&transition.id) {
                let visible = transition.to == VisibilityClass::Visible;
                let _ = runtime.set_visible(visible);
                // A chat's Files changed panel resumes what it couldn't read
                // out of view, and a permissions picker left open shows the
                // settings as they are now.
                if visible && let CardRuntime::Chat(runtime) = runtime {
                    let target = runtime.target;
                    tasks.push(self.follow_chat_changes(target, chat_ui::FollowChanges::Shown));
                    tasks.push(self.reread_permission_settings(target));
                }
                rows_outdated |= self.chat_row_outdated(transition.id);
            }
            match transition.to {
                VisibilityClass::Offscreen => {
                    schedule_delayed_sweep = true;
                    // A card's grace runs from the sweep that sees it leave
                    // the screen, so one that left without passing through
                    // the overscan is shown to a sweep now.
                    reconcile_now |= transition.from == VisibilityClass::Visible;
                }
                VisibilityClass::Overscan if browser_card => {
                    reconcile_now = true;
                    schedule_delayed_sweep = true;
                }
                VisibilityClass::Visible | VisibilityClass::Overscan => reconcile_now = true,
            }
        }
        // Some of what a chat's row says, such as that it is starting or
        // stopping, is known only while it is on screen, and moving the
        // camera alone doesn't refresh the rows.
        if rows_outdated {
            self.owe_projection(OwedProjection::full());
        }
        self.trim_warm_chats();
        self.advance_start_line();
        tasks.push(self.leave_automation_panes());
        if update.offset_changed {
            if synchronize_scroll {
                tasks.push(self.synchronize_workspace_scroll());
            }
            if self.active_workspace.is_some() {
                tasks.push(self.save_window_view_soon());
            }
        }
        if let Some(card) = self.workspace.take_widget_focus_request() {
            let arrived = self.input_focus.arriving.take();
            tasks.push(match arrived {
                Some((_, unasked)) => {
                    self.unasked_after(unasked.front, |app| app.focus_pane_keyboard(card))
                }
                None => self.focus_pane_keyboard(card),
            });
        } else if let Some(unasked) = self.shows_unasked()
            && let Some(card) = self.workspace.focused()
            && !self
                .workspace
                .visibility(card)
                .is_some_and(VisibilityClass::is_mounted)
        {
            // Once scrolled to, it would take the keyboard from what has it.
            self.input_focus.arriving.get_or_insert((card, unasked));
        } else if self.workspace.focused().is_none()
            && let Some(lost) = self.shows_unasked().and_then(|unasked| unasked.front)
        {
            tasks.push(self.wait_for_a_pane(lost));
        }
        tasks.push(self.restore_repository_editor_focus());
        reconcile_now |= self.take_passing_sweep();
        if reconcile_now {
            tasks.push(cosmic::task::message(Message::LifecycleSweep));
        }
        if schedule_delayed_sweep {
            let delay = Duration::from_millis(self.settings.hibernation_delay_ms);
            tasks.push(self.request_lifecycle_sweep(delay));
        }
        match durable_change {
            DurableChange::Content => self.persist(),
            DurableChange::Navigation => {
                // The durable state stays current; only handing it to the
                // writer waits, and that is the expensive part.
                self.snapshot_workspace_scope();
                tasks.push(self.save_navigation_soon());
            }
            DurableChange::None if focus_changed => {
                self.snapshot_workspace_scope();
                tasks.push(self.save_navigation_soon());
            }
            DurableChange::None => {}
        }
        Task::batch(tasks)
    }

    pub(super) fn save_window_view_soon(&mut self) -> Task<Message> {
        if self.session.is_none() || !self.settings_persistence.mark_window_view_save_pending() {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(NAVIGATION_SAVE_DELAY).await;
            Message::WindowViewSaveDue
        })
    }

    /// Saves a change of navigation alone, such as focus or the open channel
    /// or worktree, within [`NAVIGATION_SAVE_DELAY`], together with whatever
    /// else changes by then.
    pub(super) fn save_navigation_soon(&mut self) -> Task<Message> {
        self.defer_save(DeferredSave::Views, false)
    }

    /// Saves a change of navigation that also carries user-authored state
    /// (such as typing into a default placeholder chat) with power-loss
    /// durability.
    pub(super) fn save_durable_navigation_soon(&mut self) -> Task<Message> {
        self.defer_save(DeferredSave::Views, true)
    }

    /// Saves a change no shared view reads within [`NAVIGATION_SAVE_DELAY`],
    /// as [`Self::save_navigation_soon`] does, but without projecting views
    /// unless navigation joins it before then.
    pub(super) fn save_snapshot_soon(&mut self) -> Task<Message> {
        self.defer_save(DeferredSave::Snapshot, false)
    }

    /// As [`Self::save_snapshot_soon`], marking the deferred save as carrying
    /// user-authored state that must be flushed for power-loss durability.
    pub(super) fn save_durable_snapshot_soon(&mut self) -> Task<Message> {
        self.defer_save(DeferredSave::Snapshot, true)
    }

    pub(super) fn defer_save(&mut self, save: DeferredSave, durable: bool) -> Task<Message> {
        if let Some(pending) = &mut self.navigation_save {
            // The burst's timer is already armed, and now saves both.
            *pending = (*pending).max(save);
            self.navigation_save_durable |= durable;
            return Task::none();
        }
        self.navigation_save = Some(save);
        self.navigation_save_durable = durable;
        self.navigation_save_generation = self.navigation_save_generation.wrapping_add(1);
        let generation = self.navigation_save_generation;
        cosmic::task::future(async move {
            tokio::time::sleep(NAVIGATION_SAVE_DELAY).await;
            Message::NavigationSaveDue(generation)
        })
    }

    /// What the navigation save timer armed for `generation` still has to
    /// save, if anything: another save may have carried it already, or a
    /// later burst armed its own timer.
    pub(super) fn navigation_save_due(&self, generation: u64) -> Option<DeferredSave> {
        self.navigation_save
            .filter(|_| generation == self.navigation_save_generation)
    }

    /// Whether the work every update does after its handler, committing
    /// settings on blur and settling queued or pending closes, may change
    /// what a projection reads. A handler's narrower projection describes
    /// only what the handler changed.
    pub(super) fn update_tail_may_close_or_commit(&self) -> bool {
        self.settings_blur_pending()
            || !self.terminal_close_state.queued.is_empty()
            || self.workspace.pending_close().is_some()
            || !self.terminal_close_state.kept_panes.is_empty()
    }

    /// What a lifecycle sweep's update projects: what the sweep changed,
    /// unless the update's tail may still close or commit something.
    pub(super) fn sweep_projection(&self, sweep: Projection) -> Projection {
        if self.update_tail_may_close_or_commit() {
            Projection::Full
        } else {
            sweep
        }
    }

    /// A navigation save timer with nothing left to save changes nothing a
    /// projection reads, so it skips the sidebar and chrome rebuild.
    pub(super) fn navigation_save_is_stale(&self, message: &Message) -> bool {
        matches!(message, Message::NavigationSaveDue(generation)
            if self.navigation_save_due(*generation).is_none())
    }

    /// Saves runtime-reported titles within [`REPORTED_TITLE_SAVE_DELAY`],
    /// together with whatever else changes by then.
    pub(super) fn save_reported_titles_soon(&mut self, card: CardId) -> Task<Message> {
        self.reported_title_save.cards.insert(card);
        self.save_reported_state_soon()
    }

    /// Saves a browser page's reported scroll offset as titles are saved:
    /// a page scrolled on and off costs at most one save per window.
    #[cfg(target_os = "linux")]
    pub(super) fn save_reported_scroll_soon(&mut self) -> Task<Message> {
        self.reported_title_save.scroll = true;
        self.save_reported_state_soon()
    }

    pub(super) fn save_reported_state_soon(&mut self) -> Task<Message> {
        if std::mem::replace(&mut self.reported_title_save.scheduled, true) {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(REPORTED_TITLE_SAVE_DELAY).await;
            Message::ReportedTitleSaveDue
        })
    }

    /// Arms a timer for `deadline`, superseding any timer already pending.
    pub(super) fn arm_lifecycle_sweep(&mut self, deadline: Instant) -> Task<Message> {
        let generation = self.lifecycle_sweep.arm(deadline);
        lifecycle_sweep_timer(
            deadline.saturating_duration_since(Instant::now()),
            generation,
        )
    }

    /// Brings the debounced sweep forward to `now + delay`, if that is sooner
    /// than the wakeup already pending.
    ///
    /// Callers report when one card's grace expires, so the sweep has to run at
    /// the earliest such time: a deadline that only ever moved later would let
    /// a steady stream of newly offscreen cards postpone the oldest card's
    /// eviction indefinitely. Sweeping early costs nothing, because whatever a
    /// sweep leaves un-evicted re-arms itself from the manager.
    pub(super) fn request_lifecycle_sweep(&mut self, delay: Duration) -> Task<Message> {
        let Some(requested) = Instant::now().checked_add(delay) else {
            // A configured delay this large can never elapse anyway.
            return Task::none();
        };
        if sweep_needs_rearming(self.lifecycle_sweep.deadline, requested) {
            self.arm_lifecycle_sweep(requested)
        } else {
            Task::none()
        }
    }

    pub(super) fn lifecycle_sweep_elapsed(
        &mut self,
        generation: u64,
    ) -> (Task<Message>, Projection) {
        let now = Instant::now();
        match self.lifecycle_sweep.check_elapsed(generation, now) {
            SweepElapsed::Ignored => (Task::none(), Projection::Unchanged),
            SweepElapsed::Rearm {
                deadline,
                generation,
            } => (
                lifecycle_sweep_timer(deadline.saturating_duration_since(now), generation),
                Projection::Unchanged,
            ),
            SweepElapsed::Due => {
                let (sweep, projection) = self.lifecycle_sweep_update();
                // That reconcile made the manager's exposure current, so the next
                // wakeup can be placed exactly when the earliest card still holding
                // its grace exhausts it.
                (
                    Task::batch([sweep, self.reschedule_offscreen_lifecycle_sweep()]),
                    projection,
                )
            }
        }
    }

    pub(super) fn lifecycle_sweep(&mut self) -> Task<Message> {
        self.lifecycle_sweep_update().0
    }

    /// Brings up the cards on screen and lets go of those that left it, and
    /// answers how much of the workspace projection that changed: see
    /// [`Self::reconcile_lifecycle`].
    pub(super) fn lifecycle_sweep_update(&mut self) -> (Task<Message>, Projection) {
        let mut visible = HashSet::new();
        // On screen, but only until the camera has gone by.
        let mut passing = HashSet::new();
        let mut prefetch = HashSet::new();
        for (id, visibility) in self.workspace.mounted_visibility() {
            // A card in a worktree being deleted is not brought up: its
            // session is being closed, and one started now would outlive the
            // directory it runs in.
            if self
                .card_state(id)
                .is_some_and(|card| self.project_ui.deleting_card(card))
            {
                continue;
            }
            if visibility == VisibilityClass::Visible {
                visible.insert(id);
                if self.workspace.is_passing(id) {
                    passing.insert(id);
                }
            } else if visibility == VisibilityClass::Overscan {
                let browser = match self.cards.get(&id) {
                    Some(CardRuntime::Terminal(_))
                    | Some(CardRuntime::Repository(_))
                    | Some(CardRuntime::PullRequests(_))
                    | Some(CardRuntime::Settings)
                    | Some(CardRuntime::Accounts)
                    | Some(CardRuntime::Automations)
                    | Some(CardRuntime::Work) => false,
                    #[cfg(target_os = "linux")]
                    Some(CardRuntime::Browser(_)) => true,
                    _ => self
                        .card_state(id)
                        .is_some_and(|card| matches!(card.kind, CardKind::Browser(_))),
                };
                if !browser {
                    prefetch.insert(id);
                }
            }
        }
        // A page its agent drives keeps running wherever the pane is, as the
        // band beside the screen does.
        #[cfg(target_os = "linux")]
        prefetch.extend(
            self.driven_browser_cards()
                .filter(|card| !visible.contains(card)),
        );
        // The pane the workspace switcher previews is on screen there,
        // whichever workspace holds it.
        if let Some(card) = self.chrome_ui.workspace_switcher_preview {
            visible.insert(card);
        }
        // An ended card holds no lifecycle slot, so the reconcile below never
        // brings it up; its final screen is asked for once it is on screen.
        let retained = self.attach_retained_outputs(visible.iter().copied().collect::<Vec<_>>());
        self.lifecycle_sweep.destination =
            (!passing.is_empty()).then(|| self.workspace.camera().target());
        let (reconciled, projection) = self.reconcile_lifecycle(&visible, &passing, &prefetch);
        (Task::batch([reconciled, retained]), projection)
    }

    /// Whether the cards the last sweep left cold as passing are owed
    /// another: the camera is at rest, so whichever is still on screen is
    /// there to stay, or it has a new destination, which may be one of them.
    pub(super) fn take_passing_sweep(&mut self) -> bool {
        let camera = self.workspace.camera();
        self.lifecycle_sweep
            .take_passing(camera.is_animating(), camera.target())
    }

    /// Applies what the lifecycle decides for the cards on screen, beside it
    /// and passing, and answers how much of the workspace projection that
    /// changed. A card's exposure is read as runtimes start, attach or wake,
    /// never by a projection, so a reconcile that only moves exposures, as
    /// switching between panes that are all running does, changes nothing a
    /// projection reads. Bringing a card up or letting one go changes its
    /// runtime and residency, which projections read: the transcript
    /// probes, for one.
    pub(super) fn reconcile_lifecycle(
        &mut self,
        visible: &HashSet<CardId>,
        passing: &HashSet<CardId>,
        prefetch: &HashSet<CardId>,
    ) -> (Task<Message>, Projection) {
        let now = Instant::now();
        let actions = self.lifecycle.reconcile_focused_in_flight(
            visible,
            passing,
            prefetch,
            self.workspace.focused(),
            now,
        );
        let projection = if actions
            .iter()
            .all(|action| matches!(action, LifecycleAction::SetExposure { .. }))
        {
            Projection::Unchanged
        } else {
            Projection::Full
        };
        // Exposure and residency are this run's presence, not the workspace's,
        // so a sweep saves nothing of its own.
        let mut tasks = Vec::new();
        let mut released_lsp_paths = Vec::new();
        let mut schedule_sweep = false;
        for action in actions {
            match action {
                LifecycleAction::SetExposure { card, exposure } => {
                    self.set_exposure(card, exposure);
                }
                LifecycleAction::Hydrate { card, epoch } => {
                    tracing::debug!(target: "cagents::lifecycle", action = "hydrate", ?card);
                    self.set_residency(card, Residency::Hydrating { epoch });
                    let deferred_session = deferred_terminal_session(
                        self.card_state(card),
                        matches!(self.cards.get(&card), Some(CardRuntime::Loading)),
                    );
                    if let Some(session) = deferred_session {
                        tasks.push(self.start_terminal(
                            card,
                            session,
                            visible.contains(&card),
                            TerminalStartIntent::Background,
                        ));
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    let mut deferred_browser_started = false;
                    #[cfg(not(target_os = "linux"))]
                    let deferred_browser_started = false;
                    #[cfg(target_os = "linux")]
                    let deferred_browser =
                        self.card_state(card).and_then(|state| match &state.kind {
                            CardKind::Browser(session)
                                if matches!(self.cards.get(&card), Some(CardRuntime::Loading)) =>
                            {
                                Some(session.clone())
                            }
                            _ => None,
                        });
                    #[cfg(target_os = "linux")]
                    if let Some(session) = deferred_browser {
                        if let Some(reason) = self.browser_unavailable_reason() {
                            self.settle_unavailable_browser(card, reason);
                            continue;
                        }
                        let Some(factory) = self.browser_factory.clone() else {
                            tasks.push(cosmic::task::message(Message::InitializeBrowserFactory));
                            continue;
                        };
                        let profile = match self.browser_launch(card) {
                            browser_agents::Launch::Open(profile) => profile,
                            // Resumed once the window knows whose it is.
                            browser_agents::Launch::Wait => {
                                tasks.push(self.browser_wait_deadline());
                                continue;
                            }
                        };
                        let (session, draft) = self.browser_start(card, &session, profile.as_ref());
                        match spawn_browser(
                            BrowserStart {
                                session: &session,
                                draft: draft.as_ref(),
                                window: None,
                            },
                            profile,
                            self.browser_driven(card),
                            visible.contains(&card),
                            effective_surface_scale(
                                self.window_geometry.scale_factor,
                                self.settings.ui_scale,
                            ),
                            Some(factory),
                        ) {
                            Ok(runtime) => {
                                self.browser_started(card);
                                self.cards
                                    .insert(card, CardRuntime::Browser(Box::new(runtime)));
                                deferred_browser_started = true;
                            }
                            Err(message) => {
                                self.status = Some(self.fail_runtime_notice(
                                    Raised::Background,
                                    card,
                                    message,
                                    PaneFailure::Open,
                                ));
                                tasks.push(cosmic::task::message(Message::LifecycleSweep));
                                continue;
                            }
                        }
                    }
                    let result = if deferred_browser_started {
                        Some(Ok(()))
                    } else {
                        match self.cards.get(&card) {
                            Some(runtime) => runtime.hydrate(visible.contains(&card)),
                            None => Some(Ok(())),
                        }
                    };
                    let Some(result) = result else {
                        continue;
                    };
                    match result {
                        Ok(()) => {
                            self.lifecycle.hydration_finished(card, epoch, Ok(()));
                            self.set_residency(card, Residency::Hot);
                            self.resolve_notice(NoticeKey::PaneFailure(card));
                            self.resolve_notice(NoticeKey::PaneUnload(card));
                            tasks.push(self.resume_lsp_document(card));
                            schedule_sweep |= offscreen_hot(&self.lifecycle, card);
                        }
                        Err(message) => {
                            self.status = Some(self.fail_runtime_notice(
                                Raised::Background,
                                card,
                                message,
                                PaneFailure::Reload,
                            ));
                            tasks.push(cosmic::task::message(Message::LifecycleSweep));
                        }
                    }
                }
                LifecycleAction::Hibernate { card, epoch } => {
                    tracing::debug!(target: "cagents::lifecycle", action = "hibernate", ?card);
                    let result = match self.cards.get(&card) {
                        Some(runtime) => runtime.hibernate(),
                        None => Ok(()),
                    };
                    match result {
                        Ok(()) => {
                            self.resolve_notice(NoticeKey::PaneUnload(card));
                            self.lifecycle.hibernation_finished(card, epoch);
                            self.set_residency(card, Residency::Hibernated);
                            released_lsp_paths.extend(self.suspend_lsp_document(card));
                        }
                        Err(message) => {
                            if let Some(residency) =
                                rollback_failed_hibernation(&mut self.lifecycle, card, epoch, now)
                            {
                                self.set_residency(card, residency);
                                schedule_sweep = true;
                            }
                            // Nothing was lost: the pane stays loaded, and
                            // the next sweep tries again.
                            self.status = Some(self.unload_failed_notice(card, message));
                        }
                    }
                }
            }
        }
        // Settle the sweep before retrying so a pane hibernating or waking in
        // this sweep has already released or reopened its own document.
        for path in released_lsp_paths {
            tasks.push(self.retry_visible_lsp_document(&path, visible));
        }
        if schedule_sweep {
            let delay = Duration::from_millis(self.settings.hibernation_delay_ms);
            tasks.push(self.request_lifecycle_sweep(delay));
        }
        (Task::batch(tasks), projection)
    }

    pub(super) fn drain_terminal(&mut self, card: CardId, generation: u64) -> Task<Message> {
        self.drain_terminal_update(card, generation).0
    }

    /// Drain controls and lifecycle events on every wake, independently of grid
    /// repaint. Answers how much of the workspace projection the wake changed.
    pub(super) fn drain_terminal_update(
        &mut self,
        card: CardId,
        _generation: u64,
    ) -> (Task<Message>, Projection) {
        if self.chat_start_pending(card) {
            return (Task::none(), Projection::Unchanged);
        }
        let (proof, worker, collected, clear, resumed, typing_lost, paste_held) = {
            let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
                return (Task::none(), Projection::Unchanged);
            };
            // Before the worker: a surface that attaches hears which one it
            // has ahead of what that worker reported.
            let collected = handle.events().try_iter().collect::<Vec<_>>();
            (
                handle.host_proof(),
                handle.execution_instance(),
                collected,
                handle.take_scrollback_clear_updates(),
                handle.take_input_resumed(),
                handle.take_typing_lost(),
                handle.take_paste_held(),
            )
        };
        if (typing_lost || paste_held)
            && self.ended_terminal(card).is_none()
            && !self.terminal_close_pending(card)
        {
            // Recorded, not set as the status: the failure that lost it may
            // be told in this same update.
            let pane = self.terminal_notice_pane(card);
            self.notices.record(if paste_held {
                terminal_notices::paste_held_notice(card, &pane)
            } else {
                terminal_notices::typing_lost_notice(card, &pane)
            });
        }
        if clear.accepted {
            self.terminal_scrollback_clear_accepted(card);
        }
        if let Some(reason) = clear.refusal {
            self.report_scrollback_clear_refusal(card, reason);
        }
        if let Some((instance, owner)) = worker.zip(proof.clone())
            && let Some(CardKind::Terminal(source)) = self.card_state(card).map(|s| &s.kind)
        {
            self.shared_views.terminal_source_workers.insert(
                card,
                (
                    source.id,
                    crate::workspace_model::views::TerminalRemovalBasis::Worker { owner, instance },
                ),
            );
        }
        let mut durable_changed = false;
        let mut metadata_changed = false;
        // A reported title is durable, but only chrome reads it and its save
        // can wait; see `REPORTED_TITLE_SAVE_DELAY`.
        let mut title_changed = false;
        let mut recovery = None;
        let mut paste_lost = false;
        let mut clipboard_task = Task::none();
        let mut rejoin_look = Task::none();
        let mut exit_look = Task::none();
        if let Some(proof) = proof
            && self.ended_terminal(card).is_none()
        {
            metadata_changed |= self
                .terminal_close_state
                .uncertain_proofs
                .remove(&card)
                .is_some();
            let live = TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            };
            // The host republishes its proof on every wake, so this is reached at
            // PTY-output rate. Only a genuine identity change is durable, and
            // `card_state_mut` copies the snapshot the writer thread still holds.
            if let Some(current) = terminal_continuity(self.card_state(card))
                && *current != live
                && let Some(state) = self.card_state_mut(card)
                && let CardKind::Terminal(session) = &mut state.kind
            {
                session.continuity = live;
                durable_changed = true;
            }
        }
        for event in collected {
            match event {
                // An ended terminal runs no agent. A surface attached after
                // the end replays the activity it once reported, which must
                // not bring a finished agent's row back to life.
                TerminalEvent::AgentActivityChanged(activity) => {
                    if self.ended_terminal(card).is_none()
                        && self.sidebar_state.card_activity(card) != activity
                    {
                        metadata_changed = true;
                        self.observe_agent_activity_for_card(card, activity);
                    }
                }
                TerminalEvent::TitleChanged(title) => {
                    title_changed |= self.apply_reported_title(card, title);
                }
                TerminalEvent::WorkingDirectoryChanged(path) => {
                    if self.terminal_ui.working_directories.get(&card) != Some(&path) {
                        self.terminal_ui.working_directories.insert(card, path);
                        metadata_changed = true;
                    }
                }
                TerminalEvent::ClipboardText { request, result } => {
                    if let Some(latest) = self.terminal_ui.take_primary(request) {
                        if latest
                            && let Ok(text) = result
                            && !text.trim().is_empty()
                        {
                            clipboard_task = clipboard_task.chain(
                                iced::runtime::clipboard::write_primary(text)
                                    .map(cosmic::Action::App),
                            );
                        }
                        continue;
                    }
                    let pending = self.terminal_ui.find.get_mut(&card).and_then(|find| {
                        find.pending_copy.take_if(|pending| pending.request == request)
                    });
                    match result {
                        Ok(text) => {
                            if let Some(pending) = pending
                                && !text.trim().is_empty()
                            {
                                clipboard_task = clipboard_task.chain(pending.intent.write_literal(text));
                                self.terminal_took_request(card);
                            }
                        }
                        Err(message) => {
                            metadata_changed = true;
                            let pane = self.terminal_notice_pane(card);
                            self.status = Some(terminal_notices::copy_failed_notice(
                                card, &pane, message,
                            ));
                        }
                    }
                }
                TerminalEvent::ClipboardWrite { clipboard, text } => {
                    clipboard_task =
                        clipboard_task.chain(self.write_program_clipboard(card, clipboard, text));
                }
                TerminalEvent::SearchResults {
                    request,
                    query,
                    matches,
                    truncated,
                    ..
                } => {
                    self.terminal_search_results(card, request, query, matches, truncated);
                }
                TerminalEvent::ConversationTitleChanged(title) => {
                    if let Some(title) = crate::workspace_model::channel_title(&title) {
                        metadata_changed |= self.suggest_channel_title(
                            card,
                            title,
                            crate::model::ChannelTitleSource::Provider,
                        );
                    }
                }
                TerminalEvent::ResumeHintChanged(hint) => {
                    if self.card_state(card).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Terminal(session) if session.resume_hint != hint)
                    })
                        && let Some(state) = self.card_state_mut(card)
                        && let CardKind::Terminal(session) = &mut state.kind
                    {
                        session.resume_hint = hint;
                        durable_changed = true;
                    }
                }
                TerminalEvent::Bell => {
                    self.observe_agent_update_for_card(card);
                    metadata_changed = true;
                }
                // Root exit is not PTY completion: a descendant may still
                // accept input and produce output. Keep its live surface, and
                // say so if it doesn't end at once.
                TerminalEvent::Exited {
                    exit_code: 0,
                    signal: None,
                    ..
                } => {
                    exit_look = self.terminal_program_exited(card, worker);
                }
                TerminalEvent::Exited {
                    exit_code,
                    signal,
                    intentional,
                } => {
                    exit_look = self.terminal_program_exited(card, worker);
                    self.retire_ended_terminal(card, exit_code, signal.as_deref(), intentional);
                    durable_changed = true;
                }
                TerminalEvent::Completed {
                    exit_code,
                    signal,
                    intentional,
                } => {
                    self.terminal_ui.left_running.remove(&card);
                    self.terminal_ui.program_exits.remove(&card);
                    self.retire_ended_terminal(card, exit_code, signal.as_deref(), intentional);
                    self.refresh_completed_terminal_find(card);
                    durable_changed = true;
                }
                TerminalEvent::InputRejected { operation, message } => {
                    // The hosted adapter proved this individual command was
                    // refused before effects. Its live terminal remains owned;
                    // retry is the reader's choice, never an automatic replay.
                    if matches!(self.cards.get(&card), Some(CardRuntime::Terminal(_)))
                        && self.ended_terminal(card).is_none()
                        && !self.terminal_close_pending(card)
                    {
                        tracing::debug!(%card, operation, "terminal refused input");
                        let pane = self.terminal_notice_pane(card);
                        self.status = Some(terminal_notices::input_rejected_notice(
                            card, &pane, message,
                        ));
                    }
                }
                TerminalEvent::InputNotice { operation, message } => {
                    // This typed worker notice may follow partial delivery.
                    // Preserve the live attachment without replaying input or
                    // treating an acknowledged nonfatal condition as failure.
                    if matches!(self.cards.get(&card), Some(CardRuntime::Terminal(_)))
                        && self.ended_terminal(card).is_none()
                        && !self.terminal_close_pending(card)
                    {
                        let pane = self.terminal_notice_pane(card);
                        self.status = Some(terminal_notices::input_notice(
                            card, &pane, operation, message,
                        ));
                    }
                }
                // The pane keeps its output and says so under it.
                TerminalEvent::Error {
                    operation: "wait for processes left running",
                    ..
                } => {
                    metadata_changed = true;
                    self.terminal_ui.left_running.insert(card, worker);
                }
                TerminalEvent::Error { operation, message } => {
                    metadata_changed = true;
                    let pane = self.terminal_notice_pane(card);
                    if let Some(notice) =
                        terminal_notices::operation_notice(card, &pane, operation, &message)
                    {
                        self.status = Some(notice);
                        continue;
                    }
                    // Commands already in flight can lose the race with the
                    // process ending. They cannot turn an end into a failure.
                    if self.ended_terminal(card).is_some() {
                        continue;
                    }
                    let notice =
                        terminal_notices::failure_notice(card, &pane, operation, &message);
                    let message = format!("terminal {operation}: {message}");
                    if matches!(
                        operation,
                        "connect to cagents daemon" | "attach hosted terminal"
                    ) {
                        self.note_terminal_lost(card);
                        if self.has_terminal_transfer(card) {
                            // It goes with this connection.
                            paste_lost = true;
                            self.notices
                                .record(terminal_notices::paste_held_notice(card, &pane));
                        }
                    }
                    if operation == "connect to cagents daemon"
                        && let Some(proof) = terminal_continuity(self.card_state(card))
                            .and_then(TerminalContinuity::live_proof)
                    {
                        self.terminal_close_state.uncertain_proofs.insert(card, proof);
                        self.forget_terminal_rejoin(card);
                        rejoin_look = self.look_for_terminal_lost_off_the_primary(card);
                    }
                    if operation == "connect to cagents daemon"
                        && let Some(state) = self.card_state(card)
                        && let CardKind::Terminal(session) = &state.kind
                        && session.continuity.live_proof().is_some()
                    {
                        let session = session.clone();
                        let visible = self.exposure(card) == Exposure::Visible;
                        // Failing the runtime below forgets that it was
                        // hibernated, which decides how it recovers.
                        let hibernated = self
                            .lifecycle
                            .state(card)
                            .filter(|(_, residency)| **residency == Residency::Hibernated)
                            .map(|(exposure, _)| *exposure);
                        if self.terminal_recovery.recovery_attempts.insert(session.id) {
                            recovery = Some((session, visible, hibernated));
                        }
                    }
                    self.fail_runtime(card, message);
                    durable_changed = true;
                    if recovery.is_none() {
                        self.status = Some(notice);
                    }
                }
            }
        }
        if self.ended_terminal(card).is_none() {
            let activity = self.cards.get(&card).and_then(|runtime| match runtime {
                CardRuntime::Terminal(handle) => handle.agent_activity(),
                _ => None,
            });
            if self.sidebar_state.card_activity(card) != activity {
                metadata_changed = true;
                self.observe_agent_activity_for_card(card, activity);
            }
        }
        // After the events, which may tell of the refusal it followed.
        if resumed {
            self.terminal_took_request(card);
        }
        // Attention follows semantic agent transitions, not ordinary terminal output.
        // A save now carries any reported title with it.
        let title_save = if durable_changed {
            self.persist();
            Task::none()
        } else if title_changed {
            self.save_reported_titles_soon(card)
        } else {
            Task::none()
        };
        if let Some((session, visible, hibernated)) = recovery {
            // A hibernated agent kept attached for its row goes back to
            // waiting for its card: it may be attached again, but launching it
            // again is the user's decision, made by opening the card.
            if let Some(exposure) =
                hibernated.filter(|_| !visible && agent_ui::observes_terminal_agent(&session))
            {
                self.lifecycle
                    .register(card, exposure, Residency::Hibernated, Instant::now());
                self.set_residency(card, Residency::Hibernated);
                self.cards.insert(card, CardRuntime::Loading);
                self.terminal_adoption
                    .restored_agent_attaches
                    .push_back(card);
                return (
                    Task::batch([title_save, rejoin_look, self.attach_next_restored_agent()]),
                    Projection::Full,
                );
            }
            let residency = Residency::Hydrating {
                epoch: unix_millis().max(1) as u64,
            };
            self.set_residency(card, residency.clone());
            self.lifecycle.register(
                card,
                if visible {
                    Exposure::Visible
                } else {
                    Exposure::Offscreen
                },
                residency,
                Instant::now(),
            );
            self.cards.insert(card, CardRuntime::Loading);
            let typing_waits = self.wait_for_terminal(card, paste_lost);
            return (
                Task::batch([
                    title_save,
                    rejoin_look,
                    typing_waits,
                    self.start_terminal(card, session, visible, TerminalStartIntent::Background),
                ]),
                Projection::Full,
            );
        }
        let projection = if metadata_changed || durable_changed {
            Projection::Full
        } else if title_changed {
            Projection::Chrome
        } else {
            Projection::Unchanged
        };
        (
            Task::batch([
                clipboard_task,
                exit_look,
                title_save,
                rejoin_look,
                self.refresh_live_terminal_find(card),
            ]),
            projection,
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) fn handle_browser_event(
        &mut self,
        id: CardId,
        event: BrowserEvent,
    ) -> Task<Message> {
        // Logins go to the person's profile, so only the person's page
        // offers them; an agent's page appearing doesn't interrupt with it.
        // CEF's profile keeps them and asks when to offer.
        if let BrowserEvent::OfferImport(reason) = event {
            if self.browser_import.open() {
                // The person already opened the import dialog by hand; answer
                // the host's offer now instead of re-opening the dialog later (#8094).
                self.browser_import.offer = None;
                if let Some(CardRuntime::Browser(browser)) = self.cards.get(&id) {
                    let _ = browser.handle.import_offered();
                }
            } else {
                self.browser_import.offer = Some(reason);
            }
        }
        if self.browser_import.offer.is_some()
            && !self.modal_is_open()
            && self.card_browser_agent(id).is_none()
            && matches!(
                event,
                BrowserEvent::LifecycleChanged(crate::browser::BrowserLifecycle::Visible)
                    | BrowserEvent::OfferImport(_)
            )
        {
            let _ = self.update_browser_import(browser_import_ui::Action::Open);
        }
        let mut tasks = Vec::new();
        let mut durable_changed = false;
        match event {
            BrowserEvent::UrlChanged(url) => {
                self.browser_document_left(id, &url);
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.address.report_location(&url);
                }
                if self
                    .browser_session(id)
                    .is_some_and(|session| session.current_url != url)
                {
                    self.note_held_page(id);
                }
                if let Some(session) = self.browser_session_mut(id)
                    && session.current_url != url
                {
                    session.current_url = url;
                    self.save_kept_page(id);
                    durable_changed = true;
                }
                // The person may have gone somewhere in a pane that stood in
                // blank only until they did.
                if self.settle_stand_in(id) {
                    tasks.push(cosmic::task::message(Message::LifecycleSweep));
                }
                // The site is the page's saved name. An address reported
                // again also replaces a page's title an earlier build saved.
                if self.browser_stand_in(id).is_none()
                    && let Some(CardKind::Browser(session)) =
                        self.card_state(id).map(|card| &card.kind)
                {
                    let site = session.site().to_owned();
                    durable_changed |= self.apply_reported_title(id, site);
                }
            }
            BrowserEvent::HistoryChanged { entries, current } => {
                #[cfg(target_os = "linux")]
                self.browser_history_moved(id, &entries, current);
                // The engine reports its history again with each address
                // and load; only a change is saved.
                if self.browser_session(id).is_some_and(|session| {
                    session.history != entries || session.history_index != current
                }) {
                    self.note_held_page(id);
                }
                if let Some(session) = self.browser_session_mut(id)
                    && (session.history != entries || session.history_index != current)
                {
                    session.history = entries;
                    session.history_index = current;
                    self.save_kept_page(id);
                    durable_changed = true;
                }
            }
            // A pane standing in shows the person's page under a saved card
            // that may be an agent's, and a pane saved by address alone
            // reopens at its top: neither saves where the page was.
            BrowserEvent::ScrollChanged { x, y } if self.browser_stand_in(id).is_none() => {
                if let Some(session) = self.browser_session_mut(id)
                    && session.fidelity != BrowserRestoreFidelity::UrlOnly
                    && (session.scroll_x, session.scroll_y) != (x, y)
                {
                    session.scroll_x = x;
                    session.scroll_y = y;
                    tasks.push(self.save_reported_scroll_soon());
                }
            }
            // Reported with each document the pane shows: `None` for one
            // without a title.
            BrowserEvent::TitleChanged(title) => {
                let title = title.as_deref().and_then(browser_host::tab_title);
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id)
                    && browser.title != title
                {
                    browser.title = title;
                    tasks.push(self.sync_scoped_chrome(&[id]));
                }
            }
            BrowserEvent::InputMethod(ime) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.ime = ime;
                }
            }
            BrowserEvent::CursorChanged(cursor) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.cursor = Some(cursor);
                }
            }
            BrowserEvent::Found { current, total } => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id)
                    && let Some(find) = &mut browser.find
                {
                    find.found(current, total);
                }
            }
            BrowserEvent::Zoomed(percent) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.zoom = percent;
                }
            }
            BrowserEvent::Delegate(delegate) => match delegate {
                DelegateRequest::ClipboardRead {
                    id: request,
                    primary,
                } => {
                    let Some(CardRuntime::Browser(browser)) = self.cards.get(&id) else {
                        return Task::none();
                    };
                    let source = browser.handle.event_source_id();
                    let read = if primary {
                        iced::runtime::clipboard::read_primary().map(Ok)
                    } else {
                        iced::runtime::clipboard::read_result()
                    };
                    tasks.push(
                        read.map(move |value| Message::ClipboardRead {
                            card: id,
                            source,
                            request,
                            value,
                        })
                        .map(cosmic::Action::App),
                    );
                }
                DelegateRequest::ClipboardPermission {
                    id: request,
                    origin,
                    embedder,
                } => {
                    tasks.push(self.ask_browser_clipboard_read(id, request, origin, embedder));
                }
                DelegateRequest::ClipboardWrite {
                    text,
                    primary: true,
                } => {
                    tasks.push(
                        iced::runtime::clipboard::write_primary(text).map(cosmic::Action::App),
                    );
                }
                DelegateRequest::ClipboardWrite {
                    text,
                    primary: false,
                } => {
                    chat_ui::invalidate_copy_intent();
                    tasks.push(iced::clipboard::write(text).map(cosmic::Action::App));
                }
                DelegateRequest::ClipboardClear => {
                    chat_ui::invalidate_copy_intent();
                    tasks.push(iced::clipboard::write(String::new()).map(cosmic::Action::App));
                }
                DelegateRequest::NewWindow {
                    url,
                    background,
                    window,
                } => {
                    let url = url.unwrap_or_else(|| {
                        Url::parse("about:blank").expect("about:blank is a valid URL")
                    });
                    // An agent's popup opens as another of its pages, in its
                    // profile, unless the daemon refuses it.
                    let popup = self
                        .browser_agent_popup(id, url.clone())
                        .unwrap_or_else(|| {
                            cosmic::task::message(Message::OpenPageWindow {
                                opener: id,
                                url,
                                background,
                                window,
                            })
                        });
                    tasks.push(popup);
                }
            },
            BrowserEvent::LifecycleChanged(lifecycle) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.lifecycle = lifecycle;
                }
                if lifecycle == crate::browser::BrowserLifecycle::Hibernated {
                    self.follow_kept_page(id);
                    self.browser_document_slept(id);
                    // So is the page that asked, which nothing else says.
                    self.refuse_browser_clipboard_read(id);
                }
            }
            BrowserEvent::Error(error) => {
                tracing::warn!(card = ?id, %error, "browser operation failed");
                self.status = Some(TransientNotice::failure(
                    Raised::Background,
                    BROWSER_ACTION_FAILED,
                    error,
                ));
            }
            BrowserEvent::Crashed { reason, .. } => {
                self.fail_runtime(id, reason.clone());
                durable_changed = true;
                self.status = Some(
                    TransientNotice::error(
                        Raised::Background,
                        "The browser stopped unexpectedly".to_owned(),
                    )
                    .with_key(NoticeKey::PaneFailure(id)),
                );
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
            BrowserEvent::Unreached { reason } => {
                // Its pane says why; nothing the person had running stopped,
                // so a notice would add nothing — unless the helper is from a
                // different version, where reopening the window resolves it.
                if reason == crate::browser::HOST_VERSION_MISMATCH {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Asked,
                            "The browser is from a different version of cagents.",
                        )
                        .with_key(NoticeKey::WindowVersionMismatch),
                    );
                }
                let failure = terminal_failure::Failure::Browser(reason.clone());
                self.fail_runtime_with(id, reason, failure);
                durable_changed = true;
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
            BrowserEvent::Hung { reason } => {
                let failure = terminal_failure::Failure::Browser(reason.clone());
                self.fail_runtime_with(id, reason, failure);
                durable_changed = true;
                // A tab that isn't shown lost its page too.
                self.status = Some(
                    TransientNotice::error(
                        Raised::Background,
                        "The browser stopped responding".to_owned(),
                    )
                    .with_key(NoticeKey::PaneFailure(id)),
                );
                tasks.push(cosmic::task::message(Message::LifecycleSweep));
            }
            BrowserEvent::ClosedByContent => {
                tasks.push(cosmic::task::message(Message::PageClosed(id)));
            }
            BrowserEvent::Unrenderable(document) => {
                tasks.push(self.browser_document_found(id, document));
            }
            BrowserEvent::PdfFetch { job, update } => {
                tasks.push(self.browser_document_pdf_fetch(id, job, update));
            }
            BrowserEvent::Refused { scheme, popup } => {
                tasks.push(self.browser_navigation_refused(id, &scheme, popup));
            }
            BrowserEvent::Unsandboxed(why) => {
                let host = cagents::companion::Product::Browser.beside_current().ok();
                self.report_notice(browser_host::unsandboxed_notice(why, host.as_deref()));
            }
            BrowserEvent::CookiesWithoutKeyring => {
                self.report_notice(browser_host::cookies_without_keyring_notice());
            }
            BrowserEvent::AgentConnected(connected) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.agent_connected = connected;
                }
            }
            BrowserEvent::Ready { .. } => {
                self.resolve_notice(NoticeKey::PaneFailure(id));
                self.resolve_notice(NoticeKey::PaneUnload(id));
                if self.finish_initial_hydration(id, Ok(())) {
                    let delay = Duration::from_millis(self.settings.hibernation_delay_ms);
                    tasks.push(self.request_lifecycle_sweep(delay));
                }
                durable_changed = true;
            }
            BrowserEvent::LoadStateChanged(state) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.load_state = (!state.eq_ignore_ascii_case("complete")).then_some(state);
                }
            }
            BrowserEvent::DocumentStarted {
                arrival,
                unverified,
            } => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.unverified = unverified;
                    browser.cut_off = false;
                }
                self.browser_document_replaced(id, arrival);
                // The page that asked is gone.
                self.refuse_browser_clipboard_read(id);
                tasks.push(self.browser_menu_document_started(id));
                tasks.push(self.update_browser_view(id, browser_view::Action::CloseFind));
                self.browser_document_started(id, arrival);
            }
            BrowserEvent::Waiting(waiting) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.waiting = waiting;
                }
            }
            BrowserEvent::Followed => self.browser_followed(id),
            BrowserEvent::Elsewhere(elsewhere) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.elsewhere = elsewhere;
                }
                if elsewhere {
                    self.browser_page_left(id);
                    // They were about the page as it was here.
                    self.put_browser_document_away(id);
                    self.refuse_browser_clipboard_read(id);
                    tasks.push(self.browser_menu_document_started(id));
                    tasks.push(self.update_browser_view(id, browser_view::Action::CloseFind));
                }
            }
            BrowserEvent::CutOff(cut_off) => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&id) {
                    browser.cut_off = cut_off;
                }
            }
            BrowserEvent::Dialog(dialog) => {
                tasks.push(self.browser_dialog_changed(id, dialog));
            }
            BrowserEvent::ContextMenu(menu) => tasks.push(self.open_browser_menu(id, menu)),
            BrowserEvent::ContextMenuGone(menu) => {
                tasks.push(self.browser_menu_gone(id, menu));
            }
            // Taken in above.
            BrowserEvent::OfferImport(_) => {}
            BrowserEvent::FocusChanged(_) | BrowserEvent::ScrollChanged { .. } => {}
        }
        if durable_changed {
            self.persist();
        }
        Task::batch(tasks)
    }

    pub(super) fn synchronize_sidebar_selection(&mut self) {
        // What is open with a bot is not where the person is.
        if self.durable.active_channel.is_some() || self.shown_bot_place().is_some() {
            return;
        }
        let Some(card) = self.workspace.focused().and_then(|id| self.card_state(id)) else {
            return;
        };
        let open_worktree = |path: &Path| {
            self.first_worktree_at(path)
                .map(|(project, worktree)| SidebarAction::OpenWorktree {
                    project_id: project.id,
                    worktree_id: worktree.id,
                    path: worktree.path.clone(),
                })
        };
        let action = match &card.kind {
            CardKind::Repository(view) => self
                .sidebar_model
                .projects
                .iter()
                .find(|project| project.id == view.project)
                .and_then(|project| {
                    project
                        .worktrees
                        .iter()
                        .find(|worktree| worktree.path == view.worktree)
                        .map(|worktree| SidebarAction::OpenWorktree {
                            project_id: project.id,
                            worktree_id: worktree.id,
                            path: worktree.path.clone(),
                        })
                        .or_else(|| {
                            Some(SidebarAction::OpenRepository {
                                project_id: project.id,
                                repository: project.repository.clone(),
                            })
                        })
                }),
            CardKind::Terminal(session) => open_worktree(&session.launch.working_directory),
            CardKind::Chat(session) => open_worktree(&session.launch.recipe.working_directory),
            CardKind::Browser(session) => self.sidebar_model.projects.iter().find_map(|project| {
                #[cfg(target_os = "linux")]
                let session = self.browser_own_session(card.id).unwrap_or(session);
                project
                    .display_pull_requests()
                    .iter()
                    .find(|pull_request| pull_request.url == session.current_url)
                    .map(|pull_request| SidebarAction::OpenPullRequest {
                        project_id: project.id,
                        number: pull_request.number,
                        url: pull_request.url.clone(),
                    })
            }),
            CardKind::PullRequests(view) => view.selected_number.and_then(|number| {
                self.sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == view.repository)
                    .and_then(|project| {
                        project
                            .display_pull_requests()
                            .iter()
                            .find(|pull_request| pull_request.number == number)
                            .map(|pull_request| SidebarAction::OpenPullRequest {
                                project_id: project.id,
                                number,
                                url: pull_request.url.clone(),
                            })
                    })
            }),
            CardKind::Settings | CardKind::Accounts | CardKind::Automations | CardKind::Work => {
                None
            }
        };
        if let Some(action) = action {
            if let SidebarAction::OpenWorktree {
                project_id,
                worktree_id,
                ..
            } = &action
                && let Some(project) = self.sidebar_model.project(*project_id)
            {
                self.sidebar_state
                    .reveal_worktree(project, *worktree_id, false);
            }
            self.sidebar_state.apply(&action);
        }
    }

    pub(super) fn active_workspace_destination(&self) -> Option<WorkspaceDestination> {
        self.workspace_destination(
            self.durable.active_channel,
            self.active_workspace.as_deref(),
        )
    }

    /// Where a pane closed now reopens: the place the window shows, or in
    /// the workspace, whose slots come from anywhere, the pane's own.
    pub(super) fn closed_pane_destination(&self, card: CardId) -> Option<WorkspaceDestination> {
        if !self.slots_shown() {
            return self.active_workspace_destination();
        }
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| channel.id);
        let scope = self.durable.card_scopes.get(&card);
        self.workspace_destination(channel, scope.map(PathBuf::as_path))
    }

    /// The destination of channel `channel`, or else of the folder or
    /// worktree at `path`.
    pub(super) fn workspace_destination(
        &self,
        channel: Option<crate::model::ChannelId>,
        path: Option<&Path>,
    ) -> Option<WorkspaceDestination> {
        if let Some(id) = channel {
            return Some(WorkspaceDestination::Channel(id));
        }
        let path = path?;
        if let Some(place) = bot_place::BotPlace::at(path) {
            return match place {
                bot_place::BotPlace::Bot(id) => Some(WorkspaceDestination::Bot(id)),
                bot_place::BotPlace::Shared => None,
            };
        }
        let (project, row) = self.checkout_project(path)?;
        Some(match row {
            Some(row) => WorkspaceDestination::Worktree(row.id),
            None => WorkspaceDestination::Folder(project.id),
        })
    }

    /// The focused card, reduced to what binding the source-control panel
    /// needs. A scoped workspace binds its worktree whatever is focused. A
    /// card that names no worktree directory - a browser, an application
    /// page - is [`SidebarFocus::None`], which leaves the panel where it is
    /// rather than tearing it down.
    pub(super) fn sidebar_focus(&self) -> SidebarFocus {
        if self.slots_shown()
            && let Some(focused) = self.workspace.focused()
        {
            return self.slot_sidebar_focus(focused);
        }
        // The panel reads and changes this computer's checkouts by path; a
        // channel or pane on another device binds none of them, even where
        // the primary has a checkout at the same path, and doesn't keep the
        // one it showed before either, whose Commit and Push would then
        // seem to act on what the person is looking at.
        if self
            .durable
            .active_channel
            .is_some_and(|channel| self.channel_elsewhere(channel))
            || self
                .workspace
                .focused()
                .is_some_and(|card| self.card_elsewhere(card))
        {
            return SidebarFocus::Removed;
        }
        // A worktree channel binds its own checkout, read from the latest
        // listing rather than from the strip it installed: the worktree may
        // have been removed or listed again since. Until the listing confirms
        // it, the panel binds nothing; the main checkout the panes fall back
        // to is not the channel's to commit.
        if let Some(focus) = self
            .durable
            .active_channel
            .and_then(|channel| self.channel_checkout_focus(channel))
        {
            return focus;
        }
        if self.shown_bot_place().is_some() && self.durable.active_channel.is_none() {
            return self.bot_strip_sidebar_focus(self.workspace.focused());
        }
        if let Some(worktree) = &self.active_workspace {
            return SidebarFocus::Repository {
                worktree: worktree.clone(),
            };
        }
        self.card_sidebar_focus(self.workspace.focused())
    }

    /// The focused slot's worktree for the source-control panel. Slots can
    /// hold panes from different channels and checkouts while
    /// `durable.active_channel` and `active_workspace` keep naming where
    /// leaving the workspace returns.
    fn slot_sidebar_focus(&self, focused: CardId) -> SidebarFocus {
        if self.card_elsewhere(focused) {
            return SidebarFocus::Removed;
        }
        if let Some(channel) = channels_holding(&self.durable.channels, focused)
            .next()
            .map(|channel| channel.id)
        {
            if self.channel_elsewhere(channel) {
                return SidebarFocus::Removed;
            }
            if let Some(focus) = self.channel_checkout_focus(channel) {
                return focus;
            }
            if let Some(worktree) = self.channel_directory(channel) {
                return SidebarFocus::Repository { worktree };
            }
        }
        if let Some(state) = self.card_state(focused)
            && let Some(worktree) = self.unchanneled_card_worktree(state)
        {
            if bot_place::BotPlace::at(worktree).is_some() {
                return self.bot_strip_sidebar_focus(Some(focused));
            }
            return SidebarFocus::Repository {
                worktree: worktree.to_path_buf(),
            };
        }
        self.card_sidebar_focus(Some(focused))
    }

    /// The strip of a bot is no checkout, though what is open there may be of
    /// one. What names none leaves nothing of where the person was before.
    fn bot_strip_sidebar_focus(&self, focused: Option<CardId>) -> SidebarFocus {
        match self.card_sidebar_focus(focused) {
            SidebarFocus::None => SidebarFocus::Removed,
            focus => focus,
        }
    }

    fn card_sidebar_focus(&self, focused: Option<CardId>) -> SidebarFocus {
        let Some(card) = focused.and_then(|id| self.card_state(id)) else {
            return SidebarFocus::None;
        };
        match &card.kind {
            CardKind::Repository(view) => SidebarFocus::Repository {
                worktree: view.worktree.clone(),
            },
            CardKind::Terminal(session) => SidebarFocus::Terminal {
                working_directory: session.launch.working_directory.clone(),
            },
            CardKind::Chat(session) => SidebarFocus::Terminal {
                working_directory: session.launch.recipe.working_directory.clone(),
            },
            // The repository whose pull requests it lists, so the sidebar
            // selects its row. A project is keyed by its Git directory,
            // which on a device names no row, so the row is the project's
            // main checkout.
            CardKind::PullRequests(view) => SidebarFocus::Repository {
                worktree: self
                    .sidebar_model
                    .projects
                    .iter()
                    .find(|project| project.repository == view.repository)
                    .map_or_else(
                        || view.repository.clone(),
                        |project| project.primary_worktree().to_path_buf(),
                    ),
            },
            CardKind::Browser(_)
            | CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work => SidebarFocus::None,
        }
    }
}

#[cfg(test)]
mod sweep_state_tests {
    use super::{SweepElapsed, SweepState};
    use std::time::{Duration, Instant};

    #[test]
    fn sweep_state_enforces_generations_early_wake_and_passing_camera() {
        let mut sweep = SweepState::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(30);

        let gen1 = sweep.arm(later);
        assert_eq!(gen1, 1);
        assert_eq!(sweep.check_elapsed(0, later), SweepElapsed::Ignored);
        assert_eq!(
            sweep.check_elapsed(gen1, now),
            SweepElapsed::Rearm {
                deadline: later,
                generation: 2,
            }
        );
        assert_eq!(sweep.check_elapsed(2, later), SweepElapsed::Due);
        assert_eq!(sweep.deadline, None);
        assert_eq!(sweep.check_elapsed(2, later), SweepElapsed::Ignored);

        sweep.destination = Some(120.0);
        assert!(!sweep.take_passing(true, 120.0));
        assert!(sweep.take_passing(true, 240.0));
        assert_eq!(sweep.destination, None);
    }
}
