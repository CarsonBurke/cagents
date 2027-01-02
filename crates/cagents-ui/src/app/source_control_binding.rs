//! Source-control panel binding, snapshot loading, and repository-panel routing for [`Cagents`].

use super::*;
use crate::model::ChannelId;
use crate::repository::{SavedDiscard, ValidatedBranchName};
use cagents_ui_transcript::chat_ui::text_copy::Intent;
use cosmic::app::Task;

/// How long a commit or push runs before the panel says so in words. Most
/// finish sooner, and a row that comes and goes would only flicker.
const MUTATION_BRIEF: Duration = Duration::from_secs(1);

/// How long a closing window leaves its Git command to finish.
const MUTATION_EXIT_LIMIT: Duration = Duration::from_secs(120);

impl Cagents {
    /// Rebinds the source-control panel to whatever worktree is now focused,
    /// and loads a snapshot when that is a different worktree.
    ///
    /// Runs at the tail of every update, beside the selection sync, because
    /// focus changes for reasons that are not sidebar actions: a card closing,
    /// a session restoring, a project list arriving. Rebinding drops the
    /// previous worktree's model outright, so a stale row can never be pressed.
    pub(super) fn rebind_source_control(&mut self) -> Task<Message> {
        #[cfg(test)]
        terminal_output_tests::record_source_control_rebind();
        // Work chosen in the inspector binds the panel without moving the
        // list's selection, which stays with the focused card.
        let pinned = self.inspector_panel_pin();
        let pinned = pinned.and_then(|path| self.worktree_at(&path));
        self.sidebar_state.pin_panel_worktree(pinned);
        // The Attention list draws the focused pane's row as current.
        self.sidebar_state.follow_card(self.workspace.focused());
        // Rows offer opening in a new slot while the workspace shows.
        self.sidebar_state
            .show_workspace_slots(self.slots_ui.installed);
        let closed_tabs = self.channels_with_closed_tabs();
        self.sidebar_state.show_closed_tabs(closed_tabs);
        // Work that started under a resting pointer keeps the slot it
        // joined Working at.
        let compact = self.projects_sidebar_mode() == SidebarMode::Compact;
        self.sidebar_state.follow_list(&self.sidebar_model, compact);
        let focus = self.sidebar_focus();
        let named = focus.path().and_then(|path| self.worktree_at(path));
        let changed = self
            .sidebar_state
            .sync_named_worktree(&self.sidebar_model, &focus, named);
        if !changed {
            let secondary = self.sync_inspector_sources();
            let history = self.load_pending_history();
            return Task::batch([history, self.load_deferred_files(), secondary]);
        }
        // What the worktree left behind is still owed, if it stays on screen.
        let owed = self.refresh_ui.source_cancel.is_some()
            || self.refresh_ui.source_missed
            || self.refresh_ui.source_reload.owes_bound();
        self.cancel_source_read();
        crate::ui_trace::forget("changes shown");
        self.reset_device_source_poll();
        let key = self.sidebar_state.active_worktree().cloned();
        if let Some(previous) = self.sidebar_model.source_control.take()
            && key.as_ref() != Some(&previous.key)
        {
            self.inspector_sources
                .store_demoted(previous.key.clone(), previous, owed);
        }
        let Some(key) = key else {
            let secondary = self.sync_inspector_sources();
            let history = self.load_pending_history();
            return Task::batch([secondary, history]);
        };
        let lacks_view = self.secondary_read_lacks_view(&key);
        let mut promoted_ready = false;
        let primary_task =
            if let Some((mut promoted, needs_reload)) = self.inspector_sources.take_model(&key) {
                show_mutation_in(
                    self.source_control_mutations.get(&key.canonical_path),
                    &mut promoted,
                );
                self.sidebar_model.source_control = Some(promoted);
                if needs_reload || lacks_view {
                    self.source_control_snapshot_task(key.clone())
                } else {
                    promoted_ready = true;
                    Task::none()
                }
            } else {
                let source = self.unread_source(&key);
                self.sidebar_model.source_control = Some(source);
                if !self.folder_scope(&key) {
                    crate::ui_trace::asked("changes shown");
                }
                self.source_control_snapshot_task(key.clone())
            };
        let secondary = self.sync_inspector_sources();
        if !promoted_ready {
            let history = self.load_pending_history();
            return Task::batch([primary_task, secondary, history]);
        }
        if let Some(source) = self.sidebar_model.source_control.as_ref() {
            self.sidebar_state.settle_changes_tab(source);
            self.sidebar_state.settle_pull_choice(source);
            self.sidebar_state.retain_picked_changes(source);
            self.sidebar_state.adopt_operation_message(source);
        }
        let branch = if !self.folder_scope(&key) {
            let needs_branch = self
                .sidebar_model
                .source_control
                .as_ref()
                .and_then(|source| {
                    let missing = match &source.branch_changes {
                        sidebar::BranchChanges::Ready(_)
                        | sidebar::BranchChanges::OnBase
                        | sidebar::BranchChanges::Error { .. } => false,
                        sidebar::BranchChanges::Loading(_) => !self.branch_ui.is_pending(&key),
                        sidebar::BranchChanges::Unavailable(_) => true,
                    };
                    missing.then(|| source.source_snapshot().cloned()).flatten()
                });
            match needs_branch {
                Some(snapshot) => self.refresh_branch_changes_for(&key, &snapshot),
                None => Task::none(),
            }
        } else {
            Task::none()
        };
        self.leave_empty_branch();
        let amended = self.load_amended_message(&key);
        let history = self.load_pending_history();
        let deferred = self.load_deferred_files();
        Task::batch([secondary, branch, amended, history, deferred])
    }

    /// Asks for the first page of history once, and only once the `History`
    /// tab is showing: a page is a `git log` walk, and a view nobody opened is
    /// not worth one. The base branch shows it in place of its Branch view,
    /// which nobody chose, so that also waits for an open inspector. Covers
    /// both the primary bound worktree and any open secondary inspector's Git
    /// worktree.
    pub(super) fn load_pending_history(&mut self) -> Task<Message> {
        match self.sidebar_state.changes_tab() {
            sidebar::ChangesTab::History => {}
            sidebar::ChangesTab::Branch if self.workspace_shown() => {}
            _ => return Task::none(),
        }
        let mut tasks = Vec::new();
        if !self.active_folder_scope()
            && let Some(source) = self.sidebar_model.source_control.as_mut()
            && source.wants_history()
            && !source.history_requested()
            && self.sidebar_state.shows_history(source)
        {
            source.mark_history_requested();
            let key = source.key.clone();
            let head = source
                .head_oid
                .as_deref()
                .and_then(|oid| crate::repository::Oid::parse_object(oid).ok());
            let generation = self.history_ui.next_page_request_for(&key);
            tasks.push(Self::source_control_history_task(generation, key, head, 0));
        }
        let secondary_keys: Vec<ActiveWorktreeKey> = self
            .inspector_sources
            .entries
            .iter()
            .filter(|(key, entry)| {
                !self.folder_scope(key)
                    && entry.model.wants_history()
                    && !entry.model.history_requested()
                    && self.sidebar_state.shows_history(&entry.model)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in secondary_keys {
            let head = if let Some(entry) = self.inspector_sources.entries.get_mut(&key) {
                entry.model.mark_history_requested();
                entry
                    .model
                    .head_oid
                    .as_deref()
                    .and_then(|oid| crate::repository::Oid::parse_object(oid).ok())
            } else {
                continue;
            };
            let generation = self.history_ui.next_page_request_for(&key);
            tasks.push(Self::source_control_history_task(generation, key, head, 0));
        }
        Task::batch(tasks)
    }

    /// Which channel's repository panes a panel open from `opener` belongs to.
    ///
    /// Outside Workspace/Slots mode the strip is the active channel (or
    /// unchanneled worktree view), so `durable.active_channel` owns every open.
    /// In Workspace/Slots mode the strip shows panes from several channels at
    /// once, so the open belongs to `opener`'s channel (or the marked slot's
    /// channel when no pane emitted the action), falling back to
    /// `durable.active_channel` only when no slot is present.
    pub(super) fn repository_target_channel(&self, opener: Option<CardId>) -> Option<ChannelId> {
        if !self.slots_shown() {
            return self.durable.active_channel;
        }
        let anchor = opener
            .filter(|card| self.card_state(*card).is_some())
            .or_else(|| self.placement_anchor());
        match anchor {
            Some(card) => channels_holding(&self.durable.channels, card)
                .next()
                .map(|channel| channel.id),
            None => self.durable.active_channel,
        }
    }

    /// The project an editor on `worktree` opened from `opener` is filed
    /// under: the worktree's, or, for a folder outside Projects, the one it
    /// was opened from.
    pub(super) fn editor_project(
        &self,
        worktree: &ActiveWorktreeKey,
        opener: Option<CardId>,
    ) -> ProjectId {
        if !worktree.is_outside_projects() {
            return worktree.project_id;
        }
        self.repository_target_channel(opener)
            .and_then(|id| {
                let mut channels = self.durable.channels.iter();
                channels.find(|channel| channel.id == id)
            })
            .map(|channel| channel.project_id)
            .or_else(|| {
                let strip = self.active_workspace.as_deref()?;
                self.worktree_paths.project_of(strip)
            })
            .unwrap_or_default()
    }

    /// The open repository panes of `channel` (or unchanneled panes when
    /// `None`), in pane order.
    pub(super) fn repository_panes_in(
        &self,
        channel: Option<ChannelId>,
    ) -> impl Iterator<Item = (CardId, &RepositoryView)> {
        self.durable.cards.iter().filter_map(move |card| {
            let CardKind::Repository(view) = &card.kind else {
                return None;
            };
            (card.existence.is_open()
                && channels_holding(&self.durable.channels, card.id)
                    .next()
                    .map(|held| held.id)
                    == channel)
                .then_some((card.id, view))
        })
    }

    /// The open repository browsers for `worktree` in `channel`, in pane
    /// order. A browser shows the whole worktree rather than one fixed file.
    pub(super) fn repository_browsers_in<'a>(
        &'a self,
        channel: Option<ChannelId>,
        worktree: &'a Path,
    ) -> impl Iterator<Item = CardId> + 'a {
        self.repository_panes_in(channel)
            .filter_map(move |(card, view)| {
                (view.selected_file.is_none() && view.worktree == worktree).then_some(card)
            })
    }

