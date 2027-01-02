use super::*;

/// The reason recorded with a pane that closed here because its view had
/// retired it.
const CLOSED_ELSEWHERE: &str = "pane closed in another client";

impl Cagents {
    /// Removing an alias or moving a pane to a worktree must leave a valid
    /// saved channel even when its now-empty inactive view needs no projection.
    pub(super) fn remove_shared_channel_member(&mut self, id: CardId) {
        if !self
            .durable
            .channels
            .iter()
            .any(|channel| channel.focused == Some(id) || channel.cards.contains(&id))
        {
            return;
        }
        for channel in &mut Arc::make_mut(&mut self.durable).channels {
            channel.cards.retain(|card| *card != id);
            if channel.focused == Some(id) {
                channel.focused = channel.cards.first().copied();
            }
        }
    }

    /// Shows `reveal`'s line in the editor pane `card`, now or once its file
    /// loads, as a link to the line does: without taking the keyboard from
    /// whatever has it. The descriptor the pane publishes keeps the request,
    /// so this window never asks the others for it again.
    ///
    /// A pane the person is typing in, with the keyboard and edits not yet
    /// saved, keeps its cursor: moving it would put their next keystrokes on
    /// the agent's line.
    pub(super) fn reveal_line(
        &mut self,
        card: CardId,
        reveal: crate::model::LineReveal,
    ) -> Task<Message> {
        let typing = self.workspace.focused() == Some(card);
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        runtime.descriptor.reveal = Some(reveal);
        if typing && runtime.is_dirty() {
            return Task::none();
        }
        let task = repository_task(runtime.preview_fragment(card, &format!("L{}", reveal.line)));
        Task::batch([task, self.note_editor_place(card)])
    }

    fn observe_shared_reveal(
        &mut self,
        view: &crate::model::RepositoryView,
    ) -> Option<crate::model::LineReveal> {
        view.selected_file.as_ref()?;
        let reveal = view.reveal?;
        self.shared_views
            .seen_reveals
            .insert(reveal.request)
            .then_some(reveal)
    }

    fn queue_pending_reveal(
        &mut self,
        card: CardId,
        view: &crate::model::RepositoryView,
        reveal: crate::model::LineReveal,
    ) {
        let Some(selected_file) = view.selected_file.clone() else {
            return;
        };
        self.shared_views.pending_reveals.insert(
            card,
            super::PendingReveal {
                repository: view.repository.clone(),
                worktree: view.worktree.clone(),
                selected_file,
                reveal,
            },
        );
    }

    pub(in crate::app) fn apply_pending_reveal(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let Some(pending) = self.shared_views.pending_reveals.remove(&card) else {
            return Task::none();
        };
        if !pending.matches(&runtime.descriptor) {
            return Task::none();
        }
        self.reveal_line(card, pending.reveal)
    }

