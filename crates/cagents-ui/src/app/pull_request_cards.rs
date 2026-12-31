//! Pull-request review cards, repository-pane attachment, and PR submission for [`Cagents`].

use super::*;
use crate::repository::MutationFailure;
use cagents_source_control::NotPublished;
use cosmic::app::Task;

impl Cagents {
    pub(super) fn browse_pull_requests(&mut self, project: ProjectId) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project) else {
            return Task::none();
        };
        let repository = project.repository.clone();
        let (card, created) = match self.pull_requests_card(&repository) {
            Some(card) => (card, Task::none()),
            None => self.add_pull_requests_card(repository),
        };
        let source = self.ensure_pull_request_source(card);
        let close = self.apply_pull_request_review(card, pull_request_review::Action::Close);
        Task::batch([
            created,
            source,
            close,
            cosmic::task::message(Message::FocusCard(card)),
        ])
    }

    pub(super) fn navigate_local_diff(
        &mut self,
        card: CardId,
        shortcut: workspace_widget::GlobalShortcut,
    ) -> Task<Message> {
        use workspace_widget::GlobalShortcut;
        match shortcut {
            GlobalShortcut::ReviewNextChange => {
                cosmic::task::message(Message::Repository(RepositoryAction::NextChange { card }))
            }
            GlobalShortcut::ReviewPreviousChange => {
                cosmic::task::message(Message::Repository(RepositoryAction::PreviousChange {
                    card,
                }))
            }
            GlobalShortcut::ReviewNextFile
                if matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                    if runtime.selected_path().is_none()) =>
            {
                self.open_first_review_file(card)
            }
            GlobalShortcut::ReviewNextFile => self.step_review_file(card, true),
            GlobalShortcut::ReviewPreviousFile => self.step_review_file(card, false),
            _ => Task::none(),
        }
    }

    pub(super) fn ensure_pull_request_source(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return Task::none();
        };
        // Another device's pull requests would be listed and reviewed with
        // this computer's gh and Git, in a checkout that isn't here: the
        // pane says so and links to them on GitHub instead.
        if let Some(device) = self.card_elsewhere_device(card) {
            let link = pane.project(&self.sidebar_model).and_then(|project| {
                let repository = self.repository_load.read_repository(project)?;
                device_refusals::github_pull_requests_url(repository, pane.pending_number)
            });
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
                pane.review.set_unavailable_reason(Some(
                    device_refusals::pull_requests_elsewhere_notice(device),
                ));
                pane.review.set_unavailable_link(link);
            }
            return self
                .apply_pull_request_review(card, pull_request_review::Action::SetSource(None));
        }
        let source = pane
            .project(&self.sidebar_model)
            .and_then(|id| self.repository_load.read_repository(id))
            .map(|repository| pull_request_review::ReviewSource {
                repository: repository.clone(),
                worktree: pane.repository.clone(),
            });
        let reason = pane.project(&self.sidebar_model).and_then(|id| {
            self.repository_load
                .github_availability
                .get(&id)
                .map(GitHubAvailability::guidance)
                .or_else(|| self.device_outdated_reason(id))
        });
        // Until gh answers, a fork's checkout reads the fork its remote names,
        // which hasn't the pull request a restored pane was left on.
        let sought = pane
            .review
            .source()
            .zip(source.as_ref())
            .filter(|(held, named)| {
                held.worktree == named.worktree
                    && !held.repository.same_repository(&named.repository)
            })
            .and_then(|_| pane.review.unfound());
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.review.set_unavailable_reason(reason);
            pane.review.set_unavailable_link(None);
        }
        let read =
            self.apply_pull_request_review(card, pull_request_review::Action::SetSource(source));
        if sought.is_some()
            && let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
        {
            pane.pending_number = sought;
        }
        read
    }

    /// Drops fetched ranges of pull requests the project's GitHub state no
    /// longer lists as open, keeping whatever a pane is still reviewing.
    /// The refs live in the repository's shared store, which two projects
    /// rooted in worktrees of one clone both reach, so every pane's target
    /// is kept, not only those of panes on this project's root.
    pub(super) fn prune_pull_request_refs(&self, project: ProjectId) -> Task<Message> {
        let Some(project) = self
            .sidebar_model
            .projects
            .iter()
            .find(|candidate| candidate.id == project)
        else {
            return Task::none();
        };
        let Some(GitHubAvailability::Ready { pull_requests, .. }) =
            self.repository_load.github_availability.get(&project.id)
        else {
            return Task::none();
        };
        let mut retain: Vec<u64> = pull_requests
            .iter()
            .map(|(pull_request, _)| pull_request.number)
            .collect();
        retain.extend(self.cards.values().filter_map(|runtime| {
            match runtime {
                CardRuntime::PullRequests(pane) => pane
                    .review
                    .target()
                    .map(|target| target.pull_request.number),
                _ => None,
            }
        }));
        pull_request_review::prune_fetched_refs(
            cagents_source_control::window_review(&project.repository).1,
            project.repository.clone(),
            retain,
            CancellationToken::new(),
        )
        .discard()
    }

    pub(super) fn add_pull_requests_card(
        &mut self,
        repository: PathBuf,
    ) -> (CardId, Task<Message>) {
        let card_id = CardId::new();
        let view = crate::model::PullRequestView {
            repository: repository.clone(),
            selected_number: None,
            file_panel_width: None,
            file_panel_collapsed: None,
        };
        let title = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == repository)
            .map(|project| format!("{} PRs", project.name))
            .unwrap_or_else(|| {
                repository
                    .file_name()
                    .and_then(|name| normalize_card_name(&name.to_string_lossy()))
                    .map_or_else(|| "Pull requests".to_owned(), |name| format!("{name} PRs"))
            });
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: title.clone(),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind: CardKind::PullRequests(view.clone()),
        };
        let (index, durable_index) = self.pane_insertion_indices();
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(durable_index, card);
        durable.focused = Some(card_id);
        // A review is work in the workspace where the user opened it. Unlike
        // a global browser, it must not reappear when another worktree's
        // metadata refresh rebuilds that worktree's strip.
        if durable.active_channel.is_none() {
            let scope = self.active_workspace.clone().unwrap_or(repository.clone());
            durable.card_scopes.insert(card_id, scope.clone());
            self.worktree_owners.insert(card_id, scope);
        }
        self.set_presence(card_id, Exposure::Visible, Residency::Hot);
        self.register_channel_card(card_id);
        let mut pane = self.pull_request_pane(&view);
        pane.review.name_lists_after_pane(card_name(card_id));
        self.cards
            .insert(card_id, CardRuntime::PullRequests(Box::new(pane)));
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::new(
                    card_id,
                    title,
                    CardWidth::Fraction(
                        self.new_pane_fraction(self.settings.default_column_fraction),
                    ),
                )
                .expect("pull request card is valid"),
                index,
                true,
            )
            .unwrap_or_else(|error| {
                self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                ViewportUpdate::unchanged()
            });
        self.persist();
        let source = self.ensure_pull_request_source(card_id);
        (
            card_id,
            Task::batch([
                self.apply_viewport(update, true, DurableChange::None),
                source,
            ]),
        )
    }

    /// Opens the pull request after the one `card` shows, or the one before,
    /// in the list it was opened from: the candidates or the pane's own. The
    /// pane's is covered meanwhile, so where it ends is said here.
    pub(super) fn step_pull_request(&mut self, card: CardId, forward: bool) -> Task<Message> {
        use pull_request_review::{Action, Step};
        if let Some(stepped) = self.step_candidate(card, forward) {
            return stepped;
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return Task::none();
        };
        let step = pane.review.step(forward);
        let opened = match step {
            Step::Open(number) if pane.review.listed_target(number).is_some() => {
                self.handle_pull_request_review(card, Action::Select(number))
            }
            Step::Open(number) => self.handle_pull_request_review(card, Action::OpenNumber(number)),
            Step::More | Step::End | Step::Empty => Task::none(),
        };
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return opened;
        };
        if let Step::Open(number) = step
            && !pane.review.is_on(number)
        {
            // The pane says why.
            return opened;
        }
        let ahead = pane
            .review
            .read_ahead()
            .map(move |action| Message::PullRequestReview { card, action })
            .map(cosmic::Action::App);
        if !matches!(step, Step::Open(_)) {
            let said = pane.review.stopped(step, forward);
            self.status = Some(TransientNotice::success(Raised::Asked, said));
        }
        Task::batch([opened, ahead])
    }

    /// Routes one review action to a pull request card and carries out what
    /// the review asks of the shell: which file its runtime shows, which link
    /// to open, and which pull request the card remembers.
    pub(super) fn handle_pull_request_review(
        &mut self,
        card: CardId,
        action: pull_request_review::Action,
    ) -> Task<Message> {
        if self.modal_is_open() && !action.allowed_while_modal() {
            return Task::none();
        }
        self.apply_pull_request_review(card, action)
    }

    /// [`Self::focused_pane`] as `event`, the latest key press, meets it, which
    /// may have gone to the sidebar or an inspector. A terminal that has just
    /// ended keeps the chords typed for its shell.
    pub(super) fn pressed_pane(&self, event: &keyboard::Event) -> workspace_widget::FocusedPane {
        let pane = if self.shell_just_ended() {
            workspace_widget::FocusedPane::Terminal {
                keeps_shell_keys: self.settings.terminal_keeps_shell_keys,
            }
        } else {
            self.focused_pane()
        };
        pane.with_keyboard(self.input_focus.input_trace.keyboard(event))
    }

    /// Whether the find field of `card`'s terminal has the keyboard.
    pub(super) fn finding_in_terminal(&self, card: CardId) -> bool {
        self.terminal_ui
            .find
            .get(&card)
            .is_some_and(|find| find.focused)
    }

    /// The kind of the focused pane, which decides which shortcut scopes
    /// apply. A terminal counts as focused exactly when it is the one its own
    /// widget forwards keys from, so a chord its scope leaves to the terminal
    /// always reaches one.
    ///
    /// A terminal that has ended, or is closing, is read-only and forwards
    /// nothing, so it counts as any other pane. One whose find field has the
    /// keyboard keeps no key from the shortcuts.
    pub(super) fn focused_pane(&self) -> workspace_widget::FocusedPane {
        let Some(card) = self.workspace.focused() else {
            return workspace_widget::FocusedPane::None;
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(_)) if self.terminal_takes_input(card) => {
                workspace_widget::FocusedPane::Terminal {
                    keeps_shell_keys: self.settings.terminal_keeps_shell_keys
                        && !self.finding_in_terminal(card),
                }
            }
            Some(CardRuntime::Chat(_)) => workspace_widget::FocusedPane::Chat,
            // The review beneath a branch is out of reach.
            Some(CardRuntime::PullRequests(pane)) if pane.branch.is_none() => {
                workspace_widget::FocusedPane::Review
            }
            Some(CardRuntime::Repository(runtime)) if runtime.shows_diff() => {
                workspace_widget::FocusedPane::Review
            }
            Some(CardRuntime::Repository(_)) => workspace_widget::FocusedPane::Editor {
                inspector: self.pane_has_inspector(card),
            },
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(_)) => workspace_widget::FocusedPane::Browser {
                inspector: self.pane_has_inspector(card),
            },
            _ if !self.pane_has_inspector(card) => workspace_widget::FocusedPane::NoInspector,
            _ => workspace_widget::FocusedPane::Other,
        }
    }

    /// [`Self::handle_pull_request_review`] without the modal gate, for
    /// actions the shell itself originates: restoring a card's pull request
    /// and opening one from the sidebar are not keystrokes aimed at a dialog.
    pub(super) fn apply_pull_request_review(
        &mut self,
        card: CardId,
        action: pull_request_review::Action,
    ) -> Task<Message> {
        let action = {
            let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
                // The pane closed before GitHub answered what was done there.
                if let Some(said) = action.refused() {
                    self.status = Some(TransientNotice::warning(Raised::Asked, said));
                }
                return Task::none();
            };
            let Some(action) = pane.review.resolve_action(action, |number| {
                pane.project(&self.sidebar_model)
                    .and_then(|project| self.pull_request_target(project, number))
            }) else {
                return Task::none();
            };
            action
        };
        let narrow = narrow_review(self.pull_request_card_width(card));
        let holds_keyboard = self.card_holds_keyboard(card);
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let reviewing = pane.review.is_open();
        let described = pane.review.shows_description();
        let asked = matches!(
            &action,
            pull_request_review::Action::ShowDescription(_)
                | pull_request_review::Action::ShowPage(..)
        );
        // Explicit selection or dismissal supersedes deferred restoration.
        // Otherwise the next GitHub refresh can reopen a dismissed review.
        let dismissed_pending =
            matches!(&action, pull_request_review::Action::Close) && pane.pending_number.is_some();
        if matches!(
            action,
            pull_request_review::Action::Open(_)
                | pull_request_review::Action::OpenNumber(_)
                | pull_request_review::Action::Issues(pull_request_review::issues::Action::Open(_))
                | pull_request_review::Action::Close
        ) {
            pane.pending_number = None;
            pane.branch = None;
            // Opened again, it is seen again, and one the daemon couldn't
            // keep the last time is told once more.
            pane.read = None;
            pane.opened_file = None;
        }
        let attends = attends(&action);
        // One opened with the pointer leaves the keyboard where it was.
        let selects = matches!(&action, pull_request_review::Action::SelectFile(_));
        let from_row = selects && !crate::interaction::pointer_pressed_last();
        if selects {
            pane.opened_file = None;
        }
        let (returns, empties) = match &action {
            pull_request_review::Action::Discussion(action) => {
                use pull_request_review::discussion_ui::Action as Discussion;
                let action = unfenced(action);
                (
                    matches!(action, Discussion::ToggleSteward),
                    matches!(
                        action,
                        Discussion::CommentBox(_)
                            | Discussion::Send
                            | Discussion::HandedOver(_)
                            | Discussion::Finished { .. }
                            | Discussion::Settle { .. }
                    ),
                )
            }
            _ => (asked, false),
        };
        let wanted = match &action {
            pull_request_review::Action::Open(target) => Some(target.pull_request.number),
            pull_request_review::Action::OpenNumber(number)
            | pull_request_review::Action::ShowDescription(number)
            | pull_request_review::Action::ShowPage(number, _)
            | pull_request_review::Action::ReviewChanges(number) => Some(*number),
            _ => None,
        };
        // A step to another file, also from a file's last change, closes a
        // comment nothing is written in, and leaves any other with its file.
        // What had the keyboard goes with it.
        let leaves = !crate::interaction::pointer_pressed_last()
            && matches!(
                &action,
                pull_request_review::Action::NextChange
                    | pull_request_review::Action::PreviousChange
                    | pull_request_review::Action::NextFile
                    | pull_request_review::Action::PreviousFile
                    | pull_request_review::Action::NextUnviewed
                    | pull_request_review::Action::MarkViewedAndAdvance
            )
            && pane.review.writes_comment_here();
        let file = pane.review.selected().filter(|_| leaves).cloned();
        let (review_task, applied) = pane.review.apply_action(card, action, &mut pane.runtime);
        // The description comes before the first file.
        let comment_left = file.is_some() && pane.review.selected() != file.as_ref();
        pane.keep_origin();
        // The keyboard comes back to the box from a file, and from a button
        // that marked the pull request.
        pane.focus_answer |= pane.from_candidates.is_some() && returns;
        // A draft can keep the pane from opening another. The person asked
        // for that one, not for what is new in this.
        let refused = wanted.is_some_and(|wanted| {
            let shown = pane.review.target();
            shown.is_some_and(|shown| shown.pull_request.number != wanted)
        });
        pane.attended |= attends && !refused;
        let observed_reads = pane.review.take_observed_reads();
        // Files listed beside one have served their purpose once it is left,
        // where they leave no room to read it.
        let chosen = narrow
            && pane.review.is_open()
            && (asked || described != pane.review.shows_description())
            && pane.file_panel_collapsed == Some(false);
        // Hiding a review's files says nothing of the pull requests the panel
        // goes back to when that review closes.
        let closed = (reviewing || dismissed_pending) && !pane.review.is_open();
        let forget_panel = chosen || (closed && pane.file_panel_collapsed.is_some());
        if forget_panel {
            pane.file_panel_collapsed = None;
        }
        let mut tasks = vec![
            review_task
                .map(move |action| Message::PullRequestReview { card, action })
                .map(cosmic::Action::App),
        ];
        tasks.extend(applied.repository_tasks.into_iter().map(repository_task));
        // Someone typing in another pane goes on there.
        if holds_keyboard {
            tasks.push(
                applied
                    .focus
                    .map(move |action| Message::PullRequestReview { card, action })
                    .map(cosmic::Action::App),
            );
        }
        let selection = applied
            .selection_changed
            .or_else(|| dismissed_pending.then_some(None));
        let links = applied.open_urls;
        let page = applied.open_page;
        let checkout = applied.checkout.and_then(|target| {
            pane.project(&self.sidebar_model)
                .map(|project| (project, target))
        });
        let checkout_open = applied
            .open_checkout
            .map(|path| (pane.project(&self.sidebar_model), path));
        let descriptions_open = applied.descriptions_open;
        if let Some(asked) = applied.merge {
            tasks.push(self.ask_merge(asked));
        }
        if let Some(command) = applied.steward {
            tasks.push(self.steward_command(command, steward_ui::Place::PullRequest(card)));
        }
        if let Some(ask) = applied.ask_agent {
            tasks.push(self.ask_agent_about(card, ask));
        }
        if let Some(ask) = applied.ask_about_issue {
            tasks.push(self.ask_agent_about_issue(card, ask));
        }
        if let Some(quote) = applied.ask_about {
            tasks.push(self.ask_agent_about_quote(card, quote));
        }
        if let Some(triage) = applied.triage {
            tasks.push(self.triage_candidate(card, triage));
        }
        if let Some(said) = applied.refused {
            self.status = Some(TransientNotice::warning(Raised::Asked, said));
        }
        if !observed_reads.is_empty() {
            self.observe_pull_requests(|seen| {
                seen.take_listed(observed_reads.iter().map(|(pr, read)| (pr.as_ref(), *read)))
            });
        }
        if let Some(number) = selection
            && let Some(state) = self.card_state_mut(card)
            && let CardKind::PullRequests(view) = &mut state.kind
            && view.selected_number != number
        {
            view.selected_number = number;
            // Saved now, though it is browsing: a shared view holds the
            // pane's kind, and an update to that view arriving before a
            // deferred save would put the previous pull request back.
            self.persist_reconstructible();
        }
        if forget_panel
            && let Some(state) = self.card_state_mut(card)
            && let CardKind::PullRequests(view) = &mut state.kind
        {
            view.file_panel_collapsed = None;
            self.persist();
        }
        if let Some(open) = descriptions_open {
            self.settings.expand_description_sections = open;
            self.synchronize_descriptions();
            tasks.push(self.save_settings_task(false));
        }
        for url in links {
            tasks.push(self.open_clicked_issue_or_link(Some(card), url));
        }
        if let Some(url) = page {
            tasks.push(self.open_clicked_link_from(Some(card), url));
        }
        if let Some((project, path)) = checkout_open {
            tasks.push(match project.filter(|_| crate::device::is_remote()) {
                Some(project) => self.open_device_pull_request_checkout(project, path),
                None => self.open_checkout(path, false, DurableChange::Navigation).1,
            });
        }
        if let Some((project, target)) = checkout {
            tasks.push(self.prepare_pr_checkout(card, project, target));
        }
        self.cancel_stale_pr_creations();
        tasks.push(self.complete_closed_projects());
        tasks.push(self.pull_request_read(card));
        if from_row || comment_left {
            tasks.push(self.read_opened_file(card));
        }
        tasks.push(self.settle_candidate(card, empties));
        tasks.push(self.name_after_place(card));
        Task::batch(tasks)
    }

    /// Has the tab, and the other places that name `card`, say where it went.
    fn name_after_place(&mut self, card: CardId) -> Task<Message> {
        let moved = self.card_state(card).is_some_and(|state| {
            self.card_chrome
                .get(&card)
                .is_some_and(|chrome| chrome.title != self.card_display_title(state))
        });
        if !moved {
            return Task::none();
        }
        self.refresh_attention_card_rows();
        self.sync_scoped_chrome(&[card])
    }

    /// Moves the keyboard from a file's row, or a comment's controls that were
    /// left for the file, to the diff it opened. Until that is drawn the
    /// pane's title holds it, and [`Self::settle_opened_file`] hands it on.
    fn read_opened_file(&mut self, card: CardId) -> Task<Message> {
        if !self.card_holds_keyboard(card) {
            return Task::none();
        }
        let target = self.card_keyboard_focus(card);
        let owed = target == self.card_header_widget_id(card);
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.opened_file = Some(OpenedFile { owed });
        }
        iced::widget::operation::focus(target).map(cosmic::Action::App)
    }

    /// Hands the keyboard to a diff that was still loading when its file was
    /// opened, unless the person chose another control since.
    pub(super) fn settle_opened_file(&mut self) -> Task<Message> {
        let focused = self.workspace.focused();
        let mut owing = None;
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::PullRequests(pane) = runtime
                && let Some(opened) = pane.opened_file.as_mut().filter(|opened| opened.owed)
            {
                if focused == Some(*card) {
                    owing = focused;
                } else {
                    // The person left before it was drawn.
                    opened.owed = false;
                }
            }
        }
        let Some(card) = owing else {
            return Task::none();
        };
        let title = self.card_header_widget_id(card);
        let target = self.card_keyboard_focus(card);
        if target == title || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.opened_file = Some(OpenedFile { owed: false });
        }
        workspace_widget::focus_after_loading(title, target).map(cosmic::Action::App)
    }

    /// Gives the keyboard back to the file list of the focused pull request,
    /// to the row of the file it shows now, which stepping may have changed.
    /// `None` where no file was opened from there with the keyboard, or the
    /// list is hidden.
    pub(super) fn return_to_file_row(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        pane.opened_file?;
        if self.pane_content_inputs_blocked(card) || !self.pull_request_side_shown(card, pane) {
            return None;
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return None;
        };
        let row = pane.review.focus_file_row()?;
        pane.opened_file = None;
        Some(row.map(cosmic::Action::App))
    }

    /// Shows every pull request's description with its sections open, or
    /// folded, as the settings say.
    pub(super) fn synchronize_descriptions(&mut self) {
        let open = self.settings.expand_description_sections;
        for runtime in self.cards.values_mut() {
            if let CardRuntime::PullRequests(pane) = runtime {
                pane.review.set_descriptions_open(open);
            }
        }
    }

    /// Repository panes have no engine surface to hydrate. Start their reads
    /// when attached, including when a shared descriptor replaces a local one.
    /// In a device window the pane reads, lists and saves on the device.
    pub(super) fn attach_repository_pane(
        &mut self,
        card: CardId,
        view: RepositoryView,
    ) -> Task<Message> {
        let mut runtime = if self
            .sidebar_model
            .project(view.project)
            .is_some_and(|project| project.kind == ProjectKind::Folder)
        {
            RepositoryRuntime::new_directory(view)
        } else {
            RepositoryRuntime::new(view)
        };
        // Another device's checkout isn't on this computer's disk, and this
        // window doesn't reach that device's files yet (#5592).
        if let Some(device) = self.card_elsewhere_device(card) {
            runtime.set_file_host(repository_widget::FileHost::Device(std::sync::Arc::new(
                repository_widget::UnreachableDevice::new(device_refusals::files_elsewhere_notice(
                    device,
                )),
            )));
        }
        runtime.set_auto_save(self.settings.editor_auto_save);
        runtime.set_auto_close(self.settings.editor_auto_close);
        runtime.set_editor_font(
            cagents_ui_terminal::monospace_font(self.settings.editor_font_family()),
            self.settings.editor_font_size(),
        );
        drop(runtime.set_wrap(self.settings.editor_wrap()));
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        runtime.set_syntax_theme(self.settings.syntax_theme());
        drop(runtime.set_diff_hide_unchanged(self.settings.diff_hide_unchanged));
        runtime.set_diff_ignore_whitespace(self.settings.diff_ignore_whitespace);
        runtime.set_external_editors((*self.sidebar_model.external_editors).clone());
        let released = self.released_repository_navigation.remove(&card);
        if let Some(navigation) = self
            .durable
            .repository_navigation
            .get(&card)
            .or(released.as_ref())
        {
            runtime.restore_navigation(navigation);
        }
        if self
            .source_control_mutations
            .contains_key(&runtime.descriptor.worktree)
        {
            runtime.index_mutation_started();
        }
        let load = repository_task(runtime.initial_load(card));
        self.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        self.resolve_notice(NoticeKey::PaneFailure(card));
        self.hold_repository_pane(card);
        let reveal = self.apply_pending_reveal(card);
        Task::batch([load, reveal])
    }

    /// Hands an attached repository pane to the lifecycle, which decides when
    /// it has been hidden long enough to release its language server. It has
    /// no engine to start, so it takes no hot slot from panes that do.
    pub(super) fn hold_repository_pane(&mut self, card: CardId) {
        let exposure = self.exposure(card);
        self.set_presence(card, exposure, Residency::Hot);
        self.lifecycle
            .register_unbudgeted(card, exposure, Residency::Hot, Instant::now());
    }

    pub(super) fn attach_pull_request_pane(
        &mut self,
        card: CardId,
        view: crate::model::PullRequestView,
    ) -> Task<Message> {
        let mut pane = self.pull_request_pane(&view);
        pane.review.name_lists_after_pane(card_name(card));
        self.cards
            .insert(card, CardRuntime::PullRequests(Box::new(pane)));
        self.resolve_notice(NoticeKey::PaneFailure(card));
        self.open_pending_pull_request(card)
    }

    pub(super) fn folder_scope(&self, key: &ActiveWorktreeKey) -> bool {
        self.sidebar_model
            .project(key.project_id)
            .is_some_and(|project| project.folder_key().as_ref() == Some(key))
    }

    pub(super) fn active_folder_scope(&self) -> bool {
        self.sidebar_state
            .active_worktree()
            .is_some_and(|key| self.folder_scope(key))
    }

    pub(super) fn add_repository_card(
        &mut self,
        project: ProjectId,
        repository: PathBuf,
        worktree: PathBuf,
        opener: Option<CardId>,
    ) -> (CardId, Task<Message>) {
        let card_id = CardId::new();
        let view = RepositoryView {
            selected_file: None,
            project,
            repository,
            worktree: worktree.clone(),
            reveal: None,
        };
        let title = worktree
            .file_name()
            .and_then(|name| normalize_card_name(&name.to_string_lossy()))
            .unwrap_or_else(|| "Repository".into());
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: title.clone(),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind: CardKind::Repository(view.clone()),
        };
        let (index, durable_index) = opener.map_or_else(
            || self.pane_insertion_indices(),
            |opener| self.pane_insertion_indices_after(opener),
        );
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(durable_index, card);
        durable.focused = Some(card_id);
        self.set_presence(card_id, Exposure::Visible, Residency::Hot);
        let slots_opener = opener.filter(|opener| {
            self.slots_shown() && *opener != card_id && self.workspace.card(*opener).is_some()
        });
        match slots_opener {
            Some(opener) => self.file_beside(card_id, opener),
            None => self.register_channel_card(card_id),
        }
        let load = self.attach_repository_pane(card_id, view);
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::new(
                    card_id,
                    title,
                    CardWidth::Fraction(
                        self.new_pane_fraction(self.settings.default_column_fraction),
                    ),
                )
                .expect("repository card is valid"),
                index,
                true,
            )
            .unwrap_or_else(|error| {
                self.report_strip_error(StripAttempt::Open, Some(card_id), &error);
                ViewportUpdate::unchanged()
            });
        self.persist();
        let task = Task::batch([self.apply_viewport(update, true, DurableChange::None), load]);
        (card_id, task)
    }
    /// Creates the open dialog's pull request: with this computer's gh, or,
    /// in a `remote` device window, with the device's gh in its checkout.
    pub(super) fn submit_pull_request(&mut self, remote: bool) -> Task<Message> {
        // The draft is fenced on identity, not on liveness: a refresh that
        // completes while the dialog is open and confirms the same repository,
        // or fails, has changed nothing the user authored against. The dialog
        // says what else refuses it.
        if !self.pull_request_submission_allowed() {
            return Task::none();
        }
        if self.pull_request_waits_for_dictation() {
            return Task::none();
        }
        let Some(dialog) = self.dialogs.pull_request.take() else {
            return Task::none();
        };
        self.pull_request_dictation_forget();
        let request = CreatePullRequestRequest {
            repository: dialog.repository.clone(),
            base: dialog.base.clone(),
            head: dialog.head.clone(),
            title: dialog.title.clone(),
            body: dialog.body.0.text(),
            draft: dialog.draft,
            labels: Vec::new(),
            reviewers: Vec::new(),
        };
        if let Err(error) = request.validate() {
            // Kept, not discarded: the description is the longest thing
            // the user types anywhere in the application, and a rejected
            // title is no reason to take it away from them.
            self.status = Some(pull_request_refused(&error));
            self.dialogs.pull_request = Some(dialog);
            return iced::widget::operation::focus(pull_request_dialog_focus_id())
                .map(cosmic::Action::App);
        }
        let generation = self.dialogs.pull_request_generation;
        // A device window's checkouts are on the device, whose gh
        // creates it.
        let device_request = if remote {
            match self.device_pull_request(dialog.project_id, dialog.worktree.as_deref(), &request)
            {
                Ok(device_request) => {
                    #[cfg(test)]
                    {
                        self.device_github.created = Some(device_request.clone());
                    }
                    Some(device_request)
                }
                Err(reason) => {
                    self.status = Some(TransientNotice::error(Raised::Asked, reason.to_owned()));
                    self.dialogs.pull_request = Some(dialog);
                    return Task::none();
                }
            }
        } else {
            None
        };
        self.pull_request_sending(&dialog);
        let push = dialog.push().cloned();
        let check = dialog.check();
        let publishes = push.is_some();
        let branch = dialog.branch.clone();
        let submission = uuid::Uuid::new_v4();
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::PullRequestCreation(submission),
            if publishes {
                format!("Publishing {branch}, then creating the pull request…")
            } else {
                "Creating the pull request…".to_owned()
            },
        ));
        let creation = cosmic::task::future(async move {
            // Without its new commits, GitHub would make it from old ones.
            let ready = match (push, check) {
                (Some(push), _) => pull_request_branch::publish(push, branch).await,
                (None, Some(check)) => check.run().await,
                (None, None) => Ok(()),
            };
            let published = publishes && ready.is_ok();
            let result = create_once(ready, move || match device_request {
                Some(device_request) => device_github::create_on_device(device_request),
                // gh never ran: every failure after it starts is an outcome.
                None => GitHubService::system("gh")
                    .create(&request, &CancellationToken::default())
                    .map_err(|error| PullRequestNotSent::Refused(error.to_string())),
            })
            .await;
            Message::PullRequestCreated {
                dialog: Box::new(dialog),
                submission,
                generation,
                published,
                result,
            }
        });
        Task::batch([self.focus_after_dialog(), creation])
    }
}

