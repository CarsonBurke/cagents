//! The inspector's Work and Mentioned sections: the pull requests a chat
//! pane's conversation worked on and the worktrees it edited, and, when the
//! settings ask, the pull requests it only mentioned. The daemon keeps the
//! list and each pull request's state, changes and checks current while the
//! pane's inspector is shown. Choosing a row binds the inspector's changes
//! and files to that work.

use super::*;

mod conversation;
mod copy;
mod memory;

pub(super) use memory::Memory as PullRequestMemory;
use memory::can_label_links;

pub(super) use conversation::WorkKey;
// The inspected conversation's chats label their links from the same list.
pub(super) use conversation::Watch as ConversationWatch;
pub(super) use conversation::copy_menu;
pub(super) use conversation::watch_retry_delay;
pub(super) use copy::{CopyAs, Copying};

/// How long the Work header's copy button says it copied.
const COPIED_SHOWN: Duration = Duration::from_millis(1500);

/// Conversations with a current pull-request list in a mounted inspector.
/// Keeps up to 8 entries inline on the stack so routine postlude updates
/// perform zero heap allocations, spilling to a `HashSet` only when a window
/// simultaneously mounts more than 8 distinct listed inspectors.
pub(super) enum ListedWatched {
    Inline { ids: [TerminalId; 8], len: usize },
    Heap(HashSet<TerminalId>),
}

impl PartialEq for ListedWatched {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Inline { ids: a, len: a_len }, Self::Inline { ids: b, len: b_len }) => {
                a_len == b_len && a[..*a_len].iter().all(|id| b[..*b_len].contains(id))
            }
            (Self::Heap(a), Self::Heap(b)) => a == b,
            (Self::Inline { ids, len }, Self::Heap(set))
            | (Self::Heap(set), Self::Inline { ids, len }) => {
                *len == set.len() && ids[..*len].iter().all(|id| set.contains(id))
            }
        }
    }
}

impl Eq for ListedWatched {}

impl Default for ListedWatched {
    fn default() -> Self {
        Self::Inline {
            ids: [TerminalId::from_uuid(uuid::Uuid::nil()); 8],
            len: 0,
        }
    }
}

impl ListedWatched {
    pub(super) fn contains(&self, id: &TerminalId) -> bool {
        match self {
            Self::Inline { ids, len } => ids[..*len].contains(id),
            Self::Heap(set) => set.contains(id),
        }
    }

    fn insert(&mut self, id: TerminalId) {
        match self {
            Self::Inline { ids, len } => {
                if ids[..*len].contains(&id) {
                    return;
                }
                if *len < ids.len() {
                    ids[*len] = id;
                    *len += 1;
                } else {
                    let mut set: HashSet<TerminalId> = ids.iter().copied().collect();
                    set.insert(id);
                    *self = Self::Heap(set);
                }
            }
            Self::Heap(set) => {
                set.insert(id);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// A shown inspector's conversation's pull requests changed.
    Conversation(conversation::Watch),
    /// Open a listed pull request, in the review pane or on GitHub as the
    /// settings choose.
    Open {
        repository: GitHubRepoKey,
        number: u64,
        url: Url,
    },
    /// Show this work's changes and files in `card`'s inspector.
    Choose {
        card: CardId,
        key: WorkKey,
    },
    /// Fold or unfold an open pull request's checks beneath its Work row
    /// without opening or closing the review pane.
    ToggleChecks {
        card: CardId,
        key: WorkKey,
    },
    /// Open one check's details page.
    OpenCheck(Url),
    /// Open a listed pull request in the browser.
    OpenInBrowser(Url),
    /// Show this work's changes in `card`'s inspector, from its row's menu.
    ShowChanges {
        card: CardId,
        key: WorkKey,
    },
    /// Put a row's link, branch or path on the clipboard.
    Copy {
        text: String,
        notice: String,
    },
    /// Put `card`'s pull requests that `copying` names on the clipboard,
    /// `format`, or as the settings choose.
    CopyPullRequests {
        card: CardId,
        copying: Copying,
        format: Option<CopyAs>,
    },
    /// The Work header's copy button stops saying it copied, unless it
    /// copied again since `at`.
    CopySettled {
        card: CardId,
        at: Instant,
    },
    /// Open a row's worktree in the file manager, or in a device window,
    /// in the device's files.
    OpenFolder(PathBuf),
    /// Show or fold the merged pull requests `card`'s Work list folds into
    /// one row.
    ToggleMerged(CardId),
    /// Open `card`'s Work search, or close it while it is open and empty,
    /// from the Work header's search button.
    SearchWork(CardId),
    /// List the work of the pane's conversation alone in Candidates.
    OpenInCandidates(CardId),
    /// The text of `card`'s Work search changed.
    SearchWorkInput {
        card: CardId,
        query: String,
    },
    /// The keyboard left `card`'s Work search: an empty one closes.
    SearchWorkLeft(CardId),
    /// Escape in `card`'s Work search: clear and close it.
    CloseWorkSearch(CardId),
    /// Open the page of the candidate filed from a row's worktree.
    OpenCandidate(crate::candidates::CandidateId),
    /// What the store held of the conversations' lists, read after the
    /// first frame.
    MemoryLoaded(Result<memory::Loaded, memory::StoreFailure>),
    /// Save the conversations' lists remembered since the last save.
    SaveMemory,
    MemorySaved(memory::Saved),
}

/// The newest list a chat can label from, including a confirmed empty list.
/// When GitHub couldn't be read for a row, the inspector can fill it with
/// the facts the chat took earlier or the memory store held.
pub(super) fn labelling_list(
    inspector: Option<&Arc<crate::work::ConversationPullRequests>>,
    taken: &cagents_ui_transcript::chat_ui::pull_request_links::Inspected,
    conversation: TerminalId,
    remembered: Option<&memory::Remembered>,
) -> Option<Arc<crate::work::ConversationPullRequests>> {
    let taken = taken
        .list()
        .filter(|list| taken.conversation() == Some(conversation) && can_label_links(list));
    let prior_at = taken
        .map(|list| list.generated_at_unix_ms)
        .max(remembered.map(|held| held.listed_at));
    if let Some(listed) = inspector.filter(|list| {
        can_label_links(list) && prior_at.is_none_or(|at| list.generated_at_unix_ms >= at)
    }) {
        // `Memory::remember` took this list first, filling those rows.
        let filled = remembered.filter(|remembered| {
            remembered.listed_at == listed.generated_at_unix_ms
                && listed
                    .pull_requests
                    .iter()
                    .any(|row| row.pull_request.is_none())
        });
        return Some(filled.map_or_else(|| listed.clone(), |held| held.with_unread(listed, taken)));
    }
    match (taken, remembered) {
        (Some(taken), Some(remembered)) if remembered.listed_at > taken.generated_at_unix_ms => {
            Some(remembered.list.clone())
        }
        (Some(taken), _) => Some(taken.clone()),
        (None, Some(remembered)) => Some(remembered.list.clone()),
        (None, None) => inspector.cloned(),
    }
}

impl Action {
    pub(super) fn allowed_while_modal(&self) -> bool {
        matches!(
            self,
            Self::Conversation(..)
                | Self::MemoryLoaded(..)
                | Self::SaveMemory
                | Self::MemorySaved(..)
        )
    }
}

/// What the inspector's changes and files show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum WorkScope {
    /// The worktree the pane's card names, as without a conversation.
    #[default]
    Focus,
    /// The worktree of the work shown, named by its branch.
    Worktree { path: PathBuf, label: String },
    /// A worktree Projects does not list, whose changes this window cannot
    /// read.
    Unlisted { label: String },
    /// A pull request with no worktree here, which has no local changes or
    /// files to show.
    Elsewhere {
        label: String,
        repository: GitHubRepoKey,
        number: u64,
        url: Option<Url>,
    },
    /// The channel's worktree, removed from disk. Nothing here is its to
    /// show or commit until it is recreated.
    Removed(Box<super::channel_ui::missing_checkout::Missing>),
}

impl WorkScope {
    /// What the section beneath the Work list names as its subject, and the
    /// glyph beside the name. A worktree out of reach is not drawn as one.
    pub(super) fn header(&self) -> Option<(widget::icon::Handle, Cow<'_, str>)> {
        match self {
            Self::Focus => None,
            Self::Worktree { label, .. } | Self::Unlisted { label } => {
                Some((crate::sidebar::worktree_icon(), Cow::Borrowed(label)))
            }
            Self::Elsewhere { label, .. } => {
                Some((Icon::PullRequest.handle(), Cow::Borrowed(label)))
            }
            Self::Removed(missing) => Some((
                Icon::Warning.handle(),
                Cow::Owned(format!("{} unavailable", missing.label())),
            )),
        }
    }
}

/// Where pressing a piece of work opens it for review.
#[derive(Debug)]
enum Review {
    /// The review pane, on the pull request in the open project that has it.
    PullRequest { project: ProjectId, number: u64 },
    /// The diff editor, on a worktree's change.
    Change(sidebar::SidebarAction),
    /// The diff editor, once the worktree's changes, not read yet, are.
    Unread(ActiveWorktreeKey),
}

/// What the window knows of a worktree's changes.
#[derive(Debug)]
enum Changes {
    /// Projects lists no such worktree.
    Unlisted,
    /// Listed, but its changes are still to be read.
    Unread(ActiveWorktreeKey),
    /// Read: their summary, where it has one.
    Read(Option<sidebar::ChangesDigest>),
}

/// Where `key` opens for review: a pull request `reviewable` in a project,
/// or a worktree whose `changes` have a change to start a review at, or
/// will say once read. `None` for work with neither.
fn review_route(
    key: &WorkKey,
    reviewable: impl FnOnce(&GitHubRepoKey, u64) -> Option<ProjectId>,
    changes: impl FnOnce(&std::path::Path) -> Changes,
) -> Option<Review> {
    match key {
        WorkKey::PullRequest { repository, number } => {
            reviewable(repository, *number).map(|project| Review::PullRequest {
                project,
                number: *number,
            })
        }
        WorkKey::Worktree(path) => match changes(path) {
            Changes::Unlisted => None,
            Changes::Unread(key) => Some(Review::Unread(key)),
            Changes::Read(digest) => digest.and_then(open_first_change),
        },
    }
}

/// The diff editor on the change a review of `digest`'s starts at, if any.
fn open_first_change(digest: sidebar::ChangesDigest) -> Option<Review> {
    let (area, path) = digest.first?;
    Some(Review::Change(sidebar::SidebarAction::OpenChange {
        key: digest.key,
        path,
        area,
    }))
}

/// The control ID of `card`'s Work search field.
pub(super) fn work_search_id(card: CardId) -> widget::Id {
    super::card_control_id(card, "inspector.work.search")
}

/// Above and below the Work and Mentioned sections' lists.
pub(super) const WORK_LIST_PADDING: f32 = space::XS;

/// A pane's conversation's work, as its sections need it.
#[derive(Debug, Default)]
pub(super) struct WorkSummary {
    /// The pieces of work the Work section lists, for its header.
    pub count: usize,
    /// Whether the Work section has rows, counted or not: the worktree the
    /// conversation runs in has one too.
    pub lists_work: bool,
    /// The pull requests the Mentioned section lists, for its header.
    pub mentioned: usize,
    shown: Option<WorkKey>,
    pub scope: WorkScope,
}

#[derive(Debug, Default)]
pub struct State {
    /// The conversation of each chat pane whose inspector has been shown,
    /// with the work chosen in it, while the pane stays in the workspace, and
    /// of the Work pane while it lists one conversation's work.
    conversations: HashMap<CardId, conversation::State>,
    /// The work chosen in each conversation, whichever pane chose it.
    choices: conversation::Choices,
    /// The text of each pane's open Work search, empty while it waits for
    /// some.
    pub(super) searches: HashMap<CardId, String>,
    /// The worktree a pane's press asked to review before its changes were
    /// read, so they open once they are.
    unread_review: Option<(CardId, ActiveWorktreeKey)>,
    /// The pane whose Work header copied its pull requests, and when, while
    /// its copy button says so.
    copied: Option<(CardId, Instant)>,
}

impl State {
    /// The conversations the shown inspectors follow, for the projection
    /// check.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        super::projection_oracle::sorted_entries(&self.conversations)
    }

    /// Holds every inspector's pull request states to what their reads still
    /// vouch for at `now`, and returns when time alone next changes that.
    pub(super) fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        self.conversations
            .values_mut()
            .filter_map(|state| state.hold_pull_requests(now))
            .min()
    }