    /// The open repository browsers for this worktree in the active channel,
    /// in pane order. A browser shows the whole worktree rather than one
    /// fixed file.
    #[cfg(test)]
    pub(super) fn repository_browsers<'a>(
        &'a self,
        worktree: &'a Path,
    ) -> impl Iterator<Item = CardId> + 'a {
        self.repository_browsers_in(self.durable.active_channel, worktree)
    }

    /// The repository browser in `opener`'s channel that a row opened from
    /// `opener` shows `path` of this worktree in, or `None` for a new browser
    /// directly after `opener`.
    ///
    /// `opener` itself takes the row when it is a browser of this worktree,
    /// as a browser's own inspector or review shortcut moves it to another
    /// file. Otherwise a browser already showing `path` shows it again,
    /// wherever it is, so one file never opens twice; then the browser
    /// directly after `opener`, which the last row opened from it created.
    /// A browser further along the strip is never taken, so what opens
    /// appears beside what opened it.
    ///
    /// A browser holding unsaved edits, a save, editor recovery or a
    /// durability warning refuses navigation, so routing a click to it would
    /// only focus it and drop the request.
    pub(super) fn repository_panel_destination(
        &self,
        worktree: &Path,
        path: &Path,
        opener: Option<CardId>,
    ) -> Option<CardId> {
        self.repository_panel_destination_with(worktree, path, opener, true)
    }

    /// Like [`Self::repository_panel_destination`], but restricted to browsers
    /// currently in the strip (never returning an offscreen pane). Used for
    /// non-focusing previews in Workspace/Slots mode so previewing a match
    /// updates a visible slot without dismissing the search pane or mutating
    /// an offscreen pane.
    pub(super) fn repository_strip_destination(
        &self,
        worktree: &Path,
        path: &Path,
        opener: Option<CardId>,
    ) -> Option<CardId> {
        self.repository_panel_destination_with(worktree, path, opener, false)
    }

    fn repository_panel_destination_with(
        &self,
        worktree: &Path,
        path: &Path,
        opener: Option<CardId>,
        allow_offscreen: bool,
    ) -> Option<CardId> {
        let target_channel = self.repository_target_channel(opener);
        let in_strip = |card: CardId| self.workspace.card(card).is_some();
        let navigable = |card: CardId| {
            !self
                .cards
                .get(&card)
                .is_some_and(CardRuntime::blocks_navigation)
        };
        let shows_path = |card: CardId| match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) => runtime.selected_path() == Some(path),
            None => {
                self.durable
                    .repository_navigation
                    .get(&card)
                    .or_else(|| self.released_repository_navigation.get(&card))
                    .and_then(|navigation| navigation.selected_file.as_deref())
                    == Some(path)
            }
            _ => false,
        };
        let all_browsers = self
            .repository_browsers_in(target_channel, worktree)
            .filter(|card| navigable(*card))
            .collect::<Vec<_>>();
        let strip_browsers = all_browsers
            .iter()
            .copied()
            .filter(|card| in_strip(*card))
            .collect::<Vec<_>>();
        let opener = opener.filter(|card| in_strip(*card));
        if let Some(opener) = opener.filter(|card| strip_browsers.contains(card)) {
            return Some(opener);
        }
        if let Some(card) = strip_browsers
            .iter()
            .copied()
            .find(|card| shows_path(*card))
        {
            return Some(card);
        }
        if allow_offscreen
            && self.slots_shown()
            && let Some(card) = all_browsers
                .iter()
                .copied()
                .find(|card| !in_strip(*card) && shows_path(*card))
        {
            return Some(card);
        }
        let opener = opener?;
        if let Some(card) = self
            .workspace
            .order()
            .skip_while(|card| *card != opener)
            .nth(1)
            .filter(|card| strip_browsers.contains(card))
        {
            return Some(card);
        }
        if !allow_offscreen || !self.slots_shown() {
            return None;
        }
        let same_scope = |card: &CardState| match target_channel {
            Some(id) => channels_holding(&self.durable.channels, card.id)
                .next()
                .is_some_and(|channel| channel.id == id),
            None => {
                channels_holding(&self.durable.channels, card.id)
                    .next()
                    .is_none()
                    && self.unchanneled_card_worktree(card) == Some(worktree)
            }
        };
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && same_scope(card))
            .map(|card| card.id)
            .skip_while(|card| *card != opener)
            .nth(1)
            .filter(|card| !in_strip(*card) && all_browsers.contains(card))
    }

    /// The pane a source control or files row was opened from: the pane whose
    /// inspector emitted the action when present, else the primary inspector
    /// pane, else the pane last chosen.
    pub(super) fn panel_opener(&self) -> Option<CardId> {
        self.inspector_action_card
            .filter(|card| self.workspace.card(*card).is_some())
            .or_else(|| {
                self.pane_inspectors
                    .source_control()
                    .filter(|card| self.workspace.card(*card).is_some())
            })
            .or_else(|| self.placement_anchor())
    }

    /// Widget ID scope of the surface currently handling a sidebar action.
    pub(super) fn inspector_panel_scope(&self) -> sidebar::PanelScope {
        self.inspector_action_card
            .or_else(|| self.pane_inspectors.source_control())
            .map_or(sidebar::PanelScope::Standalone, sidebar::PanelScope::Pane)
    }

    /// The repository pane whose unsaved work on `worktree`'s `path` keeps
    /// it from navigating, preferring `opener`, then the focused pane, then
    /// any pane already in the strip, within the target channel. A file pane
    /// counts as well as a browser: either holds edits a second copy would
    /// lack.
    pub(super) fn repository_editing(
        &self,
        worktree: &Path,
        path: &Path,
        opener: Option<CardId>,
    ) -> Option<CardId> {
        let target_channel = self.repository_target_channel(opener);
        let target = worktree.join(path);
        let editing = |card: CardId| {
            matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                if runtime.blocks_navigation()
                    && runtime.selected_path().is_some_and(|selected|
                        same_file(&runtime.descriptor.worktree.join(selected), &target)))
        };
        let panes: Vec<CardId> = self
            .repository_panes_in(target_channel)
            .map(|(card, _)| card)
            .filter(|card| editing(*card))
            .collect();
        if let Some(card) = opener.filter(|card| panes.contains(card)) {
            return Some(card);
        }
        if let Some(card) = self.workspace.focused().filter(|card| panes.contains(card)) {
            return Some(card);
        }
        panes
            .iter()
            .copied()
            .find(|card| self.workspace.card(*card).is_some())
            .or_else(|| panes.first().copied())
    }

    pub(super) fn focus_pane(&mut self, card: CardId) -> Task<Message> {
        self.workspace
            .focus(card)
            .map(|update| self.apply_viewport(update, true, DurableChange::None))
            .unwrap_or_else(|_| Task::none())
    }

    /// Brings `card` into view and focuses it: in Workspace/Slots mode, a pane
    /// not yet in a slot takes `opener`'s slot (or the marked slot) so another
    /// channel's slot is left alone, and a released repository pane is attached
    /// immediately so the caller's navigation or diff action finds its runtime.
    pub(super) fn focus_pane_for(&mut self, card: CardId, opener: Option<CardId>) -> Task<Message> {
        let focus = if let Some(placed) = self.show_in_slot_for(card, opener) {
            placed
        } else {
            self.focus_pane(card)
        };
        let attach = if !matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)))
            && let Some(CardKind::Repository(view)) =
                self.card_state(card).map(|state| state.kind.clone())
        {
            self.attach_repository_pane(card, view)
        } else {
            Task::none()
        };
        Task::batch([focus, attach])
    }

    /// Focuses the repository pane a panel row opens its file or change in.
    /// An inspector laid over that pane's content, which the row was likely
    /// picked from, steps aside so what opens is in sight rather than behind
    /// the list, and the keyboard follows it there.
    pub(super) fn reveal_repository_pane(
        &mut self,
        card: CardId,
        opener: Option<CardId>,
    ) -> Task<Message> {
        let focus = self.focus_pane_for(card, opener);
        let uncover = self.uncover_pane(card);
        Task::batch([focus, uncover])
    }

    /// Routes one panel row to the worktree's repository card.
    ///
    /// A browser already editing that file is focused as it is. Otherwise the
    /// row goes to [`Self::repository_panel_destination`], and a new browser
    /// opens directly after `opener` when no browser there can take it.
    /// Either way the navigation
    /// is parked in [`Self::pending_panel_open`] and performed when that card's
    /// file list lands, because the card resolves a path against the list it
    /// holds and the sidebar's rows come from a snapshot the list may predate.
    pub(super) fn route_panel_open(
        &mut self,
        key: &ActiveWorktreeKey,
        path: &RepoPath,
        opener: Option<CardId>,
    ) -> Task<Message> {
        if self.sidebar_state.active_worktree() != Some(key) && !self.source_control_is_active(key)
        {
            return Task::none();
        }
        self.route_panel_open_in(key, path, opener)
    }

    pub(super) fn route_panel_open_in(
        &mut self,
        key: &ActiveWorktreeKey,
        path: &RepoPath,
        opener: Option<CardId>,
    ) -> Task<Message> {
        let ignored = self.source_control_model(key).is_some_and(|source| {
            source
                .files
                .iter()
                .any(|row| row.path == *path && row.ignored)
        });
        // A browser that refuses navigation because of this very file's
        // unsaved edits already shows what was asked for. Focus it rather than
        // opening a second copy that would lack those edits.
        if let Some(card) = self.repository_editing(&key.canonical_path, path.as_path(), opener) {
            self.pending_panel_open = None;
            return self.reveal_repository_pane(card, opener);
        }
        let path = path.as_path().to_path_buf();
        crate::ui_trace::asked("file shown");
        match self.repository_panel_destination(&key.canonical_path, &path, opener) {
            Some(card) => {
                self.pending_panel_open = Some(PendingPanelOpen {
                    card,
                    path,
                    ignored,
                    found: None,
                });
                let was_attached =
                    matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)));
                let focus = self.reveal_repository_pane(card, opener);
                if was_attached {
                    Task::batch([
                        focus,
                        cosmic::task::message(Message::Repository(
                            RepositoryAction::RefreshFiles { card },
                        )),
                    ])
                } else {
                    focus
                }
            }
            None => {
                // `add_repository_card` runs the card's own initial load, so
                // the parked navigation is answered by that list rather than by
                // a second one requested here.
                let (card, task) = self.add_repository_card(
                    self.editor_project(key, opener),
                    key.canonical_path.clone(),
                    key.canonical_path.clone(),
                    opener,
                );
                self.pending_panel_open = Some(PendingPanelOpen {
                    card,
                    path,
                    ignored,
                    found: None,
                });
                task
            }
        }
    }

    pub(super) fn flush_pending_panel_open(&mut self, card: CardId) -> Task<Message> {
        if self.pending_panel_open.as_ref().map(|open| open.card) != Some(card) {
            return Task::none();
        }
        let open = self
            .pending_panel_open
            .take()
            .expect("the pending open was just matched");
        let action = if let Some((target, focus)) = open.found {
            RepositoryAction::OpenMatch {
                card,
                path: open.path,
                target,
                focus,
            }
        } else if open.ignored {
            let Ok(path) = RepoPath::parse(&open.path) else {
                return Task::none();
            };
            RepositoryAction::OpenFileFromBrowser { card, path }
        } else {
            RepositoryAction::OpenFile {
                card,
                path: open.path,
            }
        };
        cosmic::task::message(Message::Repository(action))
    }

    /// True when this result still describes the worktree the panel is bound
    /// to. A snapshot for a worktree the panel left is a read of a tree nobody
    /// is looking at.
    pub(super) fn source_control_is_bound(&self, key: &ActiveWorktreeKey) -> bool {
        self.sidebar_model
            .source_control
            .as_ref()
            .is_some_and(|source| source.key == *key)
    }

    /// Returns the source-control model for `worktree` from either the primary
    /// bound panel or what is loaded for the other inspectors and diffs in
    /// view.
    pub(super) fn source_control_for_worktree(
        &self,
        worktree: &Path,
    ) -> Option<&SourceControlModel> {
        if let Some(primary) = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key.canonical_path == worktree)
        {
            return Some(primary);
        }
        self.inspector_sources
            .entries
            .values()
            .map(|entry| &entry.model)
            .find(|source| source.key.canonical_path == worktree)
    }

    /// A new page or filter of `key`'s files opens at its start: the
    /// Projects panel's list scrolls back to its top, and an inspector's
    /// card, which scrolls its sections as one, brings the Files view's
    /// start into view when the reader was past it, keeping the sections
    /// above it where they were otherwise.
    pub(super) fn reset_files_scroll_for(
        scope: sidebar::PanelScope,
        key: &ActiveWorktreeKey,
    ) -> Task<Message> {
        Task::batch([
            iced::widget::scrollable::scroll_to(
                sidebar::files_scroll_id_for(scope, key),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(0.0),
                },
            )
            .map(cosmic::Action::App),
            crate::interaction::reveal_start(sidebar::files_block_id_for(scope, key)),
        ])
    }

    /// Reloads the bound or secondary worktree, keeping whatever mutation is
    /// in flight visible so a refresh cannot make a running command look
    /// finished.
    pub(super) fn reload_source_control(&mut self, key: &ActiveWorktreeKey) -> Task<Message> {
        if self.source_control_is_bound(key) {
            if let Some(source) = self.sidebar_model.source_control.as_mut() {
                source.set_reloading(true);
            }
            self.reset_device_source_poll();
            return self.source_control_snapshot_task(key.clone());
        }
        if self.inspector_sources.entries.contains_key(key) {
            return self.reload_secondary_source_control(key);
        }
        Task::none()
    }

    pub(super) fn source_control_snapshot_task(&mut self, key: ActiveWorktreeKey) -> Task<Message> {
        let remote = crate::device::is_remote();
        self.cancel_source_read();
        // This read begins after every change the watcher has reported.
        self.refresh_ui.source_reload.read_started();
        self.refresh_ui.source_missed = false;
        self.refresh_ui.device_source_watch.read_started();
        let request = self.refresh_ui.source_generation;
        let cancellation = CancellationToken::default();
        self.refresh_ui.source_cancel = Some(cancellation.clone());
        if self.folder_scope(&key) {
            let expanded = self
                .sidebar_state
                .expanded_directory_paths()
                .map(|path| path.as_path().to_path_buf())
                .collect::<Vec<_>>();
            let previous = self
                .sidebar_model
                .source_control
                .as_ref()
                .filter(|source| source.key == key)
                .and_then(|source| source.folder_listing().cloned());
            return source_control_ui::folder_task(
                key,
                request,
                self.sidebar_state.files_query().to_owned(),
                expanded,
                remote,
                previous,
                cancellation,
            );
        }
        let worktree = key.canonical_path.clone();
        let untracked_changes = self.sidebar_state.section_expanded(PanelSection::Untracked);
        let browse_files = self.worktree_shows_files(&key);
        let options = crate::repository::SnapshotOptions {
            untracked_changes,
            untracked_files: untracked_changes || browse_files,
        };
        let bound = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key == key);
        let previous_errors = bound
            .map(|source| source.ignored_directory_errors().clone())
            .unwrap_or_default();
        let tree = if browse_files {
            FileTree::Built
        } else {
            FileTree::Deferred
        };
        let (previous, previous_digest) = source_control_ui::kept_source(bound, tree);
        let expanded = self
            .sidebar_state
            .expanded_directory_paths()
            .cloned()
            .collect::<Vec<_>>();
        let key_for_read = key.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let (read, ignored) = cagents_source_control::answer_repository(
                    RepositoryRequest::Snapshot {
                        worktree: worktree.clone(),
                        options,
                        previous: previous_digest,
                        // A device sends its file list only for a Files
                        // panel that shows it; Changes polls stay small.
                        files: !remote || browse_files,
                        ignored: browse_files,
                    },
                    &cancellation,
                )?
                .into_browsing_snapshot()?;
                let (mut snapshot, digest) = match source_control_ui::snapshot_to_build(
                    read,
                    previous.as_deref(),
                    previous_digest,
                    tree,
                )? {
                    ControlFlow::Continue(build) => build,
                    ControlFlow::Break(kept) => return Ok(kept),
                };
                // The checkout's Git named its ignored entries; open
                // ignored folders are listed from wherever it is.
                if browse_files {
                    snapshot.files.ignored = ignored.ignored;
                    snapshot.files.ignored_directories = ignored.ignored_directories;
                }
                if browse_files && remote {
                    source_control_ui::expand_device_ignored_directories(
                        &worktree,
                        &mut snapshot.files,
                        &expanded,
                        &previous_errors,
                        &cancellation,
                    )?;
                } else if browse_files {
                    repository_widget::expand_ignored_directories(
                        &worktree,
                        &mut snapshot.files,
                        &expanded,
                        &previous_errors,
                        &cancellation,
                    )?;
                }
                Ok(source_control_ui::source_control_read(
                    key_for_read,
                    previous.as_deref(),
                    snapshot,
                    digest,
                    tree,
                ))
            })
            .await
            .map_err(|error| format!("source-control reader join failed: {error}"))
            .and_then(|result| result);
            Message::SourceControlLoaded {
                key,
                request,
                result,
            }
        })
    }

    pub(super) fn secondary_source_snapshot_task(
        &mut self,
        key: ActiveWorktreeKey,
    ) -> Task<Message> {
        let remote = crate::device::is_remote();
        let request = self.inspector_sources.next_generation();
        let cancellation = CancellationToken::default();
        if let Some(entry) = self.inspector_sources.entries.get_mut(&key) {
            if let Some(previous) = entry.cancel.take() {
                previous.cancel();
            }
            entry.generation = request;
            entry.cancel = Some(cancellation.clone());
            entry.dirty = false;
        }
        self.note_secondary_read_view(&key);
        if self.folder_scope(&key) {
            let expanded = self
                .sidebar_state
                .expanded_directory_paths()
                .map(|path| path.as_path().to_path_buf())
                .collect::<Vec<_>>();
            let previous = self
                .inspector_sources
                .entries
                .get(&key)
                .and_then(|entry| entry.model.folder_listing().cloned());
            return source_control_ui::folder_task(
                key,
                request,
                self.sidebar_state.files_query().to_owned(),
                expanded,
                remote,
                previous,
                cancellation,
            )
            .map(|action| match action {
                cosmic::Action::App(Message::DirectoryFilesLoaded {
                    key,
                    request,
                    result,
                }) => cosmic::Action::App(Message::SecondaryDirectoryFilesLoaded {
                    key,
                    request,
                    result,
                }),
                other => other,
            });
        }
        let worktree = key.canonical_path.clone();
        let untracked_changes = self.sidebar_state.section_expanded(PanelSection::Untracked);
        let browse_files = self.worktree_shows_files(&key);
        let options = crate::repository::SnapshotOptions {
            untracked_changes,
            untracked_files: untracked_changes || browse_files,
        };
        let bound = self
            .inspector_sources
            .entries
            .get(&key)
            .map(|entry| &entry.model);
        let previous_errors = bound
            .map(|source| source.ignored_directory_errors().clone())
            .unwrap_or_default();
        let tree = if browse_files {
            FileTree::Built
        } else {
            FileTree::Deferred
        };
        let (previous, previous_digest) = source_control_ui::kept_source(bound, tree);
        let expanded = self
            .sidebar_state
            .expanded_directory_paths()
            .cloned()
            .collect::<Vec<_>>();
        let key_for_read = key.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let (read, ignored) = cagents_source_control::answer_repository(
                    RepositoryRequest::Snapshot {
                        worktree: worktree.clone(),
                        options,
                        previous: previous_digest,
                        files: !remote || browse_files,
                        ignored: browse_files,
                    },
                    &cancellation,
                )?
                .into_browsing_snapshot()?;
                let (mut snapshot, digest) = match source_control_ui::snapshot_to_build(
                    read,
                    previous.as_deref(),
                    previous_digest,
                    tree,
                )? {
                    ControlFlow::Continue(build) => build,
                    ControlFlow::Break(kept) => return Ok(kept),
                };
                if browse_files {
                    snapshot.files.ignored = ignored.ignored;
                    snapshot.files.ignored_directories = ignored.ignored_directories;
                }
                if browse_files && remote {
                    source_control_ui::expand_device_ignored_directories(
                        &worktree,
                        &mut snapshot.files,
                        &expanded,
                        &previous_errors,
                        &cancellation,
                    )?;
                } else if browse_files {
                    repository_widget::expand_ignored_directories(
                        &worktree,
                        &mut snapshot.files,
                        &expanded,
                        &previous_errors,
                        &cancellation,
                    )?;
                }
                Ok(source_control_ui::source_control_read(
                    key_for_read,
                    previous.as_deref(),
                    snapshot,
                    digest,
                    tree,
                ))
            })
            .await
            .map_err(|error| format!("source-control reader join failed: {error}"))
            .and_then(|result| result);
            Message::SecondarySourceControlLoaded {
                key,
                request,
                result,
            }
        })
    }

    pub(super) fn source_control_history_task(
        generation: u64,
        key: ActiveWorktreeKey,
        head: Option<crate::repository::Oid>,
        page: u32,
    ) -> Task<Message> {
        let Some(head) = head else {
            return Task::none();
        };
        let request = HistoryRequest {
            worktree: key.canonical_path.clone(),
            revision: HistoryRevision::Object { oid: head.clone() },
            page,
            path: None,
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(
                    RepositoryRequest::History(request),
                    &CancellationToken::default(),
                )?
                .into_history()
            })
            .await
            .map_err(|error| format!("history reader join failed: {error}"))
            .and_then(|result| result);
            Message::SourceControlHistory {
                generation,
                key,
                page,
                head,
                result,
            }
        })
    }

    /// The commit the draft for `key` amends. An agent may have made another
    /// since, which the message wasn't written for.
    pub(super) fn commit_to_amend(
        &self,
        key: &ActiveWorktreeKey,
    ) -> Option<crate::repository::Oid> {
        self.sidebar_state
            .commit_to_amend(self.source_control_model(key)?)
    }

    /// The commit of what is staged in `key`'s checkout, held to what the
    /// panel shows of it.
    pub(super) fn commit_request(
        &self,
        key: &ActiveWorktreeKey,
        message: String,
        amend: bool,
    ) -> RepositoryRequest {
        RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: key.canonical_path.clone(),
                message,
            },
            amend,
            amends: self.commit_to_amend(key).filter(|_| amend),
            shown: self
                .source_control_model(key)
                .map(SourceControlModel::shown_checkout),
        }
    }

    /// The `--continue` of the step the panel shows `key`'s checkout at.
    pub(super) fn continue_request(
        &self,
        key: &ActiveWorktreeKey,
        kind: crate::repository::OperationKind,
        message: Option<String>,
    ) -> RepositoryRequest {
        RepositoryRequest::Continue {
            worktree: key.canonical_path.clone(),
            kind,
            message,
            shown: self
                .source_control_model(key)
                .and_then(SourceControlModel::shown_step),
        }
    }

    /// Reads the last commit's message for a draft that is to amend it and
    /// has none of its own.
    pub(super) fn load_amended_message(&mut self, key: &ActiveWorktreeKey) -> Task<Message> {
        let source = match self.sidebar_model.source_control.as_ref() {
            Some(source) if source.key == *key => source,
            _ => match self.inspector_sources.entries.get(key) {
                Some(entry) => &entry.model,
                None => return Task::none(),
            },
        };
        let Some(head) = self.sidebar_state.wants_amended_message(source) else {
            return Task::none();
        };
        let Ok(oid) = crate::repository::Oid::parse_object(&head) else {
            return Task::none();
        };
        let key = key.clone();
        let worktree = key.canonical_path.clone();
        cosmic::task::future(async move {
            let read = tokio::task::spawn_blocking(move || read_commit_message(worktree, oid))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            let message = read
                .map(|message| message.trim_end().to_owned())
                .inspect_err(|error| {
                    tracing::warn!(%error, "could not read the message of the commit to amend");
                })
                .ok();
            Message::Sidebar(SidebarAction::AmendedMessageRead { key, head, message })
        })
    }

    /// The worktree `card`'s own Stage and Unstage act on: the one its file is
    /// in, whichever worktree the panels show. A worktree no open project
    /// lists has none, which the status bar says.
    pub(super) fn staging_worktree(
        &mut self,
        card: CardId,
        refused: &str,
    ) -> Option<ActiveWorktreeKey> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let worktree = &runtime.descriptor.worktree;
        let key = self
            .source_control_for_worktree(worktree)
            .map(|source| source.key.clone())
            .or_else(|| self.worktree_at(worktree));
        if key.is_none() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!("{refused}: its worktree isn’t in an open project."),
            ));
        }
        key
    }

    /// Whether `key`'s changes can be staged from what is open: a panel on
    /// the worktree, or a pane showing one of its files.
    pub(super) fn stages_from_open(&self, key: &ActiveWorktreeKey) -> bool {
        self.source_control_is_active(key)
            || self.cards.values().any(|runtime| {
                matches!(runtime, CardRuntime::Repository(runtime)
                    if runtime.descriptor.worktree == key.canonical_path
                        || self
                            .worktree_at(&runtime.descriptor.worktree)
                            .as_ref()
                            == Some(key))
            })
    }

    /// Starts one mutation against the bound worktree, or, to stage or
    /// unstage, against that of an open file.
    ///
    /// Refused outright when the panel has moved on or a command is already
    /// running: two `git add` runs against one index corrupt each other's
    /// `index.lock`, and the panel's own controls stand down while one is in
    /// flight, so this is the guard for a press that raced the frame.
    pub(super) fn begin_mutation(
        &mut self,
        key: &ActiveWorktreeKey,
        kind: MutationKind,
        commit_revision: Option<u64>,
    ) -> Option<uuid::Uuid> {
        let reachable = match kind {
            MutationKind::Stage | MutationKind::Unstage | MutationKind::ResolveConflict => {
                self.stages_from_open(key)
            }
            _ => self.source_control_is_active(key),
        };
        if !reachable
            || self.folder_scope(key)
            || self
                .source_control_mutations
                .contains_key(&key.canonical_path)
        {
            return None;
        }
        if self
            .source_control_model(key)
            .is_some_and(SourceControlModel::busy)
        {
            return None;
        }
        let id = uuid::Uuid::new_v4();
        let during = self
            .source_control_model(key)
            .and_then(|source| source.operation.as_ref())
            .map(|operation| operation.kind);
        self.source_control_mutations.insert(
            key.canonical_path.clone(),
            SourceControlMutation {
                id,
                kind,
                during,
                commit_revision,
                cancellation: CancellationToken::default(),
                wait: sidebar::MutationWait::Brief,
                queue: IndexQueue::default(),
            },
        );
        if let Some(source) = self.source_control_model_mut(key) {
            source.set_error(None);
        }
        if matches!(kind, MutationKind::Stage | MutationKind::Unstage) {
            self.resolve_notice(NoticeKey::GitIndex(key.clone()));
        }
        self.show_mutation(&key.canonical_path);
        // Their comparisons are stale until the completion refreshes them.
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Repository(runtime) = runtime
                && runtime.descriptor.worktree == key.canonical_path
            {
                runtime.index_mutation_started();
            }
        }
        Some(id)
    }

    /// A stage, which Git refuses for a conflicted path still holding
    /// conflict markers. That refusal becomes a question rather than a
    /// failure report; see [`Message::StageNeedsConfirmation`].
    pub(super) fn stage_task(
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        selection: Vec<PathSelection>,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let request = StageRequest {
                worktree: key.canonical_path.clone(),
                selection,
            };
            let joined = tokio::task::spawn_blocking(move || {
                let selection = request.selection.clone();
                let outcome = cagents_source_control::answer_repository(
                    RepositoryRequest::Stage(request),
                    &CancellationToken::default(),
                )
                .and_then(RepositoryReply::into_mutation);
                (selection, outcome)
            })
            .await;
            let report = match joined {
                Ok((
                    selection,
                    Ok(MutationOutcome::NotApplied {
                        failure: crate::repository::MutationFailure::ConflictMarkers { paths },
                    }),
                )) => {
                    return Message::StageNeedsConfirmation {
                        key,
                        operation,
                        selection,
                        paths,
                    };
                }
                Ok((_, outcome)) => mutation_report(MutationOperation::Stage, outcome),
                Err(error) => Some(MutationReport::worker_failed(
                    MutationOperation::Stage,
                    error,
                )),
            };
            Message::SourceControlMutated {
                key,
                operation,
                report,
                committed: false,
            }
        })
    }

    /// Shows the mutation running in `worktree`, or that none is, in every
    /// panel on it.
    pub(super) fn show_mutation(&mut self, worktree: &Path) {
        let running = self.source_control_mutations.get(worktree);
        for source in self
            .sidebar_model
            .source_control
            .iter_mut()
            .chain(
                self.inspector_sources
                    .entries
                    .values_mut()
                    .map(|entry| &mut entry.model),
            )
            .filter(|source| source.key.canonical_path == worktree)
        {
            show_mutation_in(running, source);
        }
    }

    fn set_mutation_wait(&mut self, key: &ActiveWorktreeKey, wait: sidebar::MutationWait) {
        if let Some(mutation) = self.source_control_mutations.get_mut(&key.canonical_path) {
            mutation.wait = wait;
        }
        self.show_mutation(&key.canonical_path);
    }

    /// Spells out a mutation that has run for [`MUTATION_BRIEF`], and offers
    /// to stop it where that is possible.
    pub(super) fn source_control_mutation_slow(
        &mut self,
        key: &ActiveWorktreeKey,
        operation: uuid::Uuid,
    ) {
        if self
            .source_control_mutations
            .get(&key.canonical_path)
            .is_some_and(|mutation| {
                mutation.id == operation && mutation.wait == sidebar::MutationWait::Brief
            })
        {
            self.set_mutation_wait(
                key,
                sidebar::MutationWait::Long {
                    // The daemon of another device runs Git to its end.
                    cancellable: !crate::device::is_remote(),
                },
            );
        }
    }

    /// Asks the running mutation to stop. It still settles through
    /// [`Message::SourceControlMutated`], once Git and its hooks have.
    pub(super) fn cancel_mutation(&mut self, key: &ActiveWorktreeKey) {
        if let Some(mutation) = self.source_control_mutations.get(&key.canonical_path)
            && mutation.wait == (sidebar::MutationWait::Long { cancellable: true })
        {
            mutation.cancellation.cancel();
            self.set_mutation_wait(key, sidebar::MutationWait::Cancelling);
        }
    }

    /// Leaves Git running as the window closes, but not for ever: the process
    /// waits for it, and nobody is left to cancel a hook that never ends.
    pub(super) fn abandon_mutations(&mut self) {
        let running: Vec<_> = self
            .source_control_mutations
            .drain()
            .map(|(_, mutation)| mutation.cancellation)
            .collect();
        if running.is_empty() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("git-exit-limit".into())
            .spawn(move || {
                std::thread::sleep(MUTATION_EXIT_LIMIT);
                for cancellation in running {
                    cancellation.cancel();
                }
            });
    }

    /// Runs a confirmed discard, and reports what it kept for undo.
    pub(super) fn discard_task(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        request: crate::repository::DiscardRequest,
    ) -> Task<Message> {
        let cancellation = self.mutation_cancellation(&key, operation);
        cosmic::task::future(async move {
            let (outcome, undo) = discard_undoably(request, |request| {
                ask_repository(request, cancellation.clone())
            })
            .await;
            Message::SourceControlDiscarded {
                key,
                operation,
                report: mutation_report(MutationOperation::Discard, outcome),
                undo: undo.map_err(Box::new),
            }
        })
    }

    /// Keeps one side of a conflict, and reports what it saved for undo.
    pub(super) fn resolve_conflict_task(
        &mut self,
        key: ActiveWorktreeKey,
        request: crate::repository::ResolveConflictRequest,
    ) -> Task<Message> {
        let Some(operation) = self.begin_mutation(&key, MutationKind::ResolveConflict, None) else {
            return Task::none();
        };
        let cancellation = self.mutation_cancellation(&key, operation);
        cosmic::task::future(async move {
            let selected = HashSet::from([request.path.clone()]);
            let (outcome, undo) = take_undoably(
                RepositoryRequest::ResolveConflict(request),
                selected,
                |request| ask_repository(request, cancellation.clone()),
            )
            .await;
            Message::SourceControlDiscarded {
                key,
                operation,
                report: mutation_report(MutationOperation::ResolveConflict, outcome),
                undo: undo.map_err(Box::new),
            }
        })
    }

    /// Runs one change of the stash, and lists it again once Git is done,
    /// whatever came of it.
    pub(super) fn stash_task(
        &mut self,
        key: ActiveWorktreeKey,
        kind: MutationKind,
        action: MutationOperation,
        request: RepositoryRequest,
    ) -> Task<Message> {
        let Some(operation) = self.begin_mutation(&key, kind, None) else {
            return Task::none();
        };
        let list = read_stashes(key.clone());
        self.mutation_task(key, operation, action, request, move |reply| {
            (
                mutation_report(action, reply.and_then(RepositoryReply::into_mutation)),
                false,
            )
        })
        .chain(list)
    }

    /// Lists the stash of a worktree whose changes were just read. An agent
    /// that stashes changes the worktree too, so nothing asks in between.
    pub(super) fn load_stashes(&self, key: &ActiveWorktreeKey) -> Task<Message> {
        if !self.source_control_is_active(key) || self.folder_scope(key) {
            return Task::none();
        }
        read_stashes(key.clone())
    }

    /// Looks for what the lost discards of `key` saved, now that a read of the
    /// worktree has come through to say it can be asked.
    pub(super) fn find_lost_discards(&mut self, key: &ActiveWorktreeKey) -> Task<Message> {
        let Some(lost) = self.lost_discards.remove(key) else {
            return Task::none();
        };
        let key = key.clone();
        cosmic::task::future(async move {
            let result = ask_repository(
                saved_discards(&key.canonical_path),
                CancellationToken::default(),
            )
            .await
            .and_then(RepositoryReply::into_saved_discards);
            Message::LostDiscardsRead { key, lost, result }
        })
    }

    /// Looks once for what discards from before this window kept in `key`,
    /// so that they can still be undone.
    pub(super) fn find_kept_discards(&mut self, key: &ActiveWorktreeKey) -> Task<Message> {
        if self.folder_scope(key) || !self.kept_discards_asked.insert(key.clone()) {
            return Task::none();
        }
        let key = key.clone();
        cosmic::task::future(async move {
            let request = RepositoryRequest::KeptDiscards {
                worktree: key.canonical_path.clone(),
            };
            let result = ask_repository(request, CancellationToken::default())
                .await
                .and_then(RepositoryReply::into_kept_discards);
            Message::KeptDiscardsRead { key, result }
        })
    }

    pub(super) fn undo_discard_task(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        recovery: String,
    ) -> Task<Message> {
        let cancellation = self.mutation_cancellation(&key, operation);
        cosmic::task::future(async move {
            let request = RepositoryRequest::RestoreDiscarded {
                worktree: key.canonical_path.clone(),
                recovery: recovery.clone(),
            };
            let outcome = ask_repository(request, cancellation)
                .await
                .and_then(RepositoryReply::into_discarded)
                .map(Box::new);
            Message::SourceControlDiscardUndone {
                key,
                operation,
                recovery,
                outcome,
            }
        })
    }

    /// Runs a confirmed abort, saving a `refs/cagents/snapshots/` snapshot
    /// first so unrelated uncommitted edits can be restored from the notice
    /// afterwards.
    pub(super) fn abort_operation_task(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        kind: crate::repository::OperationKind,
    ) -> Task<Message> {
        let cancellation = self.mutation_cancellation(&key, operation);
        let worktree = key.canonical_path.clone();
        cosmic::task::future(async move {
            let request = RepositoryRequest::AbortWithSnapshot { worktree, kind };
            let reply = ask_repository(request, cancellation)
                .await
                .and_then(RepositoryReply::into_aborted);
            let (outcome, snapshot, restorable_files, conflicted) = match reply {
                Ok(aborted) => (
                    Ok(aborted.outcome),
                    aborted.snapshot,
                    aborted.restorable_files,
                    aborted.conflicted,
                ),
                Err(error) if crate::repository::predates_request(&error) => {
                    (Err(UPDATE_TO_ABORT.to_owned()), None, 0, Vec::new())
                }
                Err(error) => (Err(error), None, 0, Vec::new()),
            };
            Message::SourceControlAborted {
                key,
                operation,
                kind,
                report: mutation_report(MutationOperation::Abort(Some(kind)), outcome),
                snapshot,
                restorable_files,
                conflicted,
            }
        })
    }

    /// Names the snapshot saved before aborting `kind` in place of the plain
    /// abort confirmation, and offers to restore what it can from it. Files
    /// that were in conflict stay in the snapshot, so the details say how
    /// to read them. With neither, all is the operation's own as far as can be
    /// told, so only the details name the snapshot. An abort that isn't known
    /// to have `finished` may have discarded changes too.
    pub(super) fn offer_abort_restore(
        &mut self,
        key: ActiveWorktreeKey,
        kind: crate::repository::OperationKind,
        finished: bool,
        snapshot: crate::worktree_content::Snapshot,
        restorable_files: u32,
        conflicted: &[crate::repository::RepoPath],
    ) {
        let files = |count: usize| match count {
            1 => "1 file".to_owned(),
            _ => format!("{count} files"),
        };
        let saved = match (restorable_files, conflicted.len()) {
            (0, 0) if finished => {
                let notice =
                    TransientNotice::success(Raised::Asked, format!("Aborted the {}", kind.noun()));
                self.status = Some(notice.with_details(format!(
                    "The files as they were before are saved in {}.",
                    snapshot.refname
                )));
                return;
            }
            (0, 0) => "The files as they were before are saved.".to_owned(),
            (0, 1) => "Your version of 1 conflicted file is saved.".to_owned(),
            (0, count) => format!("Your versions of {count} conflicted files are saved."),
            (count, _) => format!("Your changes in {} are saved.", files(count as usize)),
        };
        let noun = kind.noun();
        let mut details = format!("Saved in {}.", snapshot.refname);
        if let Some(first) = conflicted.first() {
            const NAMED: usize = 5;
            let mut names: Vec<String> = conflicted
                .iter()
                .take(NAMED)
                .map(|path| path.display().into_owned())
                .collect();
            if conflicted.len() > NAMED {
                names.push(format!("{} more", conflicted.len() - NAMED));
            }
            details.push_str(&format!(
                " In conflict before, so only kept there: {}. To read one: git show '{}:{}'",
                names.join(", "),
                snapshot.refname,
                first.display(),
            ));
        }
        let notice = if finished {
            TransientNotice::success(Raised::Asked, format!("Aborted the {noun}. {saved}"))
        } else {
            TransientNotice::warning(
                Raised::Asked,
                format!("Aborting the {noun} may not have finished. {saved}"),
            )
        }
        .with_details(details)
        .until_dismissed();
        self.status = Some(if restorable_files == 0 {
            notice
        } else {
            let offer = uuid::Uuid::new_v4();
            self.abort_restores.insert(
                offer,
                AbortRestoreOffer {
                    key,
                    kind,
                    snapshot,
                },
            );
            notice.with_key(NoticeKey::AbortRestore(offer))
        });
    }

    pub(super) fn abort_restore_action(
        &self,
        offer: uuid::Uuid,
        id: String,
    ) -> Option<notice_row::NoticeAction> {
        let data = self.abort_restores.get(&offer)?;
        Some(notice_row::NoticeAction::new(
            "Restore",
            format!(
                "Restore changes saved before aborting the {}",
                data.kind.noun()
            ),
            id,
            Message::RestoreAbortSnapshot(offer),
        ))
    }

    /// Starts restoring the uncommitted changes saved in `offer`'s pre-abort
    /// snapshot, holding the worktree's mutation slot until restore finishes
    /// so concurrent Git commands cannot race on the index or working files.
    pub(super) fn restore_abort_snapshot(&mut self, offer: uuid::Uuid) -> Task<Message> {
        let Some(data) = self.abort_restores.get(&offer) else {
            return Task::none();
        };
        if self
            .source_control_mutations
            .contains_key(&data.key.canonical_path)
            || self
                .source_control_model(&data.key)
                .is_some_and(SourceControlModel::busy)
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "A Git command is already running in this worktree. Try again once it finishes.",
            ));
            return Task::none();
        }
        let Some(data) = self.abort_restores.remove(&offer) else {
            return Task::none();
        };
        let operation = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::default();
        self.source_control_mutations.insert(
            data.key.canonical_path.clone(),
            SourceControlMutation {
                id: operation,
                kind: MutationKind::RestoreDiscarded,
                during: None,
                commit_revision: None,
                cancellation: cancellation.clone(),
                wait: sidebar::MutationWait::Brief,
                queue: IndexQueue::default(),
            },
        );
        self.show_mutation(&data.key.canonical_path);
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Repository(runtime) = runtime
                && runtime.descriptor.worktree == data.key.canonical_path
            {
                runtime.index_mutation_started();
            }
        }
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::AbortRestore(offer),
            "Restoring saved changes…",
        ));
        let keyboard = if crate::interaction::pointer_pressed_last()
            || self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices)
        {
            Task::none()
        } else {
            self.keyboard_after_answer()
        };
        let worktree = data.key.canonical_path.clone();
        let snapshot = data.snapshot.refname.clone();
        let restore = cosmic::task::future(async move {
            let result = ask_repository(
                RepositoryRequest::RestoreAbortSnapshot { worktree, snapshot },
                cancellation,
            )
            .await
            .and_then(RepositoryReply::into_mutation);
            Message::AbortSnapshotRestored {
                offer,
                operation,
                data: Box::new(data),
                result,
            }
        });
        Task::batch([keyboard, restore])
    }

    /// Settles a pre-abort snapshot restore, releasing the worktree's mutation
    /// slot, refreshing the worktree, and keeping the offer available if
    /// anything could not be restored.
    pub(super) fn abort_snapshot_restored(
        &mut self,
        offer: uuid::Uuid,
        operation: uuid::Uuid,
        data: AbortRestoreOffer,
        result: Result<crate::repository::MutationOutcome, String>,
    ) -> Task<Message> {
        if self
            .source_control_mutations
            .get(&data.key.canonical_path)
            .is_some_and(|mutation| mutation.id == operation)
        {
            self.source_control_mutations
                .remove(&data.key.canonical_path);
            self.show_mutation(&data.key.canonical_path);
            for runtime in self.cards.values_mut() {
                if let CardRuntime::Repository(runtime) = runtime
                    && runtime.descriptor.worktree == data.key.canonical_path
                {
                    runtime.index_mutation_finished();
                }
            }
        }
        // However it ended, files may have been written.
        match result {
            Ok(crate::repository::MutationOutcome::Applied { .. }) => {
                self.status = Some(
                    TransientNotice::success(Raised::Asked, "Restored the saved changes.")
                        .with_key(NoticeKey::AbortRestore(offer)),
                );
            }
            Ok(crate::repository::MutationOutcome::PartiallyApplied { failures, .. }) => {
                let detail = failures
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                let details = if detail.contains(&data.snapshot.refname) {
                    detail
                } else {
                    format!("{detail}\nSaved in {}.", data.snapshot.refname)
                };
                let notice =
                    TransientNotice::warning(Raised::Asked, "Restored some of the saved changes.")
                        .with_details(details)
                        .with_key(NoticeKey::AbortRestore(offer));
                self.abort_restores.insert(offer, data.clone());
                self.status = Some(notice);
            }
            Ok(
                crate::repository::MutationOutcome::NotApplied { failure }
                | crate::repository::MutationOutcome::OutcomeUnknown { failure },
            ) => {
                let detail = failure.to_string();
                let details = if detail.contains(&data.snapshot.refname) {
                    detail
                } else {
                    format!("{detail}\nSaved in {}.", data.snapshot.refname)
                };
                let notice = TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't restore the saved changes.",
                    details,
                )
                .with_key(NoticeKey::AbortRestore(offer));
                self.abort_restores.insert(offer, data.clone());
                self.status = Some(notice);
            }
            Err(error) => {
                let notice = TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't restore the saved changes.",
                    format!("{error}\nSaved in {}.", data.snapshot.refname),
                )
                .with_key(NoticeKey::AbortRestore(offer));
                self.abort_restores.insert(offer, data.clone());
                self.status = Some(notice);
            }
        }
        let mut refreshes = Vec::new();
        for (&card, runtime) in &mut self.cards {
            if let CardRuntime::Repository(runtime) = runtime
                && runtime.descriptor.worktree == data.key.canonical_path
            {
                refreshes.push(repository_task(runtime.refresh_after_mutation(card)));
            }
        }
        let bound = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key.canonical_path == data.key.canonical_path)
            .map(|source| source.key.clone());
        let secondary: Vec<ActiveWorktreeKey> = self
            .inspector_sources
            .entries
            .values()
            .filter(|entry| entry.model.key.canonical_path == data.key.canonical_path)
            .map(|entry| entry.model.key.clone())
            .collect();
        let reloaded_in_panel = bound.is_some() || !secondary.is_empty();
        if let Some(bound) = bound {
            refreshes.push(self.reload_source_control(&bound));
        }
        for secondary_key in secondary {
            refreshes.push(self.reload_secondary_source_control(&secondary_key));
        }
        refreshes.push(self.refresh_git_after_mutation(
            &data.key,
            MutationKind::RestoreDiscarded,
            reloaded_in_panel,
        ));
        Task::batch(refreshes)
    }

    /// What stops the mutation `operation` runs, as [`Self::cancel_mutation`]
    /// and a closing window do.
    fn mutation_cancellation(
        &self,
        key: &ActiveWorktreeKey,
        operation: uuid::Uuid,
    ) -> CancellationToken {
        self.source_control_mutations
            .get(&key.canonical_path)
            .filter(|mutation| mutation.id == operation)
            .map(|mutation| mutation.cancellation.clone())
            .unwrap_or_default()
    }

    /// The task one finished mutation turns into: run `request` where the
    /// worktree is, report what Git did, then re-read the worktree, because
    /// the index is the only authority on what the mutation left behind.
    /// `report` builds the structured outcome and says whether a commit was made.
    pub(super) fn mutation_task(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        action: MutationOperation,
        request: RepositoryRequest,
        report: impl FnOnce(Result<RepositoryReply, String>) -> (Option<MutationReport>, bool)
        + Send
        + 'static,
    ) -> Task<Message> {
        self.mutation_work(key, operation, action, move |cancellation| {
            report(cagents_source_control::answer_repository(
                request,
                cancellation,
            ))
        })
    }

    /// As [`Self::mutation_task`], for one that takes several requests: `work`
    /// asks them off the UI thread and reports on them all.
    pub(super) fn mutation_work(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        action: MutationOperation,
        work: impl FnOnce(&CancellationToken) -> (Option<MutationReport>, bool) + Send + 'static,
    ) -> Task<Message> {
        let mutation = self
            .source_control_mutations
            .get(&key.canonical_path)
            .filter(|mutation| mutation.id == operation);
        let cancellation = self.mutation_cancellation(&key, operation);
        let slow = if mutation.is_some_and(|mutation| mutation.kind.runs_long()) {
            let key = key.clone();
            cosmic::task::future(async move {
                tokio::time::sleep(MUTATION_BRIEF).await;
                Message::SourceControlMutationSlow { key, operation }
            })
        } else {
            Task::none()
        };
        let run = cosmic::task::future(async move {
            let joined = tokio::task::spawn_blocking(move || {
                let (outcome, committed) = work(&cancellation);
                let outcome = if cancellation.is_cancelled() {
                    outcome.map(MutationReport::cancelled)
                } else {
                    outcome
                };
                (outcome, committed)
            })
            .await;
            let (report, committed) = match joined {
                Ok(outcome) => outcome,
                Err(error) => (Some(MutationReport::worker_failed(action, error)), false),
            };
            Message::SourceControlMutated {
                key,
                operation,
                report,
                committed,
            }
        });
        Task::batch([run, slow])
    }
}

