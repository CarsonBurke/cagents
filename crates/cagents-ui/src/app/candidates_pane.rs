//! The Work pane's Candidates view, as the application drives it: handing it
//! the Work board, reading what was filed and the live sessions from the
//! daemon and Git off the update thread, and carrying out a page's actions
//! through the window's own handlers, so a candidate's channel, its pull
//! request dialog and its worktree's deletion work as they do from the
//! sidebar.
use super::work_ui::transport;
use super::*;
use crate::agent::Provider;
use crate::agent_execution::{Operation, Reply, directory::Scope};
use crate::candidates::{
    self as wire, CandidateId, Request, Response,
    items::{ItemRef, ItemRequest, Look, MAX_ITEMS},
};
use crate::candidates_ui::{
    Action, BranchKey, BranchPage, Dismissals, Effect, Halt, LIST_ID, Listed, Looks, MAX_LISTED,
    Read, Session, TIMELINE_PAGE, git,
    page::{Action as PageAction, Effect as PageEffect, Shown},
};
use crate::work_ui::{CardRef, Destination};

/// How much of the list stays in view over the old rows' line as it unfolds
/// them.
const KEPT_ABOVE: f32 = 120.0;

impl Cagents {
    /// Whether the window offers candidates. While it does not, it neither
    /// shows nor reads them: every way in below does nothing, and an answer
    /// to a read from before they were turned off is dropped. An answer to
    /// a change, such as a dismissal, still finishes what it began.
    pub(super) fn candidates_enabled(&self) -> bool {
        self.settings.candidates_enabled
    }

    /// Brings the window in line with whether candidates are offered, after
    /// the settings changed here or in another window. Turned off, the
    /// candidates are forgotten, so no worktree or conversation links to
    /// one, and a Work pane showing them shows the worktrees instead.
    /// Turned back on, a Work pane on screen showing the worktrees reads
    /// them for its links.
    pub(super) fn sync_candidates_enabled(&mut self) -> Task<Message> {
        let enabled = self.candidates_enabled();
        if self.work_ui.offers_candidates() == enabled {
            return Task::none();
        }
        self.work_ui.offer_candidates(enabled);
        self.worktrees_ui.offer_candidates(enabled);
        if enabled {
            return if (self.work_ui.shows_worktrees() || self.work_ui.shows_candidates())
                && self.work_pane_visible()
            {
                self.candidates_shown()
            } else {
                Task::none()
            };
        }
        let dismissed = if self.candidates_selection_ui.dialog.is_some() {
            self.update_candidates_selection(super::candidates_selection_ui::Action::Dismiss)
        } else {
            Task::none()
        };
        self.candidates_ui.reset();
        for runtime in self.cards.values_mut() {
            if let CardRuntime::PullRequests(pane) = runtime {
                pane.branch = None;
            }
        }
        self.sync_worktree_candidates();
        let layout = if self.work_ui.shows_candidates() {
            self.update_work_ui(crate::work_ui::Action::Layout(
                crate::work_ui::Layout::Worktrees,
            ))
        } else {
            Task::none()
        };
        Task::batch([dismissed, layout])
    }

    pub(super) fn update_candidates_ui(&mut self, action: Action) -> Task<Message> {
        let answered: Vec<_> = match &action {
            Action::Dismissed { results, .. } => results.iter().map(|(id, _)| *id).collect(),
            _ => Vec::new(),
        };
        let task = self.apply_candidates_action(action);
        self.candidates_selection_ui.settle(&answered);
        Task::batch([task, self.save_unsent_text_soon()])
    }

    fn apply_candidates_action(&mut self, action: Action) -> Task<Message> {
        if !self.candidates_enabled() {
            return self.finish_candidates_change(action);
        }
        // The schedule reads only what is on screen and due.
        if matches!(action, Action::Tick) {
            return self.candidates_caught_up();
        }
        // Only an answer changes what is listed, so only one is carried to
        // the Worktrees view's rows.
        let answered = action.is_reply();
        let list_succeeded = matches!(&action, Action::Listed(_, Ok(_)));
        let page_succeeded = matches!(
            &action,
            Action::Page(PageAction::Shown(_, Ok(_)))
                | Action::Answer(_, PageAction::Shown(_, Ok(_)))
        );
        let channel_ready = matches!(
            &action,
            Action::Page(PageAction::ChannelReady(_))
                | Action::Answer(_, PageAction::ChannelReady(_))
        );
        // A page colours its diffs in the window's syntax theme, whichever
        // it was when the page opened.
        let mut effects = self.candidates_ui.set_theme(self.settings.syntax_theme());
        // A click with Ctrl or Shift held selects rather than opens.
        self.candidates_ui.set_modifiers(self.keyboard_modifiers);
        self.candidates_ui.set_unusable(self.unusable_providers());
        let had_row = self.candidates_ui.keyboard_focus().is_some();
        effects.extend(self.candidates_ui.update(action));
        if answered {
            self.sync_worktree_candidates();
        }
        if list_succeeded {
            // "Until tomorrow" is true only for a day, and a reset passes
            // without a word from the chat.
            self.refresh_candidate_halts();
        }
        // A late ChannelReady must not pull the person away if the Work pane
        // is no longer visibly showing Candidates (for example, they switched
        // layouts or moved to another pane that scrolled Work off-screen).
        let open_channel_allowed =
            !channel_ready || (self.work_ui.shows_candidates() && self.work_pane_visible());
        let mut tasks = effects
            .into_iter()
            .filter(|effect| {
                open_channel_allowed || !matches!(effect, Effect::Page(PageEffect::OpenChannel(_)))
            })
            .map(|effect| self.candidates_effect(effect))
            .collect::<Vec<_>>();
        let needs_follow_up = (list_succeeded && self.candidates_ui.list_owed())
            || (page_succeeded
                && self.work_ui.shows_candidates()
                && self.candidates_ui.page_owed());
        if needs_follow_up {
            tasks.push(self.candidates_caught_up());
        }
        tasks.push(self.hand_keyboard_to_candidates(had_row));
        Task::batch(tasks)
    }

    /// Carries out, while candidates are off, what an answer to a change
    /// asked for before they were turned off still owes the person: deleting
    /// the worktrees a dismissal named, and saying how it went. Nothing is
    /// read or shown, and what the answer listed is forgotten again.
    fn finish_candidates_change(&mut self, action: Action) -> Task<Message> {
        if !action.answers_change() {
            return Task::none();
        }
        let effects = self.candidates_ui.update(action);
        self.candidates_ui.reset();
        Task::batch(
            effects
                .into_iter()
                .filter(|effect| {
                    matches!(
                        effect,
                        Effect::Notice { .. }
                            | Effect::DeleteWorktrees { .. }
                            | Effect::Page(PageEffect::DeleteWorktree(_))
                    )
                })
                .map(|effect| self.candidates_effect(effect))
                .collect::<Vec<_>>(),
        )
    }

    /// The listed row the keyboard goes to when `card`, the Work pane, is
    /// given it by a key. After the pointer it goes to the pane's title, as
    /// a row taking it would scroll the list away from what is pointed at.
    pub(super) fn candidates_row_for_keys(&self, card: CardId) -> Option<widget::Id> {
        (!crate::interaction::pointer_pressed_last()
            && matches!(self.cards.get(&card), Some(CardRuntime::Work))
            && self.candidates_enabled()
            && self.work_ui.shows_candidates())
        .then(|| self.candidates_ui.keyboard_focus())
        .flatten()
    }

    /// Moves the keyboard from the Work pane's title, which holds it while
    /// the list is read, to the list's row now that there is one. `had_row`
    /// says whether there was one before.
    pub(super) fn hand_keyboard_to_candidates(&self, had_row: bool) -> Task<Message> {
        let row = self
            .workspace
            .focused()
            .filter(|card| !had_row && self.card_holds_keyboard(*card) && !self.landed_on(*card))
            .and_then(|card| Some((card, self.candidates_row_for_keys(card)?)));
        row.map_or_else(Task::none, |(card, row)| {
            crate::workspace_widget::handoff_focus(self.card_header_widget_id(card), row)
                .map(cosmic::Action::App)
        })
    }