    fn conversation(&self, card: CardId) -> Option<&conversation::State> {
        self.conversations.get(&card)
    }

    /// The latest list of pull requests an inspector holds for
    pub(super) fn forget_card(&mut self, card: CardId) {
        self.conversations.remove(&card);
        self.searches.remove(&card);
        self.unread_review.take_if(|(target, _)| *target == card);
    }

    /// `conversation`, which its chats label their links from.
    pub(super) fn conversation_list(
        &self,
        conversation: TerminalId,
    ) -> Option<&Arc<crate::work::ConversationPullRequests>> {
        self.conversations
            .values()
            .filter_map(conversation::State::latest_list)
            .filter(|(listed, _, _)| *listed == conversation)
            .max_by_key(|(_, revision, _)| *revision)
            .map(|(_, _, list)| list)
    }
}

impl Cagents {
    /// Takes what a reader saw of some pull requests, and shows any it saw
    /// newer wherever the window shows them.
    pub(super) fn observe_pull_requests(
        &mut self,
        take: impl FnOnce(&mut crate::pull_request_observations::Observations) -> bool,
    ) {
        if !take(Arc::make_mut(&mut self.pull_request_observations)) {
            return;
        }
        let seen = &self.pull_request_observations;
        for project in &mut self.sidebar_model.projects {
            project.show_newest_pull_requests(seen);
        }
        self.work_ui.show_pull_requests(seen);
        let relisted: HashSet<TerminalId> = self
            .pull_request_inspector
            .conversations
            .values_mut()
            .filter_map(|state| state.show_pull_requests(seen))
            .collect();
        for runtime in self.cards.values_mut() {
            match runtime {
                CardRuntime::Chat(runtime) if relisted.contains(&runtime.session.id) => {
                    runtime.relabel_pull_requests();
                }
                CardRuntime::PullRequests(pane) => {
                    pane.review.show_pull_requests(seen);
                }
                _ => {}
            }
        }
        self.show_candidates_board();
        self.sync_candidates_chat();
    }