async fn ask_repository(
    request: RepositoryRequest,
    cancellation: CancellationToken,
) -> Result<RepositoryReply, String> {
    tokio::task::spawn_blocking(move || {
        cagents_source_control::answer_repository(request, &cancellation)
    })
    .await
    .unwrap_or_else(|error| Err(format!("Git worker failed: {error}")))
}

/// Keeps the next window from offering a dismissed discard again. This one
/// has already stopped, so a failure is nothing to interrupt anyone with.
pub(super) fn dismiss_kept_discard(worktree: PathBuf, recovery: String) -> Task<Message> {
    iced::Task::future(async move {
        let request = RepositoryRequest::DismissDiscard { worktree, recovery };
        if let Err(error) = ask_repository(request, CancellationToken::default()).await {
            tracing::debug!(%error, "could not record that a discard was dismissed");
        }
    })
    .discard()
}

fn read_stashes(key: ActiveWorktreeKey) -> Task<Message> {
    cosmic::task::future(async move {
        let stashes = ask_repository(
            RepositoryRequest::Stashes {
                worktree: key.canonical_path.clone(),
            },
            CancellationToken::default(),
        )
        .await
        .and_then(RepositoryReply::into_stashes)
        .inspect_err(|error| tracing::debug!(%error, "could not list the stash"))
        .ok();
        Message::Sidebar(SidebarAction::StashesRead { key, stashes })
    })
}