    /// Shows the Work pane on the candidates, opening `id`'s page when
    /// given, from a link elsewhere in the window.
    pub(super) fn open_candidates(&mut self, id: Option<CandidateId>) -> Task<Message> {
        if !self.candidates_enabled() {
            return Task::none();
        }
        let layout = self.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Candidates,
        ));
        let opened = self.open_utility_card(CardKind::Work);
        let shown = self.candidates_shown();
        let page = match id {
            Some(id) => {
                let effects = self.candidates_ui.open_page(id);
                Task::batch(
                    effects
                        .into_iter()
                        .map(|effect| self.candidates_effect(effect))
                        .collect::<Vec<_>>(),
                )
            }
            None => Task::none(),
        };
        Task::batch([layout, opened, shown, page])
    }

    /// Why closing the window would lose feedback written on a candidate: it
    /// is saved with the window, and nothing opens this one again by itself.
    pub(super) fn feedback_close_blocker(&self) -> Option<&'static str> {
        (!self.window_comes_back)
            .then(|| self.candidates_ui.unsent_blocker())
            .flatten()
    }

    /// The agents known to lead nowhere, were a chat started on them.
    fn unusable_providers(&self) -> Vec<Provider> {
        Provider::ALL
            .into_iter()
            .filter(|provider| {
                !self.account_ui.uses(*provider)
                    || self.account_ui.readiness(*provider).is_unusable()
            })
            .collect()
    }

    /// Shows the unsent feedback where it was written.
    pub(super) fn return_to_feedback(&mut self) -> Task<Message> {
        let Some(candidate) = self.candidates_ui.unsent_candidates().next() else {
            return self.open_candidates(None);
        };
        let open = self.open_candidates(Some(candidate));
        Task::batch([
            open,
            self.update_candidates_ui(Action::Page(PageAction::FocusUnsent)),
        ])
    }

    /// Reads what the view shows when it comes on screen.
    pub(super) fn candidates_shown(&mut self) -> Task<Message> {
        if !self.candidates_enabled() {
            return Task::none();
        }
        self.refresh_candidates_pane();
        self.show_candidates_board();
        let mut effects = self.candidates_ui.set_theme(self.settings.syntax_theme());
        effects.extend(
            self.candidates_ui
                .shown_again(self.work_ui.shows_candidates()),
        );
        Task::batch(
            effects
                .into_iter()
                .map(|effect| self.candidates_effect(effect))
                .collect::<Vec<_>>(),
        )
    }

    /// Hands the view the Work board as it is now, while the pane shows it or
    /// a branch opened from it is still open.
    pub(super) fn show_candidates_board(&mut self) {
        let read = |runtime: &CardRuntime| match runtime {
            CardRuntime::PullRequests(pane) => {
                pane.from_candidates.is_some() || pane.branch.is_some()
            }
            _ => false,
        };
        if !self.cards.values().any(read) {
            self.candidates_ui.done_reading();
        }
        let shown = self.work_ui.shows_candidates() || self.open_branches().next().is_some();
        if self.candidates_enabled() && shown {
            self.candidates_ui.show_board(self.work_ui.board());
        }
    }

    /// Hands the view what keeps each chat's agent from finishing its work,
    /// from what the window is told anyway.
    pub(super) fn refresh_candidate_halts(&mut self) {
        if !(self.candidates_enabled() && self.work_ui.shows_candidates()) {
            return;
        }
        let mut halts: HashMap<_, _> = self
            .unfinished_chats()
            .map(|(chat, fact)| (chat, Halt::Stopped(fact.clone())))
            .collect();
        halts.extend(
            self.waiting_facts()
                .map(|(_, chat, fact)| (chat, Halt::OutOfUsage(fact.words))),
        );
        // A turn its limit failed is over for want of usage.
        halts.extend(self.cards.values().filter_map(|runtime| {
            let CardRuntime::Chat(runtime) = runtime else {
                return None;
            };
            Some((
                runtime.session.id,
                Halt::OutOfUsage(runtime.out_of_usage()?),
            ))
        }));
        self.candidates_ui.set_halts(halts);
    }

    /// Takes the window's projects and settings again, as the Worktrees view
    /// does, while a Work pane shows the candidates.
    pub(super) fn refresh_candidates_pane(&mut self) {
        self.candidates_ui
            .set_pull_request_filter(self.settings.candidates_pull_request_filter);
        self.worktrees_ui
            .set_pull_request_filter(self.settings.work_pull_request_filter);
        if !(self.work_ui.shows_worktrees() || self.work_ui.shows_candidates())
            || !self.candidates_enabled()
        {
            return;
        }
        self.candidates_ui
            .set_local(self.sidebar_model.device.is_none());
        let revision = sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        self.candidates_ui
            .refresh(revision, &self.sidebar_model.projects);
        self.refresh_candidate_halts();
    }

    /// Reads the list again when it is older than the view's own poll, for
    /// a conversation's Work rows that link to candidates while the view
    /// is not on screen.
    pub(super) fn freshen_candidates(&mut self) -> Task<Message> {
        if !self.candidates_enabled() {
            return Task::none();
        }
        match self.candidates_ui.freshen() {
            Some(effect) => self.candidates_effect(effect),
            None => Task::none(),
        }
    }

    /// Hands the Worktrees view the open candidate filed from each checkout,
    /// which its row links to.
    pub(super) fn sync_worktree_candidates(&mut self) {
        self.worktrees_ui
            .set_candidates(crate::candidates_ui::by_worktree(
                self.candidates_ui.candidates(),
            ));
    }

    /// Owes the list and any open candidate page a read when the daemon pushes
    /// `CandidatesChanged`, and catches up immediately if the view is watched.
    pub(super) fn candidates_changed(&mut self) -> Task<Message> {
        if !self.candidates_enabled() || !self.live_panes_active() {
            return Task::none();
        }
        self.candidates_ui.owe();
        self.candidates_caught_up()
    }

    /// Reads what is due, as the view comes back in front of the reader
    /// (the window can be seen again or the pane comes into view), or its
    /// schedule falls due: the list, the open page when it is shown, and the
    /// branches opened from the list, which may outlast it on screen.
    pub(super) fn candidates_caught_up(&mut self) -> Task<Message> {
        let branches = self.freshen_branches();
        if !self.candidates_watched() {
            return branches;
        }
        self.refresh_candidates_pane();
        let mut effects: Vec<Effect> = self.candidates_ui.freshen().into_iter().collect();
        if self.work_ui.shows_candidates() {
            effects.extend(self.candidates_ui.freshen_page());
        }
        let mut tasks = vec![branches];
        tasks.extend(
            effects
                .into_iter()
                .map(|effect| self.candidates_effect(effect)),
        );
        Task::batch(tasks)
    }

    /// Whether a branch open on `card` is read on its schedule.
    fn branch_watched(&self, card: CardId) -> bool {
        self.refresh_ui.watching()
            && !self.modal_is_open()
            && self.workspace.visibility(card) == Some(VisibilityClass::Visible)
    }

    /// Reads the branches on screen that are due.
    fn freshen_branches(&mut self) -> Task<Message> {
        let watched: Vec<CardId> = (self.cards.keys().copied())
            .filter(|card| self.branch_page(*card).is_some() && self.branch_watched(*card))
            .collect();
        let mut reads = Vec::with_capacity(watched.len());
        for card in watched {
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card)
                && let Some(branch) = &mut pane.branch
            {
                let effects = self.candidates_ui.freshen_branch(branch);
                reads.push(read_branch(branch.visit(), effects));
            }
        }
        Task::batch(reads)
    }

    /// When the next read of a branch on screen falls due.
    fn branches_due_at(&self) -> Option<Instant> {
        (self.cards.keys().copied())
            .filter_map(|card| {
                let due = self.branch_page(card)?.due_at()?;
                self.branch_watched(card).then_some(due)
            })
            .min()
    }

    /// Whether candidates are read for a Work pane on screen: listed, or
    /// linked from its Worktrees view.
    pub(super) fn candidates_on_screen(&self) -> bool {
        self.candidates_enabled()
            && (self.work_ui.shows_worktrees() || self.work_ui.shows_candidates())
            && self.work_pane_visible()
    }

    /// Whether candidates on screen are read on their schedule: in a window
    /// someone can see, with nothing over them.
    pub(super) fn candidates_watched(&self) -> bool {
        self.refresh_ui.watching() && !self.modal_is_open() && self.candidates_on_screen()
    }

    /// Whether an open Work pane is on screen, the only place that lists
    /// candidates or links worktrees to them.
    pub(super) fn work_pane_visible(&self) -> bool {
        self.durable.cards.iter().any(|card| {
            card.kind == CardKind::Work
                && card.existence.is_open()
                && self.workspace.visibility(card.id) == Some(VisibilityClass::Visible)
        })
    }

    /// The panes that show what a branch changes.
    fn open_branches(&self) -> impl Iterator<Item = CardId> {
        self.cards.iter().filter_map(|(card, runtime)| {
            let CardRuntime::PullRequests(pane) = runtime else {
                return None;
            };
            pane.branch.is_some().then_some(*card)
        })
    }

    /// Whether what a branch changes is on screen.
    pub(super) fn branch_on_screen(&self) -> bool {
        self.open_branches()
            .any(|card| self.workspace.visibility(card) == Some(VisibilityClass::Visible))
    }

    /// Reads the list or the open page again when the sooner falls due,
    /// while the view is on screen in a window someone can see, and so a
    /// branch opened from it.
    pub(super) fn candidates_subscription(&self) -> Subscription<Message> {
        // The Worktrees view links each checkout to its candidate, so it
        // keeps the list fresh too.
        let watched = self.candidates_watched();
        let list = (watched.then(|| self.candidates_ui.list_due_at())).flatten();
        let page = (watched && self.work_ui.shows_candidates())
            .then(|| self.candidates_ui.page_due_at())
            .flatten();
        let due = [list, page, self.branches_due_at()]
            .into_iter()
            .flatten()
            .min();
        super::live_panes::deadline(super::live_panes::LivePane::Candidates, due)
    }

    pub(super) fn candidates_effect(&mut self, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Focus(control) | Effect::Reveal(control) => {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
            Effect::RevealAfter(control) => {
                crate::ui_controls::reveal_near_top(control, widget::Id::new(LIST_ID), KEPT_ABOVE)
                    .map(cosmic::Action::App)
            }
            Effect::LeaveKeyboardOn(row) => {
                crate::interaction::leave_keyboard_on(row).map(cosmic::Action::App)
            }
            Effect::ReturnFocus(opener) => {
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            Effect::Show(card) => self.open_candidate(card),
            Effect::Work(action) => self.update_work_ui(*action),
            Effect::Board(crate::work_ui::Effect::OpenWorktree { project, path }) => {
                self.open_listed_worktree(project, path)
            }
            Effect::Board(effect) => self.work_effect(effect),
            Effect::Reviews(project_id) => {
                self.dispatch(Message::Sidebar(SidebarAction::BrowsePullRequests {
                    project_id,
                }))
            }
            Effect::SavePullRequestFilter(filter) => self.save_candidates_filter(filter),
            Effect::List(ticket, known) => {
                let items = self.candidates_ui.items();
                candidates_read(
                    super::request_failure::Activity::ViewCandidates,
                    move |client, authority| list(client, authority, known, items),
                    move |result| Action::Listed(ticket, result),
                )
            }
            Effect::Page(effect) => self.candidate_page_effect(effect),
            Effect::Copy(text) => iced::clipboard::write(text).map(cosmic::Action::App),
            Effect::OpenChat(chat) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(chat.to_string()))
            }
            Effect::Settle(chats) => self.mark_chats_done(&chats),
            Effect::Opened(read) => remember_read(read, Action::LookKept),
            Effect::MarkRead(rows) => mark_read(rows),
            Effect::Steward(command, rows) => {
                self.steward_command(command, steward_ui::Place::Candidates(rows))
            }
            Effect::ConfirmDismiss(targets) => self.ask_candidates_dismissal(targets),
            Effect::ConfirmDelete(worktrees) => self.ask_candidates_deletion(worktrees),
            Effect::Discard {
                ids,
                delete_worktrees,
            } => dismiss_candidates(ids, delete_worktrees),
            Effect::DeleteWorktrees {
                dismissed,
                text,
                refused,
                details,
                warning,
            } => self.delete_dismissed_worktrees(dismissed, text, refused, details, warning),
            Effect::Notice {
                text,
                details,
                warning,
            } => {
                let notice = if warning {
                    TransientNotice::warning(Raised::Asked, text)
                } else {
                    TransientNotice::success(Raised::Asked, text)
                };
                self.status = Some(match details {
                    Some(details) => notice.with_details(details),
                    None => notice,
                });
                Task::none()
            }
        }
    }

    /// Opens a row's work where the window reads it today: its open pull
    /// request, the page of what was filed from it, what its branch changes,
    /// or else its worktree.
    fn open_candidate(&mut self, card: CardRef) -> Task<Message> {
        let item = self
            .work_ui
            .board()
            .and_then(|board| board.items.iter().find(|item| card.names(item)));
        let pull_request = item
            .and_then(|item| item.pull_request.as_ref())
            .filter(|pull_request| pull_request.state == crate::work::PullRequestState::Open)
            .map(|pull_request| Destination::PullRequest {
                number: pull_request.number,
                url: pull_request.url.clone(),
            });
        let worktree = item
            .and_then(|item| item.worktree.as_ref())
            .map(|worktree| worktree.path.clone());
        let title = item.map(|item| item.title().into_owned());
        let filed = self.candidates_ui.filed_from(&card).map(|filed| filed.id);
        if pull_request.is_none()
            && let Some(filed) = filed
        {
            let effects = self.candidates_ui.open_page(filed);
            return Task::batch(
                effects
                    .into_iter()
                    .map(|effect| self.candidates_effect(effect))
                    .collect::<Vec<_>>(),
            );
        }
        if pull_request.is_none()
            && let Some(opened) = self.open_candidate_branch(&card)
        {
            return opened;
        }
        let destination = pull_request.or(worktree.map(Destination::Worktree));
        if let Some(Destination::PullRequest { number, .. }) = destination
            && let Some(project) = self.reviewed_here(&card.project, number)
        {
            // Opened with a key, it stays in the channel of the list.
            let by_key = (self.workspace.focused())
                .is_some_and(|list| self.candidates_row_for_keys(list).is_some());
            return self.review_candidate(project, card, number, by_key);
        }
        match destination {
            Some(Destination::Worktree(path)) => self.open_listed_worktree(card.project, path),
            Some(destination) => {
                self.update_work_ui(crate::work_ui::Action::OpenDestination(card, destination))
            }
            None => {
                self.status = Some(match title {
                    Some(title) => TransientNotice::warning(
                        Raised::Asked,
                        nothing_to_open(&title, !self.git_is_here(&card.project)),
                    ),
                    None => TransientNotice::success(
                        Raised::Asked,
                        "That work isn’t in Candidates any more.",
                    ),
                });
                Task::none()
            }
        }
    }

    /// Whether the project at `repository` is one this computer's Git reads.
    fn git_is_here(&self, repository: &Path) -> bool {
        self.sidebar_model.device.is_none()
            && !(self.sidebar_model.projects.iter())
                .find(|project| project.repository == repository)
                .is_some_and(|project| self.project_elsewhere(project.id))
    }

    /// Opens a worktree from the list, and says so when that changes nothing
    /// on screen.
    fn open_listed_worktree(&mut self, project: PathBuf, path: PathBuf) -> Task<Message> {
        let in_front = |app: &Self| {
            (
                app.active_workspace.clone(),
                app.durable.active_channel,
                app.workspace.focused(),
                app.slots_target(),
            )
        };
        let before = in_front(self);
        // What opening it says is told from what was said before.
        let said = self.status.take();
        let opened = self.work_effect(crate::work_ui::Effect::OpenWorktree {
            project,
            path: path.clone(),
        });
        if self.status.is_none() {
            self.status = if in_front(self) == before {
                // A refused one leaves the window where it was, elsewhere.
                Some(worktree_stayed(&path, self.has_worktree_in_front(&path)))
            } else {
                said
            };
        }
        opened
    }

    /// Whether the window is on the worktree at `path`, which it may have
    /// come to by another path, as through a symbolic link.
    fn has_worktree_in_front(&self, path: &Path) -> bool {
        (self.active_workspace.as_deref())
            .is_some_and(|front| self.known_worktree_roots.is_same_directory(front, path))
    }

    /// Opens what the branch of `card` changes in the pane its project's pull
    /// requests open in. None where Git here can't tell, or there is no
    /// branch.
    fn open_candidate_branch(&mut self, card: &CardRef) -> Option<Task<Message>> {
        let project = (self.sidebar_model.projects.iter())
            .find(|project| project.repository == card.project)?
            .id;
        if self.project_elsewhere(project) {
            return None;
        }
        let pane = self.pull_requests_card(&card.project);
        // One already shown stays as it was scrolled.
        let shown = pane.filter(|pane| {
            self.branch_page(*pane)
                .is_some_and(|branch| branch.card() == card)
        });
        let (pane, opened) = if let Some(pane) = shown {
            (pane, Task::none())
        } else {
            let (branch, effects) = self.candidates_ui.open_branch(card)?;
            let read = read_branch(branch.visit(), effects);
            let (pane, created) = match pane {
                Some(pane) => (pane, Task::none()),
                None => self.add_pull_requests_card(card.project.clone()),
            };
            if let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&pane) {
                pane.leave_candidates();
                pane.pending_number = None;
                pane.branch = Some(Box::new(branch));
            }
            (pane, Task::batch([created, read]))
        };
        self.candidates_ui.go_on_from(card.clone());
        let focus = cosmic::task::message(Message::FocusCard(pane));
        Some(Task::batch([opened, focus]))
    }

    fn branch_page(&self, card: CardId) -> Option<&BranchPage> {
        match self.cards.get(&card)? {
            CardRuntime::PullRequests(pane) => pane.branch.as_deref(),
            _ => None,
        }
    }

    /// Carries out what was done on the branch page `visit`, or takes the
    /// answer to one of its reads. One no longer shown has nothing to say.
    pub(super) fn update_branch_page(&mut self, visit: u64, action: PageAction) -> Task<Message> {
        let shown = self.cards.values_mut().find_map(|runtime| match runtime {
            CardRuntime::PullRequests(pane) => {
                (pane.branch.as_deref_mut()).filter(|branch| branch.visit() == visit)
            }
            _ => None,
        });
        let Some(branch) = shown else {
            return Task::none();
        };
        if matches!(action, PageAction::Back) {
            return self.open_candidates(None);
        }
        // Its row opens the pull request by now.
        if matches!(action, PageAction::OpenPullRequest) {
            let card = branch.card().clone();
            return self.open_candidate(card);
        }
        let project = branch.card().project.clone();
        let effects = branch.update(action);
        Task::batch(
            effects
                .into_iter()
                .map(|effect| match effect {
                    PageEffect::OpenWorktree(path) => {
                        self.open_listed_worktree(project.clone(), path)
                    }
                    effect => read_git(effect, move |action| Message::BranchPage(visit, action)),
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Does what a key does on the branch that `card` shows.
    pub(super) fn branch_key(&mut self, card: CardId, key: BranchKey) -> Task<Message> {
        match key {
            BranchKey::Back => self.open_candidates(None),
            BranchKey::Step { forward } => self.step_branch(card, forward),
        }
    }

    /// Opens the branch after the one `card` shows in the list, or the one
    /// before, or says that it is the last.
    fn step_branch(&mut self, card: CardId, forward: bool) -> Task<Message> {
        let Some(shown) = self.branch_page(card).map(|branch| branch.card().clone()) else {
            return Task::none();
        };
        let said = if !(self.candidates_enabled() && self.candidates_ui.ready()) {
            "Open Candidates to go through its branches."
        } else if let Some(next) = self.candidates_ui.branch_beside(&shown, forward) {
            let read = self.candidates_ui.opened(&next);
            let opened = self.open_candidate_branch(&next);
            return Task::batch([
                read.map_or_else(Task::none, |read| remember_read(read, Action::LookKept)),
                opened.unwrap_or_else(Task::none),
            ]);
        } else if forward && self.candidates_ui.folds_branches() {
            "That’s the last branch in Candidates, but for the older ones folded away."
        } else if forward {
            "That’s the last branch in Candidates."
        } else {
            "That’s the first branch in Candidates."
        };
        self.status = Some(TransientNotice::success(Raised::Asked, said));
        Task::none()
    }

    /// The open project at `repository`, where its pull request `number`
    /// opens in a review pane.
    fn reviewed_here(&self, repository: &Path, number: u64) -> Option<ProjectId> {
        (self.sidebar_model.projects.iter())
            .find(|project| project.repository == repository)
            .map(|project| project.id)
            .filter(|project| self.reviews_pull_request(*project, number))
    }

    /// Reviews a row's pull request, with the keyboard in the box that answers
    /// it, and has steps from it go through the candidates.
    fn review_candidate(
        &mut self,
        project: ProjectId,
        card: CardRef,
        number: u64,
        stay_in_channel: bool,
    ) -> Task<Message> {
        let opened = if stay_in_channel {
            self.review_pull_request_in_current_strip(project, number, false)
        } else {
            self.review_pull_request(project, number, false)
        };
        // It stays on another whose comment is being sent.
        if let Some(pane) = self.pull_requests_card_for(&card.project, number)
            && let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&pane)
            && pane.review.is_on(number)
        {
            pane.from_candidates = Some(number);
            // The pane's focus finds a box that is there already.
            pane.focus_answer = pane.review.triage_id().is_none();
            self.candidates_ui.go_on_from(card);
        }
        opened
    }

    /// [`Self::step_pull_request`] through the candidates, for a pull request
    /// that was opened from there. None for any other.
    pub(super) fn step_candidate(&mut self, card: CardId, forward: bool) -> Option<Task<Message>> {
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        // A Work pane closed since has forgotten its list.
        let shown = (pane.from_candidates)
            .filter(|_| self.candidates_enabled() && self.candidates_ui.ready())?;
        let next = self
            .candidates_ui
            .pull_requests_beside(&pane.repository, shown, forward)
            .into_iter()
            .find_map(|(card, number)| {
                let project = (self.sidebar_model.projects.iter())
                    .find(|project| project.repository == card.project)?;
                Some((project.id, card, number))
            });
        let said = match next {
            // One GitHub's last answer doesn't list opens by its number, but
            // only once it is known which repository it is in.
            Some((project, _, number))
                if self.repository_load.read_repository(project).is_none() =>
            {
                let why = (self.repository_load.github_availability.get(&project))
                    .map(GitHubAvailability::guidance)
                    .unwrap_or_else(|| "Its project is still loading.".into());
                format!("Pull request #{number} can’t be opened yet. {why}")
            }
            Some((project, card, number)) => {
                return Some(self.review_candidate(project, card, number, true));
            }
            None if forward && self.candidates_ui.folds_pull_requests() => {
                "That’s the last pull request in Candidates, but for the older ones folded away."
                    .into()
            }
            None if forward => "That’s the last pull request in Candidates.".into(),
            None => "That’s the first pull request in Candidates.".into(),
        };
        self.status = Some(TransientNotice::success(Raised::Asked, said));
        Some(Task::none())
    }

    /// Has the daemon remember the commit a pull request pane shows, once for
    /// each, so that the list no longer has it as unread. One loaded out of
    /// sight, or while the person is in another window, counts at the first
    /// read once it is before them. A commit pushed while the pane stays open
    /// counts only once they do something there: they may be elsewhere.
    pub(super) fn pull_request_read(&mut self, card: CardId) -> Task<Message> {
        if !self.candidates_enabled()
            || !self.refresh_ui.focused
            || self.workspace.visibility(card) != Some(VisibilityClass::Visible)
        {
            return Task::none();
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if !pane.attended || pane.branch.is_some() {
            return Task::none();
        }
        let Some((pull_request, commit, read_at)) = pane.review.shown_commit() else {
            return Task::none();
        };
        // What a read already on its way brings is part of the same look.
        pane.attended = pane.review.review_is_refreshing();
        let now = (pull_request.url.to_string(), commit.to_owned());
        if pane.read.as_ref() == Some(&now) {
            return Task::none();
        }
        // What was pushed since GitHub answered isn't on show.
        let look = Look {
            at_unix_ms: read_at,
            head: Some(now.1.clone()),
        };
        let item = ItemRef::of_pull_request(now.0.clone(), &pull_request.head_ref_name);
        let read = Read {
            items: vec![(item, look)],
            filed: Vec::new(),
        };
        pane.read = Some(now);
        self.candidates_ui.take_read(&read);
        remember_read(read, Action::LookKept)
    }

    /// Opens a pull request where no pane here shows it.
    pub(super) fn open_pull_request_on_github(&mut self, url: Url) -> Task<Message> {
        let read = self.candidates_ui.opened_on_github(url.as_str());
        Task::batch([
            read.map_or_else(Task::none, |read| remember_read(read, Action::LookKept)),
            self.open_clicked_link(url),
        ])
    }

    /// Remembers which work the view lists by its pull request.
    fn save_candidates_filter(
        &mut self,
        filter: crate::settings::PullRequestFilter,
    ) -> Task<Message> {
        if self.settings.candidates_pull_request_filter == filter {
            return Task::none();
        }
        self.settings.candidates_pull_request_filter = filter;
        self.save_settings_task(false)
    }

    fn candidate_page_effect(&mut self, effect: PageEffect) -> Task<Message> {
        // The page shown asked for this, now: its answer names it, and is
        // dropped if another page is shown by the time it arrives.
        let visit = self.candidates_ui.page_visit().unwrap_or_default();
        let page = move |action: PageAction| Action::Answer(visit, action);
        match effect {
            PageEffect::Focus(control) => {
                iced::widget::operation::focus(control).map(cosmic::Action::App)
            }
            PageEffect::ReturnFocus(opener) => {
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            PageEffect::Show { id, ticket, known } => candidates_read(
                super::request_failure::Activity::ViewCandidates,
                move |client, authority| show(client, authority, id, known),
                move |result| page(PageAction::Shown(ticket, result)),
            ),
            PageEffect::Earlier { id, before } => candidates_read(
                super::request_failure::Activity::ViewCandidates,
                move |client, authority| match client.candidates(
                    authority,
                    Request::Timeline {
                        id,
                        before: Some(before),
                        limit: TIMELINE_PAGE,
                    },
                )? {
                    Response::Timeline(timeline) => Ok(timeline),
                    response => Err(unexpected(&response)),
                },
                move |result| page(PageAction::EarlierRead(result)),
            ),
            effect @ (PageEffect::Tips(_)
            | PageEffect::Commits(_)
            | PageEffect::Describe { .. }
            | PageEffect::Compare(_)
            | PageEffect::CompareBranch(_)
            | PageEffect::Render { .. }) => {
                read_git(effect, move |action| Message::CandidatesUi(page(action)))
            }
            PageEffect::MarkViewed { id, through_ms } => candidates_read(
                super::request_failure::Activity::ViewCandidates,
                move |client, authority| {
                    client
                        .candidates(authority, Request::MarkViewed { id, through_ms })
                        .map(drop)
                },
                // Being seen is the daemon's to remember; a failure costs
                // only the next view's marks, so nothing answers it.
                |_| Action::Refresh,
            )
            .discard(),
            PageEffect::Steward(command) => {
                self.steward_command(command, steward_ui::Place::Candidate(visit))
            }
            PageEffect::Feedback { id, outgoing } => {
                let sent = outgoing.id;
                candidates_change(
                    move |client, authority| match client.candidates(
                        authority,
                        Request::Feedback {
                            id,
                            feedback_id: outgoing.id,
                            feedback: outgoing.feedback,
                            destination: outgoing.destination,
                        },
                    )? {
                        Response::Feedback(receipt) => Ok(receipt),
                        response => Err(unexpected(&response)),
                    },
                    move |result| page(PageAction::Sent(sent, result)),
                )
            }
            PageEffect::Discard {
                id,
                delete_worktree,
            } => candidates_change(
                move |client, authority| {
                    candidate(client.candidates(authority, Request::Discard { id })?)
                },
                move |result| page(PageAction::Discarded(delete_worktree, result)),
            ),
            PageEffect::DeleteWorktree(path) => {
                let found = self.sidebar_model.projects.iter().find_map(|project| {
                    let worktree = project
                        .worktrees
                        .iter()
                        .find(|worktree| worktree.path == path)?;
                    Some((project.id, worktree.id))
                });
                match found {
                    Some((project_id, worktree_id)) => {
                        self.ask_dismissed_worktree_deletion(project_id, worktree_id)
                    }
                    None => {
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            "The candidate was dismissed; its worktree isn’t open in this window, so it was kept",
                        ));
                        Task::none()
                    }
                }
            }
            PageEffect::EnsureChannel(id) => candidates_change(
                move |client, authority| {
                    candidate(client.candidates(authority, Request::EnsureChannel { id })?)
                },
                move |result| page(PageAction::ChannelReady(result)),
            ),
            // Only a branch nothing was filed from offers it.
            PageEffect::OpenWorktree(_) => Task::none(),
            PageEffect::OpenChannel(channel_id) => {
                self.dispatch(Message::Sidebar(SidebarAction::OpenChannel { channel_id }))
            }
            PageEffect::OpenSession(session) => {
                self.handle_chat_ui(chat_ui::Action::OpenSession(session.to_string()))
            }
            PageEffect::RevealTurn { session, item } => self.open_filed_turn(session, item),
            PageEffect::CreatePullRequest(candidate) => self.candidate_pull_request(*candidate),
            PageEffect::OpenPullRequest {
                project,
                number,
                url,
            } => self.open_candidate_pull_request(project, number, url),
            PageEffect::OpenUrl(url) => match Url::parse(&url) {
                Ok(url) if matches!(url.scheme(), "https" | "http") => self.open_clicked_link(url),
                _ => Task::none(),
            },
        }
    }

    /// Opens a pull request linked from a candidate's page in the native
    /// review pane when its project reviews it here, or on GitHub otherwise,
    /// recording the read look in Candidates either way.
    fn open_candidate_pull_request(
        &mut self,
        project: Option<PathBuf>,
        number: Option<u64>,
        url: String,
    ) -> Task<Message> {
        let Ok(url) = Url::parse(&url) else {
            return Task::none();
        };
        if !matches!(url.scheme(), "https" | "http") {
            return Task::none();
        }
        let parsed = crate::github_identity::PullRequestKey::from_url(url.as_str()).ok();
        let number = number.or_else(|| parsed.as_ref().map(|key| key.number));
        if let Some(number) = number
            && let Some(project_id) =
                self.candidate_pull_request_project(project.as_deref(), number, parsed.as_ref())
        {
            let card = self
                .sidebar_model
                .project(project_id)
                .map(|project| project.repository.as_path())
                .and_then(|repository| {
                    self.work_ui.board().and_then(|board| {
                        board
                            .items
                            .iter()
                            .find(|item| {
                                item.project == repository
                                    && item.pull_request.as_ref().is_some_and(|pull_request| {
                                        pull_request.state == crate::work::PullRequestState::Open
                                            && pull_request.number == number
                                    })
                            })
                            .map(CardRef::of)
                    })
                });
            return match card {
                Some(card) => self.review_candidate(project_id, card, number, false),
                None => self.review_pull_request(project_id, number, false),
            };
        }
        self.open_pull_request_on_github(url)
    }

    /// The open project whose review pane opens pull request `number` linked
    /// from a candidate page, matching `parsed`'s repository identity when
    /// known so a URL for another repository never opens this project's PR.
    fn candidate_pull_request_project(
        &self,
        repository: Option<&Path>,
        number: u64,
        parsed: Option<&crate::github_identity::PullRequestKey>,
    ) -> Option<ProjectId> {
        let matches_key = |project: ProjectId, key: &crate::github_identity::PullRequestKey| {
            self.pull_request_target(project, number)
                .is_some_and(|target| target.repository.same_repository(&key.repository))
        };
        repository
            .and_then(|repository| self.reviewed_here(repository, number))
            .filter(|project| parsed.is_none_or(|key| matches_key(*project, key)))
            .or_else(|| {
                let key = parsed?;
                self.sidebar_model
                    .projects
                    .iter()
                    .map(|project| project.id)
                    .find(|project| {
                        self.reviews_pull_request(*project, number) && matches_key(*project, key)
                    })
            })
    }

    /// Opens the pull request dialog on the candidate's worktree, its title
    /// and description the candidate's, and marks the candidate promoted
    /// once the pull request exists.
    fn candidate_pull_request(&mut self, candidate: wire::Candidate) -> Task<Message> {
        let Some(project_id) = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == candidate.project)
            .map(|project| project.id)
        else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Open the candidate’s project in this window to open its pull request",
            ));
            return Task::none();
        };
        let task = self.dispatch(Message::Sidebar(SidebarAction::CreatePullRequest {
            project_id,
            worktree: Some(candidate.worktree.clone()),
        }));
        if let Some(dialog) = &mut self.dialogs.pull_request
            && dialog.project_id == project_id
            && dialog.worktree.as_deref() == Some(candidate.worktree.as_path())
        {
            // What the person wrote for this branch stays as they left it.
            if !dialog.edited {
                dialog.title = candidate.title.clone();
                dialog.body = candidate.description.clone().into();
            }
            // The branch's own read finds what a remote branch is on GitHub.
            if dialog.base.trim().is_empty()
                && let Some(base) = candidate.base_branch.strip_prefix("refs/heads/")
            {
                dialog.base = base.to_owned();
            }
            dialog.candidate = Some(candidate.id);
        }
        task
    }

    /// Records that candidate `id` became the pull request at `url`: always,
    /// or only if it was filed from the branch `only_from`.
    pub(super) fn promote_candidate(
        &mut self,
        id: CandidateId,
        url: String,
        only_from: Option<String>,
    ) -> Task<Message> {
        candidates_change(
            move |client, authority| {
                if let Some(branch) = only_from {
                    let show = Request::Show { id };
                    let filed = candidate(client.candidates(authority.clone(), show)?)?;
                    if filed.branch != branch {
                        return Ok(filed);
                    }
                }
                candidate(client.candidates(
                    authority,
                    Request::Promote {
                        id,
                        pull_request: url,
                    },
                )?)
            },
            // The list and page read the promotion back, or the failure
            // leaves the candidate open to promote again.
            |_| Action::Refresh,
        )
    }
}