    pub(super) fn prepare_terminal_restoration(&mut self, pane: &Pane) {
        let CardKind::Terminal(terminal) = &pane.kind else {
            return;
        };
        let already_projected = self.card_state(pane.id).is_some_and(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal.id)
        });
        if already_projected {
            if self.shared_views.restoration_requests.get(&pane.id) == Some(&terminal.id) {
                return;
            }
        } else {
            // A new reopen must resolve ownership again. The writer retains
            // queued intents across transient failures independently of this
            // projection-local deduplication.
            self.shared_views.restoration_requests.remove(&pane.id);
        }
        if self.session.is_none() || !self.closed_terminal_elsewhere(pane.id, terminal.id) {
            return;
        }
        // Resolving the recipe's actual archived owner belongs to the ordered
        // writer checkpoint. Even a contended autosave must not block native input.
        let restoration = crate::persistence::TerminalPaneRestoration {
            canonical: pane.id,
            terminal: terminal.id,
            retired_terminal_panes: self
                .shared_views
                .terminal_retirements
                .iter()
                .filter_map(|(&alias, retired)| {
                    (alias != pane.id && retired.terminal == terminal.id).then_some(alias)
                })
                .collect(),
        };
        if !self.shared_views.restorations.contains(&restoration) {
            self.shared_views.restorations.push(restoration);
        }
        self.shared_views
            .restoration_requests
            .insert(pane.id, terminal.id);
    }

    #[cfg(test)]
    pub(in crate::app) fn project_shared_view(
        &mut self,
        view: &View,
        owned: &HashSet<CardId>,
    ) -> Task<Message> {
        let front = self.workspace.focused();
        let viewport = self.workspace.capture_viewport_anchor();
        let current = self.local_view_cards(&view.scope);
        let listed = self.registry_listed_panes();
        let projection = self.project_shared_view_with_cards(view, owned, &listed, current);
        Task::batch([
            projection,
            self.finish_shared_viewport_projection(front, viewport),
        ])
    }

    /// Whether `id` is a chat this window has yet to share with `view`.
    ///
    /// Such a chat is not missing from the view: its Insert has yet to be
    /// published, as when the previous pass held its scope back and this one
    /// admits it. It keeps its place here, and the publication that follows
    /// the projection inserts it. Kept as a local-only pane instead, it would
    /// never be published, and its first message would start unrecorded
    /// (#2697). A new terminal whose Insert was held back the same way would
    /// close without a word (#4380).
    pub(super) fn awaits_first_publication(&self, id: CardId, view: &View) -> bool {
        self.unpublished_pane(id) && !view.retired.contains(&id)
    }

    /// Whether `id` is a restored chat `view` leaves out, as one the registry
    /// can't take, that still waits for a view to admit it.
    ///
    /// It keeps its place here, and the release that follows the projection
    /// opens it as this window's own (see `restore_released_chat`). Kept as a
    /// local-only pane instead, it would pass for a copy of an unsent message.
    fn awaits_release(&self, id: CardId, view: &View) -> bool {
        self.shared_views.held_chats.contains(&id)
            && !view.retired.contains(&id)
            && self.held_chat_source(id).is_some()
    }

    /// Whether `id` is a pane this window will share but has not asked any
    /// view to hold yet: a chat it has neither shared nor kept local, or a
    /// new terminal whose Insert is still unsent.
    pub(in crate::app) fn unpublished_pane(&self, id: CardId) -> bool {
        self.unpublished_chat(id) || self.unsent_creation(id)
    }

    /// A new terminal waiting for its first Insert. Once sent, the creation is
    /// the view's to accept or refuse, and a view that drops it closes it.
    pub(super) fn unsent_creation(&self, id: CardId) -> bool {
        self.durable.pending_terminal_creations.contains(&id)
            && !self.shared_views.sent_creations.contains(&id)
    }

    /// Whether `id` is a chat this window has neither shared nor kept local,
    /// and will share. An untouched automatic composer is never shared: it
    /// gives way to what the view holds, as the projection decides.
    pub(super) fn unpublished_chat(&self, id: CardId) -> bool {
        !self.shared_views.attached.contains(&id)
            && !self.shared_views.retained.contains(&id)
            && !self.chat_is_unused_default(id)
            && self
                .card_state(id)
                .is_some_and(|card| matches!(&card.kind, CardKind::Chat(_)))
    }

    /// The cards a worktree view's strip holds here: open, not a utility page,
    /// in no channel and resolving to `path`, in the workspace's card order.
    /// Only the few cards resolving to `path` are visited, never every card
    /// the workspace has ever opened.
    pub(super) fn worktree_strip_cards(
        &self,
        local_worktrees: &CardWorktrees,
        path: &Path,
    ) -> Vec<CardId> {
        let channel_cards = self
            .durable
            .channels
            .iter()
            .flat_map(|channel| channel.cards.iter().copied())
            .collect::<HashSet<_>>();
        let mut members = local_worktrees
            .cards_in(path)
            .filter(|card| !channel_cards.contains(card))
            .filter_map(|card| {
                let index = self.card_index(card)?;
                shows_in_worktree(&self.durable.cards[index]).then_some((index, card))
            })
            .collect::<Vec<_>>();
        members.sort_unstable_by_key(|&(index, _)| index);
        members.into_iter().map(|(_, card)| card).collect()
    }

    /// Adds the window's own pages, such as Automations, to the cards of the
    /// folder's strip on screen. They follow whichever folder is shown and
    /// belong to none, so the cards found by folder leave them out. Each
    /// follows the card it stands after in the strip.
    fn place_window_pages(&self, current: &mut Vec<CardId>) {
        let mut previous = None;
        for id in self.workspace.order() {
            let page = !current.contains(&id)
                && self
                    .card_state(id)
                    .is_some_and(|card| card.existence.is_open() && card.kind.is_utility());
            if page {
                let place = previous
                    .and_then(|previous| current.iter().position(|card| *card == previous))
                    .map_or(0, |index| index + 1);
                current.insert(place, id);
            }
            if current.contains(&id) {
                previous = Some(id);
            }
        }
    }

    /// Decide both sides before projecting either scope. While a replacement
    /// would discard editor work, its old local scope keeps that editor.
    pub(super) fn refresh_held_editor_placements(
        &mut self,
        views: &[View],
        topology: &ViewScopeTopology<'_>,
    ) {
        let editors: HashSet<_> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| runtime.blocks_navigation().then_some(*card))
            .collect();
        let mut held = HashSet::new();
        if !editors.is_empty() {
            for view in views {
                for incoming in view.panes.iter().filter(|pane| editors.contains(&pane.id)) {
                    let Some(original) = self
                        .card_state(incoming.id)
                        .filter(|card| card.existence.is_open())
                        .map(|card| &card.kind)
                    else {
                        continue;
                    };
                    if views::is_shared_kind(original, &incoming.kind)
                        || views::same_editor_file(original, &incoming.kind)
                    {
                        continue;
                    }
                    let local = self.local_scopes_listing_with_topology(incoming.id, topology);
                    if matches!(&local[..], [scope] if scope != &view.scope)
                        && held.insert(incoming.id)
                    {
                        let original = original.clone();
                        self.report_retained_editor_replacement(
                            incoming.id,
                            &original,
                            &incoming.kind,
                        );
                    }
                }
            }
        }
        if self.shared_views.held_editor_placements != held {
            self.shared_views.held_editor_placements = held;
            self.shared_views.settled_publication = None;
        }
    }

    pub(in crate::app) fn reconcile_released_editor_placement(
        &mut self,
        card: CardId,
    ) -> Task<Message> {
        if !self.shared_views.held_editor_placements.contains(&card) {
            return Task::none();
        }
        self.shared_views.settled_publication = None;
        self.reconcile_shared_views()
    }

    pub(in crate::app) fn reconcile_released_editor_placements(&mut self) -> Task<Message> {
        let released = self
            .shared_views
            .held_editor_placements
            .iter()
            .copied()
            .find(|card| !self.editor_holds_unsaved_work(*card));
        released.map_or_else(Task::none, |card| {
            self.reconcile_released_editor_placement(card)
        })
    }

    pub(super) fn keeps_local_projection(&self, card: CardId) -> bool {
        self.shared_views.quarantined.contains(&card)
            || self.shared_views.held_editor_placements.contains(&card)
    }

    pub(super) fn report_retained_editor_replacement(
        &mut self,
        card: CardId,
        original: &CardKind,
        incoming: &CardKind,
    ) {
        let same_replacement = self
            .shared_views
            .retained_editor_changes
            .get(&card)
            .is_some_and(|change| {
                matches!(&change.source, RetainedEditorChangeSource::Replacement(kinds)
                if &kinds.0 == original && &kinds.1 == incoming)
            });
        if same_replacement {
            self.refresh_retained_editor_change(card);
        } else {
            self.report_retained_editor_change(
                card,
                RetainedEditorChangeSource::Replacement(Box::new((
                    original.clone(),
                    incoming.clone(),
                ))),
            );
        }
    }

    pub(super) fn report_retained_editor_removal(&mut self, card: CardId, retired: bool) {
        let same_removal = self
            .shared_views
            .retained_editor_changes
            .get(&card)
            .is_some_and(|change| {
                matches!(&change.source, RetainedEditorChangeSource::Removal { retired: known }
                if *known == retired)
            });
        if same_removal {
            self.refresh_retained_editor_change(card);
        } else {
            self.report_retained_editor_change(
                card,
                RetainedEditorChangeSource::Removal { retired },
            );
        }
    }

    pub(super) fn report_retained_editor_change(
        &mut self,
        card: CardId,
        source: RetainedEditorChangeSource,
    ) {
        let Some(blocker) = self.retained_editor_blocker(card) else {
            return;
        };
        self.shared_views
            .retained_editor_changes
            .insert(card, RetainedEditorChange { source, blocker });
        self.publish_retained_editor_notice(card);
    }

    pub(super) fn publish_retained_editor_notice(&mut self, card: CardId) {
        let change = &self.shared_views.retained_editor_changes[&card];
        let guidance = change.blocker.guidance();
        let message = match change.source {
            RetainedEditorChangeSource::Replacement(_) => {
                format!("This pane changed in another window. {guidance}")
            }
            RetainedEditorChangeSource::Removal { retired: true } => {
                format!(
                    "This file's pane was closed in another window. It stays open here. {guidance}"
                )
            }
            RetainedEditorChangeSource::Removal { retired: false } => {
                self.kept_here_notice(card, guidance)
            }
        };
        self.report_notice(
            TransientNotice::warning(Raised::Background, message)
                .with_key(NoticeKey::SharedEditorChange(card)),
        );
    }

    pub(in crate::app) fn clear_retained_editor_change(&mut self, card: CardId) {
        if self
            .shared_views
            .retained_editor_changes
            .remove(&card)
            .is_some()
        {
            self.resolve_notice(NoticeKey::SharedEditorChange(card));
        }
    }

    pub(in crate::app) fn clear_retained_editor_changes(&mut self) {
        self.shared_views.held_editor_placements.clear();
        for card in std::mem::take(&mut self.shared_views.retained_editor_changes).into_keys() {
            self.resolve_notice(NoticeKey::SharedEditorChange(card));
        }
    }

    pub(in crate::app) fn refresh_retained_editor_changes(&mut self) {
        let cards: Vec<_> = self
            .shared_views
            .retained_editor_changes
            .keys()
            .copied()
            .collect();
        for card in cards {
            self.refresh_retained_editor_change(card);
        }
    }

    pub(in crate::app) fn refresh_retained_editor_change(&mut self, card: CardId) {
        if !self
            .shared_views
            .retained_editor_changes
            .contains_key(&card)
        {
            return;
        }
        let Some(blocker) = self.retained_editor_blocker(card) else {
            self.clear_retained_editor_change(card);
            return;
        };
        if let Some(change) = self.shared_views.retained_editor_changes.get_mut(&card)
            && change.blocker != blocker
        {
            change.blocker = blocker;
            if self.notice_stands(NoticeKey::SharedEditorChange(card)) {
                self.publish_retained_editor_notice(card);
            }
        }
    }

    /// What keeps `card`'s editor from being put away, if anything does.
    pub(in crate::app) fn retained_editor_blocker(
        &self,
        card: CardId,
    ) -> Option<RetainedEditorBlocker> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        if runtime.is_saving() {
            Some(RetainedEditorBlocker::Saving)
        } else if runtime.has_editor_recovery() {
            Some(RetainedEditorBlocker::Recovery)
        } else if runtime.has_durability_warning() {
            Some(RetainedEditorBlocker::Durability)
        } else if runtime.is_dirty() {
            Some(RetainedEditorBlocker::UnsavedEdits)
        } else {
            runtime
                .blocks_navigation()
                .then_some(RetainedEditorBlocker::PendingWork)
        }
    }

    /// `listed` holds every pane the registry's raw views list, which
    /// projecting a view leaves as it is.
    pub(super) fn project_shared_view_with_cards(
        &mut self,
        view: &View,
        owned: &HashSet<CardId>,
        listed: &HashSet<CardId>,
        mut current: Vec<CardId>,
    ) -> Task<Message> {
        let index = match &view.scope {
            Scope::Channel(id) => {
                let Some(index) = self
                    .durable
                    .channels
                    .iter()
                    .position(|channel| channel.id == *id)
                else {
                    return Task::none();
                };
                Some(index)
            }
            Scope::Worktree { repository, .. } => {
                if !self
                    .sidebar_model
                    .projects
                    .iter()
                    .any(|project| &project.repository == repository)
                {
                    return Task::none();
                }
                None
            }
        };
        let active = match &view.scope {
            Scope::Channel(id) => self.durable.active_channel == Some(*id),
            Scope::Worktree { path, .. } => {
                self.durable.active_channel.is_none()
                    && self.active_workspace.as_ref() == Some(path)
                    && self.history_workspace().is_none()
            }
        };
        // Historical empty scopes have no descriptors or strip to project.
        // The active scope still settles its strip, including transferred panes.
        if !active && current.is_empty() && view.panes.is_empty() {
            return Task::none();
        }
        if active && index.is_none() && !self.slots_shown() {
            self.place_window_pages(&mut current);
        }
        let mut tasks = Vec::new();
        let mut user_titles_changed = false;
        let mut retained_upgrades = Vec::new();
        let local_order = current.clone();
        let local_members = current.iter().copied().collect::<HashSet<_>>();
        for id in current.iter().copied() {
            if self.chat_is_unused_default(id) && view.panes.is_empty() {
                continue;
            }
            // A pane still reopening is not shared yet, so no view lists it.
            // One that left this view stays until what became of it is known.
            if owned.contains(&id)
                || self.awaits_new_placement(id)
                || self.shared_views.quarantined.contains(&id)
                || self.reopen_pending(id)
                || self
                    .card_state(id)
                    .is_some_and(|card| card.kind.is_utility())
            {
                continue;
            }
            // A refused new terminal says so in its pane until it is
            // retried or closed; no view was ever asked to list it.
            if self.awaits_first_publication(id, view)
                || (self.shared_views.refused_creations.contains_key(&id)
                    && !view.retired.contains(&id))
            {
                continue;
            }
            if self.awaits_release(id, view) {
                continue;
            }
            // A refused first publication keeps its chat, started or not,
            // local until the user closes it. Persisted local-only custody
            // survives UI reopen, but never overrides canonical retirement.
            if self.shared_views.retained.contains(&id)
                && self
                    .card_state(id)
                    .is_some_and(|card| matches!(&card.kind, CardKind::Chat(_)))
                && !self.pane_retired(id, view)
            {
                continue;
            }
            if self.keeps_interacting_automation_pane(id, view) {
                continue;
            }
            let (pending, saved_copy) = self.preserve_pending_shared_upgrade(id);
            tasks.push(pending);
            retained_upgrades.extend(saved_copy);
            let keeps_editor = self.editor_holds_unsaved_work(id);
            if keeps_editor || self.shared_chat_has_local_work(id) {
                // Each later read finds the same local pane absent again;
                // only the read that first kept it here reports a close.
                let newly_local = !self.shared_views.retained.contains(&id);
                self.retain_local_pane(id);
                if view.retired.contains(&id)
                    && !self.chat_start_pending(id)
                    && let Some(source) = self.shared_views.observed_chats.get(&id)
                    && matches!(self.card_state(id).map(|card| &card.kind), Some(CardKind::Chat(session)) if super::super::chat_ui::closed_draft_source_matches(source, session))
                {
                    if self.shared_views.closed_chats.get(&id) != Some(source) {
                        let source = source.clone();
                        self.shared_views.closed_chats.insert(id, source);
                    }
                    self.sync_closed_chat_draft(id);
                }
                // Only a canonical removal retires a pane. One merely absent
                // was never shared, so nothing else closed it.
                if keeps_editor
                    && (newly_local || self.shared_views.retained_editor_changes.contains_key(&id))
                {
                    self.report_retained_editor_removal(id, view.retired.contains(&id));
                } else if newly_local && !self.closes_with_its_channel(&view.scope, id) {
                    let kept = self.kept_chat_work(id);
                    self.status = Some(TransientNotice::warning(
                        Raised::Background,
                        if view.retired.contains(&id) {
                            format!("This chat was closed in another window. {kept}")
                        } else {
                            self.kept_here_notice(id, kept)
                        },
                    ));
                }
                continue;
            }
            self.clear_retained_editor_change(id);
            if self.absence_closes_pane(id, view) {
                // A new terminal closed this way disappears without a word
                // (#4380, #4400); leave a trace of which view dropped it.
                if self.durable.pending_terminal_creations.contains(&id) {
                    tracing::warn!(
                        card = %id,
                        scope = ?view.scope,
                        revision = view.revision,
                        retired = view.retired.contains(&id),
                        "closing a new terminal its shared view does not list"
                    );
                }
                // The window that closed the chat keeps its queue. Another copy
                // here would offer it again once that one was sent.
                if matches!(view.scope, Scope::Channel(channel) if self.channel_ui.is_deleting(channel))
                {
                    self.keep_stopped_queue(id);
                }
                self.detach_shared_pane(id);
                continue;
            }
            // Nobody closed this pane: a snapshot only says what the registry
            // holds, and whole-model updates re-project every view whatever
            // changed. Anything still running here stays where it is.
            if !self.shared_views.retained.contains(&id) {
                tracing::warn!(card = %id, scope = ?view.scope, "keeping a pane the shared view has neither listed nor retired");
                self.status = Some(TransientNotice::warning(
                    Raised::Background,
                    self.kept_here_notice(id, "It keeps working here."),
                ));
            }
            self.retain_local_pane(id);
        }
        current.extend(retained_upgrades);
        for shared in &view.panes {
            if self.workspace_write_held() {
                // A committed descriptor can attach its existing worker. A
                // reservation still needs the writable pass to release its
                // one start, so leave the local intent and receipt intact.
                if matches!(shared.kind, CardKind::Chat(_))
                    || matches!(&shared.kind, CardKind::Terminal(session)
                        if (shared.pending_terminal_start && session.continuity.live_proof().is_none())
                            || self.durable.pending_terminal_creations.contains(&shared.id)
                            || self.shared_views.defaults.contains_key(&shared.id))
                {
                    continue;
                }
            }
            if self
                .shared_views
                .held_editor_placements
                .contains(&shared.id)
            {
                continue;
            }
            if self.shared_views.quarantined.contains(&shared.id) {
                // A new terminal its view accepted and fences waits for no
                // Insert: the view holds it. It shows as a fenced pane, whose
                // Close is the way out, and starts once the fence lifts, as
                // its creation is still pending then (#4490).
                if self.durable.pending_terminal_creations.contains(&shared.id) {
                    self.shared_views.sent_creations.insert(shared.id);
                    self.shared_views.unqueued_creations.remove(&shared.id);
                }
                continue;
            }
            if self.chat_handoff_in_flight(shared.id, &shared.kind) {
                continue;
            }
            self.shared_views.closed_chats.remove(&shared.id);
            self.sync_closed_chat_draft(shared.id);
            self.prepare_terminal_restoration(shared);
            // Most panes project as the view lists them, so one is copied
            // only to change it.
            let mut projected = Cow::Borrowed(shared);
            if let Scope::Worktree { path, .. } = &view.scope {
                if projected.scope.as_ref() != Some(path) {
                    projected.to_mut().scope = Some(path.clone());
                }
                if self.worktree_owners.get(&projected.id) != Some(path) {
                    self.worktree_owners.insert(projected.id, path.clone());
                }
                self.remove_shared_channel_member(projected.id);
            }

            if let CardKind::Repository(repository) = &projected.kind {
                // A pane's project is window-local and never shared. When the
                // echo describes this window's own pane, its project stands:
                // a file pane's folder is rarely a project root, and a
                // different project would replace the live viewer, losing
                // the line a link asked it to open at.
                let local = self
                    .card_state(projected.id)
                    .and_then(|card| match &card.kind {
                        CardKind::Repository(local)
                            if views::shared_kind(&card.kind)
                                == views::shared_kind(&shared.kind)
                                || views::same_editor_file(&card.kind, &shared.kind) =>
                        {
                            Some(local.project)
                        }
                        _ => None,
                    });
                if let Some(project) = local
                    .or_else(|| self.project_for_repository(&repository.repository))
                    .or_else(|| {
                        self.worktree_at(&repository.worktree)
                            .map(|key| key.project_id)
                    })
                    && project != repository.project
                    && let CardKind::Repository(repository) = &mut projected.to_mut().kind
                {
                    repository.project = project;
                }
            }
            if let CardKind::Browser(browser) = &projected.kind
                && let Some(CardKind::Browser(local)) =
                    self.card_state(projected.id).map(|card| &card.kind)
                && local.current_url == browser.current_url
                && (local.scroll_x, local.scroll_y) != (browser.scroll_x, browser.scroll_y)
            {
                let (scroll_x, scroll_y) = (local.scroll_x, local.scroll_y);
                if let CardKind::Browser(browser) = &mut projected.to_mut().kind {
                    browser.scroll_x = scroll_x;
                    browser.scroll_y = scroll_y;
                }
            }
            let pane: &Pane = &projected;
            if listed.contains(&pane.id)
                && let Some(intent) = self.accept_terminal_creation(pane.id)
                && let CardKind::Terminal(session) = &pane.kind
            {
                self.shared_views.attached.insert(pane.id);
                tasks.push(self.start_terminal(pane.id, session.clone(), true, intent));
            }
            // A terminal this window restored as its own saved terminal can be
            // listed in a view later, through its own seed or once its folder
            // is opened as a project. Shared, it may only attach, so it leaves
            // the saved presentation, which no longer owns it, and hydrates on
            // the attach-only path instead of loading with nothing to start it.
            if !self.shared_views.attached.contains(&pane.id) {
                self.shared_views.attached.insert(pane.id);
            }
            let leaves_saved = matches!(pane.kind, CardKind::Terminal(_))
                && self.saved_terminals.entries.remove(&pane.id).is_some();
            if self.shared_upgrade_target_changed(pane) {
                let (pending, saved_copy) = self.preserve_pending_shared_upgrade(pane.id);
                tasks.push(pending);
                current.extend(saved_copy);
            }
            let reopening = self.project_reopening_chat(view, pane);
            let deferred = if reopening.is_none() {
                self.defer_reopening_admission(pane)
            } else {
                None
            };
            let keeps_reopening = reopening.is_some() || deferred.is_some();
            if let Some(checkpoint) = reopening {
                tasks.push(checkpoint);
            } else if deferred.is_none() {
                self.prepare_shared_chat_upgrade(pane);
                if self.chat_awaiting_admission(pane.id) {
                    let (task, saved_copy) = self.admit_shared_chat(pane);
                    tasks.push(task);
                    current.extend(saved_copy);
                }
            }
            // Only agents change it, so a pane this window keeps live takes it too.
            self.project_agent_name(pane);
            let keep_live = self.observe_terminal_save(pane);
            if !keep_live {
                let title_changed =
                    self.chrome_ui.user_titles.get(&pane.id) != pane.user_title.as_ref();
                user_titles_changed |= title_changed;
                if title_changed {
                    match &pane.user_title {
                        Some(title) => {
                            self.chrome_ui.user_titles.insert(pane.id, title.clone());
                        }
                        None => {
                            self.chrome_ui.user_titles.remove(&pane.id);
                        }
                    }
                }
                // Saved with the names: whether a name the registry later
                // lacks was cleared or never reached it.
                user_titles_changed |= if pane.user_title.is_some() {
                    self.chrome_ui.published_titles.insert(pane.id)
                } else {
                    self.chrome_ui.published_titles.remove(&pane.id)
                };
            }
            // The card as it stands before anything below changes it. Its
            // kind is copied only when it differs from the pane's.
            let existing = self.card_state(pane.id).map(|card| {
                let kind = if card.kind == pane.kind {
                    Cow::Borrowed(&pane.kind)
                } else {
                    Cow::Owned(card.kind.clone())
                };
                (card.existence.is_open(), kind)
            });
            // The exit this window saw, read before a readmission below can
            // mark the card unstarted.
            let mut observed_exit = self.ended_terminal(pane.id).cloned();
            // A restored shared terminal may have waited for the registry
            // while lifecycle hydration was admitted. Once its authoritative
            // descriptor arrives, admit that exact identity again.
            let no_start = !self
                .terminal_adoption
                .starts
                .lock()
                .expect("terminal starts lock")
                .contains_key(&pane.id);
            let waiting = matches!(self.cards.get(&pane.id), Some(CardRuntime::Loading))
                && existing.is_some()
                && matches!(self.residency(pane.id), Residency::Hydrating { .. });
            let canonical_was_ended = match &pane.kind {
                CardKind::Terminal(source) => {
                    match self.shared_views.observed_terminals.get(&pane.id) {
                        Some(previous) if previous == source => terminal_ended(previous),
                        _ => self
                            .shared_views
                            .observed_terminals
                            .insert(pane.id, source.clone())
                            .is_none_or(|previous| terminal_ended(&previous)),
                    }
                }
                _ => {
                    self.shared_views.observed_terminals.remove(&pane.id);
                    false
                }
            };
            let completed_became_live = no_start
                && canonical_was_ended
                && observed_exit.is_some()
                && matches!(self.cards.get(&pane.id), Some(CardRuntime::Completed))
                && matches!(&pane.kind, CardKind::Terminal(s) if s.continuity.live_proof().is_some())
                && !pane.pending_terminal_start;
            if completed_became_live {
                if let CardKind::Terminal(s) = &pane.kind {
                    self.terminal_recovery.retained_outputs.remove(&s.id);
                }
                self.shared_views.terminal_source_workers.remove(&pane.id);
                // The canonical live source attaches; saved exit state cannot
                // turn its replacement back into the old Completed placeholder.
                observed_exit = None;
            }
            let failed_pending = pane.pending_terminal_start
                && matches!(self.cards.get(&pane.id), Some(CardRuntime::Failed(_)));
            if matches!(pane.kind, CardKind::Terminal(_))
                && ((no_start && (waiting || failed_pending || completed_became_live))
                    || (leaves_saved
                        && matches!(self.cards.get(&pane.id), Some(CardRuntime::Loading))))
            {
                let exposure = self.exposure(pane.id);
                self.readmit_held_terminal(pane.id, exposure);
            }
            // A one-shot line reveal change on a file this window already shows
            // keeps the live editor runtime and any unsaved edits; the reveal
            // itself is queued and applied once after attachment below.
            let existing = existing.map(|(open, saved)| {
                if open
                    && views::same_editor_file(&saved, &pane.kind)
                    && let CardKind::Repository(incoming) = &pane.kind
                {
                    if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&pane.id) {
                        runtime.descriptor.reveal = incoming.reveal;
                    }
                    let mut kind = saved.into_owned();
                    if let CardKind::Repository(view) = &mut kind {
                        view.reveal = incoming.reveal;
                    }
                    let kind = if kind == pane.kind {
                        Cow::Borrowed(&pane.kind)
                    } else {
                        Cow::Owned(kind)
                    };
                    (open, kind)
                } else {
                    (open, saved)
                }
            });
            if let Some((true, saved)) = &existing
                && **saved != pane.kind
                && self.editor_holds_unsaved_work(pane.id)
            {
                self.report_retained_editor_replacement(pane.id, saved, &pane.kind);
                continue;
            }
            self.clear_retained_editor_change(pane.id);
            match existing {
                Some((true, saved)) => {
                    // A resume can be published before its reply. A first send
                    // can still see its original draft before admission. Both
                    // keep the runtime and local checkpoint that own the start.
                    let rolling_back = matches!(&pane.kind, CardKind::Chat(session)
                        if self.first_send_rollback_covers(pane.id, session));
                    let keeps_chat_start = rolling_back
                        || matches!(&pane.kind, CardKind::Chat(session)
                        if self.chat_resume_in_flight(pane.id, session)
                            || (session.is_unstarted()
                                && matches!(self.card_state(pane.id).and_then(|card| self.shared_first_send_source(card)),
                                    Some(CardKind::Chat(source)) if source.id == session.id)));
                    // Start a new conversation keeps the pane's allocation, so
                    // a window still showing the stopped conversation it
                    // replaced would otherwise keep showing it, with actions
                    // that no longer apply to what the pane holds.
                    let replaced = if !rolling_back
                        && let CardKind::Chat(canonical) = &pane.kind
                        && self.chat_shows_replaced_conversation(pane.id, canonical)
                    {
                        self.release_replaced_conversation(pane.id, canonical.is_unstarted());
                        true
                    } else {
                        false
                    };
                    // A chat this window couldn't attach while its conversation
                    // had no name attaches once the service lists the name, as
                    // one a new window opens on would.
                    let named_since_it_failed = !keeps_reopening
                        && matches!(self.cards.get(&pane.id), Some(CardRuntime::Failed(_)))
                        && matches!((&*saved, &pane.kind),
                            (CardKind::Chat(saved), CardKind::Chat(canonical))
                                if saved.id == canonical.id
                                    && saved.launch.provider == canonical.launch.provider
                                    && saved.launch.recipe == canonical.launch.recipe
                                    && names_hosted_chat(saved, canonical)
                                    && canonical
                                        .proof
                                        .as_ref()
                                        .is_some_and(crate::model::HostSessionProof::is_complete));
                    if (*saved != pane.kind || replaced) && !keeps_chat_start {
                        // Runtime metadata can change, but an exact live actor
                        // remains attached unless the session identity changes.
                        let same_session = !replaced
                            && match (&*saved, &pane.kind) {
                                (CardKind::Terminal(a), CardKind::Terminal(b)) => a.id == b.id,
                                (CardKind::Chat(a), CardKind::Chat(b)) => a.id == b.id,
                                #[cfg(target_os = "linux")]
                                (CardKind::Browser(a), CardKind::Browser(b)) if a.id == b.id => {
                                    self.keep_browser_page(pane.id, a, b)
                                }
                                (a, b) => a == b,
                            };
                        if !keeps_reopening
                            && let (CardKind::Chat(saved), CardKind::Chat(canonical)) =
                                (&*saved, &pane.kind)
                        {
                            self.adopt_shared_chat_identity(pane.id, saved, canonical);
                        }
                        // A draft choosing or loading files follows a
                        // conversation started from it once that ends.
                        let inserting = matches!(&pane.kind, CardKind::Chat(canonical) if !canonical.is_unstarted())
                            && self.chat_draft_inserting(pane.id);
                        if !same_session && !inserting {
                            self.checkpoint_card_recovered_prompts(pane.id);
                            // A held title belongs to the replaced session.
                            self.reported_title_save.cards.remove(&pane.id);
                            self.forget_peer_started(pane.id);
                            // Text the reader is composing in a draft was never
                            // sent anywhere, so the chat that replaces the draft
                            // opens with it: another unstarted draft, or the
                            // conversation another client started from it, even
                            // when the reader never saw the intermediate draft.
                            // What the runtime shows decides, not the stored
                            // descriptor, which may already name a started
                            // conversation. Text written to a connected
                            // conversation is not handed to a different one;
                            // one still opening keeps it, and says so.
                            if let CardKind::Chat(canonical) = &pane.kind
                                && matches!(self.cards.get(&pane.id),
                                    Some(CardRuntime::Chat(runtime)) if runtime.session.is_unstarted())
                            {
                                self.carry_unsent_chat_to_shared(pane.id, canonical);
                            } else if let CardKind::Chat(canonical) = &pane.kind
                                && matches!(self.cards.get(&pane.id), Some(CardRuntime::Chat(runtime))
                                if self.workspace_model.chat_pane_keeps_draft(
                                    pane.id, &runtime.session, canonical,
                                ))
                            {
                                self.leave_look_to_successor(pane.id);
                                self.stash_for_successor(pane.id);
                                self.carry_unsent_answers(pane.id, canonical);
                            } else if let CardKind::Terminal(terminal) = &pane.kind
                                && (matches!(&*saved, CardKind::Chat(_))
                                    || matches!(
                                        self.cards.get(&pane.id),
                                        Some(CardRuntime::Chat(_))
                                    ))
                            {
                                self.keep_chat_on_shared_terminal(pane.id, terminal);
                            } else if let (
                                CardKind::Terminal(terminal),
                                CardKind::Chat(canonical),
                            ) = (&*saved, &pane.kind)
                            {
                                self.reclaim_shared_terminal_draft(pane.id, terminal.id, canonical);
                            } else if let CardKind::Chat(canonical) = &pane.kind
                                && self.page_awaits_connection(pane.id)
                            {
                                self.release_superseded_page(pane.id, canonical);
                            }
                            self.cards.remove(&pane.id);
                            self.lifecycle.remove(pane.id);
                            // Card identity survives a session replacement, but
                            // the previous actor's attention does not. This is
                            // retirement, not evidence that its news was read.
                            self.sidebar_state.forget_card_attention(pane.id);
                        }
                    }
                    let mut kind = if keep_live || deferred == Some(true) {
                        saved
                    } else {
                        Cow::Borrowed(&pane.kind)
                    };
                    if observed_exit.is_some() {
                        preserve_observed_terminal_exit(observed_exit.as_ref(), kind.to_mut());
                    }
                    // A reported title waiting for its save is newer than the
                    // shared one, which it replaces when that save publishes it.
                    let reported = self.reported_title_save.cards.contains(&pane.id);
                    // A remote transfer moving the dragged pane out of the
                    // active strip ends the drag so the destination view's
                    // width projects cleanly rather than staying stuck.
                    if self
                        .workspace_resize
                        .as_ref()
                        .is_some_and(|(resized, ..)| *resized == pane.id)
                        && self.active_view_scope().as_ref() != Some(&view.scope)
                    {
                        self.workspace_resize = None;
                    }
                    // An active edge resize keeps the person's width until
                    // release so a remote `pane width` landing mid-drag cannot
                    // snap the pane back or overwrite the dragged width.
                    let keep_width = keep_live || self.is_resizing_shared_card(pane.id);
                    // Writing a card copies it while a save still holds it,
                    // so only a card the view changes is written.
                    let (title, changed) =
                        self.card_state(pane.id).map_or((None, false), |current| {
                            let title = (!reported && !keep_live && current.title != pane.title)
                                .then(|| self.canonical_pane_title(pane))
                                .filter(|title| current.title != *title);
                            let changed = title.is_some()
                                || !keep_width && current.width_fraction != pane.width_fraction
                                || (!keeps_chat_start && current.kind != *kind);
                            (title, changed)
                        });
                    if changed && let Some(current) = self.card_state_mut(pane.id) {
                        if let Some(title) = title {
                            current.title = title.to_owned();
                        }
                        if !keep_width {
                            current.width_fraction = pane.width_fraction;
                        }
                        if !keeps_chat_start {
                            current.kind = kind.into_owned();
                        }
                        // The daemon can say so before the terminal itself.
                        if observed_exit.is_none() {
                            self.terminal_end_seen(pane.id);
                        }
                    }
                    // Publishing a locally opened chat can echo its pane
                    // before the provider handshake creates a runtime. Its
                    // exact in-flight attempt already owns that attachment;
                    // replacing it would discard the first start's reply.
                    // A different canonical descriptor still needs attachment.
                    let starting = matches!(&pane.kind, CardKind::Chat(session) if self.chat_start_matches(pane.id, session));
                    if keeps_chat_start || self.holds_reopen(pane.id) {
                        // Its start attaches the card, or the close it waits
                        // behind does once it has stopped its conversation.
                    } else if !self.cards.contains_key(&pane.id) && !starting {
                        tasks.push(self.attach_shared_pane(pane));
                    } else if let CardKind::Chat(session) = &pane.kind
                        && !starting
                        && self.page_awaits_first_start(pane.id)
                    {
                        // Its saved page is there already, but of the
                        // conversation that start was for.
                        self.release_superseded_page(pane.id, session);
                        tasks.push(self.attach_shared_pane(pane));
                    } else if let CardKind::Chat(session) = &pane.kind {
                        if named_since_it_failed
                            || self.release_chat_returned_to_draft(pane.id, session)
                            || self.release_draft_started_elsewhere(pane.id, session)
                        {
                            tasks.push(self.attach_shared_pane(pane));
                        } else {
                            tasks.push(self.adopt_shared_draft_session(pane.id, session));
                        }
                    }
                }
                closed => {
                    // A closed card the view reopens may hold another
                    // conversation than the one it last saved.
                    if let (Some((false, saved)), CardKind::Chat(canonical)) = (closed, &pane.kind)
                        && let CardKind::Chat(source) = saved.as_ref()
                    {
                        self.reclaim_replaced_closed_chat_draft(pane.id, source, canonical);
                        self.adopt_shared_chat_identity(pane.id, source, canonical);
                    }
                    self.return_detached_chat(pane.id, &pane.kind);
                    let card = CardState {
                        id: pane.id,
                        generation: self.durable.generation,
                        title: self.canonical_pane_title(pane).to_owned(),
                        width_fraction: pane.width_fraction,
                        existence: Existence::Open,
                        kind: pane.kind.clone(),
                    };
                    let position = self.card_index(pane.id);
                    let cards = &mut Arc::make_mut(&mut self.durable).cards;
                    if let Some(position) = position {
                        cards.replace(position, card);
                    } else {
                        cards.push(card);
                    }
                    // A pane arriving from another window starts here unseen
                    // and unstarted, whatever this window last held for it.
                    self.set_presence(pane.id, Exposure::Offscreen, Residency::Cold);
                    tasks.push(self.attach_shared_pane(pane));
                }
            }
            // Apply any unseen line reveal once after attachment (or keep it
            // queued until `attach_repository_pane` attaches a parked or
            // retried editor). Drop any queued reveal if the pane moved away.
            if let CardKind::Repository(view) = &pane.kind {
                if self
                    .shared_views
                    .pending_reveals
                    .get(&pane.id)
                    .is_some_and(|pending| !pending.matches(view))
                {
                    self.shared_views.pending_reveals.remove(&pane.id);
                }
                if let Some(reveal) = self.observe_shared_reveal(view) {
                    self.queue_pending_reveal(pane.id, view, reveal);
                }
                tasks.push(self.apply_pending_reveal(pane.id));
            } else {
                self.shared_views.pending_reveals.remove(&pane.id);
            }
            if self.durable.card_scopes.get(&pane.id) != pane.scope.as_ref() {
                let durable = Arc::make_mut(&mut self.durable);
                match &pane.scope {
                    Some(scope) => {
                        durable.card_scopes.insert(pane.id, scope.clone());
                    }
                    None => {
                        durable.card_scopes.remove(&pane.id);
                    }
                }
            }
        }
        // A held pane stays where and as this client shows it; without
        // a local card here, there is nothing this client may show for it.
        let local_pane = |id: CardId| {
            let card = self.card_state(id)?;
            let mut local = Pane::from_card(card, self.durable.card_scopes.get(&id).cloned())?;
            local.user_title = self.chrome_ui.user_titles.get(&id).cloned();
            local.agent_title = self.chrome_ui.agent_names.get(&id).cloned();
            Some(local)
        };
        let mut strip = view
            .panes
            .iter()
            .filter_map(|pane| {
                if !self.keeps_local_projection(pane.id) {
                    Some(Cow::Borrowed(pane))
                } else if local_members.contains(&pane.id) {
                    local_pane(pane.id).map(Cow::Owned)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let shared = strip.iter().map(|pane| pane.id).collect::<HashSet<_>>();
        let retained = current
            .into_iter()
            .filter(|id| {
                !shared.contains(id)
                    && (self.keeps_local_projection(*id)
                        || self.keeps_interacting_automation_pane(*id, view)
                        || self.shared_views.retained.contains(id)
                        || (!owned.contains(id)
                            && (self.awaits_new_placement(*id) || self.awaits_release(*id, view)))
                        || self.reopen_pending(*id)
                        || self.awaits_first_publication(*id, view)
                        || (view.panes.is_empty() && self.chat_is_unused_default(*id))
                        || self
                            .card_state(*id)
                            .is_some_and(|card| card.kind.is_utility()))
            })
            .collect::<Vec<_>>();
        let mut visible = strip.iter().map(|pane| pane.id).collect::<Vec<_>>();
        let mut held = Vec::new();
        for id in retained {
            // A card the view does not place, such as one still reopening, one
            // kept for its unsaved work, or a page such as Work, keeps its
            // local place: after the nearest card it followed here, rather
            // than jumping to the end of the strip.
            let before = local_order
                .iter()
                .position(|prior| *prior == id)
                .unwrap_or(local_order.len());
            let place = local_order[..before]
                .iter()
                .rev()
                .find_map(|prior| visible.iter().position(|placed| placed == prior))
                .map_or(0, |index| index + 1);
            visible.insert(place, id);
            held.extend(local_pane(id));
        }
        // The strip shows held cards too, in their visible order.
        for pane in held {
            let place = visible
                .iter()
                .take(visible.iter().position(|id| *id == pane.id).unwrap_or(0))
                .filter(|id| strip.iter().any(|placed| placed.id == **id))
                .count();
            strip.insert(place, Cow::Owned(pane));
        }
        if let Some(index) = index {
            let channel = &self.durable.channels[index];
            let focused = channel
                .focused
                .filter(|id| visible.contains(id))
                .or_else(|| visible.first().copied());
            if channel.cards != visible || channel.focused != focused {
                let channel = &mut Arc::make_mut(&mut self.durable).channels[index];
                channel.cards = visible.clone();
                channel.focused = focused;
            }
        }
        self.normalize_projected_card_order(&visible);
        if active && self.slots_shown() {
            // The workspace's strip shows its slots, not this channel; a
            // pane that left the channel's view leaves its slot.
            self.remove_detached_from_strip();
        } else if active {
            // The strip's one edit also takes out every pane detached so far.
            let detached = std::mem::take(&mut self.shared_views.strip_detached);
            let strip = strip.into_iter().map(Cow::into_owned).collect::<Vec<_>>();
            self.project_shared_strip(&strip, &visible, &detached, None);
            if !detached.is_empty() {
                self.settle_focus();
            }
        }
        if !self.shared_views.applying {
            self.persist();
        }
        // Pane names live in the window's settings, not its workspace save.
        // Unsaved, the next start reads the old names back, which no longer
        // match the registry's, and migrates the view again (#3032).
        if user_titles_changed {
            tasks.push(self.save_settings_task(false));
        }
        Task::batch(tasks)
    }

    /// Takes the name an agent gave `pane` as the registry holds it, which
    /// this window shows below a person's and publishes back unchanged.
    pub(in crate::app) fn project_agent_name(&mut self, pane: &Pane) {
        if self.chrome_ui.agent_names.get(&pane.id) == pane.agent_title.as_ref() {
            return;
        }
        match &pane.agent_title {
            Some(name) => {
                self.chrome_ui.agent_names.insert(pane.id, name.clone());
            }
            None => {
                self.chrome_ui.agent_names.remove(&pane.id);
            }
        }
        // Shown where the person gave no name, it retitles what a rename
        // retitles: the pane's accessible name and its sidebar row.
        if self.chrome_ui.user_titles.contains_key(&pane.id) {
            return;
        }
        if let Some(card) = self.card_state(pane.id) {
            let shown = self.card_display_title(card).to_owned();
            let _ = self.workspace.rename_card(pane.id, shown);
            self.refresh_attention_card_rows();
        }
    }

    /// Normalize the selected subsequence without moving unrelated history.
    /// Local channel order alone is not proof of durable card order.
    pub(super) fn normalize_projected_card_order(&mut self, visible: &[CardId]) {
        let mut previous = None;
        let ordered = visible.iter().all(|id| {
            let Some(index) = self.card_index(*id) else {
                return true;
            };
            let follows = previous.is_none_or(|previous| previous < index);
            previous = Some(index);
            follows
        });
        if ordered {
            return;
        }
        #[cfg(test)]
        {
            self.shared_views.order_rewrites += 1;
        }
        Arc::make_mut(&mut self.durable)
            .cards
            .arrange_within(visible);
    }

    pub(in crate::app) fn presentation_chrome_cards(&self, scope: &Scope) -> Vec<CardId> {
        self.local_view_cards(scope)
    }

    /// Attaches draft `card` to the conversation another window started in the
    /// shared view while the card could not let its draft go.
    pub(in crate::app) fn attach_draft_started_elsewhere(
        &mut self,
        card: CardId,
        session: &crate::chat::Session,
    ) -> Task<Message> {
        let Some(pane) = self
            .workspace_model
            .views
            .iter()
            .flat_map(|view| &view.panes)
            .find(|pane| pane.id == card && pane.kind == CardKind::Chat(session.clone()))
            .cloned()
        else {
            return Task::none();
        };
        if !self.release_draft_started_elsewhere(card, session) {
            return Task::none();
        }
        self.attach_shared_pane(&pane)
    }

    /// Records that chat card `card`, which this window holds as `saved`,
    /// now shows the shared view's `canonical` conversation.
    ///
    /// Storage refuses a snapshot that re-points a chat card at another
    /// conversation, or changes what its conversation is bound to, unless the
    /// change is recorded explicitly. The client that made the change recorded
    /// it in its own store; this window, which only follows the canonical
    /// view, records it in its own before the next save (#2176, #2349,
    /// #2402).
    ///
    /// A stopgap for windows that keep their own copy of each card: once the
    /// daemon's store is the only one holding card content, this and
    /// `StateStore::adopt_chat_identity` have nothing left to reconcile.
    pub(in crate::app) fn adopt_shared_chat_identity(
        &mut self,
        card: CardId,
        saved: &crate::chat::Session,
        canonical: &crate::chat::Session,
    ) {
        use std::collections::hash_map::Entry;
        // While this window's own first send is saving, storage is about to
        // hold the conversation it queued rather than the draft memory still
        // shows; a peer's start that wins replaces that one. A refused send
        // leaves the draft, and the writer then expects that instead.
        let stored = self.draft_start_candidate(card).unwrap_or(saved).clone();
        match self.shared_views.chat_adoptions.entry(card) {
            // Storage decides at the write whether anything is left to adopt,
            // including a return to the conversation it already holds.
            Entry::Occupied(mut entry) => entry.get_mut().canonical = canonical.clone(),
            // It takes a name only together with the proof it holds, and may
            // not hold the one the card followed its view to yet.
            Entry::Vacant(entry)
                if crate::persistence::chat_identity_change(&stored, canonical).is_some()
                    || names_hosted_chat(&stored, canonical) =>
            {
                entry.insert(crate::session::ChatIdentityAdoption {
                    card,
                    expected: stored.id,
                    canonical: canonical.clone(),
                });
            }
            Entry::Vacant(_) => {}
        }
    }

    pub(super) fn attach_shared_pane(&mut self, pane: &Pane) -> Task<Message> {
        #[cfg(test)]
        {
            self.shared_views.pane_attachment_count += 1;
        }
        // Saved terminal outcomes are presentation, never a hydration request.
        // In particular, RelaunchAvailable retains an explicit restart action.
        if matches!(&pane.kind, CardKind::Terminal(session) if terminal_ended(session)) {
            self.cards.insert(pane.id, CardRuntime::Completed);
            self.lifecycle.remove(pane.id);
            self.set_residency(pane.id, Residency::Hibernated);
            return Task::none();
        }
        self.cards.insert(pane.id, CardRuntime::Loading);
        self.lifecycle.register(
            pane.id,
            Exposure::Offscreen,
            Residency::Cold,
            Instant::now(),
        );
        let task = match &pane.kind {
            CardKind::Chat(session) => {
                if self.durable.kept_chat_drafts.contains_key(&pane.id)
                    && self.is_automation_agent_card(pane.id)
                {
                    self.reclaim_kept_draft_for_actor(pane.id);
                }
                return self.attach_shared_chat(pane.id, session.clone());
            }
            CardKind::Repository(view) => self.attach_repository_pane(pane.id, view.clone()),
            CardKind::PullRequests(view) => self.attach_pull_request_pane(pane.id, view.clone()),
            kind @ (CardKind::Settings
            | CardKind::Accounts
            | CardKind::Automations
            | CardKind::Work) => {
                self.cards.insert(pane.id, CardRuntime::utility(kind));
                if matches!(kind, CardKind::Automations) {
                    self.update_automation_ui(crate::automation_ui::Action::Refresh)
                } else {
                    Task::none()
                }
            }
            CardKind::Browser(_) => {
                #[cfg(target_os = "linux")]
                if let Some(reason) = self.browser_unavailable_reason() {
                    self.settle_unavailable_browser(pane.id, reason);
                }
                #[cfg(target_os = "linux")]
                return Task::none();
                #[cfg(not(target_os = "linux"))]
                {
                    self.cards.insert(
                        pane.id,
                        CardRuntime::Failed(
                            "The integrated browser is not available on this platform. Open the saved URL in your system browser.".into(),
                        ),
                    );
                    Task::none()
                }
            }
            _ => return Task::none(),
        };
        // Lightweight panes are ready immediately; terminal/browser engines
        // continue through their deferred lifecycle hydration above. A
        // repository pane's attachment has already registered it.
        if !matches!(pane.kind, CardKind::Repository(_)) {
            self.lifecycle
                .register(pane.id, Exposure::Offscreen, Residency::Hot, Instant::now());
        }
        self.set_residency(pane.id, Residency::Hot);
        task
    }

    /// `view` carries this window's pending edits over the canonical one, so a
    /// local close counts here as well as a peer's.
    pub(super) fn pane_retired(&self, id: CardId, view: &View) -> bool {
        self.shared_views.closed.contains(&id)
            || view.retired.contains(&id)
            || self
                .workspace_model
                .views
                .iter()
                .any(|view| view.retired.contains(&id))
    }

    /// Whether the open pane `id` left a view this window read on its own,
    /// newer than its last complete model, and nothing yet says why.
    ///
    /// A view retires a pane that moved away as it does one that closed, so
    /// one view alone can't tell them apart. The edit that took the pane out
    /// either names it closed or brings the view it moved to, and a complete
    /// model holds both; one of them always follows.
    pub(super) fn awaits_new_placement(&self, id: CardId) -> bool {
        !self.shared_views.closed.contains(&id)
            && self
                .card_state(id)
                .is_some_and(|card| card.existence.is_open())
            && self.workspace_model.views.iter().any(|view| {
                view.retired.contains(&id)
                    && self.shared_views.view_sequences.contains_key(&view.scope)
            })
    }

    /// Whether this window closed `id` and keeps it closed whatever a view
    /// lists: storage holds its tombstone, and an identity is never reopened.
    /// A fenced pane has a close of its own, and so does a chat whose
    /// started conversation is stopping, or that the daemon refused to stop.
    /// A chat a save only left out was not closed.
    pub(super) fn closed_here(&self, id: CardId) -> bool {
        self.card_state(id).is_some_and(|card| {
            !cagents_window_store::chat_may_return(card)
                && matches!(&card.existence, Existence::Closed { tombstone }
                if tombstone.operation_id.is_some()
                    || (!self.shared_views.quarantined.contains(&id)
                        && !self.chat_close_returns_through_stop(id)))
        })
    }

    /// Whether this window keeps `id` closed when a shared view offers it as
    /// `incoming`. A chat or terminal left out of a snapshot (or whose close
    /// was retracted) may return as an open chat, subject to conversion checks
    /// in storage.
    pub(super) fn closed_here_for(&self, id: CardId, incoming: &CardKind) -> bool {
        if matches!(incoming, CardKind::Chat(_))
            && self
                .card_state(id)
                .is_some_and(cagents_window_store::card_may_return_as_chat)
        {
            return false;
        }
        self.closed_here(id)
    }

    /// The title a notice names `card` by, open or closed, when it has one.
    pub(in crate::app) fn pane_notice_title(&self, card: CardId) -> Option<String> {
        self.card_state(card)
            .map(|state| self.card_display_title(state))
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
    }

    /// The title a notice names `card` by once it has closed out of `scope`.
    /// A chat named for its channel no longer belongs to that channel, so it
    /// is named as its tab was while it was open there, not by its provider.
    pub(in crate::app) fn closed_pane_notice_title(
        &self,
        card: CardId,
        scope: &Scope,
    ) -> Option<String> {
        let state = self.card_state(card)?;
        let channel = match scope {
            Scope::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == *id && !channel.title.is_empty()),
            Scope::Worktree { .. } => None,
        };
        // Closed, it is no longer the channel's first chat, but it was if no
        // chat still open there came before it.
        let led = channel.filter(|channel| {
            let first = channel
                .cards
                .iter()
                .find(|id| **id == card || self.is_open_chat(**id));
            matches!(state.kind, CardKind::Chat(_)) && first.is_none_or(|id| *id == card)
        });
        let title = match led {
            Some(channel) => self.card_display_title_in_channel(state, || Some(channel)),
            None => self.card_display_title(state),
        };
        (!title.is_empty()).then(|| title.to_owned())
    }

    /// Whether this window is deleting the channel `scope` names, or has. That
    /// closes `card` with it and says what is kept, so it wasn't closed in
    /// another window and doesn't stay to be saved. A deletion that fails
    /// tells of it after all.
    fn closes_with_its_channel(&mut self, scope: &Scope, card: CardId) -> bool {
        matches!(scope, Scope::Channel(id)
            if self.keep_during_deletion(*id, card) || self.channel_ui.was_deleted(*id))
    }

    /// Tells that chat `card` is only in this window now, if it still is.
    pub(in crate::app) fn report_chat_kept_here(&mut self, card: CardId) {
        if !self.shared_views.retained.contains(&card)
            || !self
                .card_state(card)
                .is_some_and(|card| card.existence.is_open())
        {
            return;
        }
        let notice = self.kept_here_notice(card, self.kept_chat_work(card));
        self.report_notice(TransientNotice::warning(Raised::Background, notice));
    }

    /// What of chat `card` stays in this window when its pane is gone from
    /// the others.
    fn kept_chat_work(&self, card: CardId) -> &'static str {
        if self.chat_has_unsent_message(card) {
            "Your unsent message is still here."
        } else {
            "What was unfinished in it is still here."
        }
    }

    /// What a window says when it keeps a pane its shared view dropped, naming
    /// the pane as its tab does, with the user's name or its agent's rather
    /// than the raw title it was saved with.
    pub(super) fn kept_here_notice(&self, id: CardId, consequence: &str) -> String {
        let title = self
            .card_state(id)
            .map(|card| self.card_display_title(card))
            .filter(|title| !title.is_empty())
            .unwrap_or("This pane");
        format!(
            "\u{201c}{title}\u{201d} is open only in this window, so your other windows can't see it. {consequence}"
        )
    }

    pub(super) fn keeps_interacting_automation_pane(&self, id: CardId, view: &View) -> bool {
        self.holds_automation_pane(id) && !self.pane_retired(id, view)
    }

    /// A cached automatic pane does not get to seed itself into a view after
    /// a headless firing removed it. An explicitly opening or moving pane
    /// still has its ordinary publication pending.
    pub(super) fn detach_hidden_automation_panes(
        &mut self,
        selected: Option<&HashSet<Scope>>,
        listed: &HashSet<CardId>,
    ) {
        let hidden = self
            .workspace_model
            .agents
            .iter()
            .chain(self.shared_views.withdrawn_automation_agents.values())
            .filter_map(|agent| {
                let id = CardId::from_uuid(agent.id.as_uuid());
                let scope = &agent.placement;
                if listed.contains(&id)
                    || selected.is_some_and(|selected| !selected.contains(scope))
                    || !self.matches_live_automation_pane(id, agent)
                    || !self.can_withdraw_automation_pane(id, scope)
                {
                    return None;
                }
                Some(id)
            })
            .collect::<Vec<_>>();
        for id in hidden {
            self.detach_automation_pane(id);
            self.remove_shared_channel_member(id);
        }
    }

    pub(super) fn can_withdraw_automation_pane(&self, id: CardId, scope: &Scope) -> bool {
        !self.holds_automation_pane(id)
            && self.shared_views.attached.contains(&id)
            && !self.shared_views.quarantined.contains(&id)
            && !self.reopen_pending(id)
            && !self.shared_chat_has_local_work(id)
            && !self.shared_views.pending.iter().any(|(_, _, change)| {
                change.pane_id() == id
                    && matches!(
                        change,
                        Change::Insert { .. }
                            | Change::InsertIfEmpty { .. }
                            | Change::Transfer { .. }
                    )
            })
            && self
                .workspace_model
                .views
                .iter()
                .any(|view| &view.scope == scope && !self.pane_retired(id, view))
            && self.local_view_cards(scope).contains(&id)
    }

    /// A seed receipt can recognize a saved pane this window last saw before
    /// it was replaced. Its descriptor must still be the one that was seeded.
    pub(in crate::app) fn withdraw_seeded_automation_panes(
        &mut self,
        scope: &Scope,
        panes: &[Pane],
        removed: &[crate::model::AgentId],
    ) -> bool {
        if removed.is_empty() {
            return false;
        }
        let listed = self.registry_listed_panes();
        let mut changed = false;
        for pane in panes {
            let id = pane.id;
            if !removed.iter().any(|agent| agent.as_uuid() == id.as_uuid())
                || listed.contains(&id)
                || !self.can_withdraw_automation_pane(id, scope)
                || !self.card_state(id).is_some_and(|card| {
                    matches!((&card.kind, &pane.kind),
                        (CardKind::Chat(local), CardKind::Chat(seeded))
                            if crate::agent_execution::same_chat_process(local, seeded)
                                || local.is_saved_history_projection_of(seeded))
                })
            {
                continue;
            }
            self.detach_automation_pane(id);
            self.remove_shared_channel_member(id);
            changed = true;
        }
        changed
    }

    pub(in crate::app) fn remember_withdrawn_automation_agent(
        &mut self,
        agent: crate::agent_execution::Agent,
    ) {
        let card = CardId::from_uuid(agent.id.as_uuid());
        if self.matches_live_automation_pane(card, &agent) {
            self.shared_views
                .withdrawn_automation_agents
                .insert(card, agent);
        }
    }

    pub(in crate::app) fn forget_withdrawn_automation_agent(
        &mut self,
        agent: crate::model::AgentId,
    ) {
        self.shared_views
            .withdrawn_automation_agents
            .remove(&CardId::from_uuid(agent.as_uuid()));
    }

    pub(in crate::app) fn withdrawn_automation_agent(
        &self,
        card: CardId,
    ) -> Option<&crate::agent_execution::Agent> {
        self.shared_views.withdrawn_automation_agents.get(&card)
    }

    pub(in crate::app) fn clear_withdrawn_automation_agents(&mut self) {
        self.shared_views.withdrawn_automation_agents.clear();
    }

    /// A channel can disappear while a reusable automation is still bound to
    /// it. The actor remains available for the daemon to rehome at its next run.
    pub(in crate::app) fn withdrawn_channel_automation_panes(
        &self,
        channel: ChannelId,
        model: &crate::workspace_model::WorkspaceModel,
    ) -> Vec<CardId> {
        let Some(local) = self.durable.channels.iter().find(|row| row.id == channel) else {
            return Vec::new();
        };
        local
            .cards
            .iter()
            .copied()
            .filter(|&card| {
                model
                    .agents
                    .iter()
                    .chain(self.shared_views.withdrawn_automation_agents.values())
                    .any(|agent| self.matches_live_automation_pane(card, agent))
            })
            .collect()
    }

    pub(in crate::app) fn detach_withdrawn_channel_automation_panes(
        &mut self,
        channel: ChannelId,
        panes: &[CardId],
    ) {
        if panes.is_empty() {
            return;
        }
        for &pane in panes {
            self.detach_automation_pane(pane);
            // Channel retirement selects a new strip. A pane rehomed by
            // this same snapshot must not be detached from that strip later.
            self.shared_views.strip_detached.remove(&pane);
        }
        if let Some(local) = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .find(|row| row.id == channel)
        {
            local.cards.retain(|card| !panes.contains(card));
        }
    }

    /// Drops this window's unanswered edits of `panes` in `scope`, which the
    /// registry removed. It refuses them now, and a refused insertion would
    /// close a pane that has moved on to another view.
    pub(in crate::app) fn forget_pending_view_edits(
        &mut self,
        scope: &Scope,
        panes: &HashSet<CardId>,
    ) {
        let settled: HashSet<uuid::Uuid> = self
            .shared_views
            .pending
            .iter()
            .filter(|(_, owner, change)| owner == scope && panes.contains(&change.pane_id()))
            .map(|(operation, _, _)| *operation)
            .collect();
        if settled.is_empty() {
            return;
        }
        self.shared_views
            .pending
            .retain(|(operation, _, _)| !settled.contains(operation));
        self.shared_views
            .source_bases
            .retain(|operation, _| !settled.contains(operation));
        self.shared_views
            .peer_presentation
            .retain(|operation, _| !settled.contains(operation));
    }

    pub(super) fn matches_live_automation_pane(
        &self,
        id: CardId,
        agent: &crate::agent_execution::Agent,
    ) -> bool {
        use crate::agent_execution::{HostedSession, Origin};

        agent.id.as_uuid() == id.as_uuid()
            && !agent.closed
            && matches!(agent.origin, Origin::Automation { .. })
            && !self.shared_views.closed.contains(&id)
            && self.card_state(id).is_some_and(|card| {
                card.existence.is_open()
                    && match &card.kind {
                        CardKind::Chat(current) => {
                            current.proof.as_ref().is_some_and(|proof| proof.is_complete())
                                && matches!(&agent.session, Some(HostedSession::Chat(session))
                                    if crate::agent_execution::same_chat_process(current, session)
                                        || self.automation_history_matches(id, session, current))
                        }
                        CardKind::Terminal(current) => {
                            (current.continuity.live_proof().is_some_and(|proof| proof.is_complete())
                                && (agent.console.as_ref().is_some_and(|session| {
                                    crate::agent_execution::same_terminal_process(current, session)
                                }) || matches!(&agent.session, Some(HostedSession::Terminal(session))
                                    if crate::agent_execution::same_terminal_process(current, session))))
                                || crate::workspace_model::views::ended_managed_terminal_matches(
                                    agent, current,
                                )
                        }
                        _ => false,
                    }
            })
    }

    /// Detaches a presentation without leaving a close that would forbid
    /// reopening the same actor in a future visible run.
    pub(super) fn detach_automation_pane(&mut self, id: CardId) {
        self.keep_unsent_on_automation_hide(id);
        if let Some(CardKind::Chat(session)) = self.card_state(id).map(|card| &card.kind) {
            let session = session.clone();
            self.shared_views.detached_chats.insert(id, session);
        }
        self.detach_shared_pane(id);
        self.shared_views.attached.remove(&id);
        self.shared_views.retained.remove(&id);
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.retain(|card| card.id != id);
        durable.card_scopes.remove(&id);
        durable.local_only_cards.remove(&id);
        durable.pending_chat_admissions.remove(&id);
        durable.worktree_focus.retain(|_, focused| *focused != id);
        self.worktree_owners.remove(&id);
    }

    /// Lets a closed pane back in once a newer revision of the view that
    /// retired it lists it again as a chat, as when an automation's agent
    /// waits anew after its pane was closed. Only a newer revision of that
    /// same view shows this; any other listing may be older than the close,
    /// and a transfer moving a pane back to a view it once left never undoes
    /// a local close.
    pub(in crate::app) fn admit_reopened_panes(&mut self, views: &[&View]) {
        if self.shared_views.closed.is_empty() || views.is_empty() {
            return;
        }
        let reopened: Vec<CardId> = views
            .iter()
            .filter_map(|view| {
                let held = self
                    .workspace_model
                    .views
                    .iter()
                    .find(|held| held.scope == view.scope && held.revision < view.revision)?;
                Some((held, *view))
            })
            .flat_map(|(held, view)| {
                view.panes
                    .iter()
                    .filter(|pane| matches!(pane.kind, CardKind::Chat(_)))
                    .map(|pane| pane.id)
                    .filter(move |id| {
                        held.retired.contains(id)
                            && !view.retired.contains(id)
                            && !views.iter().any(|other| {
                                other.scope != view.scope && other.retired.contains(id)
                            })
                    })
            })
            .filter(|id| {
                self.shared_views.closed.contains(id)
                    && !self
                        .workspace_model
                        .views
                        .iter()
                        .any(|held| held.panes.iter().any(|pane| pane.id == *id))
            })
            .collect();
        for id in reopened {
            if self.closed_here(id) && !self.let_closed_card_return(id) {
                continue;
            }
            self.shared_views.closed.remove(&id);
        }
    }

    /// Lets the pane of a card closed here be admitted again as a chat,
    /// because a new wait or the person asks for it. Returns whether the
    /// stored card kind can return as a chat.
    ///
    /// Storage holds the close and never reopens it on a snapshot's word, so
    /// what is typed in the pane would not be saved. A closed chat or
    /// non-archived terminal is therefore recorded as reopened and kept as one
    /// a save left out, which storage takes back as a chat (subject to
    /// conversion checks); [`Self::return_detached_chat`] still needs any
    /// conversation it held. Any other closed card stays closed.
    pub(in crate::app) fn let_closed_card_return(&mut self, id: CardId) -> bool {
        if !self
            .card_state(id)
            .is_some_and(|card| cagents_window_store::card_kind_may_return_as_chat(&card.kind))
        {
            return false;
        }
        if let Some(card) = self.card_state_mut(id) {
            card.existence = super::super::project_ui::removed_existence(
                cagents_window_store::SNAPSHOT_ABSENCE_REASON,
            );
        }
        // Its admission lists it in its channel again.
        self.remove_shared_channel_member(id);
        self.shared_views.chat_returns.insert(id);
        true
    }

    /// Lets a hidden run's chat return as `kind` holds it now, which may be
    /// another conversation than the one storage last saved for it.
    pub(in crate::app) fn return_detached_chat(&mut self, id: CardId, kind: &CardKind) {
        let left_out = self
            .card_state(id)
            .filter(|card| cagents_window_store::chat_may_return(card))
            .and_then(|card| match &card.kind {
                CardKind::Chat(session) => Some(session.clone()),
                _ => None,
            });
        let saved = self.shared_views.detached_chats.remove(&id).or(left_out);
        if let (Some(saved), CardKind::Chat(canonical)) = (saved, kind) {
            self.adopt_shared_chat_identity(id, &saved, canonical);
        }
    }

    /// Whether a pane missing from its shared view should close here. Only a
    /// recorded removal says someone closed it. The automatic panes below have
    /// no actor and no work; a view that gained content simply replaces them.
    pub(super) fn absence_closes_pane(&self, id: CardId, view: &View) -> bool {
        self.pane_retired(id, view)
            || self.chat_is_unused_default(id)
            || self.shared_views.defaults.contains_key(&id)
            // A terminal waits for its creation to be accepted before starting,
            // so a refused one has no process to lose and would only sit on
            // Loading forever.
            || self.durable.pending_terminal_creations.contains(&id)
            || !self
                .card_state(id)
                .is_some_and(|card| card.existence.is_open())
    }

    /// Whether this window closed the pane only because the registry had
    /// stopped listing it, rather than on anyone's request made here. A
    /// registry that lists the pane shows it was never closed.
    pub(super) fn closed_for_absence(tombstone: &crate::model::Tombstone) -> bool {
        use super::super::channel_ui::Removal;
        tombstone.reason.as_deref().is_some_and(|reason| {
            [
                CLOSED_ELSEWHERE,
                Removal::Unused.reason(),
                Removal::Missing.reason(),
            ]
            .contains(&reason)
        })
    }

    /// Puts away the chat of an earlier run, which its bot's place showed by
    /// itself, unless the person is reading it or wrote in it.
    pub(in crate::app) fn put_away_bot_chat(&mut self, id: CardId) {
        let open = self
            .card_state(id)
            .is_some_and(|card| card.existence.is_open());
        if !open
            || self.holds_automation_pane(id)
            || self.reopen_pending(id)
            || self.shared_chat_has_local_work(id)
        {
            return;
        }
        self.detach_automation_pane(id);
        self.remove_detached_from_strip();
    }

    /// Passive removal detaches surfaces; it never calls a host close request.
    /// The pane leaves the strip later, in one edit with everything else the
    /// projection changes there: see `SharedViews::strip_detached`.
    pub(super) fn detach_shared_pane(&mut self, id: CardId) {
        self.note_front_going(id);
        self.clear_retained_editor_change(id);
        self.shared_views.pending_reveals.remove(&id);
        self.shared_views.defaults.remove(&id);
        Arc::make_mut(&mut self.durable)
            .pending_terminal_creations
            .remove(&id);
        self.shared_views.sent_creations.remove(&id);
        self.shared_views.unqueued_creations.remove(&id);
        self.shared_views.default_requests.remove(&id);
        self.shared_chat_detach(id);
        self.teardown_removed_card(id);
        if let Some(card) = self.card_state_mut(id) {
            card.existence = super::super::project_ui::removed_existence(CLOSED_ELSEWHERE);
        }
        self.shared_views.strip_detached.insert(id);
    }

    /// Takes the panes [`Self::detach_shared_pane`] detached, and no
    /// projection has yet, out of the strip in one edit.
    pub(super) fn remove_detached_from_strip(&mut self) {
        let detached = std::mem::take(&mut self.shared_views.strip_detached);
        if detached.is_empty() {
            return;
        }
        let _ = self.workspace.remove_cards(&detached);
        // The strip handed a removed pane's focus to a neighbour, with no
        // viewport update to tell the saved state.
        self.settle_focus();
    }

    /// Refresh presentation after an exact managed owner changes on first model
    /// sync. The existing runtime remains attached; no snapshot of the old strip
    /// may publish the pane back into its stale original channel.
    pub(in crate::app) fn refresh_managed_display_strip(
        &mut self,
        background_automation: Option<CardId>,
    ) -> Task<Message> {
        // What is on screen then is the history, not a strip of this model's.
        if self.history_workspace().is_some() {
            return self.lifecycle_sweep();
        }
        let scope = self.durable.active_channel.map(Scope::Channel).or_else(|| {
            self.active_workspace
                .as_deref()
                .and_then(|path| self.worktree_view_scope(path))
        });
        let Some(scope) = scope.filter(|_| !self.slots_shown()) else {
            return Task::none();
        };
        let panes = self.local_view_panes(&scope);
        let mut visible = self.local_view_cards(&scope);
        if matches!(scope, Scope::Worktree { .. }) {
            self.place_window_pages(&mut visible);
        }
        let front = self.workspace.focused();
        let viewport = self.workspace.capture_viewport_anchor();
        self.project_shared_strip(&panes, &visible, &HashSet::new(), background_automation);
        self.finish_shared_viewport_projection(front, viewport)
    }

    /// Commit a passive strip edit as one layout that keeps the pane being
    /// read, and any navigation already in flight, where the reader left them.
    ///
    /// `front` is the pane in front before the first pane was detached. Nobody
    /// here asked for the one that takes its place, unless they moved it away or
    /// closed it, or for the first in a strip, unless they have just opened the strip.
    pub(super) fn finish_shared_viewport_projection(
        &mut self,
        front: Option<CardId>,
        anchor: crate::workspace::ViewportAnchor,
    ) -> Task<Message> {
        self.remove_detached_from_strip();
        let cards = &self.durable.cards;
        self.shared_views
            .withdrawn_automation_agents
            .retain(|id, _| {
                cards
                    .iter()
                    .any(|card| card.id == *id && card.existence.is_open())
            });
        let update = self.workspace.restore_viewport_anchor(anchor);
        // Most snapshots leave the strip and its focus alone and need no
        // viewport pass; the sweep still settles descriptors they replaced.
        let moved_away = self.input_focus.moved_away.take();
        let asked = match front {
            Some(card) => moved_away == Some(card) || self.pane_transfer_pending(card),
            None => {
                self.workspace.focused().is_some()
                    && self
                        .input_focus
                        .awaiting_pane
                        .take()
                        .is_some_and(|since| !self.input_focus.input_trace.pressed_since(since))
            }
        };
        let replaced = self.workspace.focused() != front;
        let viewport = if replaced && !asked {
            let viewport = self.unasked_after(front, |app| {
                app.apply_viewport(update, true, DurableChange::None)
            });
            if let Some(card) = front {
                self.note_read_ahead(card);
            }
            viewport
        } else if !replaced
            && update == ViewportUpdate::unchanged()
            && self.workspace.focused() == self.durable.focused
        {
            Task::none()
        } else {
            self.apply_viewport(update, true, DurableChange::None)
        };
        Task::batch([viewport, self.lifecycle_sweep()])
    }

    pub(super) fn is_automation_agent_card(&self, card: CardId) -> bool {
        self.automation_for_card(card).is_some()
    }

    /// The automation whose run `card` shows.
    pub(in crate::app) fn automation_for_card(&self, card: CardId) -> Option<uuid::Uuid> {
        let agent = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.id.as_uuid() == card.as_uuid())
            .or_else(|| self.withdrawn_automation_agent(card))?;
        match agent.origin {
            crate::agent_execution::Origin::Automation { id } => Some(id),
            _ => None,
        }
    }

    /// An older daemon may have published a name consisting only of bidi
    /// marks. Use a visible title both in the saved card and when mounting it.
    pub(super) fn canonical_pane_title<'a>(&self, pane: &'a Pane) -> &'a str {
        if crate::names::normalize_card_name(&pane.title).is_none()
            && self.is_automation_agent_card(pane.id)
        {
            "Automation"
        } else {
            &pane.title
        }
    }

    /// Hides the surface of `id`, which leaves the strip while its session
    /// goes on elsewhere: the strip reports no visibility for a pane it no
    /// longer holds, so nothing else would.
    pub(in crate::app) fn hide_departing_surface(&mut self, id: CardId) {
        self.workspace_resize
            .take_if(|(resized, ..)| *resized == id);
        if let Some(runtime) = self.cards.get_mut(&id) {
            runtime.hide_departing();
        }
        self.set_exposure(id, Exposure::Offscreen);
    }

    /// Mirrors `panes` into the strip without moving the view: the caller
    /// captured a [`crate::workspace::ViewportAnchor`] first and restores it
    /// with [`Self::finish_shared_viewport_projection`] once the batch ends.
    ///
    /// The strip keeps the cards in `visible` and closes the rest, along with
    /// any in `detached`, whose surfaces are already gone. The panes come
    /// first, in their order, followed by the other cards it keeps, in theirs.
    /// The whole edit is one [`crate::workspace::Workspace::arrange`].
    pub(in crate::app) fn project_shared_strip(
        &mut self,
        panes: &[Pane],
        visible: &[CardId],
        detached: &HashSet<CardId>,
        background_automation: Option<CardId>,
    ) {
        let positions = visible
            .iter()
            .enumerate()
            .map(|(position, id)| (*id, position))
            .collect::<HashMap<_, _>>();
        let mut visible = visible.iter().copied().collect::<HashSet<_>>();
        // A pane the user is closing here stays until that close finishes,
        // which a transfer elsewhere must not turn into a failed one.
        visible.extend(
            self.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
        );
        let removed = self
            .workspace
            .order()
            .filter(|id| !visible.contains(id) && !detached.contains(id))
            .collect::<Vec<_>>();
        for id in removed {
            // A transfer removes only this surface, leaving the actor and its
            // local runtime available in the destination view.
            self.hide_departing_surface(id);
        }
        let mut placed = HashSet::with_capacity(panes.len());
        let mut cards = Vec::with_capacity(panes.len());
        for pane in panes {
            if detached.contains(&pane.id) || !placed.insert(pane.id) {
                continue;
            }
            // A held reported title is newer than the shared one.
            let held = self.reported_title_save.cards.contains(&pane.id);
            let card = match self.workspace.card(pane.id) {
                Some(current) => {
                    // A name or width the strip refuses leaves the one it has.
                    // A given name, the person's then the agent's, ranks
                    // above any title the pane reports.
                    let given = pane.user_title.as_deref().or(pane.agent_title.as_deref());
                    let accessible_name = (given.is_some() || !held)
                        .then(|| {
                            crate::workspace::normalize_card_name(given.unwrap_or_else(|| {
                                browser_host::presentation_title(&pane.kind, pane.shown_title())
                            }))
                        })
                        .flatten()
                        .unwrap_or_else(|| current.accessible_name.clone());
                    let resizing = self.is_resizing_shared_card(pane.id);
                    Some(WorkspaceCard {
                        id: pane.id,
                        accessible_name,
                        width: if resizing {
                            current.width
                        } else {
                            CardWidth::fraction(pane.width_fraction).unwrap_or(current.width)
                        },
                    })
                }
                None => {
                    let held = held
                        .then(|| self.card_state(pane.id).map(|card| card.title.as_str()))
                        .flatten();
                    WorkspaceCard::new(
                        pane.id,
                        pane.user_title
                            .as_deref()
                            .or(pane.agent_title.as_deref())
                            .or(held)
                            .unwrap_or_else(|| {
                                browser_host::presentation_title(&pane.kind, pane.shown_title())
                            }),
                        CardWidth::Fraction(pane.width_fraction),
                    )
                    .or_else(|error| {
                        if error == crate::workspace::WorkspaceError::EmptyAccessibleName
                            && self.is_automation_agent_card(pane.id)
                        {
                            WorkspaceCard::new(
                                pane.id,
                                "Automation",
                                CardWidth::Fraction(pane.width_fraction),
                            )
                        } else {
                            Err(error)
                        }
                    })
                    .ok()
                }
            };
            cards.extend(card);
        }
        cards.extend(
            self.workspace
                .cards()
                .iter()
                .filter(|card| {
                    visible.contains(&card.id)
                        && !detached.contains(&card.id)
                        && !placed.contains(&card.id)
                })
                .cloned(),
        );
        // Cards no view lists stand among the shared ones, not after them.
        cards.sort_by_key(|card| positions.get(&card.id).copied().unwrap_or(usize::MAX));
        let previous_focus = self.workspace.focused();
        let withdrawn_automation = previous_focus
            .filter(|card| detached.contains(card))
            .and_then(|card| self.automation_for_card(card));
        let successor = withdrawn_automation.and_then(|automation| {
            let slot = self
                .workspace
                .order()
                .position(|id| Some(id) == previous_focus)?;
            cards
                .get(slot)
                .filter(|card| self.automation_for_card(card.id) == Some(automation))
                .map(|card| card.id)
        });
        let _ = self.workspace.arrange(cards);
        if let Some(card) = successor {
            let _ = self.workspace.focus_without_scrolling(card);
        }
        // A pane another window put in this strip comes with a tab, which the
        // person may have closed here.
        self.rehide_put_away();
        if let Some(card) = self.workspace.focused()
            && previous_focus != Some(card)
            && (withdrawn_automation.is_some()
                || background_automation == Some(card)
                || self.is_automation_agent_card(card))
        {
            // Passive arrivals and withdrawals update the strip's selection
            // without giving its new selection the keyboard.
            self.workspace.discard_widget_focus_request(card);
        }
    }
}

/// Whether `canonical` names the conversation of a chat whose service hosted
/// it without a name when `saved` was read.
fn names_hosted_chat(saved: &crate::chat::Session, canonical: &crate::chat::Session) -> bool {
    saved.proof.is_some()
        && saved.launch.session_id.is_none()
        && canonical.launch.session_id.is_some()
}