/// Reads where the configuration has `branch` pushed, for the form that
/// publishes it.
pub(super) fn read_push_remote(
    key: ActiveWorktreeKey,
    branch: ValidatedBranchName,
) -> Task<Message> {
    cosmic::task::future(async move {
        let remote = ask_repository(
            RepositoryRequest::PushRemote {
                worktree: key.canonical_path.clone(),
                branch: branch.clone(),
            },
            CancellationToken::default(),
        )
        .await
        .and_then(RepositoryReply::into_push_remote)
        .inspect_err(|error| tracing::debug!(%error, "could not read where a branch is pushed"))
        .ok()
        .flatten();
        Message::Sidebar(SidebarAction::PushRemoteRead {
            key,
            branch,
            remote,
        })
    })
}

fn saved_discards(worktree: &Path) -> RepositoryRequest {
    RepositoryRequest::SavedDiscards {
        worktree: worktree.to_path_buf(),
    }
}

/// Discards what `request` names by asking `ask`, and says what can be put
/// back.
async fn discard_undoably<Answer>(
    request: crate::repository::DiscardRequest,
    ask: impl Fn(RepositoryRequest) -> Answer,
) -> (
    Result<crate::repository::MutationOutcome, String>,
    Result<Option<SavedDiscard>, LostDiscard>,
)
where
    Answer: Future<Output = Result<RepositoryReply, String>>,
{
    let selected = request
        .tracked
        .iter()
        .flat_map(|entry| entry.old_path.iter().chain([&entry.path]))
        .chain(&request.untracked)
        .cloned()
        .collect();
    take_undoably(RepositoryRequest::DiscardUndoably(request), selected, ask).await
}