/// What to say when pressing the row of the work called `title` opens nothing,
/// as it has no worktree and Git here can't tell what its branch changes. The
/// reason is known only where that is because Git is on another computer.
fn nothing_to_open(title: &str, elsewhere: bool) -> String {
    if elsewhere {
        format!(
            "“{title}” has no worktree to open, and what it changes can be read only on its own \
             computer."
        )
    } else {
        format!("“{title}” couldn’t be opened. It has no worktree.")
    }
}

/// What to say when opening the worktree at `path` changed nothing on screen:
/// it was `shown` already, or it could not be opened, for a reason nothing
/// told.
fn worktree_stayed(path: &Path, shown: bool) -> TransientNotice {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy();
    if shown {
        TransientNotice::success(
            Raised::Asked,
            format!("The worktree “{name}” is already open here."),
        )
    } else {
        TransientNotice::warning(
            Raised::Asked,
            format!("The worktree “{name}” couldn’t be opened."),
        )
    }
}

/// Whether a daemon revision requires a full read compared against `known`.
/// Returns `None` when nothing changed; otherwise `Some(revision)` to record
/// once the full read finishes. A daemon that keeps no revision (`None`)
/// always forces a read.
fn changed_since_revision(
    revision: Option<wire::Revision>,
    known: Option<wire::Revision>,
) -> Option<Option<wire::Revision>> {
    (revision.is_none() || revision != known).then_some(revision)
}

