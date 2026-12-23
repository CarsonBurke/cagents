//! Pull-request review cards, repository-pane attachment, and PR submission for [`Cagents`].

use super::*;
use cosmic::app::Task;

impl Cagents {
    pub(super) fn browse_pull_requests(&mut self, project: ProjectId) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project) else {
            return Task::none();
        };
        let repository = project.repository.clone();
        let existing = self.durable.cards.iter().find(|card| {
            card.existence.is_open()
                && self.workspace.card(card.id).is_some()
                && matches!(&card.kind, CardKind::PullRequests(view) if view.repository == repository)
        });
        let (card, created) = match existing {
            Some(card) => (card.id, Task::none()),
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
                let repository = self
                    .repository_load
                    .github_availability
                    .get(&project)
                    .and_then(GitHubAvailability::repository_key)
                    .or_else(|| self.repository_load.review_repositories.get(&project))?;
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
            .and_then(|id| {
                self.repository_load
                    .github_availability
                    .get(&id)
                    .and_then(GitHubAvailability::repository_key)
                    .or_else(|| self.repository_load.review_repositories.get(&id))
            })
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
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) {
            pane.review.set_unavailable_reason(reason);
            pane.review.set_unavailable_link(None);
        }
        self.apply_pull_request_review(card, pull_request_review::Action::SetSource(source))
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
        let pane = self.pull_request_pane(&view);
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

    /// The kind of the pane the keyboard is in, which decides which shortcut
    /// scopes apply. A terminal counts as one exactly when its own widget
    /// forwards keys, so a chord its scope leaves to the terminal always
    /// reaches one: not while the palette, a dialog or the pane's inspector
    /// covers it, nor while the inspector beside it or the sidebar's search has
    /// the keyboard.
    pub(super) fn focused_pane(&self) -> workspace_widget::FocusedPane {
        let pane = self.pane_in_use();
        let elsewhere = matches!(pane, workspace_widget::FocusedPane::Terminal { .. })
            && (self
                .sidebar_state
                .search_focused(&self.sidebar_model, self.projects_sidebar_mode())
                || self.workspace.focused().is_some_and(|card| {
                    self.pane_content_inputs_blocked(card) || self.inspector_has_keyboard(card)
                }));
        if elsewhere {
            workspace_widget::FocusedPane::Other
        } else {
            pane
        }
    }

    /// The kind of the focused pane whatever covers it, which is where the
    /// keyboard returns.
    ///
    /// A terminal that has ended, or is closing, is read-only and forwards
    /// nothing, so it counts as any other pane.
    pub(super) fn pane_in_use(&self) -> workspace_widget::FocusedPane {
        let Some(card) = self.workspace.focused() else {
            return workspace_widget::FocusedPane::None;
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(_))
                if self.ended_terminal(card).is_none() && !self.terminal_close_pending(card) =>
            {
                let finding = self
                    .terminal_ui
                    .find
                    .get(&card)
                    .is_some_and(|find| find.open && find.focused);
                if finding {
                    workspace_widget::FocusedPane::TerminalFind {
                        shell_first: self.settings.terminal_takes_shell_shortcuts,
                    }
                } else {
                    self.live_terminal_pane()
                }
            }
            Some(CardRuntime::Chat(_)) => workspace_widget::FocusedPane::Chat,
            Some(CardRuntime::PullRequests(_)) => workspace_widget::FocusedPane::Review,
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

    /// A live terminal, as shortcut scopes see one with the focus.
    pub(super) fn live_terminal_pane(&self) -> workspace_widget::FocusedPane {
        workspace_widget::FocusedPane::Terminal {
            shell_first: self.settings.terminal_takes_shell_shortcuts,
        }
    }

    /// The first chord that runs `action` with the pane focused now, for a
    /// control's tooltip.
    pub(super) fn shortcut_here(&self, action: workspace_widget::GlobalShortcut) -> Option<String> {
        workspace_widget::primary_shortcut_in(
            action,
            &self.settings.keyboard_shortcuts,
            self.focused_pane(),
        )
    }

    /// [`Self::shortcut_tip`] under the action's own name.
    pub(super) fn shortcut_action_tip(
        &self,
        action: workspace_widget::GlobalShortcut,
    ) -> crate::interaction::RichTip<'static> {
        self.shortcut_tip(action, workspace_widget::shortcut_descriptor(action).label)
    }

    /// The tooltip of a control named `label` that runs `action`, with the
    /// chord that runs it now.
    pub(super) fn shortcut_tip(
        &self,
        action: workspace_widget::GlobalShortcut,
        label: impl Into<Cow<'static, str>>,
    ) -> crate::interaction::RichTip<'static> {
        crate::interaction::RichTip::new(label).shortcut_maybe(self.shortcut_here(action))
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
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        // Explicit selection or dismissal supersedes deferred restoration.
        // Otherwise the next GitHub refresh can reopen a dismissed review.
        let dismissed_pending =
            matches!(&action, pull_request_review::Action::Close) && pane.pending_number.is_some();
        if matches!(
            action,
            pull_request_review::Action::Open(_)
                | pull_request_review::Action::OpenNumber(_)
                | pull_request_review::Action::Close
        ) {
            pane.pending_number = None;
        }
        let (review_task, applied) = pane.review.apply_action(card, action, &mut pane.runtime);
        let observed_reads = pane.review.take_observed_reads();
        let mut tasks = vec![
            review_task
                .map(move |action| Message::PullRequestReview { card, action })
                .map(cosmic::Action::App),
        ];
        tasks.extend(applied.repository_tasks.into_iter().map(repository_task));
        let selection = applied
            .selection_changed
            .or_else(|| dismissed_pending.then_some(None));
        let links = applied.open_urls;
        let checkout = applied.checkout.and_then(|target| {
            pane.project(&self.sidebar_model)
                .map(|project| (project, target))
        });
        let checkout_open = applied.open_checkout;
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
            self.persist();
        }
        for url in links {
            tasks.push(self.open_clicked_link_from(Some(card), url));
        }
        if let Some(path) = checkout_open {
            tasks.push(self.open_checkout(path, false, DurableChange::Navigation).1);
        }
        if let Some((project, target)) = checkout {
            tasks.push(self.prepare_pr_checkout(card, project, target));
        }
        self.cancel_stale_pr_creations();
        tasks.push(self.complete_closed_projects());
        Task::batch(tasks)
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
        runtime.set_editor_font(
            cagents_ui_terminal::monospace_font(self.settings.editor_font_family()),
            self.settings.editor_font_size(),
        );
        runtime.set_wrap(self.settings.editor_wrap());
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        runtime.set_syntax_theme(self.settings.syntax_theme());
        drop(runtime.set_diff_hide_unchanged(self.settings.diff_hide_unchanged));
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
        let pane = self.pull_request_pane(&view);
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
        self.register_channel_card(card_id);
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
        if self
            .dialogs
            .pull_request
            .as_ref()
            .is_some_and(|dialog| !dialog.can_submit())
        {
            return Task::none();
        }
        let Some(dialog) = self.dialogs.pull_request.take() else {
            return Task::none();
        };
        self.pull_request_dictation_forget();
        // The draft is fenced on identity, not on liveness: a refresh
        // that completes while the dialog is open and confirms the same
        // repository has changed nothing the user authored against, so
        // only a changed key or a completed refresh that revoked
        // authority may reject the submission.
        if self
            .repository_load
            .github_availability
            .get(&dialog.project_id)
            .and_then(GitHubAvailability::repository_key)
            != Some(&dialog.repository)
        {
            self.status = Some(TransientNotice::warning(
                "GitHub identity is stale. Refresh and reopen Create pull request.",
            ));
            self.dialogs.pull_request = Some(dialog);
            return Task::none();
        }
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
                    self.status = Some(TransientNotice::error(reason.to_owned()));
                    self.dialogs.pull_request = Some(dialog);
                    return Task::none();
                }
            }
        } else {
            None
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || match device_request {
                Some(device_request) => device_github::create_on_device(device_request),
                // gh never ran: every failure after it starts is an outcome.
                None => GitHubService::system("gh")
                    .create(&request, &CancellationToken::default())
                    .map_err(|error| PullRequestNotSent::Refused(error.to_string())),
            })
            .await;
            let result = joined_creation(result);
            Message::PullRequestCreated {
                dialog: Box::new(dialog),
                generation,
                result,
            }
        })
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
}