/// Runs `request`, which replaces or takes away the `selected` files and saves
/// them. The answer may be lost after the files are gone, so what is saved is
/// read first: only what was not there before is this request's.
async fn take_undoably<Answer>(
    request: RepositoryRequest,
    selected: HashSet<RepoPath>,
    ask: impl Fn(RepositoryRequest) -> Answer,
) -> (
    Result<crate::repository::MutationOutcome, String>,
    Result<Option<SavedDiscard>, LostDiscard>,
)
where
    Answer: Future<Output = Result<RepositoryReply, String>>,
{
    let before = match ask(saved_discards(request.worktree()))
        .await
        .and_then(RepositoryReply::into_saved_discards)
    {
        Ok(saved) => Some(saved),
        // The dialog promised an undo it cannot give.
        Err(error) if crate::repository::predates_request(&error) => {
            return (Err(UPDATE_TO_DISCARD.to_owned()), Ok(None));
        }
        // Then nothing saved later can be told from what already was.
        Err(_) => None,
    };
    match ask(request).await.and_then(RepositoryReply::into_discarded) {
        Ok(discarded) => {
            let undo = discarded.saved();
            (Ok(discarded.outcome), Ok(undo))
        }
        Err(error) => {
            let lost = before.map(|before| LostDiscard {
                before: before.into_iter().map(|saved| saved.recovery).collect(),
                selected,
                problem: None,
            });
            (Err(error), lost.map_or(Ok(None), Err))
        }
    }
}