/// What a control of the page asks for, without the revision it was drawn at.
fn unfenced(
    mut action: &pull_request_review::discussion_ui::Action,
) -> &pull_request_review::discussion_ui::Action {
    while let pull_request_review::discussion_ui::Action::Fenced { action: inner, .. } = action {
        action = inner;
    }
    action
}

/// Whether the person is looking at the pull request as they do this, unlike
/// a read that comes back or a refresh.
fn attends(action: &pull_request_review::Action) -> bool {
    use pull_request_review::{Action, discussion_ui::Action as Discussion};
    match action {
        Action::Fenced { action, .. } | Action::BrowserFenced { action, .. } => {
            return attends(action);
        }
        Action::Description(action) => return !action.is_completion(),
        Action::Activity(action) => return !action.is_completion(),
        Action::Issues(action) => return !action.is_completion(),
        Action::Discussion(action) => {
            return !matches!(
                unfenced(action),
                Discussion::Loaded { .. }
                    | Discussion::Finished { .. }
                    | Discussion::Reanchored { .. }
                    | Discussion::HandedOver(_)
                    | Discussion::PutBack { comment: None, .. }
            );
        }
        _ => {}
    }
    matches!(
        action,
        Action::Select(_)
            | Action::Open(_)
            | Action::OpenNumber(_)
            | Action::ShowDescription(_)
            | Action::ShowPage(..)
            | Action::ReviewChanges(_)
            | Action::Merge(_)
            | Action::Refresh
            | Action::SelectFile(_)
            | Action::NextFile
            | Action::PreviousFile
            | Action::NextUnviewed
            | Action::NextChange
            | Action::PreviousChange
            | Action::ToggleViewed(_)
            | Action::SetDirectoryViewed { .. }
            | Action::MarkViewedAndAdvance
            | Action::ShowWhole { .. }
    )
}