impl PullRequestNotSent {
    /// What happened and what to do, with what refused it beneath. The
    /// dialog comes back with everything typed into it.
    pub(super) fn notice(self) -> TransientNotice {
        match self {
            Self::Refused(cause) => TransientNotice::failure(
                "Couldn't create the pull request. Your title and description are kept, so you can try again.",
                cause,
            ),
            Self::DeviceOutdated(device) => {
                let device = device.as_deref().unwrap_or("The device this project is on");
                TransientNotice::error(format!(
                    "{device} has an older cagents that can't create pull requests from here. Update it, then try again."
                ))
            }
        }
    }
}

/// What `gh` said when it created no pull request. Exit status 4 is how it
/// says it isn't signed in, which only signing in fixes.
pub(super) fn not_created_notice(failure: &crate::process::ProcessFailure) -> TransientNotice {
    if failure.exit_code == Some(4) {
        TransientNotice::failure(
            "Couldn't create the pull request because the GitHub CLI isn't signed in. Run gh auth login, then try again. Your title and description are kept.",
            failure,
        )
    } else {
        PullRequestNotSent::Refused(failure.to_string()).notice()
    }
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
    TransientNotice::failure(message, error)
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let mut signed_out = crate::process::process_failure(
            &crate::process::CommandSpec::new("gh"),
            crate::process::ProcessFailureKind::Exit,
            "authentication required",
            true,
        );
        signed_out.exit_code = Some(4);
        let signed_out = not_created_notice(&signed_out);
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

        let outdated = PullRequestNotSent::DeviceOutdated(None).notice();
        assert_eq!(
            outdated.message,
            "The device this project is on has an older cagents that can't create pull requests from here. Update it, then try again."
        );
    }
}