/// The daemon's revision of the candidates, unless it is `known`, the one
/// what is shown was read at: then nothing needs reading. Read before the
/// candidates, so a change made while they are read leaves a newer revision
/// for the next check. A daemon that keeps none answers `None`, and
/// everything is read each time.
fn changed_since(
    client: &mut crate::control::ControlClient,
    known: Option<wire::Revision>,
) -> Result<Option<Option<wire::Revision>>, crate::control::ControlError> {
    Ok(changed_since_revision(client.candidate_revision()?, known))
}

/// The candidates' facts, not their Git ones, from the daemon: every
/// candidate a page at a time, newest first, and who is working; `None`
/// when nothing changed since the revision `known`.
fn list(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
    known: Option<wire::Revision>,
    items: Vec<ItemRef>,
) -> Result<Option<Listed>, crate::control::ControlError> {
    let Some(revision) = changed_since(client, known)? else {
        return Ok(None);
    };
    let mut candidates = Vec::new();
    let mut before = None;
    loop {
        match client.candidates(
            authority.clone(),
            Request::List {
                project: None,
                before,
                limit: wire::MAX_LIMIT,
            },
        )? {
            Response::List(page) => {
                candidates.extend(page.candidates);
                match page.earlier {
                    Some(earlier) if candidates.len() < MAX_LISTED => before = Some(earlier),
                    _ => break,
                }
            }
            response => return Err(unexpected(&response)),
        }
    }
    candidates.truncate(MAX_LISTED);
    let looks = looks(client, authority, items);
    Ok(Some(
        Listed::new(candidates, sessions(client), revision).with_looks(looks),
    ))
}