/// The picture a pull request's description shows, from the commit in the
/// repository `checkout` is in, on the device in a device window. Called off
/// the UI thread.
pub(super) fn read_picture(
    checkout: &Path,
    picture: &crate::chat_pictures::CommittedPicture,
) -> Option<iced::widget::image::Handle> {
    use chat_ui::images::{Budget, DecodeAdmission, Loaded, decode_handle};
    /// Twice what the page draws, and no more than its few pictures need.
    const BOUND: (u32, u32) = (1440, 1440);
    const ENCODED: usize = 64 * 1024 * 1024;
    const PIXELS: usize = 128 * 1024 * 1024;
    /// Its own, so a description can't take the memory chats show pictures in.
    static BUDGET: std::sync::LazyLock<Budget> =
        std::sync::LazyLock::new(|| Budget::new(ENCODED, PIXELS));
    let limit = crate::chat::MAX_INLINE_IMAGE_BYTES;
    let bytes = cagents_source_control::window_picture(checkout, picture, limit).ok()?;
    match decode_handle(&bytes, &BUDGET, Some(BOUND), limit, DecodeAdmission::Wait) {
        Loaded::Ready(handle) => Some(handle),
        Loaded::Unavailable | Loaded::Failed(_) | Loaded::Deferred(_) => None,
    }
}

/// Why a pull request was never sent to GitHub, so creating it again can't
/// make a second one. Anything that may have reached GitHub is a
/// [`PullRequestCreationOutcome::OutcomeUnknown`] instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullRequestNotSent {
    /// What refused it before it reached GitHub, such as a rate limit.
    Refused(String),
    /// The device whose checkout it is runs a cagents too old to be asked;
    /// its name, when the window knows it.
    DeviceOutdated(Option<String>),
    /// Its branch wasn't published first, or may not have been. `device` has
    /// the checkout, when that isn't this computer.
    NotPublished {
        branch: String,
        why: NotPublished,
        device: Option<String>,
    },
    /// Its branch would send something the dialog didn't show.
    BranchChanged { branch: String },
    /// Its branch couldn't be read again, so it may.
    BranchUnread { branch: String, cause: String },
}

/// How a notice begins when it says no more of why there is no pull request.
const NOT_CREATED: &str = "Couldn't create the pull request. ";

impl PullRequestNotSent {
    /// What happened and what to do, with what refused it beneath. The
    /// dialog comes back with everything typed into it.
    pub(super) fn notice(self) -> TransientNotice {
        match self {
            Self::Refused(cause) => TransientNotice::failure(
                Raised::Asked,
                format!("{NOT_CREATED}Your title and description are kept, so you can try again."),
                cause,
            ),
            Self::DeviceOutdated(device) => {
                let device = device.as_deref().unwrap_or("The device this project is on");
                TransientNotice::error(
                    Raised::Asked,
                    format!(
                        "{device} has an older cagents that can't create pull requests from here. Update it, then try again."
                    ),
                )
            }
            Self::NotPublished {
                branch,
                why: NotPublished::Refused(failure),
                ..
            } => match *failure {
                MutationFailure::Rejected { reason } => TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "{reason}. Nothing was published. Your title and description are kept, so check what this sends and try again."
                    ),
                ),
                failure => TransientNotice::failure(
                    Raised::Asked,
                    format!(
                        "Couldn't publish {branch}, so no pull request was created. Your title and description are kept."
                    ),
                    sidebar::failure_text(&failure),
                ),
            },
            Self::NotPublished {
                branch,
                why:
                    NotPublished::Unknown {
                        cause,
                        timed_out: true,
                    },
                device,
            } => {
                let instead = match device {
                    Some(device) => format!("in a terminal on {device}"),
                    None => "in a terminal".to_owned(),
                };
                TransientNotice::failure(
                    Raised::Asked,
                    format!(
                        "Publishing {branch} took too long and was stopped. Push it {instead}, then create the pull request."
                    ),
                    cause,
                )
            }
            Self::NotPublished {
                branch,
                why:
                    NotPublished::Unknown {
                        cause,
                        timed_out: false,
                    },
                ..
            } => TransientNotice::failure(
                Raised::Asked,
                format!(
                    "Couldn't tell whether {branch} was published. No pull request was created, so you can safely try again."
                ),
                cause,
            ),
            Self::BranchChanged { branch } => TransientNotice::warning(
                Raised::Asked,
                format!(
                    "{branch} has changed since this was shown, so no pull request was created. Your title and description are kept, so check what this sends and try again."
                ),
            ),
            Self::BranchUnread { branch, cause } => TransientNotice::failure(
                Raised::Asked,
                format!(
                    "Couldn't check {branch} for new commits, so no pull request was created. Your title and description are kept, so you can try again."
                ),
                cause,
            ),
        }
    }
}