/// A discard whose answer never came: it may have run, and what it saved can
/// be found once the worktree answers again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostDiscard {
    /// The discards already saved when it was asked for.
    before: HashSet<String>,
    selected: HashSet<RepoPath>,
    /// What the panel said when the answer was lost, which finding the
    /// discard contradicts.
    pub(super) problem: Option<sidebar::MutationProblem>,
}

impl LostDiscard {
    /// Which of `saved`, latest first, it is: the first made since it was
    /// asked for, as the same files can have been discarded again after it.
    /// One from before it can appear in the list when a newer one leaves it,
    /// but only after those known then.
    pub(super) fn find(&self, saved: &[SavedDiscard]) -> Option<SavedDiscard> {
        let known = |saved: &SavedDiscard| self.before.contains(&saved.recovery);
        let newer = saved.iter().rposition(known).unwrap_or(saved.len());
        saved[..newer]
            .iter()
            .rfind(|saved| {
                !known(saved) && saved.paths.iter().all(|path| self.selected.contains(path))
            })
            .cloned()
    }
}

/// What didn't happen, for [`Cagents::staging_worktree`].
pub(super) fn stage_refused(stage: bool) -> &'static str {
    if stage {
        "The change wasn’t staged"
    } else {
        "The change wasn’t unstaged"
    }
}