    /// Shows the pull requests a poll just listed for `project` as the newest
    /// read of each, and that poll's wherever it is newer.
    pub(super) fn show_listed_pull_requests(
        &mut self,
        project: ProjectId,
        availability: &GitHubAvailability,
    ) {
        if let GitHubAvailability::Ready {
            pull_requests,
            read,
            ..
        } = availability
        {
            self.observe_pull_requests(|seen| {
                seen.take_listed(pull_requests.iter().map(|(found, _)| (found, *read)))
            });
        }
        if let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|row| row.id == project)
        {
            project.show_newest_pull_requests(&self.pull_request_observations);
        }
    }

    pub(super) fn handle_pull_request_ui(&mut self, action: Action) -> Task<Message> {
        if let Action::Conversation(ConversationWatch::Listed { list, .. }) = &action {
            self.observe_pull_requests(|seen| seen.take_conversation(list));
        }
        match action {
            Action::Conversation(watch) => {
                // An inspector mounted by scrolling alone is watched before
                // a projection follows its conversation; follow it now, or
                // its first list would be dropped and it would read forever.
                self.sync_pull_request_inspector();
                for state in self.pull_request_inspector.conversations.values_mut() {
                    state.update(watch.clone(), &self.pull_request_observations);
                }
                // The conversation's chat labels its links from the same list
                // rather than watching it a second time.
                let mut remembered = Task::none();
                if let ConversationWatch::Listed { conversation, .. } = watch {
                    // Its chats label from the same list after a restart,
                    // until an inspector lists it again. Remembered first,
                    // so the chats label once, from both.
                    if let Some(list) = self.pull_request_inspector.conversation_list(conversation)
                        && self.pull_request_memory.remember(conversation, list)
                    {
                        remembered = self.pull_request_memory.save_soon();
                    }
                    self.label_chat_pull_request_links(conversation);
                }
                self.sync_candidates_chat();
                self.place_inspected_work();
                // Its Work rows link to the candidates filed from their
                // worktrees.
                Task::batch([remembered, self.freshen_candidates()])
            }
            Action::MemoryLoaded(Ok(loaded)) => self.pull_request_memory.loaded(loaded),
            Action::MemoryLoaded(Err(failure)) => self.pull_request_memory.load_failed(failure),
            Action::SaveMemory => self.pull_request_memory.save(),
            Action::MemorySaved(saved) => self.pull_request_memory.saved(saved),
            Action::Choose { card, key } => {
                let (show, _) = self.show_work(card, key.clone(), false);
                Task::batch([show, self.review_work(card, &key)])
            }
            Action::ToggleChecks { card, key } => {
                if let Some(state) = self.pull_request_inspector.conversations.get(&card) {
                    state.toggle_details(&mut self.pull_request_inspector.choices, key);
                }
                Task::none()
            }
            Action::ToggleMerged(_) => {
                self.context_sections.merged_shown = !self.context_sections.merged_shown;
                self.save_settings_task(false)
            }
            Action::OpenInCandidates(card) => match self.pane_conversation(card) {
                Some(conversation) => {
                    self.show_candidates(crate::candidates_ui::Only::Conversation(conversation))
                }
                None => Task::none(),
            },
            Action::SearchWork(card) => {
                // An open search is focused again; one left empty closed as
                // the press took focus from it, so this opens it anew.
                self.pull_request_inspector
                    .searches
                    .entry(card)
                    .or_default();
                // Searching a folded Work section opens it.
                let open = if self
                    .context_sections
                    .is_open(context_sections::Section::Work)
                {
                    Task::none()
                } else {
                    self.context_sections
                        .set_open(context_sections::Section::Work, true);
                    self.save_settings_task(false)
                };
                Task::batch([
                    open,
                    iced::widget::operation::focus(work_search_id(card)).map(cosmic::Action::App),
                ])
            }
            Action::SearchWorkInput { card, query } => {
                self.pull_request_inspector.searches.insert(card, query);
                Task::none()
            }
            Action::SearchWorkLeft(card) => {
                let searches = &mut self.pull_request_inspector.searches;
                if searches
                    .get(&card)
                    .is_some_and(|query| query.trim().is_empty())
                {
                    searches.remove(&card);
                }
                Task::none()
            }
            Action::CloseWorkSearch(card) => {
                self.pull_request_inspector.searches.remove(&card);
                iced::widget::operation::focus(context_sections::section_header_id(
                    card,
                    context_sections::Section::Work,
                ))
                .map(cosmic::Action::App)
            }
            Action::ShowChanges { card, key } => {
                let (show, _) = self.show_work(card, key, false);
                if self.active_folder_scope() {
                    // The panel still shows the plain folder it was bound to,
                    // which has no source control; the end of this update
                    // binds it to the chosen worktree and reads that.
                    self.pane_inspectors
                        .set_workspace_view(card, context_sections::WorkspaceView::SourceControl);
                    return show;
                }
                let changes = self.handle_context_section(context_sections::Action::ShowIn {
                    card,
                    view: context_sections::WorkspaceView::SourceControl,
                });
                Task::batch([show, changes])
            }
            Action::Copy { text, notice } => {
                chat_ui::invalidate_copy_intent();
                self.status = Some(TransientNotice::success(notice));
                iced::clipboard::write(text)
            }
            Action::CopyPullRequests {
                card,
                copying,
                format,
            } => {
                let format =
                    format.unwrap_or_else(|| self.settings.pull_request_copy_format.into());
                let header = copying == Copying::Work;
                let Some((text, notice)) = self.copy_pull_requests(card, &copying, format) else {
                    // Said over the status bar, where the copy's own notice
                    // would have been.
                    let one = matches!(copying, Copying::One(_));
                    self.status = Some(
                        TransientNotice::warning(match format {
                            CopyAs::Branch if one => {
                                "GitHub hasn't named this pull request's branch"
                            }
                            CopyAs::Branch => "GitHub hasn't named these pull requests' branches",
                            _ => "No pull requests to copy",
                        })
                        .answering_gesture(),
                    );
                    return Task::none();
                };
                chat_ui::invalidate_copy_intent();
                // A menu closes as it copies, so the status bar says so
                // briefly; the header's button turns to a check as well.
                self.status = Some(TransientNotice::success(notice).answering_gesture());
                let written = iced::clipboard::write(text);
                if !header {
                    return written;
                }
                // The header's button shows it copied for a moment, as the
                // chat's copy buttons do.
                let at = Instant::now();
                self.pull_request_inspector.copied = Some((card, at));
                Task::batch([
                    written,
                    cosmic::task::future(async move {
                        tokio::time::sleep(COPIED_SHOWN).await;
                        Message::PullRequestUi(Action::CopySettled { card, at })
                    }),
                ])
            }
            Action::CopySettled { card, at } => {
                self.pull_request_inspector
                    .copied
                    .take_if(|copied| *copied == (card, at));
                Task::none()
            }
            // A device window's worktree is on the device, where this
            // computer's file manager can't reach.
            Action::OpenFolder(path) if crate::device::is_remote() => {
                self.browse_device_folder(path)
            }
            Action::OpenFolder(path) => {
                project_ui::launch_task(PathBuf::from(file_manager::FOLDER_OPENER), path, false)
            }
            Action::OpenCandidate(id) => self.open_candidates(Some(id)),
            Action::OpenCheck(url) | Action::OpenInBrowser(url) => self.open_clicked_link(url),
            Action::Open {
                repository,
                number,
                url,
            } => match self.reviewable_project(&repository, number) {
                Some(project) => self.review_pull_request(project, number),
                // A pull request no open project's GitHub state lists can
                // still be read on GitHub.
                None => self.open_clicked_link(url),
            },
        }
    }

    /// The open project whose review pane would open pull request `number`
    /// of `repository`, when the settings send pull requests there and its
    /// GitHub state lists it.
    fn reviewable_project(&self, repository: &GitHubRepoKey, number: u64) -> Option<ProjectId> {
        if self.settings.pull_request_open_target != PullRequestOpenTarget::Review {
            return None;
        }
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| {
                self.repository_load
                    .github_availability
                    .get(&project.id)
                    .and_then(GitHubAvailability::repository_key)
                    .is_some_and(|own| own.same_repository(repository))
            })?
            .id;
        self.pull_request_target(project, number).map(|_| project)
    }

    /// How many files `row`'s pull request changes, preferring the count the
    /// daemon carried from GitHub (so merged pull requests without an open
    /// project still show it) and falling back to an open project's own read
    /// of the same head for older daemons or pre-upgrade snapshots.
    fn pull_request_files(&self, row: &crate::work::ConversationPullRequest) -> Option<u64> {
        if let Some(files) = row.changed_files {
            return Some(files);
        }
        let head = &row.pull_request.as_ref()?.head_oid;
        self.repository_load
            .github_availability
            .values()
            .find_map(|availability| {
                let GitHubAvailability::Ready {
                    repository_key,
                    pull_requests,
                    ..
                } = availability
                else {
                    return None;
                };
                if !repository_key.same_repository(&row.repository) {
                    return None;
                }
                pull_requests
                    .iter()
                    .map(|(pull_request, _)| pull_request)
                    .find(|pull_request| {
                        pull_request.number == row.number && pull_request.head_ref_oid == *head
                    })?
                    .changed_files
            })
    }

    /// The head branch of `row` the project's own GitHub read names, for a
    /// pull request checked out nowhere here.
    fn pull_request_branch(&self, row: &crate::work::ConversationPullRequest) -> Option<&str> {
        self.repository_load
            .github_availability
            .values()
            .find_map(|availability| {
                let GitHubAvailability::Ready {
                    repository_key,
                    pull_requests,
                    ..
                } = availability
                else {
                    return None;
                };
                if !repository_key.same_repository(&row.repository) {
                    return None;
                }
                pull_requests
                    .iter()
                    .map(|(pull_request, _)| pull_request)
                    .find(|pull_request| pull_request.number == row.number)
                    .map(|pull_request| pull_request.head_ref_name.as_str())
                    .filter(|branch| !branch.is_empty())
            })
    }

    /// What copying the pull requests `copying` names in `card`'s Work list
    /// `format` puts on the clipboard, with the notice saying so.
    fn copy_pull_requests(
        &self,
        card: CardId,
        copying: &Copying,
        format: CopyAs,
    ) -> Option<(String, String)> {
        let conversation = self.pull_request_inspector.conversation(card)?;
        let here = self.inspected_here(card);
        let openable = |path: &std::path::Path| self.lists_worktree(path);
        let work = conversation.work(here.as_deref(), &openable);
        let shown = self.work_summary(card).shown;
        // A mentioned row has its own menu, whether or not the settings
        // list mentions just now.
        let mentioned = conversation.mentioned(true);
        let taken: Vec<conversation::Work<'_>> = match copying {
            // Those the list draws, in its order: any it folds come after
            // the rest, as they do beneath the Merged row.
            Copying::Work => conversation::entries(
                &work,
                shown.as_ref(),
                self.work_query(card).as_deref(),
                true,
            )
            .into_iter()
            .filter_map(|entry| match entry {
                conversation::Entry::Work(work) => Some(work),
                conversation::Entry::Merged { .. } => None,
            })
            .collect(),
            Copying::Merged => work
                .iter()
                .copied()
                .filter(|work| conversation::folds(work, shown.as_ref()))
                .collect(),
            Copying::One(key) => work
                .iter()
                .chain(&mentioned)
                .copied()
                .filter(|work| work.is(key))
                .take(1)
                .collect(),
        };
        let rows: Vec<copy::Copied<'_>> = taken
            .iter()
            .filter_map(|work| {
                let row = work.pull_request()?;
                Some(copy::Copied {
                    repository: &row.repository,
                    number: row.number,
                    url: row.url(),
                    title: row
                        .pull_request
                        .as_ref()
                        .map(|pull_request| pull_request.title.as_str()),
                    branch: work.branch().or_else(|| self.pull_request_branch(row)),
                })
            })
            .collect();
        copy::clip(&rows, format)
    }

    /// Opens `key`'s work where it is reviewed, as its row's press does: a
    /// pull request in the review pane, when the settings send pull requests
    /// there and an open project's GitHub state lists it, and a worktree's
    /// uncommitted changes in the diff editor, from the change a review of
    /// them starts at. Work with neither opens nothing more; its changes
    /// still show beneath its row.
    fn review_work(&mut self, card: CardId, key: &WorkKey) -> Task<Message> {
        // A later press asks for something else.
        self.pull_request_inspector.unread_review = None;
        let route = review_route(
            key,
            |repository, number| self.reviewable_project(repository, number),
            |path| match self.sidebar_model.worktree_at(path) {
                None => Changes::Unlisted,
                Some(worktree) => self.read_changes(card, worktree),
            },
        );
        match route {
            Some(Review::PullRequest { project, number }) => {
                self.review_pull_request(project, number)
            }
            Some(Review::Change(open)) => {
                Task::done(cosmic::Action::App(Message::InspectorSidebar(card, open)))
            }
            Some(Review::Unread(worktree)) => {
                self.pull_request_inspector.unread_review = Some((card, worktree));
                Task::none()
            }
            None => Task::none(),
        }
    }

    /// What `card`'s inspector knows of `worktree`'s changes.
    fn read_changes(&self, card: CardId, worktree: ActiveWorktreeKey) -> Changes {
        match self
            .source_control_model(&worktree)
            .filter(|source| source.source_snapshot().is_some())
        {
            Some(source) => Changes::Read(self.changes_digest_for(card, source)),
            None => Changes::Unread(worktree),
        }
    }

    /// Opens the worktree a press asked to review before its changes were
    /// read, now that `read`'s are, when it is that worktree and they have a
    /// change to start at.
    pub(super) fn review_read_changes(&mut self, read: &ActiveWorktreeKey) -> Task<Message> {
        let Some((card, worktree)) = self
            .pull_request_inspector
            .unread_review
            .take_if(|(_, worktree)| worktree == read)
        else {
            return Task::none();
        };
        let route = match self.read_changes(card, worktree) {
            Changes::Read(digest) => digest.and_then(open_first_change),
            // A read that failed leaves nothing to open.
            Changes::Unread(_) | Changes::Unlisted => None,
        };
        match route {
            Some(Review::Change(open)) => {
                Task::done(cosmic::Action::App(Message::InspectorSidebar(card, open)))
            }
            _ => Task::none(),
        }
    }

    /// Shows `key`'s changes and files in `card`'s inspector, focusing the
    /// pane and expanding Workspace. Choosing work already shown there
    /// folds or unfolds its details when `toggle` is set; the flag returned
    /// says whether they are unfolded now.
    fn show_work(&mut self, card: CardId, key: WorkKey, toggle: bool) -> (Task<Message>, bool) {
        let shown_open = self
            .context_sections
            .is_open(context_sections::Section::Workspace);
        let inspector = &mut self.pull_request_inspector;
        let Some(state) = inspector.conversations.get(&card) else {
            return (Task::none(), false);
        };
        let unfolded = state.choose(&mut inspector.choices, key, toggle && shown_open);
        // Choosing work is asking to see it, here: a pane not focused
        // is focused, so its inspector draws the changes and files.
        let focus = if self.workspace.focused() == Some(card) {
            Task::none()
        } else {
            self.focus_workspace_card(card)
        };
        if shown_open {
            return (focus, unfolded);
        }
        self.context_sections
            .set_open(context_sections::Section::Workspace, true);
        (
            Task::batch([focus, self.save_settings_task(false)]),
            unfolded,
        )
    }

    /// The conversation a chat pane holds.
    fn pane_conversation(&self, card: CardId) -> Option<TerminalId> {
        match &self.card_state(card)?.kind {
            CardKind::Chat(session) => Some(session.id),
            _ => None,
        }
    }

    /// The panes on screen whose inspectors are drawn, docked or over the
    /// pane. An inspector the strip has scrolled away, or one deferred for
    /// want of room, keeps its state but watches nothing, so many panes cost
    /// only what is in view.
    fn mounted_inspectors(&self) -> impl Iterator<Item = CardId> + '_ {
        self.workspace
            .mounted_visibility()
            .map(|(card, _)| card)
            .filter(|card| self.pane_inspectors.is_visible(*card))
    }

    /// The conversations of the mounted inspectors that the daemon can be
    /// asked about: a draft, or a chat this window is still starting or
    /// attaching to, is not one the daemon hosts yet, and is watched once it
    /// answers with it.
    pub(super) fn inspected_conversations(&self) -> impl Iterator<Item = TerminalId> + '_ {
        self.mounted_inspectors().filter_map(|card| {
            let conversation = self.pane_conversation(card)?;
            self.chat_unhosted(card, conversation)
                .is_none()
                .then_some(conversation)
        })
    }

    /// The conversations whose work is on screen: the mounted inspectors',
    /// and the one whose work alone the Work pane lists as candidates.
    fn watched_conversations(&self) -> impl Iterator<Item = TerminalId> + '_ {
        self.inspected_conversations()
            .chain(self.listed_conversation().map(|(_, listed)| listed))
    }

    /// Those conversations' pull requests and edited worktrees, pushed by the
    /// daemon. A closed inspector watches nothing, and two panes showing one
    /// conversation share its watch.
    pub(super) fn conversation_pull_request_subscription(&self) -> Subscription<Message> {
        let mut conversations: Vec<TerminalId> = self.watched_conversations().collect();
        conversations.sort_unstable();
        conversations.dedup();
        Subscription::batch(conversations.into_iter().map(conversation::subscription))
            .map(|watch| Message::PullRequestUi(Action::Conversation(watch)))
    }

    /// Whether an inspector or the candidates on screen watch
    /// `conversation`'s pull requests.
    pub(super) fn inspector_watches(&self, conversation: TerminalId) -> bool {
        self.watched_conversations()
            .any(|watched| watched == conversation)
    }

    /// Conversations on screen with a current list. Compute this
    /// once per label sync, rather than scanning every inspector for each chat.
    /// Keeps up to 8 entries inline on the stack so routine updates perform
    /// zero heap allocations.
    pub(super) fn listed_watched_conversations(&self) -> ListedWatched {
        if !self
            .pull_request_inspector
            .conversations
            .values()
            .any(|state| state.latest_list().is_some())
        {
            return ListedWatched::default();
        }
        let mut watched = ListedWatched::default();
        for conversation in self.watched_conversations() {
            let is_listed = self
                .pull_request_inspector
                .conversations
                .values()
                .filter_map(conversation::State::latest_list)
                .any(|(listed, _, _)| listed == conversation);
            if is_listed {
                watched.insert(conversation);
            }
        }
        watched
    }

    /// Follows each mounted inspector's conversation and the one whose work
    /// the Work pane lists, and forgets the panes that have left the
    /// workspace.
    pub(super) fn sync_pull_request_inspector(&mut self) {
        let shown: Vec<(CardId, TerminalId)> = self
            .mounted_inspectors()
            .filter_map(|card| Some((card, self.pane_conversation(card)?)))
            .chain(self.listed_conversation())
            .collect();
        let conversations = &mut self.pull_request_inspector.conversations;
        for (card, conversation) in shown {
            conversations
                .entry(card)
                .or_default()
                .retarget(Some(conversation));
        }
        if conversations
            .keys()
            .any(|card| self.workspace.card(*card).is_none())
        {
            conversations.retain(|card, _| self.workspace.card(*card).is_some());
        }
        let workspace = &self.workspace;
        let inspector = &mut self.pull_request_inspector;
        inspector
            .searches
            .retain(|card, _| workspace.card(*card).is_some());
        // A review waiting on a closed pane's read has nowhere to open.
        inspector
            .unread_review
            .take_if(|(card, _)| workspace.card(*card).is_none());
    }

    /// The worktree `card`'s conversation runs in, as Projects knows it.
    fn inspected_here(&self, card: CardId) -> Option<PathBuf> {
        let CardKind::Chat(session) = &self.card_state(card)?.kind else {
            return None;
        };
        let directory = &session.launch.recipe.working_directory;
        self.lists_worktree(directory).then(|| directory.clone())
    }

    /// Fits each inspected conversation's latest list into the rows its
    /// Work section shows, with what Projects lists now. Which rows there
    /// are depends on both, so this runs when a list arrives and when
    /// Projects' worktrees change.
    pub(super) fn place_inspected_work(&mut self) {
        let heres: Vec<(CardId, Option<PathBuf>)> = self
            .pull_request_inspector
            .conversations
            .keys()
            .map(|card| (*card, self.inspected_here(*card)))
            .collect();
        let paths = &self.worktree_paths;
        let openable = |path: &std::path::Path| paths.lists(path);
        for (card, here) in heres {
            if let Some(state) = self.pull_request_inspector.conversations.get_mut(&card) {
                state.place(here.as_deref(), &openable);
            }
        }
    }

    /// Whether Projects lists a worktree at `path`, so its changes can be
    /// shown. This runs for each piece of work on every frame, so it reads
    /// the path index the update keeps rather than scanning every row.
    fn lists_worktree(&self, path: &std::path::Path) -> bool {
        self.worktree_paths.lists(path)
    }

    /// Whether `card`'s inspector follows its conversation's work: a chat's,
    /// while the settings show the Work section.
    pub(super) fn tracks_work(&self, card: CardId) -> bool {
        self.settings.inspector_show_work && self.pane_conversation(card).is_some()
    }

    /// Whether `card`'s inspector follows the pull requests its conversation
    /// names, as [`Self::tracks_work`] follows its work.
    pub(super) fn tracks_mentions(&self, card: CardId) -> bool {
        self.settings.show_mentioned_pull_requests && self.pane_conversation(card).is_some()
    }

    /// Whether `card`'s inspector shows a Work section: only once its
    /// conversation's list holds work. A chat that has done none has no
    /// section rather than one saying so; the sections around it keep their
    /// order, and it keeps its own collapsed state, as it comes and goes.
    pub(super) fn work_shown(&self, card: CardId, summary: &WorkSummary) -> bool {
        self.tracks_work(card) && summary.lists_work
    }

    /// Whether `card`'s inspector shows a Mentioned section, which, as
    /// [`Self::work_shown`] says of Work, is only once there are mentions.
    pub(super) fn mentions_shown(&self, card: CardId, summary: &WorkSummary) -> bool {
        self.tracks_mentions(card) && summary.mentioned > 0
    }

    /// What `card`'s Work and Mentioned sections and the section beneath
    /// them need of its conversation's work, worked out once per use.
    pub(super) fn work_summary(&self, card: CardId) -> WorkSummary {
        let mut summary = self.conversation_work_summary(card);
        // A pane whose channel's worktree was removed runs in another
        // checkout; it has no worktree of its own to show.
        if summary.scope == WorkScope::Focus
            && let Some(missing) = self.card_missing_checkout(card)
        {
            summary.scope = WorkScope::Removed(Box::new(missing));
        }
        summary
    }

    fn conversation_work_summary(&self, card: CardId) -> WorkSummary {
        // With neither section followed there is no work to choose, so none
        // scopes the changes and files.
        if !self.tracks_work(card) && !self.tracks_mentions(card) {
            return WorkSummary::default();
        }
        let Some(conversation) = self.pull_request_inspector.conversation(card) else {
            return WorkSummary::default();
        };
        let mentioned = conversation.mentioned(self.settings.show_mentioned_pull_requests);
        let listed = conversation.lists_work();
        if !listed && mentioned.is_empty() {
            return WorkSummary::default();
        }
        let here = self.inspected_here(card);
        let openable = |path: &std::path::Path| self.lists_worktree(path);
        let work = conversation.work(here.as_deref(), &openable);
        let choices = &self.pull_request_inspector.choices;
        let shown = conversation.shown(choices, &work, &mentioned, here.as_deref(), &openable);
        let scope = match shown {
            None => WorkScope::Focus,
            Some(shown) => match (shown.worktree(), shown.pull_request()) {
                (Some(path), _) if openable(path) => WorkScope::Worktree {
                    path: path.to_path_buf(),
                    label: shown.scope_label(),
                },
                (Some(_), _) => WorkScope::Unlisted {
                    label: shown.scope_label(),
                },
                (None, Some(row)) => WorkScope::Elsewhere {
                    label: shown.scope_label(),
                    repository: row.repository.clone(),
                    number: row.number,
                    url: Url::parse(&row.url()).ok(),
                },
                (None, None) => WorkScope::Focus,
            },
        };
        WorkSummary {
            count: conversation.work_count(),
            lists_work: listed,
            mentioned: mentioned.len(),
            shown: shown.map(|work| work.key()),
            scope,
        }
    }

    /// The worktree the source-control and file panels are pinned to, in
    /// place of the focused card's: the work shown in the inspector that
    /// draws them, or that inspector's pane's own worktree while the pane is
    /// not the focused one or is an editor. An editor names the worktree it
    /// shows, which need not be its channel's: its file may be from another
    /// worktree's changes, and the focused card's worktree is the channel's
    /// first. Only a worktree Projects lists is pinned, so the panels never
    /// show one thing under another's name.
    pub(super) fn inspector_panel_pin(&self) -> Option<PathBuf> {
        let owner = self.pane_inspectors.source_control()?;
        // Another device's work isn't this computer's checkout, and while
        // another device's channel is open the panel shows none.
        if self.card_elsewhere(owner)
            || self
                .durable
                .active_channel
                .is_some_and(|channel| self.channel_elsewhere(channel))
        {
            return None;
        }
        let editor = matches!(
            self.card_state(owner).map(|card| &card.kind),
            Some(CardKind::Repository(_))
        );
        match self.work_summary(owner).scope {
            WorkScope::Worktree { path, .. } => Some(path),
            WorkScope::Focus if editor || self.workspace.focused() != Some(owner) => self
                .card_state(owner)
                .and_then(super::worktree_ui::card_directory)
                .map(Path::to_path_buf),
            WorkScope::Focus
            | WorkScope::Unlisted { .. }
            | WorkScope::Elsewhere { .. }
            | WorkScope::Removed(_) => None,
        }
    }

    /// `card`'s Work section's list, with `inline`, what the shown work's
    /// changes and files are, beneath its row.
    pub(super) fn work_section<'a>(
        &'a self,
        card: CardId,
        summary: &WorkSummary,
        inline: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        self.work_list(card, summary, false, inline)
    }

    /// `card`'s Mentioned section's list, with `inline` as for
    /// [`Self::work_section`].
    pub(super) fn mentioned_section<'a>(
        &'a self,
        card: CardId,
        summary: &WorkSummary,
        inline: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        self.work_list(card, summary, true, inline)
    }

    /// Whether `summary`'s shown work is a row of `card`'s Work list or of
    /// its Mentioned list, `mentions`, as drawn now, so its changes go
    /// beneath that row.
    pub(super) fn lists_shown_work(
        &self,
        card: CardId,
        summary: &WorkSummary,
        mentions: bool,
    ) -> bool {
        let (Some(conversation), Some(shown)) = (
            self.pull_request_inspector.conversation(card),
            summary.shown.as_ref(),
        ) else {
            return false;
        };
        let here = self.inspected_here(card);
        let openable = |path: &std::path::Path| self.lists_worktree(path);
        let rows = if mentions {
            conversation.mentioned(self.settings.show_mentioned_pull_requests)
        } else {
            conversation.work(here.as_deref(), &openable)
        };
        self.list_entries(card, &rows, Some(shown), mentions)
            .iter()
            .any(|entry| matches!(entry, conversation::Entry::Work(work) if work.key() == *shown))
    }

    /// The rows `card`'s Work section, or its Mentioned section when
    /// `mentions`, draws of `rows`. Only Work is searched and folds its
    /// merged pull requests; what was mentioned is listed whole.
    fn list_entries<'w>(
        &self,
        card: CardId,
        rows: &[conversation::Work<'w>],
        shown: Option<&WorkKey>,
        mentions: bool,
    ) -> Vec<conversation::Entry<'w>> {
        if mentions {
            return rows
                .iter()
                .copied()
                .map(conversation::Entry::Work)
                .collect();
        }
        conversation::entries(
            rows,
            shown,
            self.work_query(card).as_deref(),
            self.context_sections.merged_shown,
        )
    }

    /// `card`'s Work search, lowercased, while it holds text.
    pub(super) fn work_query(&self, card: CardId) -> Option<String> {
        self.pull_request_inspector
            .searches
            .get(&card)
            .map(|query| query.trim().to_lowercase())
            .filter(|query| !query.is_empty())
    }

    /// Whether `card`'s Work list holds a pull request to copy.
    pub(super) fn copies_work(&self, card: CardId) -> bool {
        self.pull_request_inspector
            .conversation(card)
            .is_some_and(|conversation| {
                conversation
                    .rows()
                    .iter()
                    .any(|row| row.relation.worked_on())
            })
    }

    /// Whether `card`'s Work header copy button just copied.
    pub(super) fn work_copied(&self, card: CardId) -> bool {
        self.pull_request_inspector
            .copied
            .is_some_and(|(copied, _)| copied == card)
    }

    /// Whether `card`'s Work search is open.
    pub(super) fn work_search_open(&self, card: CardId) -> bool {
        self.pull_request_inspector.searches.contains_key(&card)
    }

    fn work_list<'a>(
        &'a self,
        card: CardId,
        summary: &WorkSummary,
        mentions: bool,
        inline: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let Some(conversation) = self.pull_request_inspector.conversation(card) else {
            return iced::widget::Space::new().into();
        };
        let here = self.inspected_here(card);
        let openable = |path: &std::path::Path| self.lists_worktree(path);
        let listed = conversation.lists_work();
        let rows = if mentions {
            conversation.mentioned(self.settings.show_mentioned_pull_requests)
        } else {
            conversation.work(here.as_deref(), &openable)
        };
        let entries = self.list_entries(card, &rows, summary.shown.as_ref(), mentions);
        let (rows, after_shown) = conversation::view(
            card,
            conversation,
            &self.pull_request_inspector.choices,
            &entries,
            summary.shown.as_ref(),
            self.context_sections
                .is_open(context_sections::Section::Workspace),
            listed != mentions,
            &openable,
            &|row| self.pull_request_files(row),
            &|repository, number| self.reviewable_project(repository, number).is_some(),
            &|row| self.pull_request_branch(row).is_some(),
            &|path| {
                self.candidates_ui
                    .by_worktree(path)
                    .map(conversation::CandidateLink::of)
            },
        );
        let mut rows: Vec<([u8; 32], Element<'a, Message>)> = rows
            .into_iter()
            .map(|(key, row)| (key, row.map(Message::PullRequestUi)))
            .collect();
        if let (Some(at), Some(inline)) = (after_shown, inline) {
            rows.insert(at, (*blake3::hash(b"shown changes").as_bytes(), inline));
        }
        let mut column = widget::column::with_capacity(2).width(Length::Fill);
        if !mentions && let Some(text) = self.pull_request_inspector.searches.get(&card) {
            column = column.push(self.work_search_field(card, text));
            if self.work_query(card).is_some() && entries.is_empty() {
                column = column.push(
                    widget::container(
                        design::caption("No work matches")
                            .class(cosmic::theme::Text::Custom(design::muted_text)),
                    )
                    .padding([space::XS, design::list::INSET]),
                );
            }
        }
        // At its own height: the inspector card scrolls it with the
        // sections around it.
        column = column.push(crate::interaction::keyed_list_rows_with_spacing(
            rows,
            conversation::ROW_SPACING,
        ));
        widget::container(column)
            .padding(design::list::scroll_padding(WORK_LIST_PADDING))
            .width(Length::Fill)
            .into()
    }

    /// `card`'s Work search field, holding `text`: Escape clears and closes
    /// it, and leaving it empty closes it.
    fn work_search_field<'a>(&self, card: CardId, text: &'a str) -> Element<'a, Message> {
        let message = move |action: Action| Message::PullRequestUi(action);
        let mut input = crate::ui_controls::field::search("Search work", text)
            .id(work_search_id(card))
            .on_unfocus(message(Action::SearchWorkLeft(card)))
            .width(Length::Fill);
        if !text.is_empty() {
            input = input.trailing_icon(crate::ui_controls::field::clear(message(
                Action::SearchWorkInput {
                    card,
                    query: String::new(),
                },
            )));
        }
        let input = input.on_input(move |query| message(Action::SearchWorkInput { card, query }));
        widget::container(crate::interaction::focused_escape(input, move || {
            message(Action::CloseWorkSearch(card))
        }))
        .padding(Padding::ZERO.bottom(space::XS))
        .width(Length::Fill)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::Relation;

    /// A chat pane on `conversation`, running in /tmp.
    fn chat_card(conversation: TerminalId) -> CardState {
        CardState {
            id: CardId::new(),
            generation: 0,
            title: "Fix the parser".into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Chat(crate::chat::Session {
                native_continuity: Default::default(),
                owned_codex_listener: None,
                id: conversation,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: crate::model::LaunchRecipe {
                        unset_environment: Default::default(),
                        program: "/bin/sh".into(),
                        arguments: Vec::new(),
                        working_directory: PathBuf::from("/tmp"),
                        environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
            }),
        }
    }

    /// The panes of [`conversation_app`].
    pub(super) struct Panes {
        pub conversation: TerminalId,
        pub chat: CardId,
        pub terminal: CardId,
    }

    /// A window with a chat pane, focused, its inspector open, and a
    /// terminal pane beside it, both on screen.
    pub(super) fn conversation_app() -> (Cagents, Panes) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let conversation = TerminalId::new();
        let chat = chat_card(conversation);
        let terminal = super::super::tests::terminal_card_state();
        let terminal_id = terminal.id;
        let chat_id = chat.id;
        app.durable = Arc::new(WorkspaceState {
            cards: vec![chat, terminal].into(),
            focused: Some(chat_id),
            ..WorkspaceState::default()
        });
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.workspace.resize_viewport(1600.0));
        app.index_cards();
        app.context_sections = context_sections::Sections::default();
        app.open_pane_inspector_now(chat_id);
        (
            app,
            Panes {
                conversation,
                chat: chat_id,
                terminal: terminal_id,
            },
        )
    }

    fn listed(
        conversation: TerminalId,
        revision: u64,
        rows: &[(u64, Relation)],
        first: bool,
    ) -> Action {
        listed_with(conversation, revision, rows, Vec::new(), first)
    }

    pub(super) fn listed_with(
        conversation: TerminalId,
        revision: u64,
        rows: &[(u64, Relation)],
        worktrees: Vec<crate::work::ConversationWorktree>,
        first: bool,
    ) -> Action {
        let repository = GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap();
        Action::Conversation(conversation::Watch::Listed {
            conversation,
            revision,
            list: Arc::new(crate::work::ConversationPullRequests {
                issues: Vec::new(),
                generated_at_unix_ms: 0,
                repository: Some(repository.clone()),
                pull_requests: rows
                    .iter()
                    .map(|(number, relation)| crate::work::ConversationPullRequest {
                        repository: repository.clone(),
                        number: *number,
                        relation: *relation,
                        by_subagent: false,
                        current_branch: false,
                        pull_request: None,
                        observed_at_unix_ms: None,
                        diff: None,
                        checks: Vec::new(),
                        changed_files: None,
                    })
                    .collect(),
                transcript: crate::work::TranscriptCoverage::Complete,
                forge_error: None,
                worktrees,
            }),
            first,
        })
    }

    /// The Work header copies every pull request listed, or those its
    /// search finds, as the settings choose; a row's menu copies that row's
    /// the way it names. Only the header's button shows it copied.
    #[test]
    fn copying_takes_the_pull_requests_it_names() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let rows = [(4, Relation::Created), (5, Relation::Pushed)];
        drop(app.handle_pull_request_ui(listed(conversation, 1, &rows, true)));
        let copy = |app: &Cagents, copying, format| {
            app.copy_pull_requests(chat, &copying, format)
                .map(|(text, _)| text)
        };
        let mut all: Vec<String> = copy(&app, Copying::Work, CopyAs::Number)
            .unwrap()
            .split(' ')
            .map(str::to_owned)
            .collect();
        all.sort();
        assert_eq!(all, ["#4", "#5"]);
        let five = WorkKey::PullRequest {
            repository: GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap(),
            number: 5,
        };
        assert_eq!(
            copy(&app, Copying::One(five.clone()), CopyAs::Markdown).as_deref(),
            Some("[#5](https://listed-inspector.invalid/o/r/pull/5)"),
            "a row GitHub hasn't answered for links to its address"
        );
        assert_eq!(
            copy(&app, Copying::Merged, CopyAs::Number),
            None,
            "none merged"
        );

        drop(app.handle_pull_request_ui(Action::SearchWorkInput {
            card: chat,
            query: "#4".into(),
        }));
        assert_eq!(
            copy(&app, Copying::Work, CopyAs::Number).as_deref(),
            Some("#4")
        );

        app.settings.pull_request_copy_format = crate::settings::PullRequestCopyFormat::Link;
        drop(app.handle_pull_request_ui(Action::CopyPullRequests {
            card: chat,
            copying: Copying::One(five),
            format: None,
        }));
        assert!(
            !app.work_copied(chat),
            "a row's copy says so in a notice only"
        );
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("Copied the link to #5")
        );
        drop(app.handle_pull_request_ui(Action::CopyPullRequests {
            card: chat,
            copying: Copying::Work,
            format: None,
        }));
        assert!(app.work_copied(chat));
        let (_, at) = app.pull_request_inspector.copied.unwrap();
        drop(app.handle_pull_request_ui(Action::CopySettled {
            card: chat,
            at: at - Duration::from_millis(1),
        }));
        assert!(app.work_copied(chat), "an earlier copy's timer leaves it");
        drop(app.handle_pull_request_ui(Action::CopySettled { card: chat, at }));
        assert!(!app.work_copied(chat));
    }

    /// Copies take the rows the list draws, in its order. In a list long
    /// enough to fold its merged pull requests, the header's copy lists
    /// them after the rest, as they sit beneath the Merged row, and that
    /// row's menu copies just them. A mentioned row's menu copies it,
    /// whether or not the settings list mentions just now.
    #[test]
    fn copies_take_the_rows_the_list_draws_in_its_order() {
        use crate::work::{PullRequest, PullRequestState};
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        // Merged first, so folding them moves them.
        let mut rows: Vec<(u64, Relation)> =
            (1..=9).map(|number| (number, Relation::Created)).collect();
        rows.push((10, Relation::Mentioned));
        let mut action = listed(conversation, 1, &rows, true);
        let Action::Conversation(conversation::Watch::Listed { list, .. }) = &mut action else {
            unreachable!("listed lists");
        };
        for row in &mut Arc::get_mut(list).unwrap().pull_requests {
            row.pull_request = Some(PullRequest {
                number: row.number,
                title: format!("Change {}", row.number),
                url: row.url(),
                state: if row.number <= 6 {
                    PullRequestState::Merged
                } else {
                    PullRequestState::Open
                },
                draft: false,
                head_oid: String::new(),
                contains_local_head: true,
                checks: None,
                review: None,
                updated_at: String::new(),
                read: None,
                size: None,
                created_at: None,
                mergeable: None,
            });
        }
        drop(app.handle_pull_request_ui(action));
        let copy = |app: &Cagents, copying| {
            app.copy_pull_requests(chat, &copying, CopyAs::Number)
                .map(|(text, _)| text)
        };
        let merged = copy(&app, Copying::Merged).expect("the merged ones fold");
        let folded: Vec<u64> = merged
            .split(' ')
            .map(|number| number.trim_start_matches('#').parse().unwrap())
            .collect();
        assert!(
            folded.len() >= 5 && folded.iter().all(|number| *number <= 6),
            "{merged}"
        );
        let work = copy(&app, Copying::Work).unwrap();
        let rest = work
            .strip_suffix(&merged)
            .expect("the folded ones come last");
        for open in ["#7", "#8", "#9"] {
            assert!(rest.contains(open), "{work}");
        }
        assert!(!work.contains("#10"), "a mention is not the chat's work");

        let mentioned = WorkKey::PullRequest {
            repository: GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap(),
            number: 10,
        };
        for shown in [true, false] {
            app.settings.show_mentioned_pull_requests = shown;
            assert_eq!(
                copy(&app, Copying::One(mentioned.clone())).as_deref(),
                Some("#10")
            );
        }
    }

    #[test]
    fn pressing_work_opens_it_where_it_is_reviewed() {
        use crate::repository::{ChangeArea, RepoPath};
        let repository = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        let project = ProjectId::new();
        let pull_request = WorkKey::PullRequest {
            repository: repository.clone(),
            number: 7,
        };
        let no_digest =
            |_: &std::path::Path| -> Changes { panic!("a pull request reads no worktree") };
        assert!(matches!(
            review_route(&pull_request, |_, number| (number == 7).then_some(project), no_digest),
            Some(Review::PullRequest { project: opened, number: 7 }) if opened == project
        ));
        assert!(
            review_route(&pull_request, |_, _| None, no_digest).is_none(),
            "one no open project has, or with pull requests opened in the browser, only shows"
        );
        let checkout = PathBuf::from("/repo/notes");
        let key = sidebar::ActiveWorktreeKey {
            project_id: project,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: checkout.clone(),
        };
        let first = RepoPath::from_bytes(b"src/cache.rs").unwrap();
        let digest = |first: Option<(ChangeArea, RepoPath)>| sidebar::ChangesDigest {
            key: key.clone(),
            files: 1,
            added: 8,
            removed: 0,
            unmeasured: 0,
            untracked: 0,
            untracked_omitted: false,
            chat: None,
            first,
            next: sidebar::NextStep::Commit,
            branch: sidebar::NextStep::Publish,
        };
        let worktree = WorkKey::Worktree(checkout.clone());
        let opened = review_route(
            &worktree,
            |_, _| panic!("a worktree is no pull request"),
            |path| {
                assert_eq!(path, checkout);
                Changes::Read(Some(digest(Some((ChangeArea::Unstaged, first.clone())))))
            },
        );
        assert!(matches!(
            opened,
            Some(Review::Change(sidebar::SidebarAction::OpenChange { key: opened, path, area: ChangeArea::Unstaged }))
                if opened == key && path == first
        ));
        assert!(
            review_route(
                &worktree,
                |_, _| None,
                |_| Changes::Read(Some(digest(None)))
            )
            .is_none(),
            "a clean worktree has nothing to review"
        );
        assert!(
            review_route(&worktree, |_, _| None, |_| Changes::Read(None)).is_none(),
            "nor one with no changes to summarize"
        );
        assert!(
            review_route(&worktree, |_, _| None, |_| Changes::Unlisted).is_none(),
            "nor one Projects does not list"
        );
        assert!(
            matches!(
                review_route(&worktree, |_, _| None, |_| Changes::Unread(key.clone())),
                Some(Review::Unread(unread)) if unread == key
            ),
            "one whose changes are still to be read opens once they are"
        );
    }

    /// A press on a worktree whose changes are still to be read waits for
    /// that worktree's read alone, and a read that finds none forgets it.
    #[test]
    fn an_unread_worktree_review_waits_for_its_own_read() {
        let (mut app, Panes { chat, .. }) = conversation_app();
        let key = |path: &str| sidebar::ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from(path),
        };
        let (notes, other) = (key("/repo/notes"), key("/repo/other"));
        app.pull_request_inspector.unread_review = Some((chat, notes.clone()));
        drop(app.review_read_changes(&other));
        assert_eq!(
            app.pull_request_inspector.unread_review,
            Some((chat, notes.clone())),
            "another worktree's read leaves it waiting"
        );
        drop(app.review_read_changes(&notes));
        assert_eq!(
            app.pull_request_inspector.unread_review, None,
            "its own read settles it, here with nothing read to open"
        );
    }

    /// Pressing work with nothing to fold beneath it reviews it on every
    /// press, not every other one. (An open pull request's checks fold on
    /// the press between, which `State::choose`'s tests cover.) A closed
    /// pane's waiting review is dropped.
    #[test]
    fn every_press_of_work_without_details_reviews_it() {
        let (mut app, Panes { chat, .. }) = conversation_app();
        app.sync_pull_request_inspector();
        let press = |app: &mut Cagents| {
            drop(app.handle_pull_request_ui(Action::Choose {
                card: chat,
                key: WorkKey::Worktree(PathBuf::from("/repo/notes")),
            }));
        };
        // A review left waiting by an earlier press stands in for what a
        // review replaces.
        let waiting = sidebar::ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/other"),
        };
        for _ in 0..3 {
            app.pull_request_inspector.unread_review = Some((chat, waiting.clone()));
            press(&mut app);
            assert_eq!(
                app.pull_request_inspector.unread_review, None,
                "each press reviews it"
            );
        }

        app.pull_request_inspector.unread_review = Some((chat, waiting));
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.retain(|card| card.id != chat);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.sync_pull_request_inspector();
        assert_eq!(app.pull_request_inspector.unread_review, None);
    }

    /// Pressing a shown pull request with checks reviews it on every press
    /// (one press, not two), while `ToggleChecks` folds or unfolds its checks
    /// without opening or disturbing review.
    #[test]
    fn every_press_of_a_shown_pull_request_with_checks_reviews_it_while_toggle_folds_checks() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let repository = GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap();
        let mut action = listed(conversation, 1, &[(7, Relation::Created)], true);
        let Action::Conversation(conversation::Watch::Listed { list, .. }) = &mut action else {
            unreachable!("listed lists");
        };
        let row = &mut Arc::get_mut(list).unwrap().pull_requests[0];
        row.pull_request = Some(crate::work::PullRequest {
            number: 7,
            title: "Add checks toggle".into(),
            url: row.url(),
            state: crate::work::PullRequestState::Open,
            draft: false,
            head_oid: String::new(),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: String::new(),
            read: None,
            size: None,
            created_at: None,
            mergeable: None,
        });
        row.checks = vec![crate::work::Check {
            name: "ci".into(),
            workflow: String::new(),
            state: crate::work::CheckState::Passed,
            url: String::new(),
        }];
        drop(app.handle_pull_request_ui(action));
        let key = WorkKey::PullRequest {
            repository,
            number: 7,
        };
        let waiting = sidebar::ActiveWorktreeKey {
            project_id: ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/other"),
        };
        // First and second presses both review (one press to reopen after closing).
        for _ in 0..2 {
            app.pull_request_inspector.unread_review = Some((chat, waiting.clone()));
            drop(app.handle_pull_request_ui(Action::Choose {
                card: chat,
                key: key.clone(),
            }));
            assert_eq!(
                app.pull_request_inspector.unread_review, None,
                "every Choose press reviews the pull request"
            );
        }
        // ToggleChecks folds checks without disturbing pending review state.
        app.pull_request_inspector.unread_review = Some((chat, waiting.clone()));
        drop(app.handle_pull_request_ui(Action::ToggleChecks {
            card: chat,
            key: key.clone(),
        }));
        assert_eq!(
            app.pull_request_inspector.unread_review,
            Some((chat, waiting)),
            "ToggleChecks only folds checks without opening review"
        );
    }

    /// The chosen work's changes sit beneath its row, rather than in a
    /// Workspace section repeating it, only while the list draws that row:
    /// not when a search leaves it out, nor when the merged pull requests
    /// fold away, which they never do to the chosen one.
    #[test]
    fn the_chosen_work_is_listed_while_its_row_is_drawn() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let rows = [(4, Relation::Created), (5, Relation::Pushed)];
        drop(app.handle_pull_request_ui(listed(conversation, 1, &rows, true)));
        let lists = |app: &Cagents| app.lists_shown_work(chat, &app.work_summary(chat), false);
        drop(app.handle_pull_request_ui(Action::Choose {
            card: chat,
            key: WorkKey::PullRequest {
                repository: GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap(),
                number: 5,
            },
        }));
        assert!(lists(&app), "its changes go beneath #5");
        drop(app.handle_pull_request_ui(Action::SearchWorkInput {
            card: chat,
            query: "#4".into(),
        }));
        assert!(
            !lists(&app),
            "a search without #5 leaves its changes a section of their own"
        );
        drop(app.handle_pull_request_ui(Action::SearchWorkInput {
            card: chat,
            query: "#5".into(),
        }));
        assert!(lists(&app));
        drop(app.handle_pull_request_ui(Action::CloseWorkSearch(chat)));
        assert!(lists(&app));
    }

    /// The work chosen in a conversation belongs to the conversation, not
    /// to the pane that chose it: closing the pane and showing the
    /// conversation in another keeps it, as the window's one inspector did.
    #[test]
    fn work_chosen_in_a_pane_outlives_the_pane() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let rows = [(4, Relation::Created), (5, Relation::Pushed)];
        drop(app.handle_pull_request_ui(listed(conversation, 1, &rows, true)));
        let key = WorkKey::PullRequest {
            repository: GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap(),
            number: 5,
        };
        assert_ne!(app.work_summary(chat).shown.as_ref(), Some(&key));
        drop(app.handle_pull_request_ui(Action::Choose {
            card: chat,
            key: key.clone(),
        }));
        assert_eq!(app.work_summary(chat).shown.as_ref(), Some(&key));

        let reopened = chat_card(conversation);
        let reopened_id = reopened.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.retain(|card| card.id != chat);
        durable.cards.push(reopened);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.workspace.resize_viewport(1600.0));
        app.index_cards();
        app.sync_pane_inspectors();
        app.open_pane_inspector_now(reopened_id);
        app.sync_pull_request_inspector();
        assert!(app.pull_request_inspector.conversation(chat).is_none());
        drop(app.handle_pull_request_ui(listed(conversation, 2, &rows, true)));
        assert_eq!(app.work_summary(reopened_id).shown.as_ref(), Some(&key));
    }

    /// The row of the worktree the chat runs in, shown once Projects lists
    /// it, keeps its place when later work arrives, though Projects began
    /// listing it between two of the conversation's lists.
    #[test]
    fn the_chats_own_worktree_row_is_placed_when_projects_lists_it() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let rows = |app: &Cagents| -> Vec<String> {
            let here = app.inspected_here(chat);
            let openable = |path: &std::path::Path| app.lists_worktree(path);
            app.pull_request_inspector
                .conversation(chat)
                .unwrap()
                .work(here.as_deref(), &openable)
                .iter()
                .map(|work| match work.pull_request() {
                    Some(row) => format!("#{}", row.number),
                    None => work.scope_label(),
                })
                .collect()
        };
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[(1, Relation::Created)], true)));
        assert_eq!(rows(&app), ["#1"]);

        // Projects begins to list the chat's working directory.
        *app.sidebar_model.projects = vec![SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "tmp".into(),
            "/tmp".into(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                "/tmp".into(),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        drop(app.refresh_sidebar_worktree_panes());
        assert_eq!(rows(&app), ["#1", "tmp"]);

        let both = [(1, Relation::Created), (2, Relation::Pushed)];
        drop(app.handle_pull_request_ui(listed(conversation, 2, &both, false)));
        assert_eq!(rows(&app), ["#1", "tmp", "#2"]);
    }

    #[test]
    fn work_lists_what_the_conversation_did_and_mentions_have_their_own_section() {
        use context_sections::Section;
        let (
            mut app,
            Panes {
                conversation,
                chat,
                terminal,
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        // While its list is on its way, and once it arrives empty, the chat
        // has no Work section at all: no header and no placeholder.
        assert!(app.tracks_work(chat));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Workspace]
        );
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[], false)));
        assert!(!app.work_shown(chat, &app.work_summary(chat)));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Workspace],
            "a chat that has done no work has no Work section"
        );
        // Collapsed while absent, it comes back collapsed, and ahead of the
        // workspace as it always stands.
        app.context_sections.set_open(Section::Work, false);
        drop(app.handle_pull_request_ui(listed(
            conversation,
            2,
            &[(4, Relation::Created), (5, Relation::Mentioned)],
            true,
        )));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Work, Section::Workspace]
        );
        assert!(!app.context_sections.is_open(Section::Work));
        app.context_sections.set_open(Section::Work, true);
        // Mentions are left out unless the settings ask for them, and then
        // are listed in their own section rather than counted with the work.
        assert!(!app.settings.show_mentioned_pull_requests);
        assert!(!app.tracks_mentions(chat));
        let summary = app.work_summary(chat);
        assert_eq!((summary.count, summary.mentioned), (1, 0));
        app.settings.show_mentioned_pull_requests = true;
        assert!(app.tracks_mentions(chat));
        let summary = app.work_summary(chat);
        assert_eq!((summary.count, summary.mentioned), (1, 1));
        assert_eq!(
            app.context_section_order(chat),
            [
                Section::Environment,
                Section::Work,
                Section::Mentioned,
                Section::Workspace
            ]
        );
        // With two sections to order beneath Environment, each has a grip.
        let names = context_sections::tests::card_names(&app, chat);
        for grip in ["Move Work section", "Move Mentioned section"] {
            assert!(
                names.iter().any(|name| name.starts_with(grip)),
                "{grip}: {names:?}"
            );
        }

        // A conversation that only mentioned pull requests lists its
        // mentions, and no Work section.
        drop(app.handle_pull_request_ui(listed(
            conversation,
            3,
            &[(5, Relation::Mentioned)],
            false,
        )));
        let summary = app.work_summary(chat);
        assert_eq!((summary.count, summary.mentioned), (0, 1));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Mentioned, Section::Workspace]
        );
        app.settings.show_mentioned_pull_requests = false;
        assert!(!app.tracks_mentions(chat));
        assert_eq!(app.work_summary(chat).mentioned, 0);
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Workspace]
        );

        // Focusing another pane keeps this pane's inspector on its
        // conversation, and the other pane's lists nothing of it.
        drop(app.workspace.focus(terminal));
        app.sync_pane_inspectors();
        app.sync_pull_request_inspector();
        drop(app.handle_pull_request_ui(listed(conversation, 4, &[(6, Relation::Pushed)], false)));
        assert_eq!(app.work_summary(chat).count, 1);
        assert!(!app.tracks_work(terminal));
        app.settings.inspector_show_work = false;
        assert!(!app.tracks_work(chat));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Workspace]
        );
    }

    #[test]
    fn a_list_arriving_before_a_projection_follows_its_inspector_is_kept() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        // Mounted and watched, but not yet followed by a projection.
        assert!(app.pull_request_inspector.conversation(chat).is_none());
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[(4, Relation::Created)], true)));
        assert_eq!(app.work_summary(chat).count, 1);
    }

    #[test]
    fn each_pane_inspector_lists_its_own_conversation() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        let other_conversation = TerminalId::new();
        let other = chat_card(other_conversation);
        let other_id = other.id;
        // Beside the chat, so both panes are on screen.
        Arc::make_mut(&mut app.durable).cards.insert(1, other);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.workspace.resize_viewport(2400.0));
        app.index_cards();
        app.open_pane_inspector_now(other_id);
        app.sync_pull_request_inspector();
        assert!(app.inspector_watches(conversation) && app.inspector_watches(other_conversation));
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[(4, Relation::Created)], true)));
        drop(app.handle_pull_request_ui(listed(
            other_conversation,
            1,
            &[(8, Relation::Pushed), (9, Relation::Created)],
            true,
        )));
        assert_eq!(app.work_summary(chat).count, 1);
        assert_eq!(app.work_summary(other_id).count, 2);

        // Panning away from an open inspector pauses its watch, while the
        // mounted inspector still has access to the list it was showing.
        let narrow = 500.0;
        drop(app.workspace.resize_viewport(narrow));
        let chat_width = app.workspace.card(chat).unwrap().width;
        drop(
            app.workspace
                .set_card_width(chat, crate::workspace::CardWidth::Fixed(narrow))
                .unwrap(),
        );
        let end = app.workspace.geometry().max_offset(narrow);
        drop(app.workspace.native_scroll(end, narrow));
        assert_eq!(
            app.workspace.visibility(chat),
            Some(VisibilityClass::Offscreen)
        );
        assert!(!app.inspector_watches(conversation));
        assert!(!app.listed_watched_conversations().contains(&conversation));
        drop(app.workspace.native_scroll(0.0, narrow));
        assert!(app.inspector_watches(conversation));
        assert!(app.listed_watched_conversations().contains(&conversation));
        drop(app.workspace.set_card_width(chat, chat_width).unwrap());
        drop(app.workspace.resize_viewport(2400.0));

        // Closing one pane's inspector stops only its watch.
        drop(app.set_pane_inspector_open(other_id, false));
        app.settle_pane_inspectors();
        app.sync_pull_request_inspector();
        assert!(app.inspector_watches(conversation));
        assert!(!app.inspector_watches(other_conversation));

        // A pane gone from the workspace is forgotten.
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|card| card.id != other_id);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.index_cards();
        app.sync_pull_request_inspector();
        assert!(app.pull_request_inspector.conversation(other_id).is_none());
        assert!(app.pull_request_inspector.conversation(chat).is_some());
    }

    /// From the Work header, the candidates list that conversation's work, and
    /// go on hearing of it when its own inspector is closed.
    #[test]
    fn a_conversations_work_opens_in_candidates_which_then_follow_it() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.settings.candidates_enabled = true;
        drop(app.workspace.resize_viewport(2400.0));
        app.sync_pull_request_inspector();
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[(4, Relation::Created)], true)));
        drop(app.handle_pull_request_ui(Action::OpenInCandidates(chat)));
        assert!(app.work_ui.shows_candidates());
        assert_eq!(app.candidates_ui.chat(), Some(conversation));

        drop(app.set_pane_inspector_open(chat, false));
        app.settle_pane_inspectors();
        app.sync_pull_request_inspector();
        assert_eq!(app.inspected_conversations().count(), 0);
        assert!(app.inspector_watches(conversation));
        let (work, _) = app.listed_conversation().unwrap();
        drop(app.handle_pull_request_ui(listed(
            conversation,
            2,
            &[(4, Relation::Created), (5, Relation::Created)],
            false,
        )));
        let followed = app.pull_request_inspector.conversation(work).unwrap();
        assert_eq!(followed.latest_list().unwrap().2.pull_requests.len(), 2);

        drop(app.update_candidates_ui(crate::candidates_ui::Action::ShowRest { typing: false }));
        assert!(!app.inspector_watches(conversation));
    }

    #[test]
    fn a_collapsed_workspace_section_reads_nothing_once_the_conversation_leads() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        app.context_sections
            .set_open(context_sections::Section::Workspace, false);
        drop(app.handle_pull_request_ui(listed_with(
            conversation,
            1,
            &[],
            vec![edited("/tmp/edited", None)],
            true,
        )));
        assert_eq!(app.work_summary(chat).count, 1);
        assert_eq!(app.workspace_view_shown(), None);
        let _ = app.update(Message::ContextSection(context_sections::Action::Toggle(
            context_sections::Section::Workspace,
        )));
        assert!(app.workspace_view_shown().is_some());
    }

    #[test]
    fn an_inspector_left_drawing_source_control_pins_it_to_its_own_pane() {
        let (mut app, Panes { chat, terminal, .. }) = conversation_app();
        if let Some(card) = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|card| card.id == terminal)
            && let CardKind::Terminal(session) = &mut card.kind
        {
            session.launch.working_directory = PathBuf::from("/elsewhere");
        }
        app.index_cards();
        app.sync_pull_request_inspector();
        assert!(app.pane_shows_source_control(chat));
        // Its own pane focused, the panels follow focus as they always did.
        assert_eq!(app.inspector_panel_pin(), None);
        // Focus moves to a pane whose inspector is closed: the open one still
        // draws source control, so it stays bound to that pane's worktree
        // rather than to the newly focused one.
        drop(app.workspace.focus(terminal));
        app.sync_pane_inspectors();
        assert!(app.pane_shows_source_control(chat));
        assert_eq!(app.inspector_panel_pin(), Some(PathBuf::from("/tmp")));
        // Opening the focused pane's inspector moves source control there.
        app.open_pane_inspector_now(terminal);
        assert!(app.pane_shows_source_control(terminal));
        assert_eq!(app.inspector_panel_pin(), None);
    }

    /// Escape closing an inspector that covers a narrow chat pane, while it
    /// shows work in another worktree, gives the source control and file
    /// panels back to the focused pane's worktree when its slide ends, and
    /// every update on the way leaves the derived state as a full projection
    /// would. Settling is off, so nothing but the updates' own work
    /// projects.
    #[test]
    fn closing_an_overlaid_inspector_by_keyboard_releases_its_work_once_it_slides_away() {
        crate::app::projection_oracle::disable_settling();
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        // Projects lists /repo/main and /repo/fix-sidebar.
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        drop(app.refresh_sidebar_worktree_panes());
        app.sync_pull_request_inspector();
        drop(app.handle_pull_request_ui(listed_with(
            conversation,
            1,
            &[],
            vec![edited("/repo/fix-sidebar", None)],
            true,
        )));
        drop(app.project_workspace(true));
        // Opened again in a narrow window, the inspector covers the pane.
        drop(app.set_pane_inspector_open(chat, false));
        app.settle_pane_inspectors();
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(500.0),
        }));
        drop(app.update(Message::TogglePaneInspector(chat)));
        app.settle_pane_inspectors();
        assert_eq!(
            app.pane_inspector_layout(chat),
            Some(InspectorLayout::Overlay)
        );
        let active = |app: &Cagents| {
            app.sidebar_state
                .active_worktree()
                .map(|key| key.canonical_path.clone())
        };
        let pinned = Some(PathBuf::from("/repo/fix-sidebar"));
        assert_eq!(app.inspector_panel_pin(), pinned);
        assert_eq!(active(&app), pinned, "the panels show the inspector's work");
        let escape = keyboard::Key::Named(keyboard::key::Named::Escape);
        drop(app.update(Message::KeyEvent {
            event: keyboard::Event::KeyPressed {
                modified_key: escape.clone(),
                key: escape,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            },
            captured: false,
        }));
        assert!(!app.pane_inspectors.is_open(chat));
        assert_eq!(
            active(&app),
            pinned,
            "the panels keep the work while the inspector slides away"
        );
        crate::app::projection_oracle::assert_projected(&mut app);
        drop(app.update(Message::Frame(
            std::time::Instant::now() + super::super::DIALOG_TRANSITION_DURATION * 2,
        )));
        assert!(!app.pane_inspectors.is_visible(chat));
        assert_eq!(app.inspector_panel_pin(), None);
        assert_ne!(
            active(&app),
            pinned,
            "the panels let go of the closed inspector's work"
        );
        crate::app::projection_oracle::assert_projected(&mut app);
    }

    #[test]
    fn a_deferred_inspector_watches_no_work_until_it_is_shown() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        drop(app.handle_pull_request_ui(listed(
            conversation,
            1,
            &[(4, Relation::Created), (5, Relation::Pushed)],
            true,
        )));
        assert!(app.inspector_watches(conversation));
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(500.0),
        }));
        assert!(app.pane_inspectors.is_deferred(chat));
        assert!(
            !app.inspector_watches(conversation),
            "nothing shows the list while the pane has no room for it"
        );

        let builds = || conversation::WORK_BUILDS.with(std::cell::Cell::get);
        let before = builds();
        for _ in 0..3 {
            drop(app.card_view(chat, true, false));
        }
        assert_eq!(builds(), before, "drawing the pane never builds the list");

        // Shown over the content, it watches again, and builds the list.
        drop(app.update(Message::TogglePaneInspector(chat)));
        app.settle_pane_inspectors();
        assert!(app.pane_inspectors.is_expanded(chat));
        assert!(app.inspector_watches(conversation));
        drop(app.card_view(chat, true, false));
        assert!(builds() > before);
    }

    fn edited(path: &str, pull_request: Option<u64>) -> crate::work::ConversationWorktree {
        crate::work::ConversationWorktree {
            path: PathBuf::from(path),
            branch: Some(path.rsplit('/').next().unwrap().into()),
            by_subagent: false,
            changed_paths: Some(2),
            diff: Some(crate::work::DiffStat {
                additions: 3,
                deletions: 1,
            }),
            pull_request,
            last_activity_unix_ms: None,
            head_comparison: None,
        }
    }

    #[test]
    fn choosing_work_scopes_the_changes_to_it_and_work_not_here_says_so() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        // Projects lists /repo/main and /repo/fix-sidebar.
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        // As the update that loads Projects does.
        drop(app.refresh_sidebar_worktree_panes());
        app.sync_pull_request_inspector();
        app.context_sections
            .set_open(context_sections::Section::Workspace, false);
        drop(app.handle_pull_request_ui(listed_with(
            conversation,
            1,
            &[(4, Relation::Created), (7, Relation::Pushed)],
            vec![
                edited("/elsewhere/on-four", Some(4)),
                edited("/repo/fix-sidebar", None),
                edited("/elsewhere/alone", None),
            ],
            true,
        )));
        // Two pull requests and the worktrees no pull request heads.
        assert_eq!(app.work_summary(chat).count, 4);
        // Nothing chosen and the chat runs in none of them: the first one
        // Projects lists is shown, not #4's worktree it does not.
        assert_eq!(
            app.work_summary(chat).scope,
            WorkScope::Worktree {
                path: PathBuf::from("/repo/fix-sidebar"),
                label: "fix-sidebar".into()
            }
        );
        assert_eq!(
            app.inspector_panel_pin(),
            Some(PathBuf::from("/repo/fix-sidebar"))
        );

        // Chosen, a worktree Projects does not list is named for what it
        // is, and the panels pin nothing rather than show another's changes
        // under its name.
        drop(app.handle_pull_request_ui(Action::Choose {
            card: chat,
            key: WorkKey::Worktree(PathBuf::from("/elsewhere/alone")),
        }));
        assert!(
            app.context_sections
                .is_open(context_sections::Section::Workspace),
            "choosing work opens what it shows"
        );
        assert_eq!(
            app.work_summary(chat).scope,
            WorkScope::Unlisted {
                label: "alone".into()
            }
        );
        assert_eq!(app.inspector_panel_pin(), None);

        let repository = GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap();
        drop(app.handle_pull_request_ui(Action::Choose {
            card: chat,
            key: WorkKey::PullRequest {
                repository,
                number: 7,
            },
        }));
        assert!(matches!(
            app.work_summary(chat).scope,
            WorkScope::Elsewhere { number: 7, .. }
        ));
        assert_eq!(app.inspector_panel_pin(), None);

        // A hidden inspector pins nothing, so the rail follows focus again.
        drop(app.handle_pull_request_ui(Action::Choose {
            card: chat,
            key: WorkKey::Worktree(PathBuf::from("/repo/fix-sidebar")),
        }));
        assert!(app.inspector_panel_pin().is_some());
        drop(app.rebind_source_control());
        let pinned = Some(PathBuf::from("/repo/fix-sidebar"));
        let active = |app: &Cagents| {
            app.sidebar_state
                .active_worktree()
                .map(|key| key.canonical_path.clone())
        };
        assert_eq!(active(&app), pinned);
        // What the panels bind with nothing pinned: the focused card's
        // worktree.
        let unpinned = {
            let mut state = app.sidebar_state.clone();
            state.pin_panel_worktree(None);
            state.sync_active_worktree(&app.sidebar_model, &app.sidebar_focus());
            state
                .active_worktree()
                .map(|key| key.canonical_path.clone())
        };
        assert_ne!(unpinned, pinned, "the test needs focus elsewhere");
        drop(app.update(Message::TogglePaneInspector(chat)));
        // The close finishes on an animation frame, which rebinds nothing
        // else; the panels must still let go of the work.
        drop(app.update(Message::Frame(
            std::time::Instant::now() + super::super::DIALOG_TRANSITION_DURATION * 2,
        )));
        assert!(!app.pane_inspectors.is_visible(chat));
        assert_eq!(app.inspector_panel_pin(), None);
        assert_eq!(active(&app), unpinned);
    }
}