/// What `gh` said when it created no pull request: what GitHub refused, with
/// what to do about it. Exit status 4 is how it says it isn't signed in,
/// which only signing in fixes.
pub(super) fn not_created_notice(failure: &crate::process::ProcessFailure) -> TransientNotice {
    use crate::github::CreationRefusal;
    if let Some(refusal) = CreationRefusal::of(failure) {
        let message = match refusal {
            CreationRefusal::AlreadyOpen { url: Some(url) } => {
                format!("Your text is kept. This branch already has an open pull request: {url}")
            }
            CreationRefusal::AlreadyOpen { url: None } => {
                "Your text is kept. This branch already has an open pull request. Refresh to see it.".into()
            }
            CreationRefusal::HeadMissing => "GitHub doesn't have this head branch. Check its name, or publish it from Changes, then try again.".into(),
            CreationRefusal::BaseMissing => {
                "GitHub doesn't have this base branch. Check its name, then try again.".into()
            }
            CreationRefusal::NothingToMerge => "The head branch has no commits that the base doesn't have. Commit and push your changes, then try again.".into(),
            CreationRefusal::NotAllowed => {
                "This GitHub sign-in isn't allowed to create pull requests here. Check its access.".into()
            }
        };
        return TransientNotice::failure(Raised::Asked, message, failure);
    }
    if failure.exit_code == Some(4) {
        TransientNotice::failure(
            Raised::Asked,
            "Couldn't create the pull request because the GitHub CLI isn't signed in. Run gh auth login, then try again. Your title and description are kept.",
            failure,
        )
    } else {
        PullRequestNotSent::Refused(failure.to_string()).notice()
    }
}

/// [`not_created_notice`] once `branch` was published for the pull request.
/// GitHub can take a moment to find a branch it was just sent.
pub(super) fn published_not_created_notice(
    branch: &str,
    failure: &crate::process::ProcessFailure,
) -> TransientNotice {
    use crate::github::CreationRefusal;
    let notice = if CreationRefusal::of(failure) == Some(CreationRefusal::HeadMissing) {
        TransientNotice::failure(
            Raised::Asked,
            "GitHub didn't find the branch yet. Wait a moment, then try again.",
            failure,
        )
    } else {
        not_created_notice(failure)
    };
    though_published(branch, notice)
}

/// `notice`, of why there is no pull request, once `branch` was published for
/// it.
pub(super) fn though_published(branch: &str, mut notice: TransientNotice) -> TransientNotice {
    let why = notice
        .message
        .strip_prefix(NOT_CREATED)
        .unwrap_or(&notice.message);
    notice.message =
        format!("{branch} is on GitHub now, but the pull request wasn't created. {why}");
    notice
}

/// Runs `create` once its branch is `ready`: a push that failed, or a branch
/// that may have more to send, ends it before GitHub is asked.
pub(super) async fn create_once(
    ready: Result<(), PullRequestNotSent>,
    create: impl FnOnce() -> Result<PullRequestCreationOutcome, PullRequestNotSent> + Send + 'static,
) -> Result<PullRequestCreationOutcome, PullRequestNotSent> {
    ready?;
    joined_creation(tokio::task::spawn_blocking(create).await)
}

/// The creator's result once its worker is joined. A worker that panicked
/// doesn't prove that gh made no mutation, so its outcome is unknown.
fn joined_creation(
    joined: Result<Result<PullRequestCreationOutcome, PullRequestNotSent>, impl std::fmt::Display>,
) -> Result<PullRequestCreationOutcome, PullRequestNotSent> {
    joined.unwrap_or_else(|error| {
        Ok(PullRequestCreationOutcome::OutcomeUnknown {
            failure: crate::process::process_failure(
                &crate::process::CommandSpec::new("gh"),
                crate::process::ProcessFailureKind::Io,
                &format!("pull request creator join failed: {error}"),
                true,
            ),
        })
    })
}

/// What a pull request whose creation may have reached GitHub says: check
/// before creating it again, so it isn't created twice.
pub(super) const PULL_REQUEST_OUTCOME_UNKNOWN: &str = "GitHub may or may not have created the pull request. Check GitHub before creating it again, so it isn't created twice.";