/// The person's last look at each of `items`. Not knowing costs only the
/// rows' unread marks, so a failure reads as a daemon that keeps none.
fn looks(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
    items: Vec<ItemRef>,
) -> Option<Looks> {
    let mut looks = Looks::with_capacity(items.len());
    for asked in items.chunks(MAX_ITEMS) {
        let request = ItemRequest::Read {
            items: asked.to_vec(),
        };
        let records = client
            .candidate_items(authority.clone(), request)
            .ok()
            .flatten()
            .filter(|records| records.len() == asked.len())?;
        let seen = records.into_iter().map(|record| record.seen);
        looks.extend(asked.iter().cloned().zip(seen));
    }
    Some(looks)
}

/// Has the daemon remember that the person has seen this work.
fn remember_read(
    read: Read,
    answer: impl FnOnce(Result<(), String>) -> Action + Send + 'static,
) -> Task<Message> {
    candidates_request(
        false,
        transport::Purpose::Mutation,
        super::request_failure::Activity::ChangeCandidates,
        move |client, authority| send_read(client, &authority, read),
        answer,
    )
}

fn send_read(
    client: &mut crate::control::ControlClient,
    authority: &crate::agent_execution::Authority,
    read: Read,
) -> Result<(), crate::control::ControlError> {
    for (item, look) in read.items {
        let seen = ItemRequest::Seen {
            item,
            head: look.head,
            at_unix_ms: Some(look.at_unix_ms),
        };
        client.candidate_items(authority.clone(), seen)?;
    }
    for (id, through_ms) in read.filed {
        client.candidates(authority.clone(), Request::MarkViewed { id, through_ms })?;
    }
    Ok(())
}

/// Has the daemon mark the work of these rows as read, one row at a time.
fn mark_read(rows: Vec<(CardRef, Read)>) -> Task<Message> {
    let activity = super::request_failure::Activity::ChangeCandidates;
    let scoped = transport::Context::capture().is_scoped();
    let cards = rows.iter().map(|(card, _)| card.clone()).collect();
    candidates_request(
        false,
        transport::Purpose::Mutation,
        activity,
        move |client, authority| {
            Ok(refusals(
                rows,
                |read| send_read(client, &authority, read),
                |error| super::request_failure::message(error, activity, scoped),
            ))
        },
        move |result| Action::MarkedRead(cards, result),
    )
}

/// Sends each row's request, and answers those that failed with the reason.
/// What the daemon refuses holds up no other row. Once it doesn't answer, the
/// rest fail with it rather than each wait as long.
fn refusals<T>(
    rows: Vec<(CardRef, T)>,
    mut send: impl FnMut(T) -> Result<(), crate::control::ControlError>,
    reason: impl Fn(crate::control::ControlError) -> String,
) -> Vec<(CardRef, String)> {
    let mut refused = Vec::new();
    let mut unanswered: Option<String> = None;
    for (card, request) in rows {
        if let Some(reason) = &unanswered {
            refused.push((card, reason.clone()));
            continue;
        }
        let Err(error) = send(request) else {
            continue;
        };
        let answered = matches!(error, crate::control::ControlError::Remote { .. });
        let reason = reason(error);
        if !answered {
            unanswered = Some(reason.clone());
        }
        refused.push((card, reason));
    }
    refused
}

/// One candidate, its newest events and who is working; `None` when
/// nothing changed since the revision `known`.
fn show(
    client: &mut crate::control::ControlClient,
    authority: crate::agent_execution::Authority,
    id: CandidateId,
    known: Option<wire::Revision>,
) -> Result<Option<Box<Shown>>, crate::control::ControlError> {
    let Some(revision) = changed_since(client, known)? else {
        return Ok(None);
    };
    let candidate = *candidate(client.candidates(authority.clone(), Request::Show { id })?)?;
    let timeline = match client.candidates(
        authority,
        Request::Timeline {
            id,
            before: None,
            limit: TIMELINE_PAGE,
        },
    )? {
        Response::Timeline(timeline) => timeline,
        response => return Err(unexpected(&response)),
    };
    Ok(Some(Box::new(Shown {
        candidate,
        timeline,
        sessions: sessions(client),
        revision,
    })))
}

/// The live sessions, for who filed and who works on each candidate. Not
/// knowing costs only those marks, so a failure reads as nobody.
fn sessions(client: &mut crate::control::ControlClient) -> Vec<Session> {
    let Ok(Reply::Directory(directory)) = client.agent(
        crate::agent_execution::Authority::default(),
        Operation::Directory(Scope::All),
    ) else {
        return Vec::new();
    };
    directory
        .caller
        .iter()
        .chain(&directory.sessions)
        .map(|entry| Session {
            id: entry.id,
            lineage: entry.lineage.0,
            title: entry.title.clone(),
            provider: entry.provider,
            state: entry.state,
            worktree: entry.worktree.clone(),
            channel: entry.channel,
        })
        .collect()
}

fn candidate(response: Response) -> Result<Box<wire::Candidate>, crate::control::ControlError> {
    match response {
        Response::Candidate(candidate) => Ok(candidate),
        response => Err(unexpected(&response)),
    }
}

fn unexpected(response: &Response) -> crate::control::ControlError {
    crate::control::ControlError::UnexpectedResponse {
        expected: "a candidates answer of another kind",
        actual: match response {
            Response::Candidate(_) => "a candidate",
            Response::List(_) => "a list of candidates",
            Response::Timeline(_) => "a candidate timeline",
            Response::Feedback(_) => "a feedback receipt",
            Response::ByChannel(_) => "a channel's candidate",
        },
    }
}

/// Dismisses each candidate in turn over one connection, off the update
/// thread, answering how each came out. A refusal for one
/// candidate does not stop the rest; losing the daemon fails those left.
fn dismiss_candidates(ids: Vec<CandidateId>, delete_worktrees: bool) -> Task<Message> {
    let activity = super::request_failure::Activity::ChangeCandidates;
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let fallback = ids.clone();
        let results = tokio::task::spawn_blocking(move || -> Dismissals {
            let mut client = match context.connect_for(true, transport::Purpose::Mutation, activity)
            {
                Ok(client) => client,
                Err(error) => {
                    return ids.into_iter().map(|id| (id, Err(error.clone()))).collect();
                }
            };
            let mut results = Vec::with_capacity(ids.len());
            let mut ids = ids.into_iter();
            while let Some(id) = ids.next() {
                let answer = client
                    .candidates(context.authority(), Request::Discard { id })
                    .and_then(candidate);
                match answer {
                    Ok(candidate) => results.push((id, Ok(candidate))),
                    Err(error) => {
                        // The daemon's answer refusing this one: the next
                        // can go on the same connection.
                        let answered = matches!(
                            error,
                            crate::control::ControlError::Remote { .. }
                                | crate::control::ControlError::UnexpectedResponse { .. }
                        );
                        let message = super::request_failure::message(error, activity, scoped);
                        results.push((id, Err(message.clone())));
                        if !answered {
                            // No answer, or a broken connection: a late
                            // reply to this request would be taken for the
                            // next one's, and every row would wait out its
                            // own timeout. The rest are left untried; the
                            // list read after the batch shows what became
                            // of this one.
                            let untried = format!("Not tried. {message}");
                            results.extend(ids.map(|id| (id, Err(untried.clone()))));
                            break;
                        }
                    }
                }
            }
            results
        })
        .await
        .unwrap_or_else(|error| {
            let failure = super::request_failure::Failure::of(activity, error).into_text();
            fallback
                .into_iter()
                .map(|id| (id, Err(failure.clone())))
                .collect()
        });
        Message::CandidatesUi(Action::Dismissed {
            delete_worktrees,
            results,
        })
    })
}

/// Runs one blocking daemon read off the update thread. A read never starts
/// a daemon: with none, there are no candidates to show.
fn candidates_read<T: Send + 'static>(
    activity: super::request_failure::Activity,
    request: impl FnOnce(
        &mut crate::control::ControlClient,
        crate::agent_execution::Authority,
    ) -> Result<T, crate::control::ControlError>
    + Send
    + 'static,
    answer: impl FnOnce(Result<T, String>) -> Action + Send + 'static,
) -> Task<Message> {
    candidates_request(false, transport::Purpose::Read, activity, request, answer)
}

/// Runs one blocking daemon change off the update thread.
fn candidates_change<T: Send + 'static>(
    request: impl FnOnce(
        &mut crate::control::ControlClient,
        crate::agent_execution::Authority,
    ) -> Result<T, crate::control::ControlError>
    + Send
    + 'static,
    answer: impl FnOnce(Result<T, String>) -> Action + Send + 'static,
) -> Task<Message> {
    candidates_request(
        true,
        transport::Purpose::Mutation,
        super::request_failure::Activity::ChangeCandidates,
        request,
        answer,
    )
}