/// What the Work section costs a frame in a workspace the size of a
/// long-lived installation, with the conversation's work in its last
/// worktrees. The timing run is ignored by default; build it optimized:
///
/// ```sh
/// scripts/cargo-gate test --locked --profile local -p cagents-ui \
///     --lib -- --ignored --nocapture app::pull_request_ui::workload
/// ```
#[cfg(test)]
mod workload {
    use super::*;
    use crate::work::{ConversationWorktree, Relation};
    use std::time::{Duration, Instant};

    const WORKTREES: usize = 3000;

    #[test]
    #[ignore = "timing workload; run optimized with --ignored --nocapture"]
    fn work_section_frame_cost() {
        let (
            mut app,
            super::tests::Panes {
                conversation, chat, ..
            },
        ) = super::tests::conversation_app();
        let paths: Vec<PathBuf> = (0..WORKTREES)
            .map(|index| PathBuf::from(format!("/w/app-wt/wt-{index}")))
            .collect();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                crate::model::ProjectId::new(),
                crate::repository::RepositoryId::new(),
                "app".into(),
                PathBuf::from("/w/app/.git"),
                paths
                    .iter()
                    .map(|path| {
                        crate::sidebar::SidebarWorktree::new(
                            crate::model::WorktreeId::new(),
                            path.clone(),
                            Some("feature".into()),
                            false,
                            false,
                            None,
                            None,
                            None,
                        )
                    })
                    .collect(),
                vec![],
            ));
        // The chat runs in the last worktree; its work is in the ones before.
        if let Some(card) = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|card| card.id == chat)
            && let CardKind::Chat(session) = &mut card.kind
        {
            session.launch.recipe.working_directory = paths[WORKTREES - 1].clone();
        }
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.workspace.resize_viewport(1600.0));
        app.index_cards();
        drop(app.refresh_sidebar_worktree_panes());
        app.sync_pull_request_inspector();
        let worktree = |index: usize, pull_request| ConversationWorktree {
            path: paths[index].clone(),
            branch: Some(format!("feature/{index}")),
            by_subagent: false,
            changed_paths: Some(3),
            diff: None,
            pull_request,
            last_activity_unix_ms: None,
            head_comparison: None,
        };
        let rows: Vec<(u64, Relation)> = (1..=4)
            .map(|number| (number, Relation::Pushed))
            .chain((10..30).map(|number| (number, Relation::Mentioned)))
            .collect();
        let worktrees = (1..=4)
            .map(|number| worktree(WORKTREES - 1 - number as usize, Some(number)))
            .chain([worktree(WORKTREES - 8, None), worktree(WORKTREES - 9, None)])
            .collect();
        drop(app.handle_pull_request_ui(super::tests::listed_with(
            conversation,
            1,
            &rows,
            worktrees,
            true,
        )));
        app.settings.show_mentioned_pull_requests = true;
        assert_eq!(app.work_summary(chat).count, 6);

        let time = |label: &str, run: &dyn Fn()| {
            for _ in 0..16 {
                run();
            }
            let mut samples: Vec<Duration> = (0..256)
                .map(|_| {
                    let started = Instant::now();
                    run();
                    started.elapsed()
                })
                .collect();
            let summary = crate::performance::LatencySummary::from_durations(&mut samples).unwrap();
            eprintln!(
                "{label:<24} median {:>9.2?}  p95 {:>9.2?}  worst {:>9.2?}",
                summary.median, summary.p95, summary.worst
            );
        };
        time("work summary", &|| {
            drop(std::hint::black_box(app.work_summary(chat)))
        });
        time("panel pin (per update)", &|| {
            drop(std::hint::black_box(app.inspector_panel_pin()))
        });
        time("sections view", &|| {
            drop(std::hint::black_box(app.context_card_view(
                chat,
                app.pane_inspector_toggle(chat, true),
            )))
        });
    }

    #[test]
    fn listed_watched_stays_inline_up_to_eight_and_spills_cleanly() {
        let mut set = ListedWatched::default();
        let ids: Vec<TerminalId> = (0..12).map(|_| TerminalId::new()).collect();
        for &id in &ids[..8] {
            set.insert(id);
            set.insert(id); // duplicates do not force heap spill
        }
        assert!(matches!(set, ListedWatched::Inline { len: 8, .. }));
        for &id in &ids[..8] {
            assert!(set.contains(&id));
        }
        assert!(!set.contains(&ids[8]));

        for &id in &ids[8..] {
            set.insert(id);
        }
        assert!(matches!(set, ListedWatched::Heap(_)));
        for &id in &ids {
            assert!(set.contains(&id));
        }
        assert!(!set.contains(&TerminalId::new()));
    }

    #[test]
    fn hold_pull_requests_caches_project_scan_until_revision_or_lapse_changes() {
        let (mut app, _) = super::tests::conversation_app();
        let project = ProjectId::new();
        let sidebar_project = crate::sidebar::SidebarProject::new(
            project,
            crate::repository::RepositoryId::new(),
            "demo".into(),
            PathBuf::from("/tmp/demo"),
            Vec::new(),
            Vec::new(),
        );
        app.sidebar_model.projects.push(sidebar_project);
        let listed_at = 1_000_000u64;
        app.refresh_ui.set_listed(project, listed_at);

        let first_lapse = app.hold_pull_requests(listed_at + 100);
        assert!(first_lapse.is_some());
        let first_cache = app.refresh_ui.projects_hold_cache;
        assert!(first_cache.is_some());

        // Advancing within the hold window reuses the cached stamp verbatim.
        let second_lapse = app.hold_pull_requests(listed_at + 200);
        assert_eq!(second_lapse, first_lapse);
        assert_eq!(app.refresh_ui.projects_hold_cache, first_cache);

        // Updating `listed_at` bumps `listed_revision` and invalidates the cache.
        app.refresh_ui.set_listed(project, listed_at + 500);
        let after_list = app.hold_pull_requests(listed_at + 600);
        assert_ne!(after_list, first_lapse);
        assert_ne!(app.refresh_ui.projects_hold_cache, first_cache);

        // Crossing the lapse deadline invalidates the cache and updates the hold.
        let lapse = after_list.unwrap();
        let after_lapse = app.hold_pull_requests(lapse);
        assert_ne!(after_lapse, Some(lapse));
    }

    #[test]
    fn sync_pull_request_labels_caches_board_refresh_until_inputs_or_availability_change() {
        let (mut app, _) = super::tests::conversation_app();
        let project = ProjectId::new();
        let sidebar_project = crate::sidebar::SidebarProject::new(
            project,
            crate::repository::RepositoryId::new(),
            "demo".into(),
            PathBuf::from("/tmp/demo"),
            Vec::new(),
            Vec::new(),
        );
        app.sidebar_model.projects.push(sidebar_project);
        let listed_at = super::unix_ms();
        app.refresh_ui.set_listed(project, listed_at);

        app.sync_pull_request_labels();
        let first_cache = app.refresh_ui.board_refresh_cache.expect("cache populated");
        let first_gen = app.pull_request_board.generation();

        // Steady-state call with unchanged inputs reuses the cached stamp.
        app.sync_pull_request_labels();
        assert_eq!(app.refresh_ui.board_refresh_cache, Some(first_cache));
        assert_eq!(app.pull_request_board.generation(), first_gen);

        // Changing GitHub availability bumps its revision and invalidates the cache.
        let repo_key =
            crate::github::GitHubRepoKey::new("github.com", None, "owner", "demo").unwrap();
        app.repository_load.github_availability.insert(
            project,
            crate::github::GitHubAvailability::Ready {
                repository_key: repo_key,
                pull_requests: Vec::new(),
                read: None,
            },
        );
        app.sync_pull_request_labels();
        let after_github = app.refresh_ui.board_refresh_cache.expect("cache refreshed");
        assert_ne!(after_github.2, first_cache.2);
        assert!(app.pull_request_board.generation() > first_gen);

        // Updating `listed_at` bumps `listed_revision` and invalidates the cache.
        app.refresh_ui.set_listed(project, listed_at + 100);
        app.sync_pull_request_labels();
        let after_listed = app.refresh_ui.board_refresh_cache.expect("cache refreshed");
        assert_ne!(after_listed.1, after_github.1);
    }

    #[test]
    fn sync_pull_request_labels_skips_card_scan_on_steady_state_updates() {
        let (mut app, panes) = super::tests::conversation_app();
        let CardKind::Chat(session) = app.card_state(panes.chat).unwrap().kind.clone() else {
            panic!("expected chat card");
        };
        drop(app.open_chat(panes.chat, session, crate::chat::Intent::Restore));
        app.sync_pull_request_labels();
        let scans_after_initial = app.refresh_ui.labels_card_scans;
        assert_eq!(scans_after_initial, 1);

        // Steady-state postlude calls skip scanning `self.cards` entirely.
        app.sync_pull_request_labels();
        app.sync_pull_request_labels();
        assert_eq!(
            app.refresh_ui.labels_card_scans, scans_after_initial,
            "unchanged inputs must skip per-chat label scanning in O(1)"
        );

        // Marking a chat for relabel invalidates the scan cache immediately.
        let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&panes.chat) else {
            panic!("expected mounted chat runtime");
        };
        runtime.relabel_pull_requests();
        app.sync_pull_request_labels();
        assert_eq!(app.refresh_ui.labels_card_scans, scans_after_initial + 1);

        // Next steady-state call is cached again.
        app.sync_pull_request_labels();
        assert_eq!(app.refresh_ui.labels_card_scans, scans_after_initial + 1);
    }

    #[test]
    fn pull_request_files_prefers_daemon_count_and_falls_back_to_matching_open_project_head() {
        let (mut app, _panes) = super::tests::conversation_app();
        let repo_key =
            crate::github::GitHubRepoKey::new("github.com", None, "owner", "demo").unwrap();
        let make_row =
            |changed_files: Option<u64>, head_oid: &str| crate::work::ConversationPullRequest {
                repository: repo_key.clone(),
                number: 7,
                relation: crate::work::Relation::Created,
                by_subagent: false,
                current_branch: false,
                pull_request: Some(crate::work::PullRequest {
                    number: 7,
                    title: "Fix".into(),
                    url: "https://github.com/owner/demo/pull/7".into(),
                    state: crate::work::PullRequestState::Merged,
                    draft: false,
                    head_oid: head_oid.into(),
                    contains_local_head: false,
                    checks: None,
                    review: None,
                    updated_at: String::new(),
                    read: None,
                    size: None,
                    created_at: None,
                    mergeable: None,
                }),
                observed_at_unix_ms: Some(1),
                diff: None,
                checks: Vec::new(),
                changed_files,
            };

        // 1. No open project: daemon changed_files (including Some(0)) is used directly.
        assert_eq!(app.pull_request_files(&make_row(Some(5), "aaa")), Some(5));
        assert_eq!(app.pull_request_files(&make_row(Some(0), "aaa")), Some(0));
        assert_eq!(app.pull_request_files(&make_row(None, "aaa")), None);

        // 2. Open project lists PR #7 at head "aaa" with 3 files: fallback works
        //    only when daemon count is None and head_oid matches.
        let project = crate::model::ProjectId::new();
        let mut gh_pr = crate::github::fixture_pull_request(7);
        gh_pr.head_ref_oid = "aaa".into();
        gh_pr.changed_files = Some(3);
        app.repository_load.github_availability.insert(
            project,
            crate::github::GitHubAvailability::Ready {
                repository_key: repo_key.clone(),
                pull_requests: vec![(gh_pr, Vec::new())],
                read: None,
            },
        );
        assert_eq!(app.pull_request_files(&make_row(Some(5), "aaa")), Some(5));
        assert_eq!(app.pull_request_files(&make_row(None, "aaa")), Some(3));
        assert_eq!(app.pull_request_files(&make_row(None, "bbb")), None);
    }
}