/// A pull request the dialog can't send as written: what to change, with the
/// check that refused it beneath.
fn pull_request_refused(error: &crate::github_identity::GitHubValidationError) -> TransientNotice {
    use crate::github_identity::GitHubValidationError;
    let message = match error {
        GitHubValidationError::InvalidField { field: "title", .. } => {
            "The pull request needs a title on a single line, without special characters."
        }
        GitHubValidationError::InvalidField { field: "body", .. } => {
            "The description contains a character GitHub can't take. Remove it and try again."
        }
        GitHubValidationError::InvalidField {
            field: "base" | "head",
            ..
        } => "The pull request's branches can't be used. Choose its branches again.",
        _ => {
            "This project's GitHub details can't be used. Refresh, then reopen Create pull request."
        }
    };
    TransientNotice::failure(Raised::Asked, message, error)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        accessible_nodes, headless_renderer, pull_request_test_app, task_focuses_from,
    };
    use super::*;
    use crate::{
        pull_request_review::{Action, test_support as review},
        repository::ChangeKind,
    };

    fn pane(app: &Cagents, card: CardId) -> &PullRequestPane {
        match app.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => pane,
            _ => panic!("a pull request pane"),
        }
    }

    /// Opens pull request 7, which changes `a.rs` and `b.rs`, in a pane of
    /// its own.
    fn open_review(app: &mut Cagents) -> CardId {
        open_review_listing(app, &[])
    }

    /// [`open_review`], where GitHub has said that `unviewed` aren't viewed.
    fn open_review_listing(app: &mut Cagents, unviewed: &[&str]) -> CardId {
        let (card, _) = app.add_pull_requests_card("/repo".into());
        let action = Action::Select(7);
        drop(app.update(Message::PullRequestReview { card, action }));
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        let files = ["a.rs", "b.rs"].map(|file| review::entry(file, ChangeKind::Modified));
        let marks = unviewed.iter().map(|file| review::remote_file(file, false));
        let mut loaded = review::loaded(files.into(), marks.collect());
        loaded.pull_request = review::pull_request(7);
        loaded.range.number = 7;
        review::finish_load(&mut pane.review, loaded);
        pane.review.describe_now(
            "Reads it once.\n\n## Testing\n\nRan it. Twice.\n\n```sh\nmise run test\n```",
        );
        card
    }

    #[test]
    fn a_tab_says_where_its_pull_request_pane_is() {
        use pull_request_review::issues::Action as Issues;
        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        let title = pane(&app, card)
            .review
            .target()
            .expect("an open pull request")
            .pull_request
            .title
            .clone();
        assert!(!title.is_empty());
        let named = |app: &Cagents| app.card_chrome[&card].tab_title().to_owned();
        let go = |app: &mut Cagents, action| {
            drop(app.update(Message::PullRequestReview { card, action }));
        };
        assert_eq!(named(&app), title);
        go(&mut app, Action::Close);
        assert_eq!(named(&app), "Pull requests");
        go(&mut app, Action::Issues(Issues::Show(true)));
        assert_eq!(named(&app), "Issues");
        go(&mut app, Action::Issues(Issues::Show(false)));
        assert_eq!(named(&app), "Pull requests");

        // A name someone gave the pane stays.
        app.chrome_ui.user_titles.insert(card, "Reviews".into());
        go(&mut app, Action::Select(7));
        assert_eq!(named(&app), "Reviews");
        app.chrome_ui.user_titles.remove(&card);
        drop(app.sync_chrome());
        assert_eq!(named(&app), title);
    }

    #[test]
    fn marks_refused_after_the_pane_closed_are_said() {
        use pull_request_review::ViewedOutcome;
        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        app.cards.remove(&card);
        app.notices.clear();
        let answered = |outcome| Message::PullRequestReview {
            card,
            action: Action::ViewedApplied {
                sending: 1,
                number: 7,
                results: vec![(review::path("a.rs"), true, outcome)],
            },
        };
        drop(app.update(answered(ViewedOutcome::Applied)));
        assert!(app.notices.is_empty());
        let refused = ViewedOutcome::NotApplied("GitHub refused.".into());
        drop(app.update(answered(refused)));
        let said: Vec<_> = (app.notices.recent())
            .map(|entry| entry.notice.message.as_str())
            .collect();
        assert_eq!(
            said,
            ["Pull request #7: Could not mark a.rs as viewed. GitHub refused."]
        );
    }

    /// The pull requests around the open one open from the keyboard.
    #[test]
    fn a_step_opens_the_pull_request_beside_the_open_one() {
        use workspace_widget::GlobalShortcut::{ReviewNextPullRequest, ReviewPreviousPullRequest};
        let (mut app, _) = pull_request_test_app(&[9, 7, 5]);
        let card = open_review(&mut app);
        let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        review::list(&mut open.review, &[9, 7, 5]);
        let step = |app: &mut Cagents, command| {
            drop(app.run_workspace_command(command, keyboard::Modifiers::empty()));
            let target = pane(app, card).review.target();
            target.map(|target| target.pull_request.number)
        };
        assert_eq!(step(&mut app, ReviewNextPullRequest), Some(5));
        assert_eq!(step(&mut app, ReviewPreviousPullRequest), Some(7));
        assert_eq!(step(&mut app, ReviewPreviousPullRequest), Some(9));
        assert!(app.status.is_none());
        assert_eq!(step(&mut app, ReviewPreviousPullRequest), Some(9));
        let said = app.status.as_ref().expect("the list's start says so");
        assert_eq!(said.message, "That’s the first pull request in the list.");
    }

    /// Opened from the candidates, a pull request goes on to the next one
    /// there, until the pane's own list is gone back to.
    #[test]
    fn a_step_goes_through_the_candidates_a_pull_request_was_opened_from() {
        use crate::pull_request_review::discussion_ui::Action as Discussion;
        use crate::work::{Board, Column, Item, ItemKey, PullRequestState};
        use iced::widget::text_editor;
        // GitHub's last answer didn't have 9, which is listed all the same.
        let (mut app, _) = pull_request_test_app(&[8, 7, 5]);
        drop(app.open_candidates(None));
        // Listed by when each was touched last, which isn't by number, and
        // one branch has no pull request.
        let items = [Some(5), None, Some(9), Some(7)].into_iter().zip(1..);
        let items = items.map(|(number, place)| Item {
            project: "/repo".into(),
            project_name: "project".into(),
            key: ItemKey::Branch(format!("topic-{place}")),
            branch: Some(format!("topic-{place}")),
            worktree: None,
            head: None,
            comparison: Some(crate::work::Comparison {
                base: "origin/main".into(),
                ahead: 1,
                behind: 0,
            }),
            dirty: None,
            pull_request: number.map(|number| crate::work::PullRequest {
                number,
                title: format!("Change {number}"),
                url: format!("https://github.com/o/r/pull/{number}"),
                state: PullRequestState::Open,
                draft: false,
                head_oid: "a".repeat(40),
                contains_local_head: true,
                checks: None,
                review: None,
                updated_at: format!("2026-12-01T00:00:0{}Z", 9 - place),
                read: None,
                size: None,
                created_at: None,
                mergeable: None,
            }),
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: Column::InReview,
            derived: Column::InReview,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
        });
        let board = Board {
            generated_at_unix_ms: 1_000,
            stale_after_days: 7,
            projects: vec![crate::work::Project {
                repository: "/repo".into(),
                name: "project".into(),
                root: Some("/repo".into()),
                base: Some("origin/main".into()),
                scanned_at_unix_ms: Some(1_000),
                scan_error: None,
                forge: crate::work::Forge::NotGitHub,
            }],
            items: items.collect(),
            linear_unavailable: None,
        };
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(crate::work_ui::Action::Watched(
            generation,
            crate::work_ui::Watch::Board {
                version: crate::work_ui::BoardVersion {
                    daemon: Arc::new(crate::model::DaemonRun::from(
                        crate::model::HostSessionProof {
                            host_session_id: crate::model::HostSessionId::new("host"),
                            boot_id: crate::model::BootId::new("boot"),
                            host_incarnation: crate::model::HostIncarnation::new("one"),
                        },
                    )),
                    revision: 1,
                },
                board: Arc::new(board),
                first: true,
            },
        )));
        let ticket = app.candidates_ui.reading_ticket().expect("a read");
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );

        let first = crate::work_ui::CardRef {
            project: "/repo".into(),
            key: ItemKey::Branch("topic-1".into()),
        };
        let open_first = crate::candidates_ui::Action::Click(first);
        drop(app.update_candidates_ui(open_first.clone()));
        let card = app.pull_requests_card(Path::new("/repo")).unwrap();
        let shown = |app: &Cagents| {
            let review = &pane(app, card).review;
            [5, 7, 8, 9]
                .into_iter()
                .find(|number| review.is_on(*number))
        };
        assert_eq!(shown(&app), Some(5));
        let step = |app: &mut Cagents, forward| {
            app.status = None;
            drop(app.step_pull_request(card, forward));
            let said = app.status.as_ref().map(|notice| notice.message.clone());
            (shown(app), said)
        };
        assert_eq!(step(&mut app, true), (Some(9), None));
        assert_eq!(step(&mut app, true), (Some(7), None));
        let last = "That’s the last pull request in Candidates.";
        assert_eq!(step(&mut app, true), (Some(7), Some(last.into())));
        assert_eq!(step(&mut app, false), (Some(9), None));

        // So does Enter in the box beneath, once with what was written there
        // on its way to an agent. It comes back if it didn't arrive.
        let answer = |app: &mut Cagents, action| {
            // As the drawn box says it.
            let action = pane(app, card).review.review_action(action);
            drop(app.update(Message::PullRequestReview { card, action }));
        };
        let load = |app: &mut Cagents, number| {
            let mut loaded = review::loaded(Vec::new(), Vec::new());
            loaded.pull_request = review::pull_request(number);
            loaded.range.number = number;
            let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
                panic!("a pull request pane");
            };
            review::finish_load(&mut open.review, loaded);
        };
        assert_eq!(step(&mut app, false), (Some(5), None));
        // The box has the keyboard while the pull request loads.
        let boxed = pane(&app, card).review.triage_id().cloned();
        assert_eq!(boxed, Some(app.card_keyboard_focus(card)));
        load(&mut app, 5);
        answer(&mut app, Discussion::Send);
        assert_eq!(shown(&app), Some(9));
        assert!(app.candidates_ui.unsent_comments().is_empty());

        assert_eq!(step(&mut app, false), (Some(5), None));
        load(&mut app, 5);
        let written = text_editor::Edit::Paste(Arc::new("Split this".to_owned()));
        let written = text_editor::Action::Edit(written);
        answer(&mut app, Discussion::CommentBox(written));
        answer(&mut app, Discussion::Send);
        assert_eq!(shown(&app), Some(9));
        let sent = app.candidates_ui.unsent_comments();
        assert_eq!(sent[0].text, "Split this");
        drop(app.update(Message::CommentAnswered {
            comment: sent[0].id,
            result: Err(crate::candidates::CommentOutcome::NotSent(
                "No agent.".into(),
            )),
        }));
        assert_eq!(step(&mut app, false), (Some(5), None));
        load(&mut app, 5);
        answer(&mut app, Discussion::TurnPage { forward: true });
        assert_eq!(pane(&app, card).review.answer_text(), "Split this");
        assert_eq!(app.candidates_ui.unsent_comments().len(), 1);

        // Taken out of the box, or sent again from there, it stays away.
        let select = text_editor::Action::SelectAll;
        answer(&mut app, Discussion::CommentBox(select));
        let delete = text_editor::Action::Edit(text_editor::Edit::Delete);
        answer(&mut app, Discussion::CommentBox(delete));
        assert_eq!(pane(&app, card).review.answer_text(), "");
        assert!(app.candidates_ui.unsent_comments().is_empty());
        assert_eq!(step(&mut app, true), (Some(9), None));

        // Come back to from anywhere else, it is still one of the candidates.
        // One opened in its place from there isn't.
        let project = app.sidebar_model.projects[0].id;
        for (number, from_candidates) in [(9, Some(9)), (8, None), (9, None)] {
            drop(app.review_pull_request(project, number, false));
            assert_eq!(shown(&app), Some(number));
            assert_eq!(pane(&app, card).from_candidates, from_candidates);
        }

        // Back in the pane's own list, the next is that list's.
        let mut send = |action| drop(app.update(Message::PullRequestReview { card, action }));
        send(Action::Close);
        send(Action::Select(7));
        let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        review::list(&mut open.review, &[9, 8, 7, 5]);
        assert_eq!(step(&mut app, true), (Some(5), None));

        // So it is once the candidates are closed.
        drop(app.update_candidates_ui(open_first));
        app.candidates_ui.reset();
        assert_eq!(step(&mut app, false), (Some(7), None));
    }

    /// What is chosen on one description holds for them all, the ones opened
    /// later and in other windows included.
    #[test]
    fn opening_every_section_is_remembered_for_every_description() {
        let is_open = |app: &Cagents, card| pane(app, card).review.sections_open();
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _) = pull_request_test_app(&[7]);
        app.settings_path = Some(directory.path().join("settings.toml"));
        app.settings_write_blocked = false;
        let (chosen, other) = (open_review(&mut app), open_review(&mut app));
        assert_eq!(is_open(&app, chosen), Some(false));
        let saves = app.settings_persistence.save_generation;

        let action = Action::SetDescriptionsOpen(true);
        drop(app.update(Message::PullRequestReview {
            card: chosen,
            action,
        }));
        assert!(app.settings.expand_description_sections);
        assert!(app.settings_persistence.save_generation > saves);
        let later = open_review(&mut app);
        for card in [chosen, other, later] {
            assert_eq!(is_open(&app, card), Some(true));
        }

        let previous = app.settings.clone();
        app.settings.expand_description_sections = false;
        drop(app.synchronize_settings(&previous));
        assert_eq!(is_open(&app, other), Some(false));
    }

    /// Whatever its pane showed of it before, opening a pull request shows
    /// its description, and reviewing it the first file not viewed.
    #[test]
    fn a_pull_request_opens_on_its_description_or_its_changes() {
        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        let project = app.sidebar_model.projects[0].id;
        for (changes, file) in [(true, Some("a.rs")), (false, None)] {
            drop(app.review_pull_request(project, 7, changes));
            let selected = pane(&app, card).review.selected();
            assert_eq!(selected.map(|path| path.display()).as_deref(), file);
        }
    }

    /// Find opens and closes over the file a review shows, as it does in a file
    /// pane, and leaves the description alone.
    #[test]
    fn find_in_pane_searches_the_file_under_review() {
        use workspace_widget::GlobalShortcut::FindInPane;
        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        app.workspace.focus(card).unwrap();
        let send = |app: &mut Cagents, action| {
            drop(app.update(Message::PullRequestReview { card, action }));
        };
        drop(app.run_workspace_command(FindInPane, keyboard::Modifiers::empty()));
        assert!(!pane(&app, card).runtime.find_is_open());

        send(
            &mut app,
            Action::SelectFile(RepoPath::parse("a.rs").unwrap()),
        );
        let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        repository_widget::test_support::finish_comparison(
            &mut shown.runtime,
            "needle\nold\n",
            "needle\nnew needle\n",
        );
        drop(app.run_workspace_command(FindInPane, keyboard::Modifiers::empty()));
        assert!(pane(&app, card).runtime.find_is_open());
        assert_eq!(app.focused_repository_card_with_find(), Some(card));

        // It goes along to the next file, until Escape closes it.
        send(&mut app, Action::NextFile);
        assert_eq!(app.focused_repository_card_with_find(), Some(card));
        assert_eq!(
            app.card_keyboard_focus(card),
            repository_widget::find_focus_id(card)
        );
        drop(app.update(Message::Repository(RepositoryAction::CloseFind { card })));
        assert_eq!(app.focused_repository_card_with_find(), None);

        // The description has no strip for Escape to close.
        send(&mut app, Action::ShowDescription(7));
        assert_eq!(app.focused_repository_card_with_find(), None);
        assert_eq!(app.focused_findable_repository_card(), None);
    }

    /// Enter on a file's row goes on to its diff once that is drawn, and
    /// Escape there comes back to the row.
    #[test]
    fn a_file_opened_with_a_key_takes_the_keyboard_and_gives_it_back() {
        let (mut app, _) = pull_request_test_app(&[7]);
        drop(app.workspace.resize_viewport(3000.0));
        let card = open_review(&mut app);
        app.workspace.focus(card).unwrap();
        assert!(app.return_to_file_row().is_none());

        let action = Action::SelectFile(RepoPath::parse("a.rs").unwrap());
        drop(app.update(Message::PullRequestReview { card, action }));
        let owed = |app: &Cagents| pane(app, card).opened_file.map(|opened| opened.owed);
        assert_eq!(owed(&app), Some(true), "the diff is still loading");
        let title = app.card_header_widget_id(card);
        let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        repository_widget::test_support::finish_comparison(&mut shown.runtime, "old\n", "new\n");
        let diff = repository_widget::diff_focus_id(card);
        assert_eq!(app.card_keyboard_focus(card), diff);
        let handed = app.settle_opened_file();
        assert_eq!(task_focuses_from(handed, &diff, &title), (true, false));
        assert_eq!(owed(&app), Some(false));

        // Escape on a control of the toolbar isn't about the file.
        escape_on(&mut app, None);
        assert_eq!(owed(&app), Some(false));
        escape_on(&mut app, Some(card));
        assert_eq!(owed(&app), None);
        assert!(app.return_to_file_row().is_none(), "it is on the row now");
    }

    /// Undo of a comment on another file opens that file. The comment takes the
    /// keyboard once it is drawn, so nothing else may hold it until then.
    #[test]
    fn a_comment_taken_up_in_another_file_takes_the_keyboard_there() {
        use cosmic::iced::widget::text_editor::{Action as Type, Edit};
        use pull_request_review::discussion_ui::Action as Discussion;

        let (mut app, _) = pull_request_test_app(&[7]);
        drop(app.workspace.resize_viewport(3000.0));
        let card = open_review(&mut app);
        app.workspace.focus(card).unwrap();
        let send = |app: &mut Cagents, action| {
            drop(app.update(Message::PullRequestReview { card, action }));
        };
        let select = |file| Action::SelectFile(RepoPath::parse(file).unwrap());
        send(&mut app, select("a.rs"));
        for action in [
            Discussion::BeginFile("a.rs".into()),
            Discussion::Composer(Type::Edit(Edit::Insert('?'))),
            Discussion::Cancel,
        ] {
            send(&mut app, Action::Discussion(action));
        }
        send(&mut app, select("b.rs"));
        let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        shown.opened_file = None;

        send(&mut app, Action::Discussion(Discussion::Undo));
        let shown = pane(&app, card);
        assert_eq!(
            shown.review.selected(),
            RepoPath::parse("a.rs").ok().as_ref()
        );
        assert!(
            shown.opened_file.is_none(),
            "neither the title nor the diff"
        );
        let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        assert_eq!(shown.review.changes_read(card, &shown.runtime).units(), 0);
        repository_widget::test_support::finish_comparison(&mut shown.runtime, "old\n", "new\n");
        assert_ne!(shown.review.changes_read(card, &shown.runtime).units(), 0);
    }

    /// A step to another file closes a comment nothing is written in. The
    /// keyboard goes from its box to that file's diff, or from the first file
    /// to the title over the description.
    #[test]
    fn a_step_out_of_an_empty_comment_takes_the_keyboard_along() {
        use pull_request_review::discussion_ui::Action as Discussion;

        let steps = [
            (Action::NextChange, Some("b.rs")),
            (Action::NextFile, Some("b.rs")),
            (Action::NextUnviewed, Some("b.rs")),
            (Action::MarkViewedAndAdvance, Some("b.rs")),
            (Action::PreviousFile, None),
        ];
        let steps = steps
            .iter()
            .flat_map(|step| [true, false].map(|comments| (step, comments)));
        for ((step, leads_to), comments) in steps {
            let (mut app, _) = pull_request_test_app(&[7]);
            drop(app.workspace.resize_viewport(3000.0));
            let card = open_review_listing(&mut app, &["a.rs", "b.rs"]);
            app.workspace.focus(card).unwrap();
            let action = Action::SelectFile(RepoPath::parse("a.rs").unwrap());
            drop(app.update(Message::PullRequestReview { card, action }));
            let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
                panic!("a pull request pane");
            };
            repository_widget::test_support::finish_comparison(
                &mut shown.runtime,
                "old\n",
                "new\n",
            );
            shown.opened_file = None;
            if comments {
                let action = Action::Discussion(Discussion::BeginFile("a.rs".into()));
                drop(app.update(Message::PullRequestReview { card, action }));
            }
            let action = step.clone();
            drop(app.update(Message::PullRequestReview { card, action }));
            let shown = pane(&app, card);
            let selected = shown.review.selected().map(|path| path.display());
            assert_eq!(selected.as_deref(), *leads_to, "{step:?}");
            // Without a comment the keyboard stays where it was.
            let owed = shown.opened_file.map(|opened| opened.owed);
            assert_eq!(owed, comments.then_some(true), "{step:?}");
        }
    }

    /// Presses Escape on a control in `pane`, or outside every pane, as the
    /// window delivers it.
    fn escape_on(app: &mut Cagents, pane: Option<CardId>) {
        use cosmic::iced::advanced::widget::{Tree, operation::focusable};
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};

        let escape = super::super::tests::KeyPress::named(keyboard::key::Named::Escape);
        let control = widget::Id::new("the control in use");
        let button: Element<'_, ()> = widget::button::text("Press")
            .id(control.clone())
            .on_press(())
            .into();
        let button = match pane {
            Some(card) => {
                widget::id_container(button, workspace_widget::card_widget_id(card)).into()
            }
            None => button,
        };
        let mut window = crate::input_trace::observe(button, &app.input_focus.input_trace);
        let renderer = headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(300.0, 300.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        window.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focusable::focus::<()>(control),
        );
        window.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(escape.clone().event()),
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        drop(app.update(escape.message(false)));
    }

    /// Each pane gives the keyboard back to its own list, whatever was opened
    /// in another since.
    #[test]
    fn two_panes_each_return_to_their_own_file_row() {
        let (mut app, _) = pull_request_test_app(&[7]);
        drop(app.workspace.resize_viewport(3000.0));
        let cards = [open_review(&mut app), open_review(&mut app)];
        // A pane still sliding in is too narrow to show its files.
        app.workspace.tick(std::time::Duration::from_secs(1));
        for card in cards {
            app.workspace.focus(card).unwrap();
            let action = Action::SelectFile(RepoPath::parse("a.rs").unwrap());
            drop(app.update(Message::PullRequestReview { card, action }));
        }
        let owed =
            |app: &Cagents| cards.map(|card| pane(app, card).opened_file.map(|opened| opened.owed));
        assert_eq!(owed(&app), [Some(false), Some(true)]);
        for card in cards {
            app.workspace.focus(card).unwrap();
            assert!(app.return_to_file_row().is_some());
            assert!(app.return_to_file_row().is_none(), "it returns once");
        }
    }

    /// The keys and the toolbar both go on from a file's last change to the next
    /// file, and holding the key stops at the file's end.
    #[test]
    fn a_step_past_a_files_changes_goes_to_the_next_file_under_review() {
        use super::super::tests::{KeyPress, pane_command_modifiers};

        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        app.workspace.focus(card).unwrap();
        let read = |app: &mut Cagents| {
            let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
                panic!("a pull request pane");
            };
            repository_widget::test_support::finish_comparison(&mut open.runtime, "old\n", "new\n");
        };
        let press = |character: &str, repeat: bool| {
            KeyPress::character(character)
                .modifiers(pane_command_modifiers())
                .repeat(repeat)
                .message(false)
        };
        let shown = |app: &Cagents| {
            let path = pane(app, card).review.selected()?;
            Some(path.display().into_owned())
        };
        let action = Action::SelectFile(RepoPath::parse("a.rs").unwrap());
        drop(app.update(Message::PullRequestReview { card, action }));
        read(&mut app);
        let button = |forward| {
            Message::Repository(if forward {
                RepositoryAction::NextChange { card }
            } else {
                RepositoryAction::PreviousChange { card }
            })
        };
        for (message, shows) in [
            (press("j", true), "a.rs"),
            (press("j", false), "b.rs"),
            (press("k", true), "b.rs"),
            (press("k", false), "a.rs"),
            (button(true), "b.rs"),
            (button(false), "a.rs"),
        ] {
            let before = shown(&app);
            drop(app.update(message));
            assert_eq!(shown(&app).as_deref(), Some(shows));
            if shown(&app) != before {
                read(&mut app);
            }
        }
    }

    /// What a refresh brings under a pane left open is read once the person
    /// does something there.
    #[test]
    fn a_pull_request_is_read_when_the_person_looks_at_it() {
        let (mut app, _) = pull_request_test_app(&[7]);
        app.refresh_ui.focused = true;
        drop(app.workspace.resize_viewport(3000.0));
        let card = open_review(&mut app);
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        let act = |app: &mut Cagents, action| {
            drop(app.apply_pull_request_review(card, action));
            let read = pane(app, card).read.as_ref();
            read.map(|(_, commit)| commit.clone())
        };
        let commit = |letter: &str| Some(letter.repeat(40));
        assert_eq!(act(&mut app, Action::DismissNotice), commit("a"));

        let files = ["a.rs", "b.rs"].map(|file| review::entry(file, ChangeKind::Modified));
        let mut pushed = review::loaded(files.into(), Vec::new());
        pushed.pull_request = review::pull_request(7);
        pushed.range.number = 7;
        pushed.range.head = crate::repository::Oid::parse("d".repeat(40)).unwrap();
        pushed.context.head_oid = "d".repeat(40);
        let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        review::finish_load(&mut open.review, pushed);
        assert_eq!(act(&mut app, Action::DismissNotice), commit("a"));
        assert_eq!(act(&mut app, Action::NextFile), commit("d"));
    }

    #[test]
    fn answering_a_pull_request_is_looking_at_it_and_a_reply_from_github_is_not() {
        use crate::pull_request_review::{
            discussion::Outcome, discussion_ui::Action as Discussion,
        };
        let fenced = |action| {
            Action::Discussion(Discussion::Fenced {
                generation: 1,
                authority_revision: 1,
                action: Box::new(action),
            })
        };
        assert!(attends(&fenced(Discussion::PostComment)));
        assert!(attends(&Action::Discussion(Discussion::ConfirmSubmit)));
        assert!(attends(&Action::Refresh));
        assert!(!attends(&Action::RefreshIfDue(std::time::Instant::now())));
        assert!(!attends(&fenced(Discussion::Finished {
            generation: 1,
            outcome: Outcome::Unknown(String::new()),
        })));
    }

    /// What a review says is above what is on show while its files are
    /// hidden, a file's changes included, and only once.
    #[test]
    fn a_review_says_what_it_has_to_with_its_files_hidden() {
        for file in [None, Some("a.rs")] {
            for collapsed in [true, false] {
                let (mut app, _) = pull_request_test_app(&[7]);
                let card = open_review(&mut app);
                if let Some(file) = file {
                    let action = Action::SelectFile(RepoPath::parse(file).unwrap());
                    drop(app.update(Message::PullRequestReview { card, action }));
                }
                drop(app.update(Message::ReviewFilePanelToggle { card, collapsed }));
                let Some(CardRuntime::PullRequests(open)) = app.cards.get_mut(&card) else {
                    panic!("a pull request pane");
                };
                pull_request_review::discussion_ui::test_support::unconfirm(&mut open.review);
                let nodes = accessible_nodes(
                    &mut app.pull_request_card_view(card, pane(&app, card)),
                    &headless_renderer(),
                    iced::Size::new(900.0, 900.0),
                );
                let answers = nodes
                    .iter()
                    .filter(|node| {
                        node.node().role() == iced_accessibility::accesskit::Role::Button
                            && node.node().label() == Some("It's there")
                    })
                    .count();
                assert_eq!(answers, 1, "{file:?}, hidden: {collapsed}");
            }
        }
    }

    /// Beside its files a narrow card has no room to read, so they make way for
    /// what is chosen there.
    #[test]
    fn the_files_of_a_narrow_card_fold_away_once_one_is_chosen() {
        for (width, folds) in [(500.0, true), (3000.0, false)] {
            let (mut app, _) = pull_request_test_app(&[7]);
            drop(app.workspace.resize_viewport(width));
            let card = open_review(&mut app);
            let shown = |app: &Cagents| app.pull_request_side_shown(card, pane(app, card));
            let choose = |app: &mut Cagents, file: &str| {
                let action = Action::SelectFile(RepoPath::parse(file).unwrap());
                drop(app.update(Message::PullRequestReview { card, action }));
            };
            assert!(!shown(&app), "the conversation has the whole card");
            let show = Message::ReviewFilePanelToggle {
                card,
                collapsed: false,
            };
            choose(&mut app, "a.rs");
            assert_eq!(shown(&app), !folds, "the file has the room");

            // Beside a diff they were asked for on purpose.
            drop(app.update(show.clone()));
            choose(&mut app, "b.rs");
            assert!(shown(&app));
            let action = Action::ShowDescription(7);
            drop(app.update(Message::PullRequestReview { card, action }));
            assert!(!shown(&app), "the conversation has it again");
            choose(&mut app, "a.rs");
            assert_eq!(shown(&app), !folds, "as before they were asked for");
        }
    }

    /// A pull request the dialog can't send says what to change; the check's
    /// field name stays in the details.
    #[test]
    fn a_refused_pull_request_says_what_to_change() {
        let error = crate::github_identity::GitHubValidationError::InvalidField {
            field: "title",
            reason: "must be non-empty and contain no control characters".into(),
        };
        let notice = pull_request_refused(&error);
        assert_eq!(
            notice.message,
            "The pull request needs a title on a single line, without special characters."
        );
        assert_eq!(notice.details, Some(error.to_string()));
    }

    /// A creator that died may already have run gh, so creating the pull
    /// request again is something to check first, not to invite.
    #[test]
    fn a_failed_creator_leaves_the_outcome_unknown() {
        match joined_creation(Err("task 7 panicked")) {
            Ok(PullRequestCreationOutcome::OutcomeUnknown { failure }) => {
                assert!(failure.started);
                assert!(failure.to_string().contains("task 7 panicked"), "{failure}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Only what never reached GitHub invites trying again; an outdated
    /// device leads with updating it.
    #[test]
    fn a_pull_request_that_was_never_sent_says_what_to_do() {
        let refused = PullRequestNotSent::Refused("rate limited until 12:00".into()).notice();
        assert!(
            refused.message.ends_with("so you can try again."),
            "{}",
            refused.message
        );
        assert_eq!(refused.details.as_deref(), Some("rate limited until 12:00"));

        let signed_out_failure = || {
            let mut failure = crate::process::process_failure(
                &crate::process::CommandSpec::new("gh"),
                crate::process::ProcessFailureKind::Exit,
                "authentication required",
                true,
            );
            failure.exit_code = Some(4);
            failure
        };
        let signed_out = not_created_notice(&signed_out_failure());
        assert!(
            signed_out.message.contains("Run gh auth login"),
            "{}",
            signed_out.message
        );
        assert!(
            !not_created_notice(&crate::process::process_failure(
                &crate::process::CommandSpec::new("gh"),
                crate::process::ProcessFailureKind::Spawn,
                "gh not found",
                false,
            ))
            .message
            .contains("gh auth login")
        );

        let mut refused = signed_out_failure();
        refused.exit_code = Some(1);
        for (stderr, says) in [
            (
                "a pull request for branch \"topic\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/7\n",
                "already has an open pull request: https://github.com/o/r/pull/7",
            ),
            (
                "pull request create failed: GraphQL: Head ref must be a branch (createPullRequest)",
                "publish it from Changes",
            ),
        ] {
            refused.stderr = stderr.into();
            let notice = not_created_notice(&refused);
            assert!(notice.message.contains(says), "{}", notice.message);
            assert!(notice.details.is_some(), "gh's own words stay beneath");
        }

        let outdated = PullRequestNotSent::DeviceOutdated(None).notice();
        assert_eq!(
            outdated.message,
            "The device this project is on has an older cagents that can't create pull requests from here. Update it, then try again."
        );
    }

    /// Runs `event` through `app.input_focus.input_trace` while `content`'s
    /// `control` has focus, then delivers the uncaptured key to `app`.
    fn observe_key_on(
        app: &mut Cagents,
        content: Element<'_, ()>,
        control: widget::Id,
        press: super::super::tests::KeyPress,
    ) {
        use cosmic::iced::advanced::widget::{Tree, operation::focusable};
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};

        let mut window = crate::input_trace::observe(content, &app.input_focus.input_trace);
        let renderer = headless_renderer();
        let viewport = iced::Rectangle::with_size(iced::Size::new(300.0, 300.0));
        let mut tree = Tree::new(&window);
        let node = window.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        window.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut focusable::focus::<()>(control),
        );
        let event = press.clone().event();
        window.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(event),
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        drop(app.update(press.message(false)));
    }

    /// Drives immediate `Message` outputs returned by `task` back into `app`.
    fn pump_messages(app: &mut Cagents, task: Task<Message>) {
        use cosmic::iced::futures::{FutureExt, StreamExt};

        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        while let Some(Some(action)) = stream.next().now_or_never() {
            if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                drop(app.update(message));
            }
        }
    }

    /// Ctrl+= / Ctrl+- / Ctrl+0 zoom the diff font and row height when a
    /// repository diff pane has focus, and leave focused text inputs alone.
    #[test]
    fn repository_diff_pane_zooms_font_without_hijacking_inputs() {
        use super::super::tests::KeyPress;

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let mut runtime = RepositoryRuntime::shown_diff_fixture(card);
        let before = "first\n1\n2\n3\n4\n5\n6\n7\n8\nlast\n";
        let after = "FIRST\n1\n2\n3\n4\n5\n6\n7\n8\nLAST\n";
        repository_widget::test_support::finish_comparison(&mut runtime, before, after);
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));

        let metrics = |app: &Cagents| {
            let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
                panic!("a repository pane");
            };
            repository_widget::test_support::diff_font_and_row_height(runtime)
        };
        let zoom_in = || {
            KeyPress::character("=")
                .code(keyboard::key::Code::Equal)
                .modifiers(keyboard::Modifiers::COMMAND)
        };
        let zoom_out = || {
            KeyPress::character("-")
                .code(keyboard::key::Code::Minus)
                .modifiers(keyboard::Modifiers::COMMAND)
        };
        let zoom_reset = || {
            KeyPress::character("0")
                .code(keyboard::key::Code::Digit0)
                .modifiers(keyboard::Modifiers::COMMAND)
        };

        let (base_size, base_height) = metrics(&app);
        let ratio = base_height / base_size;

        // Zoom in scales both diff font size and laid-out row height.
        drop(app.update(zoom_in().message(false)));
        let (larger, larger_height) = metrics(&app);
        assert_eq!(larger, base_size + 1.0);
        assert!((larger_height - larger * ratio).abs() < 1e-4);
        assert_eq!(app.settings.editor_font_size(), base_size + 1.0);

        // Already-captured events (e.g. from the code editor or a text_input)
        // must not zoom a second time.
        drop(app.update(zoom_in().message(true)));
        assert_eq!(metrics(&app).0, base_size + 1.0);

        // Zoom out decreases back to base size and row height.
        drop(app.update(zoom_out().message(false)));
        let (back, back_height) = metrics(&app);
        assert_eq!(back, base_size);
        assert!((back_height - base_height).abs() < 1e-4);

        // Zoom in twice, then reset to default (follows terminal font size).
        drop(app.update(zoom_in().message(false)));
        drop(app.update(zoom_in().message(false)));
        assert_eq!(metrics(&app).0, base_size + 2.0);
        drop(app.update(zoom_reset().message(false)));
        assert_eq!(app.settings.editor_font_size, None);
        assert_eq!(metrics(&app).0, base_size);

        // Focused Find input inside the diff pane is not hijacked.
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindInputFocus {
                card,
                focused: true,
            })),
        );
        let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
            panic!("a repository pane");
        };
        assert!(runtime.find_input_is_focused());
        drop(app.update(zoom_in().message(false)));
        assert_eq!(metrics(&app).0, base_size);
        drop(
            app.update(Message::Repository(RepositoryAction::FindInputFocus {
                card,
                focused: false,
            })),
        );

        // Focused inspector commit editor is not hijacked.
        let commit_id = widget::Id::new("commit-box");
        let commit_content = iced::widget::text_editor::Content::new();
        let commit_box = crate::input_trace::inspector(
            card,
            crate::ui_controls::field::editor("Commit", &commit_content)
                .id(commit_id.clone())
                .on_action(|_| ()),
        );
        observe_key_on(&mut app, commit_box, commit_id, zoom_in());
        assert_eq!(metrics(&app).0, base_size);

        // Returning focus to a non-field pane control leaves input_trace on
        // the pane before F7 / Shift+F7 step through hunks.
        let button_id = widget::Id::new("local-diff-control");
        let control: Element<'_, ()> = widget::button::text("Diff")
            .id(button_id.clone())
            .on_press(())
            .into();
        observe_key_on(&mut app, control, button_id, zoom_in());
        assert_eq!(metrics(&app).0, base_size + 1.0);
        drop(app.update(zoom_reset().message(false)));
        assert_eq!(metrics(&app).0, base_size);

        // F7 and Shift+F7 step forward and back between hunks in a local diff.
        let f7 = KeyPress::named(keyboard::key::Named::F7).code(keyboard::key::Code::F7);
        let shift_f7 = f7.clone().shift(true);
        let current = |app: &Cagents| {
            let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
                panic!("a repository pane");
            };
            repository_widget::test_support::current_change(runtime)
        };
        assert_eq!(current(&app), 0);
        let task = app.update(f7.message(false));
        pump_messages(&mut app, task);
        assert_eq!(current(&app), 1);
        let task = app.update(shift_f7.message(false));
        pump_messages(&mut app, task);
        assert_eq!(current(&app), 0);
    }

    /// Ctrl+= / Ctrl+- / Ctrl+0 zoom the diff font and row height in a focused
    /// pull-request diff pane, without hijacking PR comment boxes or Find, and
    /// F7 / Shift+F7 step through changes.
    #[test]
    fn pull_request_diff_pane_zooms_font_and_steps_with_f7() {
        use super::super::tests::KeyPress;

        let (mut app, _) = pull_request_test_app(&[7]);
        let card = open_review(&mut app);
        let zoom_in = || {
            KeyPress::character("=")
                .code(keyboard::key::Code::Equal)
                .modifiers(keyboard::Modifiers::COMMAND)
        };
        let zoom_out = || {
            KeyPress::character("-")
                .code(keyboard::key::Code::Minus)
                .modifiers(keyboard::Modifiers::COMMAND)
        };
        let zoom_reset = || {
            KeyPress::character("0")
                .code(keyboard::key::Code::Digit0)
                .modifiers(keyboard::Modifiers::COMMAND)
        };

        // Without a selected file diff, zoom does not change editor font size.
        let initial_size = app.settings.editor_font_size();
        assert!(pane(&app, card).review.selected().is_none());
        drop(app.update(zoom_in().message(false)));
        assert_eq!(app.settings.editor_font_size(), initial_size);

        // Select a file diff with two hunks.
        let action = Action::SelectFile(RepoPath::parse("a.rs").unwrap());
        drop(app.update(Message::PullRequestReview { card, action }));
        let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&card) else {
            panic!("a pull request pane");
        };
        let before = "first\n1\n2\n3\n4\n5\n6\n7\n8\nlast\n";
        let after = "FIRST\n1\n2\n3\n4\n5\n6\n7\n8\nLAST\n";
        repository_widget::test_support::finish_comparison(&mut shown.runtime, before, after);

        let metrics = |app: &Cagents| {
            repository_widget::test_support::diff_font_and_row_height(&pane(app, card).runtime)
        };
        let (base_size, base_height) = metrics(&app);
        let ratio = base_height / base_size;

        // Zoom in, zoom out, and reset all update the PR diff's typography.
        drop(app.update(zoom_in().message(false)));
        let (larger, larger_height) = metrics(&app);
        assert_eq!(larger, base_size + 1.0);
        assert!((larger_height - larger * ratio).abs() < 1e-4);

        drop(app.update(zoom_out().message(false)));
        assert_eq!(metrics(&app).0, base_size);

        drop(app.update(zoom_in().message(false)));
        assert_eq!(metrics(&app).0, base_size + 1.0);
        drop(app.update(zoom_reset().message(false)));
        assert_eq!(app.settings.editor_font_size, None);
        assert_eq!(metrics(&app).0, base_size);

        // A focused PR comment editor inside the pane is not hijacked.
        let comment_id = widget::Id::new("pr-comment");
        let comment_content = iced::widget::text_editor::Content::new();
        let comment: Element<'_, ()> =
            crate::ui_controls::field::editor("Review comment", &comment_content)
                .id(comment_id.clone())
                .on_action(|_| ())
                .into();
        observe_key_on(&mut app, comment, comment_id, zoom_in());
        assert_eq!(metrics(&app).0, base_size);

        // Returning focus to a non-field control lets zoom act again.
        let button_id = widget::Id::new("diff-control");
        let control: Element<'_, ()> = widget::button::text("Diff")
            .id(button_id.clone())
            .on_press(())
            .into();
        observe_key_on(&mut app, control, button_id, zoom_in());
        assert_eq!(metrics(&app).0, base_size + 1.0);

        // F7 and Shift+F7 step forward and backward between hunks in PR diff.
        let f7 = KeyPress::named(keyboard::key::Named::F7).code(keyboard::key::Code::F7);
        let shift_f7 = f7.clone().shift(true);
        assert_eq!(
            repository_widget::test_support::current_change(&pane(&app, card).runtime),
            0
        );
        let task = app.update(f7.message(false));
        pump_messages(&mut app, task);
        assert_eq!(
            repository_widget::test_support::current_change(&pane(&app, card).runtime),
            1
        );
        let task = app.update(shift_f7.message(false));
        pump_messages(&mut app, task);
        assert_eq!(
            repository_widget::test_support::current_change(&pane(&app, card).runtime),
            0
        );
    }

    fn channel_pair(
        app: &mut Cagents,
        project: ProjectId,
    ) -> (crate::model::ChannelId, crate::model::ChannelId) {
        use crate::model::{ChannelId, ProjectChannel};

        let review_channel = ChannelId::new();
        let agent_channel = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels = vec![
            ProjectChannel {
                id: review_channel,
                project_id: project,
                title: "Review".into(),
                title_source: Default::default(),
                ordinal: 0,
                checkout: None,
                shared: false,
                cards: Vec::new(),
                focused: None,
            },
            ProjectChannel {
                id: agent_channel,
                project_id: project,
                title: "Agent".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                shared: false,
                cards: Vec::new(),
                focused: None,
            },
        ];
        (review_channel, agent_channel)
    }

    fn open_pull_request_cards(app: &Cagents) -> Vec<CardId> {
        app.durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open() && matches!(card.kind, CardKind::PullRequests(_))
            })
            .map(|card| card.id)
            .collect()
    }

    /// Returning to PR #7 from an agent chat in another channel reveals the
    /// existing PR #7 pane instead of spawning a duplicate, keeping its active
    /// file, candidates stepping context, and unsent comment draft intact.
    /// Opening a different PR (#8) from the agent's channel leaves PR #7 alone.
    #[test]
    fn returning_to_a_pull_request_from_another_channel_reuses_its_existing_pane() {
        use cosmic::iced::widget::text_editor::{Action as Type, Edit};
        use pull_request_review::discussion_ui::Action as Discussion;

        let (mut app, project) = pull_request_test_app(&[7, 8]);
        let (review_channel, agent_channel) = channel_pair(&mut app, project);
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        drop(app.workspace.resize_viewport(1600.0));

        // Open PR #7 in Channel A, move to unviewed file b.rs, record
        // candidates stepping context, and write an unsent comment draft.
        drop(app.navigate_to_channel(review_channel));
        let review_card = open_review_listing(&mut app, &["a.rs", "b.rs"]);
        drop(app.update(Message::PullRequestReview {
            card: review_card,
            action: Action::SelectFile(RepoPath::parse("b.rs").unwrap()),
        }));
        drop(app.update(Message::PullRequestReview {
            card: review_card,
            action: Action::Discussion(Discussion::CommentBox(Type::Edit(Edit::Paste(Arc::new(
                "Keep this review draft".into(),
            ))))),
        }));
        if let Some(CardRuntime::PullRequests(shown)) = app.cards.get_mut(&review_card) {
            shown.from_candidates = Some(7);
        }

        // Jump to the agent's chat in Channel B.
        drop(app.navigate_to_channel(agent_channel));
        drop(app.new_native_chat(
            crate::agent::Provider::Claude,
            Some(folder.path().to_owned()),
        ));
        let agent_chat = app.workspace.focused().unwrap();
        assert!(matches!(
            app.cards.get(&agent_chat),
            Some(CardRuntime::Chat(_))
        ));
        assert_eq!(app.durable.active_channel, Some(agent_channel));
        assert!(app.workspace.card(agent_chat).is_some());
        assert!(app.workspace.card(review_card).is_none());

        // Clicking PR #7 from the chat's Inspector Work list (changes=true)
        // reveals Channel A's existing PR #7 pane without spawning a duplicate.
        let repo_key = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
        let pr_url = Url::parse("https://github.com/o/r/pull/7").unwrap();
        drop(
            app.update(Message::PullRequestUi(pull_request_ui::Action::Open {
                repository: repo_key,
                number: 7,
                url: pr_url,
                changes: true,
            })),
        );
        assert_eq!(app.durable.active_channel, Some(review_channel));
        assert!(app.workspace.card(review_card).is_some());
        assert_eq!(open_pull_request_cards(&app), vec![review_card]);
        let shown = pane(&app, review_card);
        assert_eq!(
            shown
                .review
                .selected()
                .map(|path| path.display())
                .as_deref(),
            Some("b.rs"),
            "active unviewed file stays open"
        );
        assert_eq!(shown.from_candidates, Some(7));
        assert_eq!(
            shown.review.answer_text().trim_end(),
            "Keep this review draft"
        );

        // Returning to Channel B and opening a DIFFERENT PR (#8) must not yank
        // back to Channel A or collide with PR #7's unsent draft.
        drop(app.navigate_to_channel(agent_channel));
        drop(app.review_pull_request(project, 8, false));
        assert_eq!(app.durable.active_channel, Some(agent_channel));
        let cards = open_pull_request_cards(&app);
        assert_eq!(cards.len(), 2);
        let pr8_card = app.pull_requests_card(Path::new("/repo")).unwrap();
        assert_ne!(pr8_card, review_card);
        assert!(pane(&app, pr8_card).review.is_on(8));
        assert!(pane(&app, review_card).review.is_on(7));
        assert_eq!(
            pane(&app, review_card).review.answer_text().trim_end(),
            "Keep this review draft"
        );

        // From Channel B (even while it now holds PR #8), clicking PR #7 again
        // still returns to Channel A's PR #7 pane rather than duplicating PR #7.
        drop(app.review_pull_request(project, 7, true));
        assert_eq!(app.durable.active_channel, Some(review_channel));
        assert!(app.workspace.card(review_card).is_some());
        assert_eq!(open_pull_request_cards(&app).len(), 2);
        assert!(pane(&app, pr8_card).review.is_on(8));
    }

    /// In Workspace/Slots mode, returning to PR #7 after its slot was replaced
    /// by the agent's chat puts the existing PR #7 pane back in a slot instead
    /// of creating a duplicate review pane.
    #[test]
    fn returning_to_a_pull_request_in_slots_mode_reuses_its_existing_pane() {
        let (mut app, project) = pull_request_test_app(&[7]);
        let (review_channel, agent_channel) = channel_pair(&mut app, project);
        let (folder, runtime) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        app.worktree_protections
            .use_fixture_runtime(runtime.path().to_owned());
        drop(app.workspace.resize_viewport(1600.0));

        drop(app.navigate_to_channel(review_channel));
        let review_card = open_review_listing(&mut app, &["a.rs", "b.rs"]);
        drop(app.update(Message::PullRequestReview {
            card: review_card,
            action: Action::SelectFile(RepoPath::parse("b.rs").unwrap()),
        }));

        drop(app.navigate_to_channel(agent_channel));
        drop(app.new_native_chat(
            crate::agent::Provider::Claude,
            Some(folder.path().to_owned()),
        ));
        let agent_chat = app.workspace.focused().unwrap();
        assert!(matches!(
            app.cards.get(&agent_chat),
            Some(CardRuntime::Chat(_))
        ));

        // Enter Workspace/Slots mode while on Channel B's agent chat: only the
        // agent chat is in the slots strip, while Channel A's PR #7 pane stays
        // open off-strip.
        app.settings
            .set_experiment(crate::settings::Experiment::WorkspaceView, true);
        app.slots_ui.ready = true;
        drop(app.update(Message::Slots(slots::Action::Toggle)));
        assert!(app.slots_shown());
        assert!(app.workspace.card(agent_chat).is_some());
        assert!(app.workspace.card(review_card).is_none());

        // Clicking PR #7 brings the existing PR #7 pane into the workspace slot
        // without spawning a second pull request card.
        drop(app.review_pull_request(project, 7, true));
        assert!(app.slots_shown());
        assert!(app.workspace.card(review_card).is_some());
        assert!(app.is_workspace_slot(review_card));
        assert_eq!(open_pull_request_cards(&app), vec![review_card]);
        assert_eq!(
            pane(&app, review_card)
                .review
                .selected()
                .map(|path| path.display())
                .as_deref(),
            Some("b.rs")
        );
    }

    /// Stepping Next/Previous or opening a pull request beside the Candidates
    /// list stays in the current channel even when that pull request is already
    /// open in another channel.
    #[test]
    fn stepping_through_candidates_stays_in_the_current_channel() {
        use crate::work::{Board, Column, Item, ItemKey, PullRequestState};
        use cosmic::iced::widget::text_editor::{Action as Type, Edit};
        use pull_request_review::discussion_ui::Action as Discussion;

        let (mut app, project) = pull_request_test_app(&[5, 7, 9]);
        let (review_channel, candidates_channel) = channel_pair(&mut app, project);
        drop(app.workspace.resize_viewport(1600.0));

        // Channel A holds an open review of PR #7 with an unsent comment draft.
        drop(app.navigate_to_channel(review_channel));
        let review_card = open_review_listing(&mut app, &["a.rs", "b.rs"]);
        drop(app.update(Message::PullRequestReview {
            card: review_card,
            action: Action::Discussion(Discussion::CommentBox(Type::Edit(Edit::Paste(Arc::new(
                "Keep this review draft".into(),
            ))))),
        }));

        // Channel B opens Candidates with PRs #5, #7, and #9 in order.
        drop(app.navigate_to_channel(candidates_channel));
        drop(app.open_candidates(None));
        let items = [5, 7, 9].into_iter().zip(1..).map(|(number, place)| Item {
            project: "/repo".into(),
            project_name: "project".into(),
            key: ItemKey::Branch(format!("topic-{place}")),
            branch: Some(format!("topic-{place}")),
            worktree: None,
            head: None,
            comparison: Some(crate::work::Comparison {
                base: "origin/main".into(),
                ahead: 1,
                behind: 0,
            }),
            dirty: None,
            pull_request: Some(crate::work::PullRequest {
                number,
                title: format!("Change {number}"),
                url: format!("https://github.com/o/r/pull/{number}"),
                state: PullRequestState::Open,
                draft: false,
                head_oid: "a".repeat(40),
                contains_local_head: true,
                checks: None,
                review: None,
                updated_at: format!("2026-12-01T00:00:0{}Z", 9 - place),
                read: None,
                size: None,
                created_at: None,
                mergeable: None,
            }),
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: Column::InReview,
            derived: Column::InReview,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
        });
        let board = Board {
            generated_at_unix_ms: 1_000,
            stale_after_days: 7,
            projects: vec![crate::work::Project {
                repository: "/repo".into(),
                name: "project".into(),
                root: Some("/repo".into()),
                base: Some("origin/main".into()),
                scanned_at_unix_ms: Some(1_000),
                scan_error: None,
                forge: crate::work::Forge::NotGitHub,
            }],
            items: items.collect(),
            linear_unavailable: None,
        };
        let generation = app.work_ui.watch_generation();
        drop(app.update_work_ui(crate::work_ui::Action::Watched(
            generation,
            crate::work_ui::Watch::Board {
                version: crate::work_ui::BoardVersion {
                    daemon: Arc::new(crate::model::DaemonRun::from(
                        crate::model::HostSessionProof {
                            host_session_id: crate::model::HostSessionId::new("host"),
                            boot_id: crate::model::BootId::new("boot"),
                            host_incarnation: crate::model::HostIncarnation::new("one"),
                        },
                    )),
                    revision: 1,
                },
                board: Arc::new(board),
                first: true,
            },
        )));
        let ticket = app.candidates_ui.reading_ticket().expect("a read");
        drop(
            app.update_candidates_ui(crate::candidates_ui::Action::Listed(
                ticket,
                Ok(Some(crate::candidates_ui::Listed::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                ))),
            )),
        );
        let list = app.utility_card(&CardKind::Work).unwrap();

        // Open PR #5 from Candidates in Channel B, then step Next onto PR #7.
        let first = crate::work_ui::CardRef {
            project: "/repo".into(),
            key: ItemKey::Branch("topic-1".into()),
        };
        drop(app.update_candidates_ui(crate::candidates_ui::Action::Click(first)));
        assert_eq!(app.durable.active_channel, Some(candidates_channel));
        let step_card = app.pull_requests_card(Path::new("/repo")).unwrap();
        assert_ne!(step_card, review_card);
        assert!(pane(&app, step_card).review.is_on(5));

        drop(app.step_pull_request(step_card, true));
        assert_eq!(app.durable.active_channel, Some(candidates_channel));
        assert!(app.workspace.card(step_card).is_some());
        assert!(app.workspace.card(review_card).is_none());
        assert!(pane(&app, step_card).review.is_on(7));
        assert_eq!(pane(&app, step_card).from_candidates, Some(7));
        assert_eq!(open_pull_request_cards(&app).len(), 2);
        assert_eq!(
            pane(&app, review_card).review.answer_text().trim_end(),
            "Keep this review draft"
        );

        // Step Next to PR #9 and Previous back to PR #7: stays in Channel B.
        drop(app.step_pull_request(step_card, true));
        assert!(pane(&app, step_card).review.is_on(9));
        drop(app.step_pull_request(step_card, false));
        assert_eq!(app.durable.active_channel, Some(candidates_channel));
        assert!(pane(&app, step_card).review.is_on(7));
        assert!(app.workspace.card(review_card).is_none());

        // Opening PR #7 with a key in the Candidates list also stays in
        // Channel B instead of moving to Channel A.
        drop(app.step_pull_request(step_card, true));
        assert!(pane(&app, step_card).review.is_on(9));
        drop(app.review_pull_request_in_current_strip(project, 7, false));
        assert_eq!(app.durable.active_channel, Some(candidates_channel));
        assert!(app.workspace.card(list).is_some());
        assert!(app.workspace.card(step_card).is_some());
        assert!(app.workspace.card(review_card).is_none());
        assert!(pane(&app, step_card).review.is_on(7));
        assert_eq!(open_pull_request_cards(&app).len(), 2);
        assert_eq!(
            pane(&app, review_card).review.answer_text().trim_end(),
            "Keep this review draft"
        );
    }
}