fn candidates_request<T: Send + 'static>(
    may_start: bool,
    purpose: transport::Purpose,
    activity: super::request_failure::Activity,
    request: impl FnOnce(
        &mut crate::control::ControlClient,
        crate::agent_execution::Authority,
    ) -> Result<T, crate::control::ControlError>
    + Send
    + 'static,
    answer: impl FnOnce(Result<T, String>) -> Action + Send + 'static,
) -> Task<Message> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut client = context.connect_for(may_start, purpose, activity)?;
            request(&mut client, context.authority())
                .map_err(|error| super::request_failure::message(error, activity, scoped))
        })
        .await
        .unwrap_or_else(|error| {
            Err(super::request_failure::Failure::of(activity, error).into_text())
        });
        Message::CandidatesUi(answer(result))
    })
}

/// Carries out what the branch page `visit` reads.
pub(super) fn read_branch(visit: u64, effects: Vec<PageEffect>) -> Task<Message> {
    Task::batch(
        effects
            .into_iter()
            .map(|effect| read_git(effect, move |action| Message::BranchPage(visit, action)))
            .collect::<Vec<_>>(),
    )
}

/// Carries out what a page reads from Git, and none of its other effects.
fn read_git(
    effect: PageEffect,
    answer: impl Fn(PageAction) -> Message + Copy + Send + 'static,
) -> Task<Message> {
    match effect {
        PageEffect::Tips(candidate) => blocking(
            move || git::tips(&candidate),
            move |result| answer(PageAction::Tips(result)),
            answer(PageAction::Tips(Err(GIT_FAILED.to_owned()))),
        ),
        PageEffect::Commits(candidate) => blocking(
            move || git::commits(&candidate),
            move |result| answer(PageAction::Commits(result)),
            answer(PageAction::Commits(Err(GIT_FAILED.to_owned()))),
        ),
        PageEffect::Describe { project, oids } => blocking(
            move || git::describe(&project, &oids),
            move |described| answer(PageAction::Described(described)),
            answer(PageAction::Described(Default::default())),
        ),
        PageEffect::Compare(candidate) => blocking(
            move || git::compare(&candidate).map(Arc::new),
            move |result| answer(PageAction::Compared(result)),
            answer(PageAction::Compared(Err(GIT_FAILED.to_owned()))),
        ),
        PageEffect::CompareBranch(candidate) => blocking(
            move || git::compare_branch(&candidate).map(Arc::new),
            move |result| answer(PageAction::Compared(result)),
            answer(PageAction::Compared(Err(GIT_FAILED.to_owned()))),
        ),
        PageEffect::Render {
            comparison,
            files,
            theme,
            ticket,
        } => {
            // Files that failed to render say so, rather than reading
            // forever or being rendered again to fail the same way.
            let failed = Arc::new(crate::diff_view::RenderedDiff::Error(GIT_FAILED.to_owned()));
            let failed = files.iter().map(|file| (*file, failed.clone())).collect();
            blocking(
                move || git::render(&comparison, &files, theme),
                move |rendered| answer(PageAction::Rendered(ticket, rendered)),
                answer(PageAction::Rendered(ticket, failed)),
            )
        }
        _ => Task::none(),
    }
}

/// Runs a Git read on a blocking worker, answering `failed` if it panics so
/// the view does not wait on it forever.
fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    answer: impl FnOnce(T) -> Message + Send + 'static,
    failed: Message,
) -> Task<Message> {
    cosmic::task::future(async move {
        match tokio::task::spawn_blocking(work).await {
            Ok(value) => answer(value),
            Err(_) => failed,
        }
    })
}

const GIT_FAILED: &str = "Git stopped unexpectedly";

#[cfg(test)]
mod tests {
    use super::*;

    /// Feedback's menu leaves out an agent that isn't installed, and keeps
    /// every one the accounts have yet to answer for.
    #[test]
    fn only_an_agent_known_to_be_missing_is_unusable_for_feedback() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.account_ui.set_cli_for_test(Provider::Claude, true);
        app.account_ui.set_cli_for_test(Provider::Codex, false);
        let unusable = app.unusable_providers();
        assert!(unusable.contains(&Provider::Codex));
        assert!(!unusable.contains(&Provider::Claude));

