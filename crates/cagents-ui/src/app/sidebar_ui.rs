//! Dispatch for the sidebar's actions: navigation, project, channel and
//! worktree rows, and the confirmations they open.
use super::*;
use crate::{
    interaction::{Ends, ListStep},
    model::ChannelId,
};
use cagents_source_control::{CommitAll, commit_all};
use sidebar::{
    SelectionIntent, SelectionRow,
    navigation::{Activation, Current},
};
use std::ops::ControlFlow;

enum OpenRow {
    Checkout {
        row: SelectionRow,
        project: ProjectId,
        directory: PathBuf,
        birth: Option<i64>,
    },
    Channel {
        id: ChannelId,
        linked: Option<LinkedCheckout>,
    },
    Card(CardId),
}

struct LinkedCheckout {
    project: ProjectId,
    repository: PathBuf,
    checkout: PathBuf,
    was_listed: bool,
    birth: Option<i64>,
}

impl OpenRow {
    fn current(current: Current<'_>) -> Self {
        match current {
            Current::Project(project) | Current::Worktree(project, _) => Self::Checkout {
                row: current.row(),
                project: project.id,
                directory: Cagents::sidebar_checkout_directory(current).expect("a checkout row"),
                birth: match current {
                    Current::Worktree(_, worktree) => worktree.checkout_birth_time(),
                    _ => None,
                },
            },
            Current::Channel(project, channel) => Self::Channel {
                id: channel.id,
                linked: channel.navigation_binding().and_then(|binding| {
                    Some(LinkedCheckout {
                        project: project.id,
                        repository: project.repository.clone(),
                        checkout: binding.checkout.clone()?,
                        was_listed: binding.checkout_listed,
                        birth: binding.checkout_birth,
                    })
                }),
            },
            Current::Card(_, card) => Self::Card(card.id),
        }
    }
}

impl Cagents {
    /// Whether the sidebar lists checkouts, which their experiment decides.
    pub(super) fn sidebar_checkouts_enabled(&self) -> bool {
        self.settings
            .experiment(crate::settings::Experiment::SidebarCheckouts)
    }

    /// Gives the sidebar how the settings show checkouts, and whether it
    /// may show them at all.
    pub(super) fn sync_sidebar_checkouts(&mut self) {
        self.sidebar_state
            .set_sidebar_worktrees(self.settings.sidebar_worktrees);
        self.sidebar_state
            .set_worktree_overrides(self.settings.sidebar_worktree_overrides.clone());
        self.sidebar_state
            .withhold_checkouts(!self.sidebar_checkouts_enabled());
    }

    fn first_sidebar_result(&self) -> Option<SelectionRow> {
        let rows = self.visible_sidebar_rows();
        rows.iter()
            .find(|row| !matches!(row, SelectionRow::Project(_)))
            .or_else(|| rows.first())
            .copied()
    }

    fn activate_focused_sidebar_row(&mut self, row: SelectionRow) -> Task<Message> {
        if let SelectionRow::Bot(id) = row {
            return self.dispatch(Message::Sidebar(SidebarAction::OpenBot(id)));
        }
        let activation = match Current::find(&self.sidebar_model, row) {
            Some(Current::Project(project)) => Activation::project_heading(project),
            Some(current) => Some(Activation::open(current)),
            None => None,
        };
        activation.map_or_else(Task::none, |activation| {
            self.dispatch(Message::Sidebar(SidebarAction::ActivateRow(activation)))
        })
    }