const UPDATE_TO_DISCARD: &str =
    "Update cagents on the device to discard changes from here. Nothing was changed.";

const UPDATE_TO_ABORT: &str =
    "Update cagents on the device to abort from here. Nothing was changed.";

/// A pre-abort snapshot offered for restoration from its post-abort notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbortRestoreOffer {
    pub(super) key: ActiveWorktreeKey,
    pub(super) kind: crate::repository::OperationKind,
    pub(super) snapshot: crate::worktree_content::Snapshot,
}

/// Puts the whole message of the commit at `oid` on the clipboard, unless
/// something else is copied while Git reads it.
pub(super) fn copy_commit_message(
    key: &ActiveWorktreeKey,
    oid: crate::repository::Oid,
) -> Task<Message> {
    let intent = Intent::begin();
    let worktree = key.canonical_path.clone();
    let read = async move {
        tokio::task::spawn_blocking(move || read_commit_message(worktree, oid))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result)
    };
    iced::Task::future(read).then(move |read| match read {
        Ok(message) => intent.clone().write_literal(message.trim_end().to_owned()),
        Err(error) => cosmic::task::message(Message::CommitMessageNotCopied(error)),
    })
}

/// The message of the commit at `oid`, as far as a device that predates being
/// asked for it can tell: its history joins the lines of a wrapped subject.
fn read_commit_message(worktree: PathBuf, oid: crate::repository::Oid) -> Result<String, String> {
    let ask =
        |request| cagents_source_control::answer_repository(request, &CancellationToken::default());
    match ask(RepositoryRequest::CommitMessage {
        worktree: worktree.clone(),
        oid: oid.clone(),
    }) {
        Err(error) if crate::repository::predates_request(&error) => {}
        reply => return reply?.into_commit_message(),
    }
    let commits = ask(RepositoryRequest::History(HistoryRequest {
        worktree,
        revision: HistoryRevision::Object { oid },
        page: 0,
        path: None,
    }))?
    .into_history()?;
    let commit = commits.into_iter().next().ok_or("the commit is gone")?;
    Ok(format!("{}\n\n{}", commit.subject, commit.body))
}

/// Shows `running` in one panel's `source`.
pub(super) fn show_mutation_in(
    running: Option<&SourceControlMutation>,
    source: &mut SourceControlModel,
) {
    source.set_mutation(running.map(|running| running.kind));
    if let Some(running) = running {
        source.set_mutation_wait(running.wait);
        source.set_index_clicks(Some(Arc::clone(&running.queue.clicks)));
    }
}

#[cfg(test)]
mod tests;