        app.account_ui.set_provisional_for_test();
        assert!(!app.unusable_providers().contains(&Provider::Codex));
    }

    /// One row the daemon refuses holds up no other, and each keeps its own
    /// reason. A daemon that stopped answering isn't asked for the rest.
    #[test]
    fn marking_as_read_tries_every_row_the_daemon_answers_for() {
        use crate::control::ControlError;
        let card = |id: u32| CardRef {
            project: "/src/acme/.git".into(),
            key: crate::work::ItemKey::Branch(format!("topic-{id}")),
        };
        let rows = || -> Vec<(CardRef, u32)> { (1..=4).map(|id| (card(id), id)).collect() };
        let refusal = |id: u32| ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::Internal,
            message: format!("no {id}"),
            retryable: false,
        };
        let said = |error: ControlError| match error {
            ControlError::Remote { message, .. } => message,
            error => error.to_string(),
        };
        let mut asked = Vec::new();
        let refused = refusals(
            rows(),
            |id| {
                asked.push(id);
                if id % 2 == 0 {
                    Err(refusal(id))
                } else {
                    Ok(())
                }
            },
            said,
        );
        assert_eq!(asked, [1, 2, 3, 4]);
        assert_eq!(
            refused,
            [(card(2), "no 2".to_owned()), (card(4), "no 4".to_owned())]
        );

        let mut asked = Vec::new();
        let refused = refusals(
            rows(),
            |id| {
                asked.push(id);
                if id == 1 {
                    Ok(())
                } else {
                    Err(ControlError::ConnectionClosed)
                }
            },
            said,
        );
        assert_eq!(asked, [1, 2]);
        let closed = ControlError::ConnectionClosed.to_string();
        assert_eq!(refused, [2, 3, 4].map(|id| (card(id), closed.clone())));
    }

    fn filed() -> wire::Candidate {
        wire::Candidate {
            id: CandidateId::from(uuid::Uuid::from_u128(7)),
            title: "Close the seam".into(),
            description: String::new(),
            project: "/src/atlas/.git".into(),
            worktree: "/trees/atlas-seam".into(),
            branch: "fix/seam".into(),
            base_branch: "refs/heads/main".into(),
            author: None,
            created_ms: 100,
            updated_ms: 100,
            state: wire::State::Open,
            channel: None,
            last_viewed_ms: None,
            worktree_gone: false,
            session_ended: false,
        }
    }

    /// GitHub knows a base by its own name, not as `origin/main`.
    #[test]
    fn a_pull_request_from_a_candidate_never_goes_into_a_remote_s_copy() {
        for (base_branch, base) in [
            ("refs/heads/release", "release"),
            ("refs/remotes/origin/main", ""),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let candidate = wire::Candidate {
                base_branch: base_branch.into(),
                ..filed()
            };
            let project_id = ProjectId::new();
            app.sidebar_model.projects.push(SidebarProject::new(
                project_id,
                crate::repository::RepositoryId::new(),
                "atlas".into(),
                candidate.project.clone(),
                vec![SidebarWorktree::from_durable(
                    crate::model::WorktreeId::new(),
                    candidate.worktree.clone(),
                    Some(candidate.branch.clone()),
                )],
                Vec::new(),
            ));
            app.repository_load.github_availability.insert(
                project_id,
                GitHubAvailability::Ready {
                    repository_key: GitHubRepoKey::new("github.com", None, "owner", "repo")
                        .unwrap(),
                    pull_requests: Vec::new(),
                    read: None,
                },
            );
            drop(app.candidate_pull_request(candidate));
            let dialog = app.dialogs.pull_request.as_ref().expect("the dialog");
            assert_eq!(dialog.title, "Close the seam");
            assert_eq!(dialog.base, base);
        }
    }

    /// Work filed for review has a page to read, which its row opens and
    /// leaving gives the keyboard back to.
    #[test]
    fn a_row_opens_the_page_of_what_was_filed_from_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        drop(app.open_candidates(None));
        let filed = filed();
        let id = filed.id;
        let card = CardRef {
            project: filed.project.clone(),
            key: crate::work::ItemKey::Branch(filed.branch.clone()),
        };
        // The list waits for the board, though this branch has no card there.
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
                board: Arc::new(crate::work::Board {
                    generated_at_unix_ms: 1_000,
                    stale_after_days: 7,
                    projects: Vec::new(),
                    items: Vec::new(),
                    linear_unavailable: None,
                }),
                first: true,
            },
        )));
        let ticket = app.candidates_ui.reading_ticket().expect("a read");
        drop(app.update_candidates_ui(Action::Listed(
            ticket,
            Ok(Some(Listed::new(vec![filed], Vec::new(), None))),
        )));
        drop(app.update_candidates_ui(Action::Click(card)));
        assert_eq!(app.candidates_ui.page().map(|page| page.id()), Some(id));
        drop(app.update_candidates_ui(Action::Back));
        assert!(app.candidates_ui.page().is_none());
    }

    /// Feedback that isn't sent is saved with the window, so neither closing
    /// it, an update, a crash nor turning candidates off loses it.
    #[test]
    fn feedback_that_is_not_sent_is_saved_with_the_window() {
        use cosmic::iced::widget::text_editor;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        drop(app.sync_candidates_enabled());
        let id = CandidateId::from(uuid::Uuid::from_u128(7));
        drop(app.open_candidates(Some(id)));
        app.navigation_save = None;
        drop(app.update_candidates_ui(Action::Page(PageAction::Compose(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "Split this function".into(),
            ))),
        ))));
        assert!(app.navigation_save.is_some(), "typing alone saves it");
        assert_eq!(app.window_close_transient_blocker(), None);
        assert_eq!(app.window_update_blocker(), None);
        assert_eq!(
            app.persistent_workspace().unsent_text.feedback[&id].comment,
            "Split this function"
        );

        // Turned off, there is nowhere to show it, and it is still kept.
        app.settings.candidates_enabled = false;
        drop(app.sync_candidates_enabled());
        let saved = app.persistent_workspace().unsent_text.clone();
        assert_eq!(saved.feedback[&id].comment, "Split this function");

        // The window that comes back shows it where it was written.
        let mut back = crate::app::tests::context_inspector_test_app(false);
        back.settings.candidates_enabled = true;
        back.restore_unsent_text(saved);
        drop(back.open_candidates(Some(id)));
        let page = back.candidates_ui.page().expect("the page it was on");
        assert_eq!(page.composer_text().trim(), "Split this function");
    }

    /// Nothing opens this window again by itself, so closing it would lose
    /// the feedback it saves: it asks. An update opens it again, and doesn't.
    #[test]
    fn a_window_that_will_not_come_back_asks_about_feedback_that_is_not_sent() {
        use cosmic::iced::widget::text_editor;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.window_comes_back = false;
        app.settings.candidates_enabled = true;
        drop(app.sync_candidates_enabled());
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let id = CandidateId::from(uuid::Uuid::from_u128(7));
        drop(app.open_candidates(Some(id)));
        assert_eq!(app.window_close_transient_blocker(), None);
        drop(app.update_candidates_ui(Action::Page(PageAction::Compose(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "Split this function".into(),
            ))),
        ))));
        drop(app.update_candidates_ui(Action::Back));
        assert_eq!(app.window_update_blocker(), None);

        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        drop(app.update(Message::ReturnToFeedbackBeforeClose));
        assert_eq!(app.dialogs.transient_work_close, None);
        let page = app
            .candidates_ui
            .page()
            .expect("the page it was written on");
        assert_eq!(page.id(), id);
        assert_eq!(page.composer_text().trim(), "Split this function");

        drop(app.update(Message::WindowCloseRequested(window)));
        let asked = app.dialogs.automation_close_generation;
        drop(app.update(Message::DiscardFeedbackAndClose(asked - 1)));
        assert_eq!(
            app.dialogs.transient_work_close,
            Some(window),
            "an answer to an earlier question discards nothing"
        );
        drop(app.update(Message::DiscardFeedbackAndClose(asked)));
        assert_eq!(app.dialogs.transient_work_close, None);
        assert_eq!(app.window_close_transient_blocker(), None);
        assert!(app.persistent_workspace().unsent_text.feedback.is_empty());
    }

    /// A row without a pull request opens what its branch changes in the pane
    /// its pull request would open in. From there the arrows go on to the
    /// next, Escape goes back to the list, and a pull request takes its
    /// place.
    #[test]
    fn a_row_opens_what_its_branch_changes_where_its_pull_request_would_open() {
        use crate::candidates_ui::test_support as list;
        use cosmic::iced::keyboard::{Key, Location, Modifiers, key, key::Named};
        let (mut app, _) = crate::app::tests::pull_request_test_app(&[7]);
        app.settings.candidates_enabled = true;
        drop(app.open_candidates(None));
        let mut listed = list::board(
            &["atlas"],
            vec![
                list::branch("atlas", "fix/zoom", "Keep the zoom", 1),
                list::branch("atlas", "fix/seam", "Close the seam", 2),
            ],
        );
        // The project the window has open.
        listed.projects[0].repository = "/repo".into();
        for item in &mut listed.items {
            item.project = "/repo".into();
        }
        let [zoom, seam] = [0, 1].map(|item| CardRef::of(&listed.items[item]));
        app.candidates_ui = list::viewing(listed, Vec::new());
        app.candidates_ui.set_local(true);
        let shown = |app: &Cagents| {
            let pane = app.pull_requests_card(Path::new("/repo"))?;
            app.branch_page(pane).map(|branch| branch.card().clone())
        };
        let press = |app: &mut Cagents, key| {
            let key = Key::Named(key);
            let event = keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
                location: Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            };
            let card = app.pull_requests_card(Path::new("/repo")).unwrap();
            let message = app.candidate_tab_key(card, &event).expect("a key it takes");
            app.notices.clear();
            drop(app.update(message));
            let said = app.notices.recent().next();
            said.map(|entry| entry.notice.message.clone())
        };

        drop(app.update_candidates_ui(Action::Click(zoom.clone())));
        assert_eq!(shown(&app), Some(zoom.clone()));
        let pane = app.pull_requests_card(Path::new("/repo")).unwrap();
        let first = app.branch_page(pane).unwrap().visit();
        assert_eq!(press(&mut app, Named::ArrowDown), None);
        assert_eq!(shown(&app), Some(seam.clone()));
        // What the one before was still reading isn't about this one.
        let late = PageAction::Compared(Err("late".into()));
        drop(app.update(Message::BranchPage(first, late)));
        assert_eq!(shown(&app), Some(seam.clone()));
        let last = "That’s the last branch in Candidates.";
        assert_eq!(press(&mut app, Named::ArrowDown), Some(last.into()));
        assert_eq!(press(&mut app, Named::ArrowUp), None);
        assert_eq!(shown(&app), Some(zoom.clone()));

        drop(app.update(Message::FocusCard(pane)));
        press(&mut app, Named::Escape);
        let front = app.workspace.focused().unwrap();
        assert!(matches!(app.cards.get(&front), Some(CardRuntime::Work)));

        // A pull request asked for since is what the pane shows.
        let action = crate::pull_request_review::Action::OpenNumber(7);
        drop(app.update(Message::PullRequestReview { card: pane, action }));
        assert_eq!(shown(&app), None);
    }

    /// The page of a branch leads to the pull request opened from it since,
    /// which takes its place.
    #[test]
    fn a_branch_page_opens_the_pull_request_the_branch_got() {
        use crate::candidates_ui::test_support as list;
        let (mut app, _) = crate::app::tests::pull_request_test_app(&[7]);
        app.settings.candidates_enabled = true;
        drop(app.open_candidates(None));
        app.candidates_ui.set_local(true);
        let mut item = list::branch("atlas", "fix/zoom", "Keep the zoom", 1);
        item.project = "/repo".into();
        let card = CardRef::of(&item);
        let show = |app: &mut Cagents, revision, item: &crate::work::Item| {
            let mut board = list::board(&["atlas"], vec![item.clone()]);
            board.projects[0].repository = "/repo".into();
            let watch = crate::work_ui::Watch::Board {
                version: crate::work_ui::BoardVersion {
                    daemon: Arc::new(crate::model::DaemonRun::from(
                        crate::model::HostSessionProof {
                            host_session_id: crate::model::HostSessionId::new("host"),
                            boot_id: crate::model::BootId::new("boot"),
                            host_incarnation: crate::model::HostIncarnation::new("one"),
                        },
                    )),
                    revision,
                },
                board: Arc::new(board),
                first: revision == 1,
            };
            let generation = app.work_ui.watch_generation();
            drop(app.update_work_ui(crate::work_ui::Action::Watched(generation, watch)));
        };
        show(&mut app, 1, &item);
        drop(app.open_candidate(card.clone()));
        let pane = app.pull_requests_card(Path::new("/repo")).unwrap();
        let visit = app.branch_page(pane).expect("its branch is shown").visit();

        // The board keeps coming while the Work pane shows something else.
        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Worktrees,
        )));
        app.workspace.resize_viewport(2_400.0);
        app.workspace.native_scroll(0.0, 2_400.0);
        app.refresh_ui.focused = true;
        assert!(app.work_board_watched());
        item.pull_request = Some(list::pull_request(7, "Keep the zoom"));
        show(&mut app, 2, &item);
        assert!(app.candidates_ui.open_branch(&card).is_none(), "it has one");
        assert!(app.branch_page(pane).is_some());
        drop(app.update(Message::BranchPage(visit, PageAction::OpenPullRequest)));
        assert!(app.branch_page(pane).is_none());
        let Some(CardRuntime::PullRequests(pane)) = app.cards.get(&pane) else {
            panic!("its pane is open");
        };
        assert!(pane.review.is_on(7));
    }

    /// A row that leads nowhere says why, and so does one whose worktree is
    /// open already.
    #[test]
    fn a_row_that_changes_nothing_on_screen_says_so() {
        let (mut app, project) = crate::app::tests::pull_request_test_app(&[]);
        let said = |app: &mut Cagents| app.status.take().map(|notice| notice.message);
        // One the sidebar doesn't list opens by its path alone.
        let open = Effect::Board(crate::work_ui::Effect::OpenWorktree {
            project: "/unlisted".into(),
            path: "/repo".into(),
        });
        drop(app.candidates_effect(open.clone()));
        assert_eq!(said(&mut app), None);
        drop(app.candidates_effect(open));
        assert_eq!(
            said(&mut app).as_deref(),
            Some("The worktree “repo” is already open here.")
        );
        assert_eq!(
            worktree_stayed(Path::new("/repo/zoom"), false).message,
            "The worktree “zoom” couldn’t be opened."
        );
        // The window can have come to it through a link.
        let link = Path::new("/links/repo");
        assert!(app.has_worktree_in_front(Path::new("/repo")));
        assert!(!app.has_worktree_in_front(link));
        let forms = HashMap::from([(link.to_owned(), Some("/repo".into()))]);
        app.known_worktree_roots.seed_canonical_paths(&forms);
        assert!(app.has_worktree_in_front(link));

        let card = CardRef {
            project: "/repo".into(),
            key: crate::work::ItemKey::Branch("fix/zoom".into()),
        };
        drop(app.open_candidate(card));
        assert_eq!(
            said(&mut app).as_deref(),
            Some("That work isn’t in Candidates any more.")
        );
        assert!(app.sidebar_model.project(project).is_some());
        assert!(app.git_is_here(Path::new("/repo")));
        assert_eq!(
            nothing_to_open("Keep the zoom", false),
            "“Keep the zoom” couldn’t be opened. It has no worktree."
        );
        assert_eq!(
            nothing_to_open("Keep the zoom", true),
            "“Keep the zoom” has no worktree to open, and what it changes can be read only on \
             its own computer."
        );
    }

    /// Whether feedback on its way arrives is not known yet, so the window
    /// waits for it, with candidates on or off.
    #[test]
    fn the_window_waits_for_feedback_on_its_way() {
        use cosmic::iced::widget::text_editor;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        drop(app.sync_candidates_enabled());
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        drop(app.open_candidates(Some(CandidateId::from(uuid::Uuid::from_u128(7)))));
        drop(app.update_candidates_ui(Action::Page(PageAction::Compose(
            text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                "Split this function".into(),
            ))),
        ))));
        drop(app.update_candidates_ui(Action::Page(PageAction::Send)));
        app.settings.candidates_enabled = false;
        drop(app.sync_candidates_enabled());
        assert!(app.window_update_blocker().is_some());
        drop(app.update(Message::WindowCloseRequested(window)));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
    }

    /// The list opens on pull requests. Another choice stays when the pane is
    /// opened again, and is not the Worktrees view's.
    #[test]
    fn the_list_opens_on_pull_requests_and_keeps_another_choice() {
        use crate::settings::PullRequestFilter;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.settings.candidates_enabled = true;
        drop(app.open_candidates(None));
        assert_eq!(
            app.candidates_ui.pull_request_filter(),
            PullRequestFilter::With
        );
        assert_eq!(
            app.worktrees_ui.pull_request_filter(),
            PullRequestFilter::Any
        );

        drop(app.update_candidates_ui(Action::PullRequests(PullRequestFilter::Without)));
        app.refresh_candidates_pane();
        assert_eq!(
            app.candidates_ui.pull_request_filter(),
            PullRequestFilter::Without
        );
        assert_eq!(
            app.settings.candidates_pull_request_filter,
            PullRequestFilter::Without
        );
        assert_eq!(
            app.worktrees_ui.pull_request_filter(),
            PullRequestFilter::Any
        );
    }

    #[test]
    fn changed_since_distinguishes_unchanged_moved_and_unversioned_daemons() {
        let r1 = wire::Revision {
            epoch: uuid::Uuid::from_u128(1),
            sequence: 10,
        };
        let r2 = wire::Revision {
            epoch: uuid::Uuid::from_u128(1),
            sequence: 11,
        };
        let r_restarted = wire::Revision {
            epoch: uuid::Uuid::from_u128(2),
            sequence: 10,
        };

        // First read (`known: None`) always reads and remembers `r1`.
        assert_eq!(changed_since_revision(Some(r1), None), Some(Some(r1)));
        // Matching revision skips the full read.
        assert_eq!(changed_since_revision(Some(r1), Some(r1)), None);
        // Moved sequence or new daemon epoch triggers a full read.
        assert_eq!(changed_since_revision(Some(r2), Some(r1)), Some(Some(r2)));
        assert_eq!(
            changed_since_revision(Some(r_restarted), Some(r1)),
            Some(Some(r_restarted))
        );
        // Older daemon returning `None` always triggers a full read.
        assert_eq!(changed_since_revision(None, Some(r1)), Some(None));
        assert_eq!(changed_since_revision(None, None), Some(None));
    }

    fn candidate_page_with_pr_board(app: &mut Cagents, project_path: &str, number: u64, url: &str) {
        app.settings.candidates_enabled = true;
        drop(app.open_candidates(None));
        let filed = wire::Candidate {
            id: CandidateId::from(uuid::Uuid::from_u128(42)),
            title: "Ship the change".into(),
            description: String::new(),
            project: project_path.into(),
            worktree: project_path.into(),
            branch: "feature".into(),
            base_branch: "refs/heads/main".into(),
            author: None,
            created_ms: 100,
            updated_ms: 100,
            state: wire::State::Promoted {
                pull_request: url.to_owned(),
            },
            channel: None,
            last_viewed_ms: Some(100),
            worktree_gone: false,
            session_ended: false,
        };
        let id = filed.id;
        let item = crate::work::Item {
            project: project_path.into(),
            project_name: "project".into(),
            key: crate::work::ItemKey::Branch("feature".into()),
            branch: Some("feature".into()),
            worktree: None,
            head: None,
            comparison: None,
            dirty: None,
            pull_request: Some(crate::work::PullRequest {
                number,
                title: format!("Change {number}"),
                url: url.to_owned(),
                state: crate::work::PullRequestState::Open,
                draft: false,
                head_oid: "a".repeat(40),
                contains_local_head: true,
                checks: None,
                review: None,
                updated_at: "2026-01-01T00:00:00Z".into(),
                read: None,
                size: None,
                created_at: None,
                mergeable: None,
            }),
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: crate::work::Column::InProgress,
            derived: crate::work::Column::InProgress,
            pinned: false,
            head_comparison: None,
            subject: None,
            summary: None,
            size: None,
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
                board: Arc::new(crate::work::Board {
                    generated_at_unix_ms: 1_000,
                    stale_after_days: 7,
                    projects: vec![crate::work::Project {
                        repository: project_path.into(),
                        name: "project".into(),
                        root: Some(project_path.into()),
                        base: Some("origin/main".into()),
                        scanned_at_unix_ms: Some(1_000),
                        scan_error: None,
                        forge: crate::work::Forge::Synced {
                            at_unix_ms: 1_000,
                            error: None,
                        },
                    }],
                    items: vec![item],
                    linear_unavailable: None,
                }),
                first: true,
            },
        )));
        let pr_ref = ItemRef::of_pull_request(url.to_owned(), "feature");
        let ticket = app.candidates_ui.reading_ticket().expect("a read");
        let looks = HashMap::from([(pr_ref.clone(), None)]);
        drop(app.update_candidates_ui(Action::Listed(
            ticket,
            Ok(Some(
                Listed::new(vec![filed], Vec::new(), None).with_looks(Some(looks)),
            )),
        )));
        assert!(
            app.candidates_ui.items().contains(&pr_ref),
            "PR row is listed in Candidates"
        );
        drop(app.open_candidates(Some(id)));
        assert_eq!(app.candidates_ui.page().map(|page| page.id()), Some(id));
        assert!(
            app.candidates_ui
                .page()
                .and_then(|page| page.candidate())
                .is_some()
        );
    }

    #[test]
    fn candidate_page_view_pull_request_opens_native_review_pane_when_project_is_open() {
        let url = "https://github.com/o/r/pull/7";
        for number in [Some(7), None] {
            let (mut app, _) = crate::app::tests::pull_request_test_app(&[7]);
            app.settings.pull_request_open_target = PullRequestOpenTarget::Review;
            candidate_page_with_pr_board(&mut app, "/repo", 7, url);

            drop(
                app.update_candidates_ui(Action::Page(PageAction::ViewPullRequest {
                    number,
                    url: url.to_owned(),
                })),
            );

            let pane = app
                .pull_requests_card(Path::new("/repo"))
                .and_then(|card| match app.cards.get(&card) {
                    Some(CardRuntime::PullRequests(pane)) => Some(pane),
                    _ => None,
                })
                .expect("native PR review pane opens for open project");
            assert!(pane.review.is_on(7));
            assert_eq!(pane.from_candidates, Some(7));
        }
    }

    #[test]
    fn candidate_page_view_pull_request_falls_back_to_github_and_marks_read() {
        let url = "https://github.com/o/r/pull/7";

        // Browser preference: skips the native review pane and marks the PR read.
        let (mut app, _) = crate::app::tests::pull_request_test_app(&[7]);
        app.settings.pull_request_open_target = PullRequestOpenTarget::Link;
        candidate_page_with_pr_board(&mut app, "/repo", 7, url);

        drop(
            app.update_candidates_ui(Action::Page(PageAction::ViewPullRequest {
                number: Some(7),
                url: url.to_owned(),
            })),
        );

        assert!(app.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(
            app.candidates_ui.opened_on_github(url),
            None,
            "opening on GitHub already recorded the read look"
        );

        // Closed project: skips the native review pane and marks the PR read.
        let mut closed = crate::app::tests::context_inspector_test_app(false);
        closed.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        candidate_page_with_pr_board(&mut closed, "/repo", 7, url);

        drop(
            closed.update_candidates_ui(Action::Page(PageAction::ViewPullRequest {
                number: None,
                url: url.to_owned(),
            })),
        );

        assert!(closed.pull_requests_card(Path::new("/repo")).is_none());
        assert_eq!(
            closed.candidates_ui.opened_on_github(url),
            None,
            "fallback for a closed project still records the read look"
        );

        // Different repository with the same PR number does not open `/repo`'s PR #7.
        let (mut other, _) = crate::app::tests::pull_request_test_app(&[7]);
        other.settings.pull_request_open_target = PullRequestOpenTarget::Review;
        candidate_page_with_pr_board(&mut other, "/repo", 7, url);

        drop(
            other.update_candidates_ui(Action::Page(PageAction::ViewPullRequest {
                number: None,
                url: "https://github.com/other/repo/pull/7".to_owned(),
            })),
        );

        assert!(other.pull_requests_card(Path::new("/repo")).is_none());
    }

    #[test]
    fn late_channel_ready_does_not_pull_focus_after_leaving_candidate_page() {
        let setup = || {
            let (mut app, first_channel, second_channel, _conversation) =
                crate::app::channel_ui::tests::channel_with_a_conversation();
            app.settings.candidates_enabled = true;
            drop(app.select_channel(first_channel));
            drop(app.open_candidates(None));
            app.workspace.resize_viewport(1200.0);
            assert!(app.work_pane_visible());
            assert!(app.work_ui.shows_candidates());

            let filed = wire::Candidate {
                id: CandidateId::from(uuid::Uuid::from_u128(77)),
                title: "Close the seam".into(),
                description: String::new(),
                project: "/repo/.git".into(),
                worktree: "/repo".into(),
                branch: "fix/seam".into(),
                base_branch: "refs/heads/main".into(),
                author: None,
                created_ms: 100,
                updated_ms: 100,
                state: wire::State::Open,
                channel: None,
                last_viewed_ms: None,
                worktree_gone: false,
                session_ended: false,
            };
            let ticket = app.candidates_ui.reading_ticket().expect("a read");
            drop(app.update_candidates_ui(Action::Listed(
                ticket,
                Ok(Some(Listed::new(vec![filed.clone()], Vec::new(), None))),
            )));
            drop(app.open_candidates(Some(filed.id)));
            let visit = app.candidates_ui.page_visit().expect("a page is open");
            assert_eq!(app.durable.active_channel, Some(first_channel));
            (app, first_channel, second_channel, filed, visit)
        };

        // After Back, a late ChannelReady records the channel on the candidate
        // without switching away from the active channel.
        let (mut app, first_channel, second_channel, mut filed, visit) = setup();
        let id = filed.id;
        filed.channel = Some(second_channel);
        drop(app.update_candidates_ui(Action::Back));
        drop(app.update_candidates_ui(Action::Answer(
            visit,
            PageAction::ChannelReady(Ok(Box::new(filed))),
        )));
        assert_eq!(app.durable.active_channel, Some(first_channel));
        assert_eq!(
            app.candidates_ui
                .candidates()
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.channel),
            Some(second_channel)
        );

        // Switching the Work pane away from Candidates also suppresses opening
        // the channel from a late ChannelReady while keeping candidate state fresh.
        let (mut app, first_channel, second_channel, mut filed, visit) = setup();
        let id = filed.id;
        filed.channel = Some(second_channel);
        drop(app.update_work_ui(crate::work_ui::Action::Layout(
            crate::work_ui::Layout::Worktrees,
        )));
        drop(app.update_candidates_ui(Action::Answer(
            visit,
            PageAction::ChannelReady(Ok(Box::new(filed))),
        )));
        assert_eq!(app.durable.active_channel, Some(first_channel));
        assert_eq!(
            app.candidates_ui
                .candidates()
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.channel),
            Some(second_channel)
        );

        // Moving to another channel so the Work pane is off-screen suppresses
        // pulling the user back when the late ChannelReady arrives.
        let (mut app, first_channel, second_channel, mut filed, visit) = setup();
        let id = filed.id;
        filed.channel = Some(first_channel);
        drop(app.select_channel(second_channel));
        assert_eq!(app.durable.active_channel, Some(second_channel));
        assert!(!app.work_pane_visible());
        drop(app.update_candidates_ui(Action::Answer(
            visit,
            PageAction::ChannelReady(Ok(Box::new(filed))),
        )));
        assert_eq!(app.durable.active_channel, Some(second_channel));
        assert_eq!(
            app.candidates_ui
                .candidates()
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.channel),
            Some(first_channel)
        );

        // Staying on the visible candidate page still opens the channel as expected.
        let (mut app, _first_channel, second_channel, mut filed, visit) = setup();
        let id = filed.id;
        filed.channel = Some(second_channel);
        drop(app.update_candidates_ui(Action::Answer(
            visit,
            PageAction::ChannelReady(Ok(Box::new(filed))),
        )));
        assert_eq!(app.durable.active_channel, Some(second_channel));
        assert_eq!(
            app.candidates_ui
                .candidates()
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.channel),
            Some(second_channel)
        );
    }
}