    /// A projection can lag behind a registry update while the input is
    /// queued. Check the resulting live channel before opening its panes.
    pub(super) fn current_sidebar_activation(
        &self,
        activation: &Activation,
    ) -> Option<Current<'_>> {
        let current = activation.resolve(&self.sidebar_model)?;
        if let Current::Channel(project, channel) = &current
            && let Some(binding) = channel.navigation_binding()
            && (binding.incarnation.registry != self.workspace_model.identity
                || !self.durable.channels.iter().any(|live| {
                    live.id == binding.incarnation.channel
                        && live.ordinal == binding.incarnation.creation_ordinal
                        && live.project_id == project.id
                        && live.checkout == binding.checkout
                }))
        {
            return None;
        }
        Some(current)
    }

    pub(super) fn sidebar_checkout_directory(current: Current<'_>) -> Option<PathBuf> {
        match current {
            Current::Project(project) => Some(worktree_ui::project_main_checkout(project)),
            Current::Worktree(_, worktree) => Some(worktree.path.clone()),
            _ => None,
        }
    }

    fn activate_sidebar_row(&mut self, activation: Activation) -> Option<(bool, Task<Message>)> {
        let current = self.current_sidebar_activation(&activation)?;
        let Some(action) = activation.heading_action(&current) else {
            return Some(self.open_sidebar_row(OpenRow::current(current)));
        };
        let heading = current.project().map(|project| project.id);
        let task = self.dispatch(Message::Sidebar(action));
        if let Some(project) = heading {
            self.select_sidebar_rows(SelectionRow::Project(project), SelectionIntent::Navigate);
        }
        Some((true, task))
    }

    fn open_sidebar_row(&mut self, target: OpenRow) -> (bool, Task<Message>) {
        // In the workspace, a channel or checkout puts its focused pane in
        // the marked slot.
        let name = match &target {
            OpenRow::Channel { id, .. } => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == *id)
                .map(|channel| channel.title.clone()),
            // A checkout by the name its row shows: the project's, or the
            // worktree's branch.
            OpenRow::Checkout { row, .. } => match Current::find(&self.sidebar_model, *row) {
                Some(Current::Project(project)) => Some(project.name.clone()),
                Some(Current::Worktree(_, worktree)) => Some(worktree.label().to_owned()),
                _ => None,
            },
            _ => None,
        };
        if matches!(target, OpenRow::Checkout { .. } | OpenRow::Channel { .. }) {
            self.slots_ui.arrived_empty = false;
            self.arrive_in_slots(slots::Arrival::ScopeFocus);
        }
        let (accepted, task) = self.open_sidebar_row_target(target);
        if accepted {
            self.report_empty_arrival(name);
        }
        self.slots_ui.arrived_empty = false;
        // An arrival no scope took, as when the row was refused, does not
        // wait for a later one, nor does a placement no slot took.
        self.slots_ui.arrival = None;
        self.slots_ui.placement = slots::Placement::default();
        (accepted, task)
    }

    /// Opens `row` in the workspace at `placement`: a new slot, or a
    /// numbered one. Outside the workspace there are no slots to choose, so
    /// nothing opens; the gestures that ask for one are offered only there.
    pub(super) fn open_row_in_slot(
        &mut self,
        row: SelectionRow,
        placement: slots::Placement,
    ) -> (bool, Task<Message>) {
        if !self.slots_ui.installed {
            return (false, Task::none());
        }
        // A checkout's row names a place rather than a pane; Put in slot N
        // and the new-slot gestures are for channels and panes. A pane opens
        // as its row in the Attention list does.
        let target = match row {
            SelectionRow::Card(card) => OpenRow::Card(card),
            SelectionRow::Channel(_) => match Current::find(&self.sidebar_model, row) {
                Some(current) => OpenRow::current(current),
                None => return (false, Task::none()),
            },
            SelectionRow::Project(_) | SelectionRow::Worktree(..) | SelectionRow::Bot(_) => {
                return (false, Task::none());
            }
        };
        if self.refuse_slot_past_most(row, placement) {
            return (false, Task::none());
        }
        self.slots_ui.placement = placement;
        self.open_sidebar_row(target)
    }

    fn open_sidebar_row_target(&mut self, target: OpenRow) -> (bool, Task<Message>) {
        let without_a_tab = self.put_away.cards().count();
        let (row, accepted, mut task) = match target {
            OpenRow::Checkout {
                row,
                project,
                directory,
                birth,
            } => {
                if self.refuse_in_deleting_worktree(&directory) {
                    return (false, Task::none());
                }
                let (accepted, task) = self.open_sidebar_checkout(project, directory, birth);
                if accepted {
                    if let SelectionRow::Worktree(project, worktree) = row
                        && let Some(project) = self.sidebar_model.project(project)
                    {
                        self.sidebar_state.reveal_worktree(project, worktree, true);
                    }
                    self.sidebar_state.select_checkout_row(row);
                }
                (row, accepted, task)
            }
            OpenRow::Channel { id, linked } => {
                if self.channel_ui.is_deleting(id)
                    || linked
                        .is_some_and(|linked| !self.sidebar_channel_checkout_matches(id, &linked))
                {
                    return (false, Task::none());
                }
                let task = self.handle_channel_ui(channel_ui::Action::Open(id));
                (
                    SelectionRow::Channel(id),
                    self.durable.active_channel == Some(id),
                    task,
                )
            }
            OpenRow::Card(card) => {
                let aliases = self
                    .sidebar_state
                    .attention_cards_shown_on(card)
                    .into_iter()
                    .filter(|alias| *alias != card)
                    .collect::<Vec<_>>();
                let focus = self.focus_attention_card(card);
                let accepted = self.workspace.focused() == Some(card);
                let read = if accepted && !aliases.is_empty() {
                    self.mark_cards_read(aliases)
                } else {
                    Task::none()
                };
                (
                    SelectionRow::Card(card),
                    accepted,
                    Task::batch([focus, read]),
                )
            }
        };
        if accepted {
            self.select_sidebar_rows(row, SelectionIntent::Navigate);
            // One chat at a time comes back, which opening may have done.
            if !matches!(row, SelectionRow::Card(_))
                && self.put_away.cards().count() == without_a_tab
                && let Some(card) = self.put_away_behind_row()
            {
                task = Task::batch([task, self.focus_attention_card(card)]);
            }
        }
        (accepted, task)
    }

    fn sidebar_channel_checkout_matches(
        &mut self,
        id: ChannelId,
        expected: &LinkedCheckout,
    ) -> bool {
        use crate::workspace_model::{canonical_checkout, canonical_repository};

        let listed = |app: &Cagents| {
            app.sidebar_model
                .project(expected.project)
                .is_some_and(|project| {
                    worktree_ui::listed_worktree(
                        project,
                        &app.known_worktree_roots,
                        &expected.checkout,
                    )
                    .is_some()
                })
        };
        if !listed(self) {
            self.resolve_channel_checkout_aliases(expected.project);
            if !listed(self) {
                return !expected.was_listed;
            }
        }
        if crate::device::is_remote() {
            return true;
        }
        let Some(directory) = self.channel_directory(id) else {
            return false;
        };
        if expected
            .birth
            .is_some_and(|birth| !Self::matches_checkout_birth(&directory, birth))
        {
            return false;
        }
        canonical_repository(&expected.repository)
            .and_then(|repository| canonical_checkout(&repository, &directory))
            .is_ok_and(|checkout| checkout.as_ref() == Some(&expected.checkout))
    }

    pub(super) fn update_sidebar(&mut self, action: SidebarAction) -> Handled {
        // A control in the pane can still be activated while a dialog
        // is up: the modal captures the pointer, and the focus
        // operation the dialog issues on open cannot reach a pane
        // widget to unfocus it, so a focused control keeps its focus
        // and answers to Enter, and an assistive technology's own
        // activation is not captured at all. Acting on one would
        // replace the dialog the user is filling in with a fresh one,
        // discarding what they had typed. Nothing is recorded either:
        // the selection an open would set is a claim that a card
        // exists, and refusing the open would make it a false one.
        //
        // The one exception is the discard confirmation's own answer.
        // That dialog is itself a modal, and its Cancel and Discard are
        // `SidebarAction`s that arrive right here, so refusing
        // everything while it is up would strand it with no way out - a
        // worse fault than the one this guard exists for.
        // A dialog that opens during a drag of the edge still lets it end,
        // which saves the width.
        if self.modal_is_open()
            && !action.answers_confirmation()
            && !action.is_report()
            && !matches!(action, SidebarAction::ResizeFinished)
        {
            return ControlFlow::Break(Task::none());
        }
        // Nothing reaches the primary, or this computer's disk, for another
        // device's project.
        if self.refuse_sidebar_elsewhere(&action) {
            return ControlFlow::Break(Task::none());
        }
        if matches!(
            &action,
            SidebarAction::OpenChange { key, .. }
                | SidebarAction::OpenBranchFile { key, .. }
                | SidebarAction::OpenCommit { key, .. }
                | SidebarAction::OpenCommitFile { key, .. }
                | SidebarAction::ToggleStash { key, .. }
                | SidebarAction::OpenStashFile { key, .. }
                | SidebarAction::CloseCommit { key, .. }
                | SidebarAction::ShowMoreCommitFiles { key, .. }
                | SidebarAction::SetChangesTab { key, .. }
                | SidebarAction::ToggleSection { key, .. }
                | SidebarAction::SetChangeListMode { key, .. }
                | SidebarAction::ToggleChangeDirectory { key, .. }
                | SidebarAction::CommitMessageChanged { key, .. }
                | SidebarAction::AmendChanged { key, .. }
                | SidebarAction::ChangeGroup { key, .. }
                | SidebarAction::SelectChanges { key, .. }
                | SidebarAction::ClearPickedChanges { key }
                | SidebarAction::ChangePicked { key, .. }
                if self.source_control_is_active(key)
        ) {
            self.device_source_activity(false);
        }
        if let SidebarAction::ListHover(over) = action {
            let compact = self.projects_sidebar_mode() == SidebarMode::Compact;
            self.sidebar_state
                .hover_list(&self.sidebar_model, compact, over);
            return ControlFlow::Break(Task::none());
        }
        // Folding takes the rows, and any keyboard focus on one, out
        // of the tree; ask the tree drawn now before it does.
        if action == SidebarAction::ToggleInProgress {
            if !self.sidebar_state.toggle_in_progress() {
                return ControlFlow::Break(self.save_window_view_soon());
            }
            return ControlFlow::Break(
                sidebar::in_progress_holds_focus(
                    &self.sidebar_model,
                    &self.sidebar_state,
                    self.projects_sidebar_mode() == SidebarMode::Compact,
                )
                .map(|refocus| cosmic::Action::App(Message::FoldInProgress { refocus })),
            );
        }
        if matches!(&action, SidebarAction::FilesPage { key, .. }
            | SidebarAction::FilesQueryChanged { key, .. }
            | SidebarAction::ToggleFilesFilter { key }
            | SidebarAction::CommitMessageChanged { key, .. }
            | SidebarAction::CommitSubjectEditorCursor { key, .. }
            | SidebarAction::CommitEditorCursor { key, .. }
            | SidebarAction::CommitSubjectEditorAction { key, .. }
            | SidebarAction::CommitEditorAction { key, .. }
            | SidebarAction::AmendChanged { key, .. } if !self.source_control_is_active(key))
        {
            return ControlFlow::Break(Task::none());
        }
        if let SidebarAction::SelectChanges {
            key,
            area,
            path,
            gesture,
            open,
        } = &action
        {
            if let Some(picked) = self.source_control_model(key).and_then(|source| {
                self.sidebar_state
                    .select_changes(source, *area, path, *gesture, open.as_ref())
            }) {
                self.sidebar_state.pick_changes(picked);
            }
            let within = self
                .inspector_action_card
                .map(super::pane_inspector::card_sections_id);
            return ControlFlow::Break(
                sidebar::focus_picked_row(within, key, *area, path, *gesture)
                    .map(cosmic::Action::App),
            );
        }
        let action = if let SidebarAction::ChangeGroup { key, .. }
        | SidebarAction::ChangePicked { key, .. } = &action
        {
            let Some(source) = self.source_control_model(key) else {
                return ControlFlow::Break(Task::none());
            };
            let Some(resolved) =
                sidebar::resolve_group_command(&self.sidebar_state, source, &action)
            else {
                return ControlFlow::Break(Task::none());
            };
            resolved
        } else {
            action
        };
        // Even a refused checkout can have refreshed path ownership. Once
        // the route is checked, let the ordinary update project its effects.
        let action = match action {
            SidebarAction::ActivateRow(activation) => {
                return match self.activate_sidebar_row(activation) {
                    Some((_, task)) => ControlFlow::Continue(task),
                    None => ControlFlow::Break(Task::none()),
                };
            }
            SidebarAction::ActivatePaletteWorkspace(activation) => {
                let row = activation.row();
                let (accepted, task) = self
                    .activate_sidebar_row(activation)
                    .unwrap_or_else(|| (false, Task::none()));
                return ControlFlow::Continue(
                    self.finish_palette_workspace_activation(row, accepted, task),
                );
            }
            action
            @ (SidebarAction::OpenRepository { .. } | SidebarAction::OpenWorktree { .. }) => {
                let Some(current) = Current::for_action(&self.sidebar_model, &action) else {
                    return ControlFlow::Break(Task::none());
                };
                return ControlFlow::Continue(self.open_sidebar_row(OpenRow::current(current)).1);
            }
            SidebarAction::OpenChannel { channel_id } => {
                return ControlFlow::Continue(
                    self.open_sidebar_row(OpenRow::Channel {
                        id: channel_id,
                        linked: None,
                    })
                    .1,
                );
            }
            SidebarAction::NewChannelChat(id) => {
                let (opened, scope) =
                    self.open_sidebar_row_target(OpenRow::Channel { id, linked: None });
                if !opened {
                    return ControlFlow::Continue(scope);
                }
                let chat = match self.channel_directory(id) {
                    Some(directory) => self.new_native_thread_at(directory),
                    None => self.new_native_thread(),
                };
                return ControlFlow::Continue(Task::batch([scope, chat]));
            }
            SidebarAction::NewChannelTerminal(id) => {
                let (opened, scope) =
                    self.open_sidebar_row_target(OpenRow::Channel { id, linked: None });
                if !opened {
                    return ControlFlow::Continue(scope);
                }
                let directory = self
                    .channel_directory(id)
                    .or_else(|| self.terminal_directory())
                    .unwrap_or_else(|| STARTING_DIRECTORY.clone());
                let terminal = self.add_terminal(directory);
                return ControlFlow::Continue(Task::batch([scope, terminal]));
            }
            SidebarAction::OpenCard { card } => {
                return ControlFlow::Continue(self.open_sidebar_row(OpenRow::Card(card)).1);
            }
            SidebarAction::OpenInNewSlot(row) => {
                return ControlFlow::Continue(self.open_row_in_slot(row, slots::Placement::New).1);
            }
            SidebarAction::OpenPaletteResultInNewSlot(SelectionRow::Card(card))
                if self.slots_ui.installed =>
            {
                if self.refuse_palette_pane(card)
                    || self.refuse_slot_past_most(SelectionRow::Card(card), slots::Placement::New)
                {
                    return ControlFlow::Continue(self.finish_palette_new_slot(
                        SelectionRow::Card(card),
                        false,
                        Task::none(),
                    ));
                }
                return ControlFlow::Continue(
                    self.open_palette_pane_in_slot(card, slots::Placement::New),
                );
            }
            SidebarAction::OpenPaletteResultInNewSlot(row) => {
                let (accepted, task) = self.open_row_in_slot(row, slots::Placement::New);
                return ControlFlow::Continue(self.finish_palette_new_slot(row, accepted, task));
            }
            action => action,
        };
        // Only the confirmation the mounted dialog describes may run; a
        // stale or forged one does nothing.
        if !self.sidebar_state.accepts_confirmation(&action) {
            return ControlFlow::Break(Task::none());
        }
        self.sidebar_state.apply(&action);
        let task = match action {
            SidebarAction::ToggleProjects => self.update_chrome(chrome_ui::Action::ToggleProjects),
            // A step of a drag, whose end saves it.
            SidebarAction::SetProjectsCollapsed(collapsed) => {
                self.set_projects_collapsed(collapsed);
                Task::none()
            }
            SidebarAction::RenameChannel(id) => self.update_chrome(chrome_ui::Action::RenameChannel(id)),
            SidebarAction::ReopenTabs(id) => self.reopen_tabs(id),
            SidebarAction::MarkChannelRead(id) => {
                let cards = self.durable.channels.iter().find(|channel| channel.id == id)
                    .map(|channel| channel.cards.clone()).unwrap_or_default();
                self.mark_cards_read(cards)
            }
            SidebarAction::MarkWorktreeRead(project, worktree) => {
                let cards = self.sidebar_state.unread_cards_on_worktree(project, worktree);
                self.mark_cards_read(cards)
            }
            SidebarAction::MarkAllRead => {
                let cards = self.sidebar_state.unread_updates().keys().copied().collect();
                self.mark_cards_read(cards)
            }
            SidebarAction::MarkDone(row) => {
                self.mark_row_done(row)
            }
            SidebarAction::ScrollProjects(y) => iced::widget::operation::scroll_by(
                widget::Id::new("sidebar.projects.scroll"),
                iced::widget::operation::AbsoluteOffset { x: 0.0, y },
            ).map(cosmic::Action::App),
            SidebarAction::OpenFirstSearchResult => self
                .first_sidebar_result()
                .map_or_else(Task::none, |row| self.activate_focused_sidebar_row(row)),
            SidebarAction::FocusFirstSearchResult => self.first_sidebar_result().map_or_else(
                Task::none,
                |row| sidebar::focus_and_reveal(sidebar::selection_row_focus_id(row)).map(cosmic::Action::App),
            ),
            SidebarAction::FocusProjectGrip(project) => {
                sidebar::focus_and_reveal(sidebar::project_grip_id(project)).map(cosmic::Action::App)
            }
            SidebarAction::NavigateRow { row, key } => {
                use keyboard::key::Named;
                if matches!(key, Named::Enter | Named::ArrowLeft | Named::ArrowRight)
                    && !self.visible_sidebar_rows().contains(&row)
                {
                    return ControlFlow::Break(Task::none());
                }
                if key == Named::Enter {
                    return ControlFlow::Break(self.activate_focused_sidebar_row(row));
                }
                if matches!(key, Named::ArrowLeft | Named::ArrowRight) {
                    if let SelectionRow::Project(project) = row {
                        let expanded = self.sidebar_state.project_expanded(project);
                        // A search shows its matches whether folded or not.
                        if expanded == (key == Named::ArrowLeft)
                            && !self.sidebar_state.has_search_query()
                        {
                            return ControlFlow::Break(self.dispatch(Message::Sidebar(SidebarAction::ToggleProject(project))));
                        }
                    } else if key == Named::ArrowLeft
                        && let Some(heading) = self.sidebar_row_heading(row)
                    {
                        // As in any tree, from where another Left folds it.
                        return ControlFlow::Break(
                            sidebar::focus_and_reveal(heading).map(cosmic::Action::App),
                        );
                    }
                    return ControlFlow::Break(Task::none());
                }
                // Its rows differ in height, so a page is measured as drawn.
                if let Some(step @ (ListStep::PageUp | ListStep::PageDown)) = ListStep::named(key) {
                    return ControlFlow::Break(
                        step.among_drawn(
                            self.visible_sidebar_rows()
                                .into_iter()
                                .map(sidebar::selection_row_focus_id)
                                .collect(),
                            sidebar::selection_row_focus_id(row),
                            Ends::Stop,
                            sidebar::focus_and_reveal,
                        )
                        .map(cosmic::Action::App),
                    );
                }
                self.sidebar_keyboard_neighbor(row, key).map_or_else(Task::none, |row| sidebar::focus_and_reveal(sidebar::selection_row_focus_id(row)).map(cosmic::Action::App))
            }
            SidebarAction::SelectRows { row, intent } => {
                self.select_sidebar_rows(row, intent);
                if matches!(intent, sidebar::SelectionIntent::Toggle | sidebar::SelectionIntent::Range { .. }) {
                    sidebar::focus_and_reveal(sidebar::selection_row_focus_id(row)).map(cosmic::Action::App)
                } else { Task::none() }
            }
            SidebarAction::DeleteRow(row) => self.delete_sidebar_row(row),
            SidebarAction::DeleteSelectedRows => self.begin_sidebar_group_delete(),
            SidebarAction::ClearRowSelection => {
                self.sidebar_state.clear_row_selection();
                Task::none()
            }
            SidebarAction::DragWindow => Task::done(cosmic::Action::Cosmic(cosmic::app::Action::Drag)),
            SidebarAction::MaximizeWindow => self.native_window_action(cosmic::app::Action::Maximize),
            SidebarAction::WindowMenu => Task::done(cosmic::Action::Cosmic(cosmic::app::Action::ShowWindowMenu)),
            SidebarAction::ReorderMember { project, source, before } => self.reorder_sidebar_member(project, source, before),
            SidebarAction::ReorderProject { project, before } => self.reorder_sidebar_project(project, before),
            SidebarAction::ReviewRequest { id, revision } => {
                self.update_automation_approval(automation_approval::Action::Open { id, revision })
            }
            SidebarAction::CancelWorktreeOperation(id) => self.cancel_worktree_operation(id),
            SidebarAction::DismissWorktreeOperation(id) => self.dismiss_worktree_operation(id),
            SidebarAction::EditWorktreeOperation(id) => self.reopen_worktree_operation(id, false),
            SidebarAction::RetryWorktreeOperation(id) => self.reopen_worktree_operation(id, true),
            SidebarAction::RetryWorktreeDeletion { project_id, worktree_id } => {
                let (deletion, next) = self.retry_deletion_from_its_row(project_id, worktree_id);
                Task::batch([deletion, next])
            }
            SidebarAction::RetryChannelDeletion { channel_id } => {
                self.handle_channel_ui(channel_ui::Action::RetryFailed(channel_id))
            }
            // The dismiss control leaves with the failure; its row keeps the
            // focus it had.
            SidebarAction::DismissWorktreeDeletion { project_id, worktree_id } => Task::batch([
                self.handle_project_action(project_ui::Action::DismissFailedDelete(worktree_id)),
                sidebar::focus_and_reveal(sidebar::selection_row_focus_id(
                    sidebar::SelectionRow::Worktree(project_id, worktree_id),
                ))
                .map(cosmic::Action::App),
            ]),
            SidebarAction::DismissChannelDeletion { channel_id } => Task::batch([
                self.handle_channel_ui(channel_ui::Action::DismissFailed(channel_id)),
                sidebar::focus_and_reveal(sidebar::selection_row_focus_id(
                    sidebar::SelectionRow::Channel(channel_id),
                ))
                .map(cosmic::Action::App),
            ]),
            SidebarAction::OpenRepositoryPicker => {
                cosmic::task::message(Message::OpenRepository)
            }
            SidebarAction::ProjectCommand { project_id, worktree_id, command } => {
                self.handle_project_action(project_ui::Action::Command { project_id, worktree_id, command })
            }
            SidebarAction::ActivateRow(_)
            | SidebarAction::ActivatePaletteWorkspace(_)
            | SidebarAction::OpenRepository { .. }
            | SidebarAction::OpenWorktree { .. }
            | SidebarAction::OpenChannel { .. }
            | SidebarAction::NewChannelChat(_)
            | SidebarAction::NewChannelTerminal(_)
            | SidebarAction::OpenCard { .. }
            | SidebarAction::OpenInNewSlot(_)
            | SidebarAction::OpenPaletteResultInNewSlot(_) => unreachable!("row activations are handled above"),
            SidebarAction::BrowsePullRequests { project_id } => self.browse_pull_requests(project_id),
            SidebarAction::OpenPullRequest {
                project_id,
                number,
                url,
            } => {
                if self.reviews_pull_request(project_id, number) {
                    self.review_pull_request(project_id, number, false)
                } else {
                    self.open_clicked_link(url)
                }
            }
            SidebarAction::NewWorktree {
                project_id,
                repository,
            } => {
                if self.sidebar_model.project(project_id).is_some_and(|project| project.kind == ProjectKind::Folder) {
                    return ControlFlow::Break(Task::none());
                }
                self.open_worktree_dialog(
                    project_id,
                    repository,
                    WorktreeDraft::default(),
                    None,
                )
            }
            SidebarAction::Refresh => {
                let mut targets = repository_refresh_targets(&self.sidebar_model.projects);
                if targets.is_empty() {
                    return ControlFlow::Break(cosmic::task::message(Message::OpenRepository));
                }
                // Another device's projects aren't on this computer's disk,
                // and its window refreshes them.
                targets.retain(|(_, project)| !self.project_elsewhere(*project));
                if targets.is_empty() {
                    return ControlFlow::Break(Task::none());
                }
                self.sidebar_model.data_state = SidebarDataState::Loading;
                Task::batch(targets.into_iter().map(|(repository, id)| {
                    self.repository_load_task(repository, Some(id), false)
                }))
            }
            SidebarAction::RefreshProject {
                project_id,
                repository,
            } => {
                // The row says it is trying again until the read answers,
                // and a device read that fails again then says why.
                if let Some(project) = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|project| project.id == project_id)
                {
                    project.reloading = true;
                }
                self.repository_load_task(repository, Some(project_id), false)
            }
            SidebarAction::RetryUnavailableProject(repository) => {
                self.retry_shared_checkout(&repository)
            }
            SidebarAction::RemoveUnavailableProject(repository) => {
                self.remove_unavailable_project(&repository)
            }
            SidebarAction::CloseProjectPanes { project_id } => {
                self.close_project_panes(project_id)
            }
            SidebarAction::ToggleProjectErrorDetails(_)
            | SidebarAction::ToggleUnavailableErrorDetails(_) => Task::none(),
            SidebarAction::CreatePullRequest {
                project_id,
                worktree,
            } => {
                let Some(repository) = self.repository_load.github_availability.get(&project_id).and_then(GitHubAvailability::repository_key).cloned()
                else {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        self.github_missing(project_id),
                    ));
                    return ControlFlow::Break(Task::none());
                };
                let head = pull_request_head(
                    &self.sidebar_model.projects,
                    project_id,
                    worktree.as_deref(),
                );
                let source = match worktree.as_deref() {
                    Some(path) => self
                        .source_control_for_worktree(path)
                        .filter(|source| source.key.project_id == project_id),
                    None => self
                        .sidebar_model
                        .source_control
                        .as_ref()
                        .filter(|source| source.key.project_id == project_id),
                };
                let base = source
                    .map(|source| {
                        proven_pull_request_base(
                            &source.branch_changes,
                            &source.remotes,
                        )
                    })
                    .unwrap_or_default();
                self.open_pull_request_dialog(PullRequestDialog {
                    project_id,
                    repository,
                    worktree,
                    branch: head.clone(),
                    base,
                    head,
                    title: String::new(),
                    body: String::new().into(),
                    draft: false,
                    retry_confirmation: None,
                    candidate: None,
                    edited: false,
                    reading: None,
                })
            }
            SidebarAction::NewChannel { project_id } => {
                self.handle_channel_ui(channel_ui::Action::Create(project_id))
            }
            SidebarAction::DeleteChannel { channel_id } => {
                self.handle_channel_ui(channel_ui::Action::Delete(channel_id))
            }
            SidebarAction::FilesPage { key, .. } => {
                Self::reset_files_scroll_for(self.inspector_panel_scope(), &key)
            }
            SidebarAction::FilesQueryChanged { key, .. } => {
                let scope = self.inspector_panel_scope();
                let reload = if !self.folder_scope(&key) {
                    Task::none()
                } else if crate::device::is_remote() {
                    self.settle_device_folder_search(&key);
                    Task::none()
                } else {
                    self.reload_source_control(&key)
                };
                Task::batch([Self::reset_files_scroll_for(scope, &key), reload])
            }
            SidebarAction::ToggleFilesFilter { key } => {
                let scope = self.inspector_panel_scope();
                let followup = if self.sidebar_state.files_filter_open() {
                    widget::text_input::focus(sidebar::files_filter_focus_id_for(scope, &key))
                        .map(cosmic::Action::App)
                } else if self.folder_scope(&key) {
                    // Closing the filter clears its query. Folder rows
                    // must be read again with that cleared query.
                    self.reload_source_control(&key)
                } else {
                    Task::none()
                };
                Task::batch([Self::reset_files_scroll_for(scope, &key), followup])
            }
            SidebarAction::OpenSettings => self.open_utility_card(CardKind::Settings),
            SidebarAction::OpenProjectPage(project) => self.open_project_page(project),
            SidebarAction::EnterBotMode => {
                let refresh = if !self.automation_ui.list_loaded() {
                    self.update_automation_ui(crate::automation_ui::Action::ReadList)
                } else {
                    Task::none()
                };
                let focus = if !self.modal_is_open()
                    && matches!(self.projects_sidebar_mode(), sidebar::SidebarMode::Expanded)
                {
                    iced::widget::operation::focus(sidebar::bots_back_focus_id())
                        .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                Task::batch([refresh, focus])
            }
            SidebarAction::ExitBotMode => {
                if !self.modal_is_open() {
                    let target = match self.projects_sidebar_mode() {
                        sidebar::SidebarMode::Expanded => sidebar::bots_heading_focus_id(),
                        sidebar::SidebarMode::Compact => sidebar::bots_more_focus_id(),
                    };
                    iced::widget::operation::focus(target).map(cosmic::Action::App)
                } else {
                    Task::none()
                }
            }
            SidebarAction::ToggleBotsSection => Task::none(),
            SidebarAction::BotSearchChanged(_) => self.load_searched_bots(),
            SidebarAction::OpenBot(id) => self.open_bot(id),
            SidebarAction::TogglePinBot { id, pinned } => {
                self.handle_bot_inspector(bot_inspector::Action::TogglePin { id, pinned })
            }
            SidebarAction::NewBot { project } => self.open_new_bot(project),
            SidebarAction::AddBuiltinBot(key) => self.add_builtin_bot(key),
            SidebarAction::Bots(action) => self.act_on_bots(action),
            SidebarAction::NextDecision => self.open_next_decision(),
            SidebarAction::NextFailed => self.open_next_failed(),
            // The handle clamps to its own rendered bounds, and the
            // settings file accepts a narrower range, so the width is
            // clamped again before it can reach a rejected save.
            SidebarAction::Resize { width } => {
                self.settings.sidebar_width =
                    width.clamp(sidebar::EXPANDED_WIDTH_MIN, sidebar::EXPANDED_WIDTH_MAX);
                Task::none()
            }
            SidebarAction::ResizeFinished => self.save_settings_task(false),
            SidebarAction::OpenBranchFile { key, path, old_path, base_ref, head, merge_base } => {
                let opener = self.panel_opener();
                let opened = path.clone();
                let open = self.open_branch_file(key, path, old_path, base_ref, head, merge_base);
                self.note_review_opener(opener, &opened);
                open
            }
            // Disclosing `Untracked` is what decides whether the
            // snapshot walks for untracked paths at all, and the
            // disclosure state is shared across every open inspector,
            // so every active Git worktree whose loaded state no longer
            // matches is reissued.
            SidebarAction::ToggleSection { section: PanelSection::Untracked, .. } => {
                self.reload_for_untracked_toggle()
            }
            // `Stashes` disclosure is likewise shared across open
            // inspectors.
            SidebarAction::ToggleSection { section: PanelSection::Stashes, .. } => {
                self.load_stashes_for_section_toggle()
            }
            SidebarAction::OpenCommit { key, oid } => self.open_history_commit(key, oid),
            SidebarAction::CommitCommand { key, oid, command } => match command {
                sidebar::CommitCommand::CopyId => {
                    chat_ui::invalidate_copy_intent();
                    iced::clipboard::write(oid.to_string()).map(cosmic::Action::App)
                }
                sidebar::CommitCommand::CopyMessage => {
                    source_control_binding::copy_commit_message(&key, oid)
                },
                sidebar::CommitCommand::NewWorktree => {
                    let Some(repository) = self
                        .sidebar_model
                        .project(key.project_id)
                        .filter(|project| project.kind == ProjectKind::Git)
                        .map(|project| project.repository.clone())
                    else {
                        return ControlFlow::Break(Task::none());
                    };
                    self.open_worktree_dialog(
                        key.project_id,
                        repository,
                        WorktreeDraft {
                            base: oid.to_string(),
                            ..WorktreeDraft::default()
                        },
                        None,
                    )
                }
            },
            SidebarAction::CloseCommit { key } => {
                if self.source_control_is_active(&key) {
                    self.history_ui.cancel_commit(&key);
                    let reading = self.reads_open_commit(&key);
                    if let Some(source) = self.source_control_model_mut(&key) {
                        source.close_commit(reading);
                    }
                }
                Task::none()
            }
            SidebarAction::ShowMoreCommitFiles { key, oid } => {
                if self.source_control_is_active(&key)
                    && let Some(changes) = self
                        .source_control_model_mut(&key)
                        .and_then(|source| source.commit_changes.as_mut())
                    && changes.commit.oid == oid
                {
                    changes.visible_files = changes.visible_files.saturating_add(200);
                }
                Task::none()
            }
            SidebarAction::OpenCommitFile { key, oid, path } => {
                let opener = self.panel_opener();
                let opened = path.clone();
                let open = self.open_commit_file(key, oid, path);
                self.note_review_opener(opener, &opened);
                open
            }
            SidebarAction::ToggleDirectory { key, path } if self.source_control_model(&key).is_some_and(|source| source.files.iter().any(|row| row.path == path && row.ignored)) => {
                if let Some(source) = self.source_control_model_mut(&key) {
                    source.retry_ignored_directory(&path);
                }
                self.reload_source_control(&key)
            }
            SidebarAction::ToggleDirectory { key, .. } if self.folder_scope(&key) => {
                self.reload_source_control(&key)
            }
            SidebarAction::ToggleSection { .. }
            | SidebarAction::SetChangesTab { .. }
            | SidebarAction::ToggleSourceControlPanel { .. }
            | SidebarAction::SetChangeListMode { .. }
            | SidebarAction::ChangeGroup { .. }
            | SidebarAction::SelectChanges { .. }
            | SidebarAction::ClearPickedChanges { .. }
            | SidebarAction::ChangePicked { .. }
            | SidebarAction::SetWorktreePanel { .. }
            | SidebarAction::ToggleDirectory { .. }
            | SidebarAction::ToggleChangeDirectory { .. }
            | SidebarAction::CommitSubjectEditorCursor { .. }
            | SidebarAction::CommitEditorCursor { .. }
            | SidebarAction::AmendedMessageRead { .. }
            | SidebarAction::StashesRead { .. }
            | SidebarAction::PublishRemoteChanged { .. }
            | SidebarAction::PublishBranchChanged { .. }
            // `apply` already cleared the pending discard, and the
            // dialog it was driving is gone with it.
            | SidebarAction::CancelDiscard
            | SidebarAction::CancelGitConfirmation => Task::none(),
            SidebarAction::DismissDiscardUndo { key, recovery } => {
                source_control_binding::dismiss_kept_discard(key.canonical_path, recovery)
            }
            SidebarAction::RequestStageConflictMarkers { .. }
            | SidebarAction::RequestAbortOperation { .. }
            | SidebarAction::RequestDropStash { .. } => {
                let handed_on = crate::interaction::keyboard_handed_on();
                self.sidebar_state
                    .pending_git_confirmation()
                    .map_or_else(Task::none, |pending| {
                        // From the Delete of a stash that went, the keyboard
                        // goes on to the next one's.
                        let focus = match pending {
                            sidebar::GitConfirmation::DropStash { .. } if handed_on => {
                                sidebar::git_confirmation_cancel_id()
                            }
                            _ => pending.initial_focus(),
                        };
                        iced::widget::operation::focus(focus).map(cosmic::Action::App)
                    })
            }
            SidebarAction::RequestDiscard { .. } => {
                if self.sidebar_state.pending_discard().is_some() {
                    dialog_ui::Question::DiscardChanges.focus(
                        sidebar::discard_cancel_id(),
                        sidebar::discard_confirm_id(),
                    )
                } else {
                    Task::none()
                }
            }
            SidebarAction::RefreshWorktree { key } => {
                if let Some(source) = self.source_control_model_mut(&key) {
                    source.retry_ignored_directories();
                }
                // Another worktree's stash changes nothing here to be noticed by.
                let stashes = self.load_stashes(&key);
                Task::batch([self.reload_source_control(&key), stashes])
            },
            SidebarAction::OpenFile { key, path } => {
                let opener = self.panel_opener();
                self.route_panel_open(&key, &path, opener)
            }
            SidebarAction::OpenFileInEditor { key, path, editor_id } => {
                if !self.source_control_is_active(&key) {
                    return ControlFlow::Break(Task::none());
                }
                self.open_file_in_editor(
                    key.canonical_path.join(path.as_path()),
                    crate::external_editor::Item::File(None),
                    editor_id,
                )
            }
            SidebarAction::OpenChange { key, path, area } => {
                // The card has two diff bases. A conflict has no staged
                // side to show, so it is opened against the working
                // tree like any other unstaged change.
                let opener = self.panel_opener();
                let opened = path.clone();
                let open = self.open_working_change(key, path, area, opener);
                self.note_review_opener(opener, &opened);
                open
            }
            SidebarAction::Stage { key, selection } => {
                self.change_index(key, IndexChangeKind::Stage, selection)
            }
            SidebarAction::ConfirmStageConflictMarkers { key, selection } => {
                self.change_index(key, IndexChangeKind::MarkResolved, selection)
            }
            SidebarAction::Unstage { key, selection } => {
                self.change_index(key, IndexChangeKind::Unstage, selection)
            }
            SidebarAction::ConfirmAbortOperation { key, kind } => {
                let Some(operation) = self.begin_mutation(&key, MutationKind::Abort, None) else {
                    return ControlFlow::Break(Task::none());
                };
                self.abort_operation_task(key, operation, kind)
            }
            SidebarAction::Stash { key } => {
                let Some(message) = self
                    .source_control_model(&key)
                    .and_then(SourceControlModel::stash_message)
                else {
                    return ControlFlow::Break(Task::none());
                };
                let request = RepositoryRequest::Stash {
                    worktree: key.canonical_path.clone(),
                    message,
                };
                self.stash_task(key, MutationKind::Stash, MutationOperation::Stash, request)
            }
            SidebarAction::ToggleStash { key, stash } => {
                let Some(open) = self.sidebar_state.expanded_stash(&key) else {
                    return ControlFlow::Break(Task::none());
                };
                if open.oid != stash.oid || open.result.is_some() {
                    return ControlFlow::Break(Task::none());
                }
                let Some(parent) = stash.parent.clone() else {
                    return ControlFlow::Break(Task::none());
                };
                let oid = stash.oid.clone();
                let untracked = stash.untracked.clone();
                cosmic::task::future(async move {
                    let worktree = key.canonical_path.clone();
                    let cancel = CancellationToken::default();
                    let tracked_oid = oid.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut files = Vec::new();
                        let tracked = cagents_source_control::answer_repository(
                            RepositoryRequest::CommitFiles {
                                worktree: worktree.clone(),
                                oid: tracked_oid.clone(),
                                parent: Some(parent.clone()),
                            },
                            &cancel,
                        )?
                        .into_files()?;
                        for entry in tracked {
                            files.push(sidebar::StashFileEntry {
                                entry,
                                basis_oid: tracked_oid.clone(),
                                basis_parent: Some(parent.clone()),
                            });
                        }
                        if let Some(untracked_oid) = untracked {
                            let untracked_files = cagents_source_control::answer_repository(
                                RepositoryRequest::CommitFiles {
                                    worktree,
                                    oid: untracked_oid.clone(),
                                    parent: None,
                                },
                                &cancel,
                            )?
                            .into_files()?;
                            for entry in untracked_files {
                                files.push(sidebar::StashFileEntry {
                                    entry,
                                    basis_oid: untracked_oid.clone(),
                                    basis_parent: None,
                                });
                            }
                        }
                        Ok::<_, String>(files)
                    })
                    .await
                    .map_err(|error| format!("Stash reader failed: {error}"))
                    .and_then(|result| result);
                    Message::Sidebar(SidebarAction::StashFilesRead { key, oid, result })
                })
            }
            SidebarAction::StashFilesRead { .. } => Task::none(),
            SidebarAction::OpenStashFile {
                key,
                path,
                old_path,
                oid,
                parent,
            } => {
                let opener = self.panel_opener();
                let basis = DiffBasis::CommitToParent {
                    oid: oid.clone(),
                    parent,
                };
                let (task, card) =
                    self.open_committed_comparison(key, path, old_path, basis, opener);
                if let Some(CardRuntime::Repository(runtime)) =
                    card.and_then(|card| self.cards.get_mut(&card))
                {
                    runtime.note_stash(oid);
                }
                task
            }
            SidebarAction::RestoreStash { key, stash } => {
                let request = RepositoryRequest::RestoreStash {
                    worktree: key.canonical_path.clone(),
                    stash,
                };
                self.stash_task(
                    key,
                    MutationKind::RestoreStash,
                    MutationOperation::RestoreStash,
                    request,
                )
            }
            SidebarAction::ConfirmDropStash { key, stash } => {
                let request = RepositoryRequest::DropStash {
                    worktree: key.canonical_path.clone(),
                    stash,
                };
                self.stash_task(
                    key,
                    MutationKind::DropStash,
                    MutationOperation::DropStash,
                    request,
                )
            }
            SidebarAction::ContinueOperation { key, kind } => {
                // A rebase step commits with the message in the commit box,
                // which starts as the stopped commit's own; once the step is
                // done, that draft is settled as a commit's is.
                let (message, revision) = if kind == cagents::repository::OperationKind::Rebase {
                    let message = self.sidebar_state.commit_message_for(&key).to_owned();
                    let revision =
                        self.sidebar_state
                            .submitted_commit_revision(&key, &message, false);
                    (Some(message), revision)
                } else {
                    (None, None)
                };
                let Some(operation) = self.begin_mutation(&key, MutationKind::Continue, revision)
                else {
                    return ControlFlow::Break(Task::none());
                };
                let request = self.continue_request(&key, kind, message);
                let action = MutationOperation::Continue(Some(kind));
                self.mutation_task(key, operation, action, request, move |reply| {
                    let outcome = reply.and_then(RepositoryReply::into_mutation);
                    let applied = matches!(
                        outcome,
                        Ok(MutationOutcome::Applied { .. } | MutationOutcome::PartiallyApplied { .. })
                    );
                    (mutation_report(action, outcome), applied)
                })
            }
            SidebarAction::SkipOperation { key, kind } => {
                // The draft was for the dropped step.
                let revision = self.sidebar_state.submitted_commit_revision(
                    &key,
                    self.sidebar_state.commit_message_for(&key),
                    false,
                );
                let Some(operation) = self.begin_mutation(&key, MutationKind::Skip, revision)
                else {
                    return ControlFlow::Break(Task::none());
                };
                let request = RepositoryRequest::Skip {
                    worktree: key.canonical_path.clone(),
                    kind,
                };
                let action = MutationOperation::Skip;
                self.mutation_task(key, operation, action, request, move |reply| {
                    let outcome = reply.and_then(RepositoryReply::into_mutation);
                    let applied = matches!(
                        outcome,
                        Ok(MutationOutcome::Applied { .. } | MutationOutcome::PartiallyApplied { .. })
                    );
                    (mutation_report(action, outcome), applied)
                })
            }
            // The only arm that takes work away, and the only one the
            // dialog can raise: `RequestDiscard` builds the request
            // with `confirmed: false`, the dialog rebuilds it with
            // `confirmed: true`, and the service refuses an
            // unconfirmed one outright.
            SidebarAction::ConfirmDiscard { key, request } => {
                let Some(operation) = self.begin_mutation(&key, MutationKind::Discard, None) else {
                    return ControlFlow::Break(Task::none());
                };
                self.discard_task(key, operation, request)
            }
            SidebarAction::UndoDiscard { key } => {
                let Some(undo) = self.sidebar_state.discard_undo(&key).cloned() else {
                    return ControlFlow::Break(Task::none());
                };
                let Some(operation) =
                    self.begin_mutation(&key, MutationKind::RestoreDiscarded, None)
                else {
                    return ControlFlow::Break(Task::none());
                };
                self.undo_discard_task(key, operation, undo.recovery)
            }
            SidebarAction::Commit { key, message, amend } => {
                let commit_revision = self.sidebar_state.submitted_commit_revision(&key, &message, amend);
                let Some(operation) = self.begin_mutation(&key, MutationKind::Commit, commit_revision) else {
                    return ControlFlow::Break(Task::none());
                };
                let request = self.commit_request(&key, message, amend);
                self.mutation_task(
                    key,
                    operation,
                    MutationOperation::Commit,
                    request,
                    |reply| commit_report(reply.and_then(RepositoryReply::into_commit)),
                )
            }
            SidebarAction::CommitAll { key, message } => {
                let Some((selection, shown)) = self
                    .source_control_model(&key)
                    .map(|source| (source.commit_all_selection(), source.shown_checkout()))
                    .filter(|(selection, _)| !selection.is_empty())
                else {
                    return ControlFlow::Break(Task::none());
                };
                let commit_revision =
                    self.sidebar_state.submitted_commit_revision(&key, &message, false);
                let Some(operation) = self.begin_mutation(&key, MutationKind::Commit, commit_revision) else {
                    return ControlFlow::Break(Task::none());
                };
                let worktree = key.canonical_path.clone();
                self.mutation_work(key, operation, MutationOperation::Commit, move |cancellation| {
                    match commit_all(
                        worktree,
                        message,
                        selection,
                        Some(shown),
                        cancellation,
                        cagents_source_control::answer_repository,
                    ) {
                        CommitAll::Refused(reason) => commit_report(Err(reason)),
                        CommitAll::NotStaged(staged) => {
                            (mutation_report(MutationOperation::Stage, staged), false)
                        }
                        CommitAll::Ran(outcome) => commit_report(outcome),
                    }
                })
            }
            SidebarAction::Push {
                key,
                branch,
                target,
            } => {
                let Some(operation) = self.begin_mutation(&key, MutationKind::Push, None) else {
                    return ControlFlow::Break(Task::none());
                };
                let request = PushRequest {
                    worktree: key.canonical_path.clone(),
                    branch,
                    target,
                };
                self.mutation_task(
                    key,
                    operation,
                    MutationOperation::Push,
                    RepositoryRequest::Push(request),
                    |reply| (push_report(reply.and_then(RepositoryReply::into_push)), false),
                )
            }
            SidebarAction::Fetch { key, remote } => {
                let Some(operation) = self.begin_mutation(&key, MutationKind::Fetch, None) else {
                    return ControlFlow::Break(Task::none());
                };
                let request = RepositoryRequest::Fetch {
                    worktree: key.canonical_path.clone(),
                    remote,
                };
                let action = MutationOperation::Fetch;
                self.mutation_task(key, operation, action, request, move |reply| {
                    (mutation_report(action, reply.and_then(RepositoryReply::into_mutation)), false)
                })
            }
            SidebarAction::Pull {
                key,
                branch,
                remote,
                how,
            } => {
                let Some(operation) = self.begin_mutation(&key, MutationKind::Pull, None) else {
                    return ControlFlow::Break(Task::none());
                };
                let request = RepositoryRequest::Pull {
                    worktree: key.canonical_path.clone(),
                    remote,
                    branch,
                    how,
                };
                let action = MutationOperation::Pull;
                self.mutation_task(key, operation, action, request, move |reply| {
                    (mutation_report(action, reply.and_then(RepositoryReply::into_mutation)), false)
                })
            }
            SidebarAction::TogglePullChoice { key } => {
                let scope = self.inspector_panel_scope();
                widget::text_input::focus(match self.source_control_model(&key) {
                    Some(source) if self.sidebar_state.asks_how_to_pull(&key) => {
                        sidebar::pull_choice_focus_id(scope, source)
                    }
                    _ => sidebar::pull_focus_id(scope, &key),
                })
            }
            SidebarAction::CommitMessageChanged { .. }
            | SidebarAction::CommitSubjectEditorAction { .. }
            | SidebarAction::CommitEditorAction { .. } => self.save_unsent_text_soon(),
            SidebarAction::AmendChanged { key, amend } => {
                let read = self.load_amended_message(&key);
                // "Amend last commit" goes as the commit box comes. The box's
                // own checkbox stays, and keeps the keyboard.
                let focus = if amend && !crate::interaction::pointer_pressed_last() {
                    let scope = self.inspector_panel_scope();
                    let message = sidebar::commit_message_focus_id_for(scope, &key);
                    workspace_widget::focus_if_unheld(message).map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                Task::batch([read, self.save_unsent_text_soon(), focus])
            }
            SidebarAction::CancelMutation { key } => {
                self.cancel_mutation(&key);
                Task::none()
            }
            SidebarAction::ToggleGitOutput { .. } => Task::none(),
            SidebarAction::CopyGitOutput { key } => {
                let output = self
                    .source_control_model(&key)
                    .and_then(|source| source.error.as_ref())
                    .and_then(|problem| problem.output.clone());
                match output {
                    Some(output) => chat_ui::copy_saying(output, "Copied Git output"),
                    None => Task::none(),
                }
            }
            SidebarAction::CopyCommand { command, .. } => {
                chat_ui::copy_saying(command, "Copied command")
            }
            // The publish form opens in the changes list and takes focus, so
            // it is in view.
            SidebarAction::OpenPublish { key, .. } => {
                widget::text_input::focus(sidebar::publish_branch_focus_id_for(
                    self.inspector_panel_scope(),
                    &key,
                ))
            }
            SidebarAction::CancelPublish { key } => crate::ui_controls::return_focus(
                sidebar::push_focus_id(self.inspector_panel_scope(), &key),
            ),
            SidebarAction::LoadMoreHistory { key, page } => {
                if !self.source_control_is_active(&key) {
                    return ControlFlow::Break(Task::none());
                }
                let head = {
                    let Some(source) = self.source_control_model_mut(&key) else {
                        return ControlFlow::Break(Task::none());
                    };
                    if source.history_loading || source.next_history_page != page {
                        return ControlFlow::Break(Task::none());
                    }
                    source.mark_history_requested();
                    source
                        .head_oid
                        .as_deref()
                        .and_then(|oid| crate::repository::Oid::parse_object(oid).ok())
                };
                let generation = self.history_ui.next_page_request_for(&key);
                Self::source_control_history_task(generation, key, head, page)
            }
            SidebarAction::CloseControls => self.save_window_view_soon(),
            SidebarAction::ToggleControls => {
                let target = if self.sidebar_state.controls_expanded() {
                    sidebar::search_focus_id()
                } else {
                    sidebar::search_toggle_focus_id()
                };
                Task::batch([
                    iced::widget::operation::focus(target).map(cosmic::Action::App),
                    self.save_window_view_soon(),
                ])
            }
            // Creating, renaming, duplicating and deleting belong to
            // standalone ceditor; this model never enables those menu
            // items. The two copy commands are pure clipboard work that a
            // worktree browser needs regardless of file management.
            SidebarAction::FileCommand { key, path, command } => match command {
                sidebar::FileCommand::RevealInFileManager => {
                    if !self.source_control_is_active(&key) {
                        return ControlFlow::Break(Task::none());
                    }
                    // This computer's file manager can't reach a device's
                    // files, so the device's file browser shows the folder.
                    if crate::device::is_remote() {
                        let directory = self
                            .source_control_model(&key)
                            .is_some_and(|source| {
                                source.files.iter().any(|row| row.path == path && row.directory)
                            });
                        let path = key.canonical_path.join(path.as_path());
                        let folder = if directory {
                            path
                        } else {
                            path.parent().map_or_else(|| key.canonical_path.clone(), Path::to_path_buf)
                        };
                        return ControlFlow::Continue(self.browse_device_folder(folder));
                    }
                    let path = key.canonical_path.join(path.as_path());
                    cosmic::task::future(async move {
                        Message::FileRevealed(file_manager::reveal(&path).await)
                    })
                }
                sidebar::FileCommand::CopyPath => chat_ui::copy_saying(
                    key.canonical_path.join(path.as_path()).display().to_string(),
                    "Copied path",
                ),
                sidebar::FileCommand::CopyRelativePath => {
                    chat_ui::copy_saying(path.display().into_owned(), "Copied relative path")
                }
                sidebar::FileCommand::Rename
                | sidebar::FileCommand::CopyFile
                | sidebar::FileCommand::Delete => Task::none(),
                sidebar::FileCommand::AddToGitignore => {
                    let Some(operation) =
                        self.begin_mutation(&key, MutationKind::AddToGitignore, None)
                    else {
                        return ControlFlow::Break(Task::none());
                    };
                    let action = MutationOperation::AddToGitignore;
                    let request = RepositoryRequest::AddToGitignore {
                        worktree: key.canonical_path.clone(),
                        path,
                    };
                    self.mutation_task(key, operation, action, request, move |reply| {
                        (
                            mutation_report(
                                action,
                                reply.and_then(RepositoryReply::into_mutation),
                            ),
                            false,
                        )
                    })
                }
            },
            SidebarAction::NewEntry { .. } => Task::none(),
            // Hiding removes the control that did it.
            SidebarAction::HideReadAttention => {
                iced::widget::operation::focus(sidebar::attention_filter_focus_id())
                    .map(cosmic::Action::App)
            }
            SidebarAction::SearchChanged(query) => {
                self.prune_sidebar_row_selection();
                Task::batch([
                    self.save_window_view_soon(),
                    self.settle_device_statuses_search(&query),
                    self.load_searched_bots(),
                ])
            }
            SidebarAction::SetFilter(_)
            | SidebarAction::ToggleProject(_)
            | SidebarAction::ToggleWorktrees(_) => self.save_window_view_soon(),
            SidebarAction::ToggleInProgress | SidebarAction::ListHover(_) => Task::none(),
            // Nothing offers these while checkouts are withheld; one sent
            // anyway, as from another window's stale menu, changes nothing.
            SidebarAction::ToggleCheckouts | SidebarAction::SetWorktreeDisplay { .. }
                if !self.sidebar_checkouts_enabled() =>
            {
                Task::none()
            }
            // The settings page edits the same default, so this goes
            // through its path: the page's draft, the save and the
            // sidebar all follow.
            SidebarAction::ToggleCheckouts => self.apply_setting_input(
                SettingsField::SidebarWorktrees,
                self.settings.toggled_sidebar_worktrees().key().to_owned(),
            ),
            SidebarAction::SetWorktreeDisplay { project_id, mode } => {
                if let Some(mode) = mode {
                    self.settings.sidebar_worktree_overrides.insert(project_id, mode);
                } else {
                    self.settings.sidebar_worktree_overrides.remove(&project_id);
                }
                self.save_settings_task(false)
            },
        };
        ControlFlow::Continue(task)
    }

    /// Every worktree key currently backing either the primary source-control
    /// panel or an open secondary inspector, deduplicated with the primary
    /// first.
    fn active_source_control_keys(&self) -> Vec<ActiveWorktreeKey> {
        let mut keys = Vec::new();
        let mut push_unique = |candidate: ActiveWorktreeKey| {
            if !keys.contains(&candidate) {
                keys.push(candidate);
            }
        };
        if let Some(primary) = self.sidebar_state.active_worktree() {
            push_unique(primary.clone());
        }
        if let Some(bound) = self.sidebar_model.source_control.as_ref() {
            push_unique(bound.key.clone());
        }
        for secondary in self.inspector_sources.entries.keys() {
            push_unique(secondary.clone());
        }
        keys
    }

    /// Whether `key`'s active source-control model needs a fresh snapshot
    /// after `PanelSection::Untracked` toggled to `expanded`.
    fn active_source_needs_untracked_reload(
        &self,
        key: &ActiveWorktreeKey,
        expanded: bool,
    ) -> bool {
        if self.folder_scope(key) {
            return false;
        }
        let (model, in_flight) = if let Some(primary) = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| &source.key == key)
        {
            (
                primary,
                self.refresh_ui.source_cancel.is_some() || primary.is_reloading(),
            )
        } else if let Some(entry) = self.inspector_sources.entries.get(key) {
            (
                &entry.model,
                entry.cancel.is_some() || entry.dirty || entry.model.is_reloading(),
            )
        } else {
            return false;
        };
        if model.is_folder() {
            return false;
        }
        if in_flight || matches!(model.data_state, SidebarDataState::Loading) {
            return true;
        }
        matches!(model.data_state, SidebarDataState::Ready) && model.untracked_omitted() == expanded
    }

    /// Reissues snapshots for every open Git inspector whose loaded untracked
    /// state no longer matches the shared `Untracked` disclosure state.
    fn reload_for_untracked_toggle(&mut self) -> Task<Message> {
        let expanded = self.sidebar_state.section_expanded(PanelSection::Untracked);
        let keys: Vec<ActiveWorktreeKey> = self
            .active_source_control_keys()
            .into_iter()
            .filter(|key| self.active_source_needs_untracked_reload(key, expanded))
            .collect();
        Task::batch(keys.into_iter().map(|key| self.reload_source_control(&key)))
    }

    /// Refreshes stashes for every open Git inspector when the shared
    /// `Stashes` section is disclosed.
    fn load_stashes_for_section_toggle(&self) -> Task<Message> {
        if !self.sidebar_state.section_expanded(PanelSection::Stashes) {
            return Task::none();
        }
        Task::batch(
            self.active_source_control_keys()
                .into_iter()
                .filter(|key| {
                    self.source_control_model(key)
                        .is_some_and(|source| !source.is_folder())
                })
                .map(|key| self.load_stashes(&key)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WorktreeId;

    fn omitted_untracked_snapshot() -> RepositorySnapshot {
        let mut snapshot = sidebar::test_support::snapshot();
        snapshot.status.untracked_omitted = true;
        snapshot.status.dirty.untracked = 0;
        snapshot
            .status
            .entries
            .retain(|entry| entry.area != ChangeArea::Untracked);
        snapshot
    }

    fn install_ready_secondary(
        app: &mut Cagents,
        key: ActiveWorktreeKey,
        model: SourceControlModel,
    ) -> u64 {
        let generation = app.inspector_sources.next_generation();
        app.inspector_sources.entries.insert(
            key,
            source_control_ui::SecondarySource {
                model,
                generation,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );
        generation
    }

    /// Expanding `Untracked` in either a secondary inspector or the primary
    /// inspector reloads both open Git worktrees whose snapshots omitted
    /// untracked files.
    #[test]
    fn expanding_untracked_reloads_both_primary_and_secondary_inspectors() {
        let key_a = sidebar::test_support::main_key();
        let key_b = sidebar::test_support::fix_key();
        let omitted = omitted_untracked_snapshot();

        for toggled_key in [&key_b, &key_a] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            app.sidebar_model = sidebar::test_support::panel_model();
            app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
            app.sidebar_state.apply(&SidebarAction::ToggleSection {
                key: key_a.clone(),
                section: PanelSection::Untracked,
            });
            assert!(!app.sidebar_state.section_expanded(PanelSection::Untracked));

            let primary_model = SourceControlModel::ready(key_a.clone(), &omitted);
            let secondary_model = SourceControlModel::ready(key_b.clone(), &omitted);
            assert!(primary_model.untracked_omitted());
            assert!(secondary_model.untracked_omitted());

            app.sidebar_model.source_control = Some(primary_model);
            app.refresh_ui.source_cancel = None;
            let gen_a = app.refresh_ui.source_generation;
            let gen_b = install_ready_secondary(&mut app, key_b.clone(), secondary_model);

            let handled = app.update_sidebar(SidebarAction::ToggleSection {
                key: toggled_key.clone(),
                section: PanelSection::Untracked,
            });
            assert!(matches!(handled, ControlFlow::Continue(_)));
            assert!(app.sidebar_state.section_expanded(PanelSection::Untracked));

            assert!(
                app.refresh_ui.source_generation > gen_a
                    && app.refresh_ui.source_cancel.is_some()
                    && app
                        .sidebar_model
                        .source_control
                        .as_ref()
                        .is_some_and(SourceControlModel::is_reloading),
                "toggling Untracked from {toggled_key:?} must reload primary worktree A"
            );
            let entry_b = &app.inspector_sources.entries[&key_b];
            assert!(
                entry_b.generation > gen_b
                    && entry_b.cancel.is_some()
                    && entry_b.model.is_reloading(),
                "toggling Untracked from {toggled_key:?} must reload secondary worktree B"
            );
        }
    }

    /// Expanding `Untracked` skips folder scopes and Git worktrees whose
    /// current ready snapshot already includes untracked files.
    #[test]
    fn expanding_untracked_skips_folders_and_models_with_untracked_already_loaded() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.sidebar_model = sidebar::test_support::panel_model();
        let folder_project = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "Notes".into(),
            PathBuf::from("/notes"),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder);
        let folder_key = folder_project.folder_key().expect("folder project key");
        app.sidebar_model.projects.push(folder_project);
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let key_a = sidebar::test_support::main_key();
        let key_b = sidebar::test_support::fix_key();
        let key_c = ActiveWorktreeKey {
            project_id: key_a.project_id,
            worktree_id: WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/already-loaded"),
        };

        app.sidebar_state.apply(&SidebarAction::ToggleSection {
            key: key_a.clone(),
            section: PanelSection::Untracked,
        });
        assert!(!app.sidebar_state.section_expanded(PanelSection::Untracked));

        let complete = sidebar::test_support::snapshot();
        let omitted = omitted_untracked_snapshot();
        app.sidebar_model.source_control =
            Some(SourceControlModel::ready(key_a.clone(), &complete));
        app.refresh_ui.source_cancel = None;
        let gen_a = app.refresh_ui.source_generation;
        let gen_b = install_ready_secondary(
            &mut app,
            key_b.clone(),
            SourceControlModel::ready(key_b.clone(), &omitted),
        );
        let gen_c = install_ready_secondary(
            &mut app,
            key_c.clone(),
            SourceControlModel::ready(key_c.clone(), &complete),
        );
        let gen_folder = install_ready_secondary(
            &mut app,
            folder_key.clone(),
            SourceControlModel::directory(folder_key.clone(), &[]),
        );

        let handled = app.update_sidebar(SidebarAction::ToggleSection {
            key: key_b.clone(),
            section: PanelSection::Untracked,
        });
        assert!(matches!(handled, ControlFlow::Continue(_)));

        assert_eq!(app.refresh_ui.source_generation, gen_a);
        assert!(app.refresh_ui.source_cancel.is_none());
        assert!(
            !app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .is_reloading()
        );

        let entry_b = &app.inspector_sources.entries[&key_b];
        assert!(
            entry_b.generation > gen_b && entry_b.cancel.is_some() && entry_b.model.is_reloading()
        );

        let entry_c = &app.inspector_sources.entries[&key_c];
        assert_eq!(entry_c.generation, gen_c);
        assert!(entry_c.cancel.is_none());
        assert!(!entry_c.model.is_reloading());

        let entry_folder = &app.inspector_sources.entries[&folder_key];
        assert_eq!(entry_folder.generation, gen_folder);
        assert!(entry_folder.cancel.is_none());
        assert!(!entry_folder.model.is_reloading());
    }

    /// Collapsing `Untracked` reloads every open Git inspector that previously
    /// loaded untracked files, and disclosing `Stashes` refreshes every open
    /// Git inspector while skipping folders.
    #[test]
    fn collapsing_untracked_and_expanding_stashes_cover_primary_and_secondary_inspectors() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.sidebar_model = sidebar::test_support::panel_model();
        let folder_project = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "Notes".into(),
            PathBuf::from("/notes"),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder);
        let folder_key = folder_project.folder_key().expect("folder project key");
        app.sidebar_model.projects.push(folder_project);
        app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
        let key_a = sidebar::test_support::main_key();
        let key_b = sidebar::test_support::fix_key();

        let complete = sidebar::test_support::snapshot();
        app.sidebar_model.source_control =
            Some(SourceControlModel::ready(key_a.clone(), &complete));
        app.refresh_ui.source_cancel = None;
        let gen_a = app.refresh_ui.source_generation;
        let gen_b = install_ready_secondary(
            &mut app,
            key_b.clone(),
            SourceControlModel::ready(key_b.clone(), &complete),
        );
        let gen_folder = install_ready_secondary(
            &mut app,
            folder_key.clone(),
            SourceControlModel::directory(folder_key.clone(), &[]),
        );

        assert!(app.sidebar_state.section_expanded(PanelSection::Untracked));
        let handled = app.update_sidebar(SidebarAction::ToggleSection {
            key: key_b.clone(),
            section: PanelSection::Untracked,
        });
        assert!(matches!(handled, ControlFlow::Continue(_)));
        assert!(!app.sidebar_state.section_expanded(PanelSection::Untracked));
        assert!(app.refresh_ui.source_generation > gen_a && app.refresh_ui.source_cancel.is_some());
        let entry_b = &app.inspector_sources.entries[&key_b];
        assert!(entry_b.generation > gen_b && entry_b.cancel.is_some());
        let entry_folder = &app.inspector_sources.entries[&folder_key];
        assert_eq!(entry_folder.generation, gen_folder);
        assert!(entry_folder.cancel.is_none());

        // `panel_state` starts with `Stashes` open; collapse it first, then
        // expand from the secondary inspector and confirm both Git worktrees
        // (and not the folder) schedule stash reads.
        app.sidebar_state.apply(&SidebarAction::ToggleSection {
            key: key_a.clone(),
            section: PanelSection::Stashes,
        });
        assert!(!app.sidebar_state.section_expanded(PanelSection::Stashes));
        let ControlFlow::Continue(expand_stashes) =
            app.update_sidebar(SidebarAction::ToggleSection {
                key: key_b.clone(),
                section: PanelSection::Stashes,
            })
        else {
            panic!("expanding stashes should continue");
        };
        assert!(app.sidebar_state.section_expanded(PanelSection::Stashes));
        assert_eq!(expand_stashes.units(), 2);

        let ControlFlow::Continue(collapse_stashes) =
            app.update_sidebar(SidebarAction::ToggleSection {
                key: key_b,
                section: PanelSection::Stashes,
            })
        else {
            panic!("collapsing stashes should continue");
        };
        assert!(!app.sidebar_state.section_expanded(PanelSection::Stashes));
        assert_eq!(collapse_stashes.units(), 0);
    }
}
