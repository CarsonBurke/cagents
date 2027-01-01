//! The inspector's Work and Mentioned sections: the pull requests a chat
//! pane's conversation worked on and the worktrees it edited, and, when the
//! settings ask, the pull requests it only mentioned. The daemon keeps the
//! list and each pull request's state, changes and checks current while the
//! pane's inspector is shown. A row opens its work in a pane, and the
//! inspector's changes and files follow the worktrees of that work.

use super::*;
use crate::github::PullRequestKey;

mod conversation;
mod copy;
mod memory;

pub(super) use memory::Memory as PullRequestMemory;
use memory::can_label_links;

// The inspected conversation's chats label their links from the same list.
pub(super) use conversation::Watch as ConversationWatch;
pub(super) use conversation::copy_menu;
pub(super) use conversation::refusal_delay;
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
    /// settings choose. The pane shows its description, or its `changes`.
    Open {
        repository: GitHubRepoKey,
        number: u64,
        url: Url,
        changes: bool,
    },
    /// Open the uncommitted changes of the worktree at `path`, from its row
    /// in `card`'s inspector.
    OpenChanges {
        card: CardId,
        path: PathBuf,
    },
    /// List or fold an open pull request's checks beneath its Work row.
    ToggleChecks {
        card: CardId,
        key: PullRequestKey,
    },
    /// Open one check's details page.
    OpenCheck(Url),
    /// Ask about merging a listed pull request.
    Merge(crate::github::merging::Asked),
    /// Open a listed pull request in the browser.
    OpenInBrowser(Url),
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
    /// List more of the merged pull requests in `card`'s Work list, or of
    /// those its search finds. `next` is the first row it adds.
    MoreWork {
        card: CardId,
        next: widget::Id,
    },
    /// Open `card`'s Work search, or close it while it is open and empty,
    /// from the Work header's search button.
    SearchWork(CardId),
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
        return Some(listed.clone());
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
                // A timer that fires once.
                | Self::CopySettled { .. }
        )
    }
}

/// What the inspector's changes and files show.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum WorkScope {
    /// The worktree the pane's card names, as without a conversation.
    #[default]
    Focus,
    /// A worktree the conversation edited, named by its branch.
    Worktree { path: PathBuf, label: String },
    /// The channel's worktree, removed from disk. Nothing here is its to
    /// show or commit until it is recreated.
    Removed(Box<super::channel_ui::missing_checkout::Missing>),
}

impl WorkScope {
    /// What the workspace section names as its subject, and the glyph beside
    /// the name. A worktree out of reach is not drawn as one.
    pub(super) fn header(&self) -> Option<(widget::icon::Handle, Cow<'_, str>)> {
        match self {
            Self::Focus => None,
            Self::Worktree { label, .. } => {
                Some((crate::sidebar::worktree_icon(), Cow::Borrowed(label)))
            }
            Self::Removed(missing) => Some((
                Icon::Warning.handle(),
                Cow::Owned(format!("{} unavailable", missing.label())),
            )),
        }
    }
}

/// What viewing a worktree's changes finds of them.
#[derive(Debug)]
enum Changes {
    /// They are still to be read, or the read failed.
    Unread,
    /// The files are read, and the branch's changes are still being
    /// compared with its base.
    Comparing,
    /// Nothing differs: none is uncommitted, and the branch made none, or
    /// what it made couldn't be compared.
    None,
    /// The change a review of them starts at, for the diff editor.
    First(sidebar::SidebarAction),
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
    /// The pull requests the Mentioned section lists, for its header.
    pub mentioned: usize,
    pub scope: WorkScope,
}

/// A pane's open Work search.
#[derive(Debug, Default)]
pub(super) struct Search {
    /// Empty while it waits for some.
    text: String,
    /// How many merged pull requests it lists past the first page.
    more: usize,
}

impl Search {
    /// What it looks for, lowercased, while it holds text.
    fn query(&self) -> Option<String> {
        let query = self.text.trim();
        (!query.is_empty()).then(|| query.to_lowercase())
    }
}

/// Changes a press asked for that are still to be read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnreadReview {
    /// The pane pressed in, beside which they open.
    card: CardId,
    worktree: ActiveWorktreeKey,
    /// The pane that had the focus at the press.
    focused: Option<CardId>,
}

#[derive(Debug, Default)]
pub struct State {
    /// The conversation of each chat pane whose inspector has been shown,
    /// while the pane stays in the workspace.
    conversations: HashMap<CardId, conversation::State>,
    /// The chat of the run open in Automations, whose page lists its work.
    run: conversation::State,
    /// What was chosen in each conversation's inspector, whichever pane
    /// chose it.
    choices: conversation::Choices,
    /// Each pane's open Work search.
    pub(super) searches: HashMap<CardId, Search>,
    /// The changes a press in a pane's inspector asked for before they were
    /// read, so they open once they are, and are read while no pane in view
    /// reads them.
    unread_review: Option<UnreadReview>,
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
            .chain([&mut self.run])
            .filter_map(|state| state.hold_pull_requests(now))
            .min()
    }

    fn conversation(&self, card: CardId) -> Option<&conversation::State> {
        self.conversations.get(&card)
    }

    /// The worktree whose changes wait to be read to open.
    pub(super) fn awaited_review(&self) -> Option<&ActiveWorktreeKey> {
        self.unread_review.as_ref().map(|review| &review.worktree)
    }

    /// Whether a press in `card` waits for the changes it asked for.
    pub(super) fn awaits_review_for(&self, card: CardId) -> bool {
        self.unread_review
            .as_ref()
            .is_some_and(|review| review.card == card)
    }

    /// Drops what was kept for `card`, a pane that is gone.
    pub(super) fn forget_card(&mut self, card: CardId) {
        self.conversations.remove(&card);
        self.searches.remove(&card);
        self.unread_review.take_if(|review| review.card == card);
    }

    /// The latest list of pull requests an inspector holds for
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
    /// newer wherever the window shows them. Whether there were any.
    pub(super) fn observe_pull_requests(
        &mut self,
        take: impl FnOnce(&mut crate::pull_request_observations::Observations) -> bool,
    ) -> bool {
        let newer = self.observe_pull_requests_beside_work(take);
        if newer {
            self.work_ui
                .show_pull_requests(&self.pull_request_observations);
            self.show_candidates_board();
        }
        newer
    }

    /// [`Self::observe_pull_requests`] for everything but the Work pane, which
    /// takes the reads together with the board they came on. Whether any of
    /// them was newer.
    pub(super) fn observe_pull_requests_beside_work(
        &mut self,
        take: impl FnOnce(&mut crate::pull_request_observations::Observations) -> bool,
    ) -> bool {
        if !take(Arc::make_mut(&mut self.pull_request_observations)) {
            return false;
        }
        let seen = &self.pull_request_observations;
        let forgot = self.merge_pull_request.forget_merged(seen);
        let forgot = self.comment_chats.forget_finished(seen) || forgot;
        self.carried.forget_merged_unsent_asides(seen);
        for project in &mut self.sidebar_model.projects {
            project.show_newest_pull_requests(seen);
        }
        let relisted: HashSet<TerminalId> = self
            .pull_request_inspector
            .conversations
            .values_mut()
            .filter_map(|state| state.show_pull_requests(seen))
            .collect();
        self.pull_request_inspector.run.show_pull_requests(seen);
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
        // Else a restart would bring back the edit of one that has merged.
        if forgot {
            self.save_snapshot();
        }
        true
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

    /// Takes what a conversation's watch says of its work, and answers
    /// whether anything a projection reads changed with it: a newer read of
    /// some pull request, or the worktree an inspector follows that work to.
    pub(super) fn conversation_watched(
        &mut self,
        watch: ConversationWatch,
    ) -> (Task<Message>, bool) {
        let followed = self.followed_worktrees();
        let newer = match &watch {
            ConversationWatch::Listed { list, .. } => {
                self.observe_pull_requests(|seen| seen.take_conversation(list))
            }
            ConversationWatch::Lost { .. } => false,
        };
        // An inspector mounted by scrolling alone is watched before a
        // projection follows its conversation; follow it now, or its first
        // list would be dropped and it would read forever.
        self.sync_pull_request_inspector();
        for state in self.pull_request_inspector.conversations.values_mut() {
            state.update(watch.clone(), &self.pull_request_observations);
        }
        self.pull_request_inspector
            .run
            .update(watch.clone(), &self.pull_request_observations);
        self.recall_inspected_work();
        // The conversation's chat labels its links from the same list rather
        // than watching it a second time.
        let mut remembered = Task::none();
        if let ConversationWatch::Listed { conversation, .. } = watch {
            // Its chats label from the same list after a restart, until an
            // inspector lists it again. Remembered first, so the chats label
            // once, from both.
            if let Some(list) = self.pull_request_inspector.conversation_list(conversation)
                && self.pull_request_memory.remember(conversation, list)
            {
                remembered = self.pull_request_memory.save_soon();
            }
            self.label_chat_pull_request_links(conversation);
        }
        self.place_inspected_work();
        let changed = newer || followed != self.followed_worktrees();
        // Its Work rows link to the candidates filed from their worktrees.
        let candidates = self.freshen_candidates();
        (Task::batch([remembered, candidates]), changed)
    }

    /// The worktree each inspector follows its conversation's work to, where
    /// it shows another than its pane's own.
    fn followed_worktrees(&self) -> HashMap<CardId, PathBuf> {
        self.pull_request_inspector
            .conversations
            .keys()
            .filter_map(|card| match self.conversation_work_summary(*card).scope {
                WorkScope::Worktree { path, .. } => Some((*card, path)),
                WorkScope::Focus | WorkScope::Removed(_) => None,
            })
            .collect()
    }

    pub(super) fn handle_pull_request_ui(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Conversation(watch) => self.conversation_watched(watch).0,
            Action::MemoryLoaded(Ok(loaded)) => {
                let saving = self.pull_request_memory.loaded(loaded);
                self.recall_inspected_work();
                self.place_inspected_work();
                saving
            }
            Action::MemoryLoaded(Err(failure)) => self.pull_request_memory.load_failed(failure),
            Action::SaveMemory => self.pull_request_memory.save(),
            Action::MemorySaved(saved) => self.pull_request_memory.saved(saved),
            Action::OpenChanges { card, path } => {
                // The worktree pressed is the one the chat's work goes on
                // in, which its search looks through.
                if let Some(state) = self.pull_request_inspector.conversations.get(&card) {
                    state.choose_changes(&mut self.pull_request_inspector.choices, path.clone());
                }
                self.open_worktree_changes(card, path)
            }
            Action::ToggleChecks { card, key } => {
                let inspector = &mut self.pull_request_inspector;
                if let Some(state) = inspector.conversations.get(&card) {
                    state.toggle_checks(&mut inspector.choices, key);
                }
                Task::none()
            }
            Action::ToggleMerged(_) => {
                self.context_sections.merged_shown = !self.context_sections.merged_shown;
                self.pull_request_inspector.choices.start_merged_over();
                self.save_settings_task(false)
            }
            Action::MoreWork { card, next } => {
                let inspector = &mut self.pull_request_inspector;
                let search = inspector.searches.get_mut(&card);
                if let Some(search) = search.filter(|search| search.query().is_some()) {
                    search.more += conversation::PAGE;
                } else if let Some(state) = inspector.conversations.get(&card) {
                    state.list_more_merged(&mut inspector.choices);
                }
                crate::interaction::hand_keyboard_to(next).map(cosmic::Action::App)
            }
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
                let search = Search {
                    text: query,
                    more: 0,
                };
                self.pull_request_inspector.searches.insert(card, search);
                Task::none()
            }
            Action::SearchWorkLeft(card) => {
                let searches = &mut self.pull_request_inspector.searches;
                if searches
                    .get(&card)
                    .is_some_and(|search| search.query().is_none())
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
            Action::Copy { text, notice } => {
                chat_ui::invalidate_copy_intent();
                self.status = Some(TransientNotice::success(Raised::Asked, notice));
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
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        match format {
                            CopyAs::Branch if one => {
                                "GitHub hasn't named this pull request's branch"
                            }
                            CopyAs::Branch => "GitHub hasn't named these pull requests' branches",
                            _ => "No pull requests to copy",
                        },
                    ));
                    return Task::none();
                };
                chat_ui::invalidate_copy_intent();
                // A menu closes as it copies, so the status bar says so
                // briefly; the header's button turns to a check as well.
                self.status = Some(TransientNotice::success(Raised::Asked, notice));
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
            Action::OpenFolder(path) => self.open_folder(path),
            Action::OpenCandidate(id) => self.open_candidates(Some(id)),
            Action::Merge(asked) => self.ask_merge(asked),
            Action::OpenCheck(url) | Action::OpenInBrowser(url) => self.open_clicked_link(url),
            Action::Open {
                repository,
                number,
                url,
                changes,
            } => {
                // It is what the user asked for last.
                self.pull_request_inspector.unread_review = None;
                if self.clicked_link_gesture().is_none()
                    && let Some(project) = self.reviewable_project(&repository)
                {
                    self.review_pull_request(project, number, changes)
                } else {
                    self.open_clicked_link(url)
                }
            }
        }
    }

    /// The open project whose review pane opens `repository`'s pull requests,
    /// open or not, when the settings send them there and gh can read them.
    pub(super) fn reviewable_project(&self, repository: &GitHubRepoKey) -> Option<ProjectId> {
        if self.settings.pull_request_open_target != PullRequestOpenTarget::Review {
            return None;
        }
        let load = &self.repository_load;
        self.sidebar_model
            .projects
            .iter()
            .map(|project| project.id)
            .find(|project| {
                !self.project_elsewhere(*project)
                    && load
                        .read_repository(*project)
                        .is_some_and(|own| own.same_repository(repository))
                    && !load.github_availability.get(project).is_some_and(|github| {
                        // A host gh isn't signed in to counts as not
                        // associated, whatever the remotes name. One gh
                        // did resolve is still watched.
                        github.needs_setup()
                            || *github == GitHubAvailability::NotAssociated
                                && !load.review_watches.contains_key(project)
                    })
            })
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
        let work = conversation.work();
        // A mentioned row has its own menu, whether or not the settings
        // list mentions just now.
        let mentioned = conversation.mentioned(true);
        let taken: Vec<conversation::Work<'_>> = match copying {
            // All of the list, or of what its search finds, in its order,
            // listed yet or not: any it folds come after the rest, as they do
            // beneath the Merged row.
            Copying::Work => {
                let query = self.work_query(card);
                conversation::entries(&work, query.as_deref(), true, usize::MAX, &|_| false)
                    .into_iter()
                    .filter_map(|entry| match entry {
                        conversation::Entry::Work(work) => Some(work),
                        conversation::Entry::Merged { .. } | conversation::Entry::More { .. } => {
                            None
                        }
                    })
                    .collect()
            }
            Copying::Merged => work
                .iter()
                .copied()
                .filter(|work| {
                    conversation::folds(work, self.context_sections.merged_shown, &|work| {
                        self.work_in_pane(work)
                    })
                })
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

    /// The folder whose changes `card`'s View changes opens, and, when it
    /// isn't the pane's own, the branch to name it by: the worktree the
    /// pane's conversation works in, as its Work section scopes it, else the
    /// pane's folder.
    pub(super) fn changes_target(&self, card: CardId) -> Option<(PathBuf, Option<String>)> {
        let own = self.quick_action_directory(card);
        // The listed worktree the pane's folder is in, which may be one of
        // its subfolders.
        let holding = own.and_then(|own| self.listed_checkout_holding(own));
        match self.work_summary(card).scope {
            WorkScope::Worktree { path, label } => {
                let own = holding.is_some() && holding == self.worktree_at(&path);
                Some((path, (!own).then_some(label)))
            }
            WorkScope::Focus | WorkScope::Removed(_) => {
                let path = match holding {
                    Some(key) => key.canonical_path,
                    None => own?.to_path_buf(),
                };
                Some((path, None))
            }
        }
    }

    /// Opens the changes of the worktree at `path` in the diff editor beside
    /// `card`, as View changes or a press on the worktree's Work row asks:
    /// at the first `card`'s conversation made, else the first uncommitted,
    /// else the first the branch made, once they are read. With none, opens
    /// the worktree's source control in an editor beside `card`, where its
    /// branch is pulled, pushed and published.
    ///
    /// What was read may predate the agent's latest writes, as a worktree no
    /// pane shows isn't read as it changes, so a read already out of date is
    /// read again first.
    pub(super) fn open_worktree_changes(&mut self, card: CardId, path: PathBuf) -> Task<Message> {
        // A later press asks for something else.
        self.pull_request_inspector.unread_review = None;
        let focused = self.workspace.focused();
        let Some(worktree) = self.worktree_at(&path) else {
            let label = self
                .pull_request_inspector
                .conversation(card)
                .and_then(|conversation| conversation.worktree_label(&path))
                .unwrap_or_else(|| path.display().to_string());
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!("{label} isn't in Projects, so its changes can't be shown here"),
            ));
            return Task::none();
        };
        // A folder has no changes to compare, only the files the agent
        // edited among the others.
        if self.folder_scope(&worktree) {
            return self.show_worktree_beside(
                card,
                &worktree,
                context_sections::WorkspaceView::Files,
            );
        }
        // A worktree whose read failed, or whose read is out of date, is read
        // again; one being read is waited for.
        let failed = self
            .source_control_model(&worktree)
            .is_some_and(|source| source.failure().is_some());
        let stale = self.source_read_stale(&worktree);
        if failed || stale.is_some() {
            let again = match stale {
                Some(true) => Task::none(),
                _ => self.reload_source_control(&worktree),
            };
            self.pull_request_inspector.unread_review = Some(UnreadReview {
                card,
                worktree,
                focused,
            });
            return again;
        }
        match self.changes_in(card, &worktree) {
            // No pane in view may read it; the wait does until it is read.
            Changes::Unread | Changes::Comparing => {
                self.pull_request_inspector.unread_review = Some(UnreadReview {
                    card,
                    worktree,
                    focused,
                });
                self.sync_inspector_sources()
            }
            read => self.open_read_changes(card, &worktree, read),
        }
    }

    /// Whether what was read of `worktree` may be out of date: it changed
    /// since, while nothing on screen read it, or it is being read again.
    /// `Some(true)` while a read is under way.
    fn source_read_stale(&self, worktree: &ActiveWorktreeKey) -> Option<bool> {
        if self.source_control_is_bound(worktree) {
            let reading = self.refresh_ui.source_cancel.is_some();
            let owed = self.refresh_ui.source_missed || self.refresh_ui.source_reload.owes_bound();
            return (reading || owed).then_some(reading);
        }
        let entry = self.inspector_sources.entries.get(worktree)?;
        let reading = entry.cancel.is_some();
        (reading || entry.dirty).then_some(reading)
    }

    /// Stops waiting to open `worktree`'s changes once nothing holds what a
    /// read of them would answer. A later read, which nobody pressed for,
    /// then opens nothing.
    pub(super) fn drop_unread_review(&mut self, worktree: &ActiveWorktreeKey) {
        if self.source_control_model(worktree).is_none() {
            self.pull_request_inspector
                .unread_review
                .take_if(|review| review.worktree == *worktree);
        }
    }

    /// What `card`'s inspector knows of the changes in `worktree`: the one
    /// its conversation made first, else the first uncommitted, else the
    /// first of the branch's, while the branch's are still read waiting.
    fn changes_in(&self, card: CardId, worktree: &ActiveWorktreeKey) -> Changes {
        let Some(source) = self
            .source_control_model(worktree)
            .filter(|source| source.source_snapshot().is_some())
        else {
            return Changes::Unread;
        };
        let uncommitted = self.changes_digest_for(card, source).and_then(|digest| {
            let (area, path) = digest.first?;
            Some(sidebar::SidebarAction::OpenChange {
                key: digest.key,
                path,
                area,
            })
        });
        let committed = || {
            let branch = self.listed_branch(source)?;
            let row = branch.listed().next()?;
            Some(sidebar::SidebarAction::OpenBranchFile {
                key: source.key.clone(),
                path: row.entry.path.clone(),
                old_path: row.entry.old_path.clone(),
                base_ref: branch.base_ref.clone(),
                head: branch.head.clone(),
                merge_base: branch.merge_base.clone(),
            })
        };
        match uncommitted.or_else(committed) {
            Some(first) => Changes::First(first),
            None if matches!(source.branch_changes, sidebar::BranchChanges::Loading(_)) => {
                Changes::Comparing
            }
            None => Changes::None,
        }
    }

    /// Opens what `read` found of `worktree`'s changes beside `card`, or says
    /// why there is nothing to open.
    fn open_read_changes(
        &mut self,
        card: CardId,
        worktree: &ActiveWorktreeKey,
        read: Changes,
    ) -> Task<Message> {
        match read {
            // At once, while what was read is held: nothing may hold it once
            // this press stops waiting for it, until its editor shows it.
            Changes::First(open) => self.dispatch(Message::InspectorSidebar(card, open)),
            Changes::None => self.show_worktree_beside(
                card,
                worktree,
                context_sections::WorkspaceView::SourceControl,
            ),
            Changes::Unread | Changes::Comparing => {
                if let Some(failure) = self
                    .source_control_model(worktree)
                    .and_then(|source| source.failure())
                {
                    let name = worktree.canonical_path.file_name().map_or_else(
                        || worktree.canonical_path.display().to_string(),
                        |name| name.to_string_lossy().into_owned(),
                    );
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        format!("The changes in {name} couldn't be read"),
                        failure,
                    ));
                }
                Task::none()
            }
        }
    }

    /// The checkout whose files hold `folder`: the listed one it is in, else
    /// the folder itself, as one outside Projects.
    pub(super) fn files_holding(&self, folder: &Path) -> ActiveWorktreeKey {
        self.listed_checkout_holding(folder)
            .unwrap_or_else(|| ActiveWorktreeKey::outside_projects(folder.to_path_buf()))
    }

    /// Whether `card`'s own inspector lists the files of `checkout`, so they
    /// are shown there rather than in an editor beside it.
    pub(super) fn lists_files_of(&self, card: CardId, checkout: &ActiveWorktreeKey) -> bool {
        self.inspects_checkout(card)
            && self
                .pane_worktree_key(card, &self.work_summary(card).scope)
                .as_ref()
                == Some(checkout)
    }

    /// Shows `folder` among the files of the checkout holding it, opened down
    /// to it: in `card`'s own inspector where that lists them, else in an
    /// editor beside `card`, so what `card` shows stays in view.
    pub(super) fn show_folder_files(&mut self, card: CardId, folder: &Path) -> Task<Message> {
        let checkout = self.files_holding(folder);
        let within = folder
            .strip_prefix(&checkout.canonical_path)
            .ok()
            .and_then(|within| crate::repository::RepoPath::parse(within).ok());
        let view = context_sections::WorkspaceView::Files;
        let show = if self.lists_files_of(card, &checkout) {
            self.handle_context_section(context_sections::Action::ShowIn { card, view })
        } else {
            self.show_worktree_beside(card, &checkout, view)
        };
        // A folder's rows are read as each opens; a worktree's all at once.
        let opened = within.is_some_and(|path| {
            self.sidebar_state
                .expand_directories_to(&checkout.canonical_path, &path)
        });
        let read = if opened && self.folder_scope(&checkout) {
            self.reload_source_control(&checkout)
        } else {
            Task::none()
        };
        Task::batch([show, read])
    }

    /// Shows `worktree` in an editor beside `card`, the one already in the
    /// strip on it or a new one, with its inspector on `view`: source control,
    /// where a worktree with nothing to review is still pulled, pushed and
    /// published, or a folder's files.
    fn show_worktree_beside(
        &mut self,
        card: CardId,
        worktree: &ActiveWorktreeKey,
        view: context_sections::WorkspaceView,
    ) -> Task<Message> {
        let channel = self.repository_target_channel(Some(card));
        let shown = self
            .repository_browsers_in(channel, &worktree.canonical_path)
            .find(|editor| self.workspace.card(*editor).is_some());
        let (editor, open) = match shown {
            Some(editor) => (editor, self.reveal_repository_pane(editor, Some(card))),
            None => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                self.add_repository_card(
                    self.editor_project(worktree, Some(card)),
                    worktree.canonical_path.clone(),
                    worktree.canonical_path.clone(),
                    Some(card),
                )
            }
        };
        self.pane_inspectors.set_workspace_view(editor, view);
        let inspector = self.reveal_context_section(editor, context_sections::Section::Workspace);
        let read = self.sync_inspector_sources();
        Task::batch([open, inspector, read])
    }

    /// Opens the changes a press asked for before they were read, now that
    /// `read`'s are, when that is the worktree it asked for. Its branch's
    /// may still be compared, which this waits for while nothing else is to
    /// open. The read is taken as it lands, though the agent may write on:
    /// waiting for a quiet worktree could wait for as long as it works.
    pub(super) fn review_read_changes(&mut self, read: &ActiveWorktreeKey) -> Task<Message> {
        let Some(review) = self
            .pull_request_inspector
            .unread_review
            .take_if(|review| review.worktree == *read)
        else {
            return Task::none();
        };
        // The person went on to another pane meanwhile: an editor opening
        // now would take the keyboard from it. The pane that had the focus
        // at the press is no other, though it may not be the one pressed in:
        // a screen reader presses a button without focusing its pane.
        let focused = self.workspace.focused();
        if focused != review.focused && focused != Some(review.card) {
            return Task::none();
        }
        let UnreadReview { card, worktree, .. } = &review;
        let changes = self.changes_in(*card, worktree);
        // Still to be read while what holds the worktree reads it without
        // failing; nothing holding it any more, no read is coming.
        let reading = self
            .source_control_model(worktree)
            .is_some_and(|source| source.failure().is_none());
        match changes {
            Changes::Comparing => {}
            Changes::Unread if reading => {}
            changes => return self.open_read_changes(*card, worktree, changes),
        }
        self.pull_request_inspector.unread_review = Some(review);
        Task::none()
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
    pub(super) fn watched_conversations(&self) -> impl Iterator<Item = TerminalId> + '_ {
        self.mounted_inspectors().filter_map(|card| {
            let conversation = self.pane_conversation(card)?;
            self.chat_unhosted(card, conversation)
                .is_none()
                .then_some(conversation)
        })
    }

    /// The chat of the run whose page is in view.
    fn viewed_run_chat(&self) -> Option<TerminalId> {
        self.automation_ui
            .run_chat()
            .filter(|_| self.automations_visible())
    }

    /// Has the open run's page list its chat's work as it is now known, held
    /// to what its reads still vouch for.
    pub(super) fn show_run_work(&mut self) {
        // A page out of view keeps what it listed.
        if let Some(chat) = self.viewed_run_chat() {
            let run = &mut self.pull_request_inspector.run;
            run.retarget(Some(chat));
            if let Some(work) = run.changed_run_work() {
                self.automation_ui.set_run_work(work);
            }
        } else if self.automation_ui.run_chat().is_none() {
            self.pull_request_inspector.run.retarget(None);
            self.automation_ui.set_run_work(None);
        }
    }

    /// The pull requests and edited worktrees of the mounted inspectors'
    /// conversations and of the open run's, pushed by the daemon. A closed
    /// inspector watches nothing, and two panes showing one conversation
    /// share its watch.
    pub(super) fn conversation_pull_request_subscription(&self) -> Subscription<Message> {
        let mut conversations: Vec<TerminalId> = self
            .watched_conversations()
            .chain(self.viewed_run_chat())
            .collect();
        conversations.sort_unstable();
        conversations.dedup();
        Subscription::batch(conversations.into_iter().map(conversation::subscription))
            .map(|watch| Message::PullRequestUi(Action::Conversation(watch)))
    }

    /// Whether a mounted inspector watches `conversation`'s pull requests.
    pub(super) fn inspector_watches(&self, conversation: TerminalId) -> bool {
        self.watched_conversations()
            .any(|watched| watched == conversation)
    }

    /// Conversations with a current list in a mounted inspector. Compute this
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

    /// Follows each mounted inspector's conversation, and forgets the panes
    /// that have left the workspace.
    pub(super) fn sync_pull_request_inspector(&mut self) {
        let shown: Vec<(CardId, TerminalId)> = self
            .mounted_inspectors()
            .filter_map(|card| Some((card, self.pane_conversation(card)?)))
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
            .take_if(|review| workspace.card(review.card).is_none());
    }

    /// The worktree `card`'s conversation runs in, as Projects knows it.
    fn inspected_here(&self, card: CardId) -> Option<PathBuf> {
        let CardKind::Chat(session) = &self.card_state(card)?.kind else {
            return None;
        };
        let directory = &session.launch.recipe.working_directory;
        self.lists_worktree(directory).then(|| directory.clone())
    }

    /// Has each inspector say what is remembered of the pull requests the
    /// daemon couldn't describe, as when it has just started.
    fn recall_inspected_work(&mut self) {
        let now = unix_ms();
        let State {
            conversations, run, ..
        } = &mut self.pull_request_inspector;
        for state in conversations.values_mut().chain([run]) {
            if let Some(remembered) = state
                .conversation
                .and_then(|conversation| self.pull_request_memory.list(conversation, now))
            {
                state.recall(&remembered.list, &self.pull_request_observations);
            }
        }
    }

    /// Fits each inspected conversation's latest list into the rows its
    /// Work section shows, and settles which worktree its changes follow
    /// with what Projects lists now, so this runs when a list arrives and
    /// when Projects' worktrees change.
    pub(super) fn place_inspected_work(&mut self) {
        let paths = &self.worktree_paths;
        let openable = |path: &std::path::Path| paths.lists(path);
        for state in self.pull_request_inspector.conversations.values_mut() {
            state.place(&openable);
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
        self.tracks_work(card) && summary.count > 0
    }

    /// Whether `card`'s inspector shows a Mentioned section, which, as
    /// [`Self::work_shown`] says of Work, is only once there are mentions.
    pub(super) fn mentions_shown(&self, card: CardId, summary: &WorkSummary) -> bool {
        self.tracks_mentions(card) && summary.mentioned > 0
    }

    /// What `card`'s Work and Mentioned sections and its workspace section
    /// need of its conversation's work, worked out once per use.
    pub(super) fn work_summary(&self, card: CardId) -> WorkSummary {
        let mut summary = self.conversation_work_summary(card);
        // A pane whose channel's worktree was removed runs in another
        // checkout; it has no worktree of its own to show. An editor on a
        // worktree that is still there does.
        if summary.scope == WorkScope::Focus
            && let Some(missing) = self.card_missing_checkout(card)
            && !self.edits_listed_worktree(card, &missing.path)
        {
            summary.scope = WorkScope::Removed(Box::new(missing));
        }
        summary
    }

    /// Whether `card` is an editor on a file in a worktree Projects lists,
    /// other than the one its channel is `missing`: a channel held in this
    /// window is missing a worktree that may still be listed.
    fn edits_listed_worktree(&self, card: CardId, missing: &Path) -> bool {
        let Some(CardKind::Repository(view)) = self.card_state(card).map(|card| &card.kind) else {
            return false;
        };
        let Some(checkout) = self.editor_checkout(view) else {
            return false;
        };
        // The missing worktree may be nested in the listed one.
        !view
            .worktree
            .ancestors()
            .take_while(|ancestor| ancestor.starts_with(checkout))
            .any(|ancestor| {
                ancestor == missing || self.known_worktree_roots.is_alias(missing, ancestor)
            })
    }

    /// The listed checkout holding an editor's file. An editor opened on one
    /// file names the file's folder, which may be anywhere in its worktree.
    fn editor_checkout(&self, view: &RepositoryView) -> Option<&Path> {
        self.worktree_paths
            .checkout_holding(&view.worktree, |path| {
                self.channel_ui.retired_worktree_projects.contains_key(path)
            })
    }

    /// The directory whose worktree `card`'s inspector shows and acts on: the
    /// checkout holding an editor's file, and otherwise the pane's own.
    pub(super) fn inspected_directory(&self, card: CardId) -> Option<&Path> {
        let state = self.card_state(card)?;
        if let CardKind::Repository(view) = &state.kind
            && let Some(checkout) = self.editor_checkout(view)
        {
            return Some(checkout);
        }
        super::worktree_ui::card_directory(state)
    }

    fn conversation_work_summary(&self, card: CardId) -> WorkSummary {
        // With neither section followed no work is listed, so none scopes
        // the changes and files.
        if !self.tracks_work(card) && !self.tracks_mentions(card) {
            return WorkSummary::default();
        }
        let Some(conversation) = self.pull_request_inspector.conversation(card) else {
            return WorkSummary::default();
        };
        let mentioned = conversation
            .mentioned(self.settings.show_mentioned_pull_requests)
            .len();
        if !conversation.lists_work() {
            return WorkSummary {
                mentioned,
                ..WorkSummary::default()
            };
        }
        let scope = conversation
            .changes(
                &self.pull_request_inspector.choices,
                &conversation.work(),
                self.inspected_here(card).as_deref(),
                &|path| self.lists_worktree(path),
            )
            .map_or(WorkScope::Focus, |worktree| WorkScope::Worktree {
                path: worktree.path.clone(),
                label: conversation::worktree_branch(worktree),
            });
        WorkSummary {
            count: conversation.work_count(),
            mentioned,
            scope,
        }
    }

    /// The worktree the source-control and file panels are pinned to, in
    /// place of the focused card's: a focused repository pane's own listed Git
    /// worktree so its diff review stays bound while another pane's open
    /// inspector keeps its worktree in `inspector_sources`; otherwise the
    /// worktree the inspector that draws them shows of its conversation's
    /// work, or that inspector's pane's own worktree while the pane is not
    /// the focused one or is an editor. An editor names the worktree it
    /// shows, which need not be its channel's: its file may be from another
    /// worktree's changes, and the focused card's worktree is the channel's
    /// first. Only a worktree Projects lists is pinned, so the panels never
    /// show one thing under another's name.
    pub(super) fn inspector_panel_pin(&self) -> Option<PathBuf> {
        // Another device's work isn't this computer's checkout, and while
        // another device's channel is open the panel shows none.
        if !self.slots_shown()
            && self
                .durable
                .active_channel
                .is_some_and(|channel| self.channel_elsewhere(channel))
        {
            return None;
        }
        let slot_channel_elsewhere = |card: CardId| {
            self.slots_shown()
                && channels_holding(&self.durable.channels, card)
                    .next()
                    .is_some_and(|channel| self.channel_elsewhere(channel.id))
        };
        if let Some(focused) = self.workspace.focused()
            && !self.card_elsewhere(focused)
            && !slot_channel_elsewhere(focused)
            && matches!(
                self.card_state(focused).map(|card| &card.kind),
                Some(CardKind::Repository(_))
            )
            && self.work_summary(focused).scope == WorkScope::Focus
            && let Some(directory) = self.inspected_directory(focused)
            && self
                .worktree_at(directory)
                .is_some_and(|key| !self.folder_scope(&key))
        {
            return Some(directory.to_path_buf());
        }
        let owner = self.pane_inspectors.source_control()?;
        if self.card_elsewhere(owner) || slot_channel_elsewhere(owner) {
            return None;
        }
        let editor = matches!(
            self.card_state(owner).map(|card| &card.kind),
            Some(CardKind::Repository(_))
        );
        match self.work_summary(owner).scope {
            WorkScope::Worktree { path, .. } => Some(path),
            WorkScope::Focus if editor || self.workspace.focused() != Some(owner) => {
                self.inspected_directory(owner).map(Path::to_path_buf)
            }
            WorkScope::Focus | WorkScope::Removed(_) => None,
        }
    }

    /// Whether a pane of the workspace shows `work`: its pull request under
    /// review, or a diff of a worktree with none.
    fn work_in_pane(&self, work: &conversation::Work<'_>) -> bool {
        self.workspace
            .order()
            .filter_map(|card| self.cards.get(&card))
            .any(|runtime| match (runtime, work) {
                (CardRuntime::PullRequests(pane), conversation::Work::PullRequest { row, .. }) => {
                    pane.review.shows(&row.repository, row.number)
                }
                (CardRuntime::Repository(editor), conversation::Work::Worktree(worktree)) => {
                    editor.shows_diff() && editor.descriptor.worktree == worktree.path
                }
                _ => false,
            })
    }

    /// `card`'s Work search, lowercased, while it holds text.
    pub(super) fn work_query(&self, card: CardId) -> Option<String> {
        self.pull_request_inspector.searches.get(&card)?.query()
    }

    /// How many merged pull requests `card`'s Work search lists, or its open
    /// Merged row.
    fn work_limit(&self, card: CardId) -> usize {
        let inspector = &self.pull_request_inspector;
        let search = inspector.searches.get(&card);
        let more = match search.filter(|search| search.query().is_some()) {
            Some(search) => search.more,
            None => inspector
                .conversation(card)
                .map_or(0, |state| state.more_merged(&inspector.choices)),
        };
        conversation::PAGE + more
    }

    /// Whether `card`'s Work list holds a pull request to copy.
    pub(super) fn copies_work(&self, card: CardId) -> bool {
        self.pull_request_inspector
            .conversation(card)
            .is_some_and(conversation::State::lists_pull_requests)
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

    /// The list of `card`'s Work section, or of its Mentioned section when
    /// `mentions`. Only Work is searched and folds its merged pull requests;
    /// what was mentioned is listed whole.
    pub(super) fn work_list(&self, card: CardId, mentions: bool) -> Element<'_, Message> {
        let Some(conversation) = self.pull_request_inspector.conversation(card) else {
            return iced::widget::Space::new().into();
        };
        let entries = if mentions {
            conversation
                .mentioned(self.settings.show_mentioned_pull_requests)
                .into_iter()
                .map(conversation::Entry::Work)
                .collect()
        } else {
            conversation::entries(
                &conversation.work(),
                self.work_query(card).as_deref(),
                self.context_sections.merged_shown,
                self.work_limit(card),
                &|work| self.work_in_pane(work),
            )
        };
        let rows: Vec<([u8; 32], Element<'_, Message>)> = conversation::view(
            card,
            conversation,
            &self.pull_request_inspector.choices,
            &entries,
            // The notes are the whole list's, so one section carries them.
            conversation.lists_work() != mentions,
            &|work| self.work_in_pane(work),
            &|path| self.lists_worktree(path),
            &|row| self.pull_request_files(row),
            &|repository| self.reviewable_project(repository).is_some(),
            &|row| self.pull_request_branch(row).is_some(),
            &|path| {
                self.candidates_ui
                    .by_worktree(path)
                    .map(conversation::CandidateLink::of)
            },
        )
        .into_iter()
        .map(|(key, row)| (key, row.map(Message::PullRequestUi)))
        .collect();
        let mut column = widget::column::with_capacity(2).width(Length::Fill);
        if !mentions && let Some(search) = self.pull_request_inspector.searches.get(&card) {
            column = column.push(self.work_search_field(card, &search.text));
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
pub(super) mod tests {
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
    pub(in crate::app) struct Panes {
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

    /// The repository of every pull request [`listed_with`] lists.
    fn repository() -> GitHubRepoKey {
        GitHubRepoKey::new("listed-inspector.invalid", None, "o", "r").unwrap()
    }

    fn key(number: u64) -> PullRequestKey {
        PullRequestKey {
            repository: repository(),
            number,
        }
    }

    /// A press on the row of pull request `number`.
    fn press(number: u64) -> Action {
        Action::Open {
            repository: repository(),
            number,
            url: Url::parse(&format!(
                "https://listed-inspector.invalid/o/r/pull/{number}"
            ))
            .unwrap(),
            changes: false,
        }
    }

    /// As [`conversation_app`], with Projects listing the panel fixture's
    /// `/repo/main` and `/repo/fix-sidebar`, and the conversation's list
    /// holding `rows` and `worktrees`.
    pub(in crate::app) fn working_app(
        rows: &[(u64, Relation)],
        worktrees: Vec<crate::work::ConversationWorktree>,
    ) -> (Cagents, Panes) {
        let (mut app, panes) = conversation_app();
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        // As the update that loads Projects does.
        drop(app.refresh_sidebar_worktree_panes());
        app.sync_pull_request_inspector();
        drop(app.handle_pull_request_ui(listed_with(panes.conversation, 1, rows, worktrees, true)));
        (app, panes)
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
        let repository = repository();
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

    /// A pull request the conversation opened, as GitHub last said it is.
    pub(super) fn opened(
        number: u64,
        state: crate::work::PullRequestState,
    ) -> crate::work::ConversationPullRequest {
        let mut row = crate::work::ConversationPullRequest {
            repository: repository(),
            number,
            relation: Relation::Created,
            by_subagent: false,
            current_branch: false,
            pull_request: None,
            observed_at_unix_ms: None,
            diff: None,
            checks: Vec::new(),
            changed_files: None,
        };
        row.pull_request = Some(crate::work::PullRequest {
            number,
            title: format!("Change {number}"),
            url: row.url(),
            state,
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
        row
    }

    /// GitHub's first answer about `conversation`: these pull requests.
    pub(in crate::app) fn listed_rows(
        conversation: TerminalId,
        pull_requests: Vec<crate::work::ConversationPullRequest>,
    ) -> Action {
        Action::Conversation(conversation::Watch::Listed {
            conversation,
            revision: 1,
            list: Arc::new(crate::work::ConversationPullRequests {
                issues: Vec::new(),
                generated_at_unix_ms: 0,
                repository: pull_requests.first().map(|row| row.repository.clone()),
                pull_requests,
                transcript: crate::work::TranscriptCoverage::Complete,
                forge_error: None,
                worktrees: Vec::new(),
            }),
            first: true,
        })
    }

    /// A daemon that has just started lists a chat's work before it has read
    /// what each pull request is, and what the window remembers of them can
    /// come later still.
    #[test]
    fn work_the_daemon_cannot_describe_yet_shows_as_it_was_remembered() {
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = conversation_app();
        app.sync_pull_request_inspector();
        let list = |described: bool| {
            let mut row = opened(4, crate::work::PullRequestState::Open);
            row.by_subagent = true;
            if !described {
                row.pull_request = None;
            }
            let Action::Conversation(mut watch) = listed_rows(conversation, vec![row]) else {
                unreachable!()
            };
            let conversation::Watch::Listed { list, .. } = &mut watch else {
                unreachable!()
            };
            Arc::make_mut(list).generated_at_unix_ms = unix_ms();
            (list.clone(), Action::Conversation(watch))
        };
        let remembered = list(true).0;
        drop(app.handle_pull_request_ui(list(false).1));
        assert_eq!(app.conversation_work_summary(chat).count, 0);

        drop(
            app.handle_pull_request_ui(Action::MemoryLoaded(Ok(vec![(conversation, remembered)]))),
        );
        assert_eq!(app.conversation_work_summary(chat).count, 1);
        // The chat's links are labelled from the same list.
        let shown = app
            .pull_request_inspector
            .conversation_list(conversation)
            .unwrap();
        assert!(shown.pull_requests[0].pull_request.is_some());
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
        assert_eq!(
            copy(&app, Copying::One(key(5)), CopyAs::Markdown).as_deref(),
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
            copying: Copying::One(key(5)),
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
        // The timer fires once, also under a dialog opened since.
        app.settings_ui.reset_confirm = true;
        drop(app.update(Message::PullRequestUi(Action::CopySettled {
            card: chat,
            at,
        })));
        assert!(!app.work_copied(chat));
    }

    /// Copies take the list's rows in the order it draws them. In a list long
    /// enough to fold its merged pull requests, the header's copy lists
    /// them after the rest, as they sit beneath the Merged row, and that
    /// row's menu copies just those it folds. A mentioned row's menu copies it,
    /// whether or not the settings list mentions just now.
    #[test]
    fn copies_take_the_rows_the_list_draws_in_its_order() {
        use crate::work::PullRequestState::{Merged, Open};
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = working_app(&[], Vec::new());
        // Merged first, so folding them moves them.
        let mut rows: Vec<_> = (1..=10)
            .map(|number| opened(number, if number <= 6 { Merged } else { Open }))
            .collect();
        rows[9].relation = Relation::Mentioned;
        drop(app.handle_pull_request_ui(listed_rows(conversation, rows)));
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

        // One a pane shows stays above the closed fold, which then copies
        // as many as it says it holds.
        let project = app.sidebar_model.projects[0].id;
        app.repository_load
            .review_repositories
            .insert(project, repository());
        drop(app.handle_pull_request_ui(press(folded[0])));
        let left = copy(&app, Copying::Merged).unwrap();
        assert_eq!(left.split(' ').count(), folded.len() - 1, "{left}");
        assert!(
            !left
                .split(' ')
                .any(|number| number == format!("#{}", folded[0]))
        );
        app.context_sections.merged_shown = true;
        assert_eq!(copy(&app, Copying::Merged), Some(merged));

        for shown in [true, false] {
            app.settings.show_mentioned_pull_requests = shown;
            assert_eq!(copy(&app, Copying::One(key(10))).as_deref(), Some("#10"));
        }
    }

    /// "Show more" lists another page in its place: pressed with a key, it
    /// leaves the keyboard on the first row it lists, and clicked, where it
    /// was. A search has pages of its own, copying takes every match, and
    /// folding the merged pull requests starts them over.
    #[test]
    fn show_more_lists_another_page_of_work_in_its_place() {
        use conversation::PAGE;
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = working_app(&[], Vec::new());
        let merged = |number| opened(number, crate::work::PullRequestState::Merged);
        let all = 3 * PAGE + 12;
        let rows = (1..=all as u64).map(merged).collect();
        drop(app.handle_pull_request_ui(listed_rows(conversation, rows)));
        app.context_sections.merged_shown = true;
        let row = |app: &Cagents, place: usize| {
            let conversation = app.pull_request_inspector.conversation(chat).unwrap();
            conversation::row_id(chat, conversation.work()[place])
        };
        let more = conversation::more_id(chat);
        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.focus(&more);
        window.press(keyboard::key::Named::Enter);
        let first = row(window.app, PAGE);
        assert_eq!(window.focused(), Some(first));

        window.focus(&more);
        window.click_at(iced::Point::new(-10.0, -10.0));
        let next = row(window.app, 2 * PAGE);
        let held = window.focused();
        window.update(Message::PullRequestUi(Action::MoreWork {
            card: chat,
            next: next.clone(),
        }));
        assert_eq!(window.focused(), held);
        window.focus(&next);
        // The last page is shorter, and nothing is left for the row to list.
        window.focus(&more);
        window.press(keyboard::key::Named::Enter);
        let last = row(window.app, 3 * PAGE);
        assert_eq!(window.focused(), Some(last));
        assert_eq!(app.work_limit(chat), 4 * PAGE);

        let search = |app: &mut Cagents, query: &str| {
            drop(app.handle_pull_request_ui(Action::SearchWorkInput {
                card: chat,
                query: query.into(),
            }));
            app.work_limit(chat)
        };
        assert_eq!(search(&mut app, "chang"), PAGE);
        drop(app.handle_pull_request_ui(Action::MoreWork { card: chat, next }));
        assert_eq!(app.work_limit(chat), 2 * PAGE);
        assert_eq!(search(&mut app, "change"), PAGE);
        let (copied, _) = app
            .copy_pull_requests(chat, &Copying::Work, CopyAs::Number)
            .unwrap();
        assert_eq!(copied.split(' ').count(), all);
        drop(app.handle_pull_request_ui(Action::CloseWorkSearch(chat)));
        assert_eq!(app.work_limit(chat), 4 * PAGE);

        drop(app.handle_pull_request_ui(Action::ToggleMerged(chat)));
        assert_eq!(app.work_limit(chat), PAGE);
    }

    /// The pull request each review pane is on, of those numbered up to ten.
    fn reviewed(app: &Cagents) -> Vec<Option<u64>> {
        app.workspace
            .order()
            .filter_map(|card| match app.cards.get(&card)? {
                CardRuntime::PullRequests(pane) => {
                    Some((1..=10).find(|number| pane.review.shows(&repository(), *number)))
                }
                _ => None,
            })
            .collect()
    }

    /// Pressing a pull request's row opens it in the review pane, beside the
    /// chat, and changes nothing in the inspector but the row's mark: no
    /// section unfolds or moves, and source control stays on the worktree it
    /// showed. The next one takes the same pane over, and one that isn't
    /// among its project's open pull requests does the same.
    #[test]
    fn pressing_a_pull_request_opens_its_pane_and_leaves_the_inspector_alone() {
        use context_sections::Section;
        let (mut app, Panes { chat, .. }) = working_app(
            &[
                (4, Relation::Created),
                (7, Relation::Pushed),
                (9, Relation::Created),
            ],
            vec![
                edited("/repo/fix-sidebar", Some(4)),
                edited("/repo/main", None),
            ],
        );
        let project = app.sidebar_model.projects[0].id;
        app.repository_load.github_availability.insert(
            project,
            GitHubAvailability::Ready {
                repository_key: repository(),
                pull_requests: [4, 7]
                    .map(|number| (crate::github::fixture_pull_request(number), Vec::new()))
                    .into(),
                read: None,
            },
        );
        app.context_sections.set_open(Section::Workspace, false);
        let inspector = |app: &Cagents| {
            (
                app.work_summary(chat).scope,
                app.context_section_order(chat),
                app.workspace_open(chat),
            )
        };
        let marked = |app: &Cagents| {
            let conversation = app.pull_request_inspector.conversation(chat).unwrap();
            conversation
                .work()
                .iter()
                .filter(|work| app.work_in_pane(work))
                .filter_map(|work| Some(work.pull_request()?.number))
                .collect::<Vec<_>>()
        };
        let before = inspector(&app);
        assert_eq!(before.1, [Section::Environment, Section::Work]);
        assert!(marked(&app).is_empty());

        for number in [7, 9, 4] {
            drop(app.handle_pull_request_ui(press(number)));
            assert_eq!(reviewed(&app), [Some(number)], "one pane, showing the last");
            assert_eq!(marked(&app), [number]);
            assert_eq!(inspector(&app), before);
        }
        let names = context_sections::tests::card_names(&app, chat);
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("#4, state unknown, shown in a pane")),
            "{names:?}"
        );

        // With gh signed out only GitHub can show it, and its row says so
        // before the press.
        let load = &mut app.repository_load;
        load.review_repositories.insert(project, repository());
        load.github_availability
            .insert(project, GitHubAvailability::Unauthenticated);
        let names = context_sections::tests::card_names(&app, chat);
        assert!(
            names
                .iter()
                .any(|name| name.starts_with("Show #9, state unknown on GitHub")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|name| {
                name.starts_with("Show #4, state unknown on GitHub, shown in a pane")
            }),
            "{names:?}"
        );
        drop(app.handle_pull_request_ui(press(9)));
        assert_eq!(reviewed(&app), [Some(4)]);
        assert_eq!(inspector(&app), before);
    }

    /// A pull request opens here when a project in the sidebar has its
    /// repository, whether or not GitHub answered last time; the pane shows
    /// what it read before, or says why it can't read.
    #[test]
    fn a_projects_pull_requests_open_here_while_github_is_out_of_reach() {
        let (mut app, _) = working_app(&[], Vec::new());
        let project = app.sidebar_model.projects[0].id;
        assert_eq!(app.reviewable_project(&repository()), None);
        app.repository_load
            .review_repositories
            .insert(project, repository());
        for (availability, here) in [
            (
                GitHubAvailability::Failed {
                    detail: "offline".into(),
                },
                true,
            ),
            (GitHubAvailability::Loading { confirmed: None }, true),
            (GitHubAvailability::MissingCli, false),
            // gh isn't signed in to the host its remotes name.
            (GitHubAvailability::NotAssociated, false),
        ] {
            app.repository_load
                .github_availability
                .insert(project, availability);
            assert_eq!(
                app.reviewable_project(&repository()),
                here.then_some(project)
            );
        }
        app.repository_load.github_availability.remove(&project);
        assert_eq!(app.reviewable_project(&repository()), Some(project));
        app.settings.pull_request_open_target = PullRequestOpenTarget::Link;
        assert_eq!(app.reviewable_project(&repository()), None);
    }

    /// Just after launch only the remotes have named the repository, in
    /// whatever case they were typed. A pull request opens here all the same,
    /// and stays open when gh answers with GitHub's own spelling.
    #[test]
    fn a_pull_request_opened_before_gh_answers_stays_open_once_it_does() {
        let (mut app, _) = working_app(&[(9, Relation::Created)], Vec::new());
        let project = app.sidebar_model.projects[0].id;
        app.repository_load.next_generation(project);
        let typed = GitHubRepoKey::new("listed-inspector.invalid", None, "O", "R").unwrap();
        assert_ne!(typed, repository());
        drop(app.update(Message::RepositoryIdentified {
            project_id: project,
            repository: typed,
        }));
        drop(app.handle_pull_request_ui(press(9)));
        assert_eq!(reviewed(&app), [Some(9)]);

        app.repository_load.github_availability.insert(
            project,
            GitHubAvailability::Ready {
                repository_key: repository(),
                pull_requests: Vec::new(),
                read: None,
            },
        );
        drop(app.open_pending_pull_requests(project));
        assert_eq!(reviewed(&app), [Some(9)]);
    }

    /// A review that can't be left yet stays, and the window says why: the
    /// press was in the inspector, and the pane says it only beside the
    /// review's files, which can be hidden.
    #[test]
    fn a_press_the_open_review_refuses_says_why_in_the_window() {
        let (mut app, _) =
            working_app(&[(4, Relation::Created), (7, Relation::Pushed)], Vec::new());
        let project = app.sidebar_model.projects[0].id;
        app.repository_load.github_availability.insert(
            project,
            GitHubAvailability::Ready {
                repository_key: repository(),
                pull_requests: [4, 7]
                    .map(|number| (crate::github::fixture_pull_request(number), Vec::new()))
                    .into(),
                read: None,
            },
        );
        drop(app.handle_pull_request_ui(press(4)));
        assert!(app.status.is_none());
        for runtime in app.cards.values_mut() {
            if let CardRuntime::PullRequests(pane) = runtime {
                pane.file_panel_collapsed = Some(true);
                pane.review.fixture_existing_checkout_pending();
            }
        }
        drop(app.handle_pull_request_ui(press(7)));
        assert_eq!(reviewed(&app), [Some(4)]);
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.contains("still being checked out"))
        );
    }

    /// The worktree of the diff editor a press in `chat` opened, which takes
    /// the keyboard, if it opened one. The keyboard goes back to `chat`.
    fn opened_change(app: &mut Cagents, chat: CardId) -> Option<PathBuf> {
        let focused = app.workspace.focused()?;
        let opened = match &app.card_state(focused)?.kind {
            CardKind::Repository(view) => Some(view.worktree.clone()),
            _ => None,
        };
        drop(app.workspace.focus(chat));
        opened
    }

    /// The changes of `worktree`, still to be read, that a press in `chat`
    /// asked for while it had the focus.
    fn asked_in(chat: CardId, worktree: ActiveWorktreeKey) -> Option<UnreadReview> {
        Some(UnreadReview {
            card: chat,
            worktree,
            focused: Some(chat),
        })
    }

    /// Pressing a worktree's row opens the change a review of it starts at,
    /// once its changes are read. One with nothing changed opens its source
    /// control in an editor instead, where its branch is pulled and pushed,
    /// the same editor on every press.
    #[test]
    fn pressing_a_worktree_opens_its_first_change_once_read() {
        use crate::sidebar::{SourceControlModel, test_support};
        use context_sections::Section;
        let (mut app, Panes { chat, .. }) = working_app(
            &[],
            vec![
                edited("/repo/main", None),
                edited("/repo/fix-sidebar", None),
            ],
        );
        // A press saves what it unfolds and reads the worktree.
        let home = tempfile::tempdir().unwrap();
        app.settings_path = Some(home.path().join("settings.toml"));
        let runtime = super::super::tests::current_thread_runtime();
        let _entered = runtime.enter();
        app.context_sections.set_open(Section::Workspace, false);
        let open = || Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/repo/fix-sidebar"),
        };
        let fix = test_support::fix_key();
        // Only /repo/main's changes are read so far.
        drop(app.handle_pull_request_ui(open()));
        assert_eq!(opened_change(&mut app, chat), None);
        assert_eq!(
            app.pull_request_inspector.unread_review,
            asked_in(chat, fix.clone())
        );
        assert_eq!(
            app.work_summary(chat).scope,
            WorkScope::Worktree {
                path: fix.canonical_path.clone(),
                label: "fix-sidebar".into()
            }
        );
        // The bar's View changes follows the conversation there, and names
        // it, as it isn't the chat's own folder.
        assert_eq!(
            app.changes_target(chat),
            Some((fix.canonical_path.clone(), Some("fix-sidebar".into())))
        );
        let view_changes = app
            .inspector_toolbar_entries(chat, false)
            .into_iter()
            .find(|entry| entry.kind == super::super::inspector_toolbar::Kind::ViewChanges)
            .expect("a chat's bar views its changes");
        assert_eq!(view_changes.title, "View changes in fix-sidebar");
        assert!(view_changes.busy, "it waits for the read it asked for");
        assert!(
            app.needed_secondary_inspector_keys().contains(&fix),
            "its changes are read to be opened"
        );

        let read = |snapshot| {
            Some(
                SourceControlModel::ready(fix.clone(), &snapshot).built_from(snapshot.into(), None),
            )
        };
        app.sidebar_model.source_control = read(test_support::snapshot());
        drop(app.review_read_changes(&fix));
        assert_eq!(
            opened_change(&mut app, chat),
            Some(fix.canonical_path.clone())
        );
        assert_eq!(app.pull_request_inspector.unread_review, None);
        // Read already, and not since changed, they open at once, on every
        // press, rather than waiting for another read.
        let settle = |app: &mut Cagents| {
            app.refresh_ui.source_cancel = None;
            app.refresh_ui.source_missed = false;
            app.refresh_ui.source_reload.read_started();
        };
        for _ in 0..2 {
            app.sidebar_model.source_control = read(test_support::snapshot());
            settle(&mut app);
            drop(app.handle_pull_request_ui(open()));
            assert_eq!(app.pull_request_inspector.unread_review, None);
        }
        drop(app.workspace.focus(chat));

        let mut clean = test_support::snapshot();
        clean.status.entries.clear();
        clean.status.dirty = Default::default();
        let editors = |app: &Cagents| {
            app.repository_browsers_in(
                app.repository_target_channel(Some(chat)),
                &fix.canonical_path,
            )
            .count()
        };
        let before = editors(&app);
        for _ in 0..2 {
            app.sidebar_model.source_control = read(clean.clone());
            settle(&mut app);
            drop(app.handle_pull_request_ui(open()));
            assert_eq!(app.pull_request_inspector.unread_review, None);
            let editor = app.workspace.focused().unwrap();
            assert_ne!(editor, chat, "an editor beside the chat takes the keyboard");
            assert_eq!(
                opened_change(&mut app, chat),
                Some(fix.canonical_path.clone())
            );
            assert_eq!(
                app.pane_inspectors.workspace_view(editor),
                Some(context_sections::WorkspaceView::SourceControl)
            );
            assert!(app.pane_inspectors.is_open(editor));
            assert!(
                app.workspace_open(editor),
                "it lists the worktree's source control"
            );
            assert_eq!(
                editors(&app),
                before.max(1),
                "the same editor on every press"
            );
        }
        assert!(
            !app.workspace_open(chat),
            "a chat's inspector lists no changes"
        );
    }

    /// A chat's bar views the changes in its folder in an editor beside it,
    /// where its inspector lists none of them. What was read before the
    /// agent's latest writes is read again first, the button turning while
    /// it is, so a press never misses them. A terminal's inspector lists
    /// them itself, so its bar has no View changes.
    #[test]
    fn a_chats_bar_views_its_folders_changes_in_an_editor() {
        use super::super::inspector_toolbar::{self, Kind};
        use crate::sidebar::{SourceControlModel, test_support};
        let (mut app, Panes { chat, terminal, .. }) =
            working_app(&[], vec![edited("/repo/main", None)]);
        let main = test_support::main_key();
        let CardKind::Chat(session) = &mut app.card_state_mut(chat).unwrap().kind else {
            unreachable!("the pane is a chat")
        };
        session.launch.recipe.working_directory = main.canonical_path.clone();
        let read = |snapshot| {
            Some(
                SourceControlModel::ready(main.clone(), &snapshot)
                    .built_from(snapshot.into(), None),
            )
        };
        app.sidebar_model.source_control = read(test_support::snapshot());
        assert!(
            !app.context_section_order(chat)
                .contains(&context_sections::Section::Workspace),
            "a chat's inspector lists no changes"
        );
        let view_changes = |app: &Cagents, card| {
            app.inspector_toolbar_entries(card, false)
                .into_iter()
                .find(|entry| entry.kind == Kind::ViewChanges)
                .map(|entry| entry.press.map_err(|reason| reason.into_owned()))
        };
        assert!(matches!(
            view_changes(&app, chat),
            Some(Ok(inspector_toolbar::Action::ViewChanges(card))) if card == chat
        ));
        assert!(view_changes(&app, terminal).is_none());

        drop(app.handle_inspector_toolbar(inspector_toolbar::Action::ViewChanges(chat)));
        assert_eq!(
            opened_change(&mut app, chat),
            Some(main.canonical_path.clone())
        );

        // A clean worktree is still one to view: nothing on screen reads it
        // as the agent writes, so the bar can't know it stays clean.
        let mut clean = test_support::snapshot();
        clean.status.entries.clear();
        clean.status.dirty = Default::default();
        app.sidebar_model.source_control = read(clean);
        assert!(matches!(
            view_changes(&app, chat),
            Some(Ok(inspector_toolbar::Action::ViewChanges(_)))
        ));

        // The agent wrote while no pane read the worktree.
        app.refresh_ui.source_missed = true;
        app.refresh_ui.source_cancel = None;
        drop(app.handle_inspector_toolbar(inspector_toolbar::Action::ViewChanges(chat)));
        assert_eq!(opened_change(&mut app, chat), None);
        assert_eq!(
            app.pull_request_inspector.unread_review,
            asked_in(chat, main.clone())
        );
        assert!(app.refresh_ui.source_cancel.is_some(), "it is read again");
        assert!(!app.refresh_ui.source_missed);
        let busy = |app: &Cagents| {
            app.inspector_toolbar_entries(chat, false)
                .into_iter()
                .find(|entry| entry.kind == Kind::ViewChanges)
                .is_some_and(|entry| entry.busy)
        };
        assert!(busy(&app));
        // Pressed again while it is read, it waits for the same read.
        drop(app.handle_inspector_toolbar(inspector_toolbar::Action::ViewChanges(chat)));
        assert!(app.refresh_ui.source_cancel.is_some());
        assert!(busy(&app));
        // The read finds the agent's change, which opens.
        app.refresh_ui.source_cancel = None;
        app.sidebar_model.source_control = read(test_support::snapshot());
        drop(app.review_read_changes(&main));
        assert_eq!(app.pull_request_inspector.unread_review, None);
        assert!(!busy(&app));
        assert_eq!(
            opened_change(&mut app, chat),
            Some(main.canonical_path.clone())
        );
    }

    /// A screen reader can press View changes in a chat that hasn't the
    /// focus, which stays where it is. Changes that must be read first still
    /// open once they are, unless the person goes to another pane meanwhile.
    #[test]
    fn view_changes_pressed_in_an_unfocused_chat_opens_once_read() {
        use super::super::inspector_toolbar;
        use crate::sidebar::{SourceControlModel, test_support};
        let (mut app, Panes { chat, terminal, .. }) =
            working_app(&[], vec![edited("/repo/main", None)]);
        let main = test_support::main_key();
        let CardKind::Chat(session) = &mut app.card_state_mut(chat).unwrap().kind else {
            unreachable!("the pane is a chat")
        };
        session.launch.recipe.working_directory = main.canonical_path.clone();
        let snapshot = test_support::snapshot();
        let read =
            SourceControlModel::ready(main.clone(), &snapshot).built_from(snapshot.into(), None);
        app.sidebar_model.source_control = Some(read.clone());
        // Another pane, for the person to go on to.
        drop(app.handle_inspector_toolbar(inspector_toolbar::Action::ViewChanges(chat)));
        let editor = app.workspace.focused().unwrap();
        assert!(![chat, terminal].contains(&editor));

        for (pressed_from, then, opens) in [
            (terminal, terminal, true),
            (terminal, chat, true),
            (terminal, editor, false),
            (chat, terminal, false),
        ] {
            let case = format!("{:?}", (pressed_from == chat, then == chat, opens));
            drop(app.workspace.focus(pressed_from));
            // The agent wrote while no pane read the worktree.
            app.sidebar_model.source_control = Some(read.clone());
            app.refresh_ui.source_missed = true;
            app.refresh_ui.source_cancel = None;
            drop(app.handle_inspector_toolbar(inspector_toolbar::Action::ViewChanges(chat)));
            assert!(app.pull_request_inspector.awaits_review_for(chat), "{case}");
            assert_eq!(app.workspace.focused(), Some(pressed_from), "{case}");

            drop(app.workspace.focus(then));
            app.refresh_ui.source_cancel = None;
            app.sidebar_model.source_control = Some(read.clone());
            drop(app.review_read_changes(&main));
            assert!(
                !app.pull_request_inspector.awaits_review_for(chat),
                "{case}"
            );
            let focused = app.workspace.focused();
            if opens {
                assert_ne!(focused, Some(then), "{case}");
                assert_eq!(
                    opened_change(&mut app, chat),
                    Some(main.canonical_path.clone()),
                    "{case}"
                );
            } else {
                assert_eq!(focused, Some(then), "{case}");
            }
        }
    }

    /// A chat in a folder that isn't a Git repository has no changes to
    /// compare: its turn's Review opens the folder's files in an editor
    /// beside it, rather than waiting for a comparison no read makes, and
    /// the bar's View changes says why it can't run.
    #[test]
    fn a_folder_chats_review_opens_its_files_beside_it() {
        use super::super::inspector_toolbar::Kind;
        let (mut app, Panes { chat, .. }) = conversation_app();
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        let notes = PathBuf::from("/notes");
        app.sidebar_model.projects.push(
            crate::sidebar::SidebarProject::new(
                crate::model::ProjectId::new(),
                crate::repository::RepositoryId::new(),
                "Notes".into(),
                notes.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(crate::model::ProjectKind::Folder),
        );
        let CardKind::Chat(session) = &mut app.card_state_mut(chat).unwrap().kind else {
            unreachable!("the pane is a chat")
        };
        session.launch.recipe.working_directory = notes.join("drafts");
        assert_eq!(app.changes_target(chat), Some((notes.clone(), None)));
        let view_changes = app
            .inspector_toolbar_entries(chat, false)
            .into_iter()
            .find(|entry| entry.kind == Kind::ViewChanges)
            .expect("a chat's bar has View changes");
        assert!(
            view_changes.press.is_err(),
            "a folder has no changes to view"
        );

        drop(app.open_worktree_changes(chat, notes.clone()));
        assert_eq!(app.pull_request_inspector.unread_review, None);
        let editor = app.workspace.focused().unwrap();
        assert_ne!(editor, chat);
        assert!(matches!(
            &app.card_state(editor).unwrap().kind,
            CardKind::Repository(view) if view.worktree == notes
        ));
        assert_eq!(
            app.pane_inspectors.workspace_view(editor),
            Some(context_sections::WorkspaceView::Files)
        );
        assert!(app.pane_inspectors.is_open(editor));
    }

    /// An app whose Projects lists `/repo/main` and `/repo/fix-sidebar`, with
    /// a chat and a terminal, each in its own of `folders`.
    fn panes_in(folders: [&str; 2]) -> (Cagents, Panes) {
        let (mut app, panes) = conversation_app();
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        for (card, folder) in [panes.chat, panes.terminal].into_iter().zip(folders) {
            match &mut app.card_state_mut(card).unwrap().kind {
                CardKind::Chat(session) => {
                    session.launch.recipe.working_directory = folder.into();
                }
                CardKind::Terminal(session) => session.launch.working_directory = folder.into(),
                _ => unreachable!("the panes are a chat and a terminal"),
            }
        }
        drop(app.refresh_sidebar_worktree_panes());
        (app, panes)
    }

    fn show_files(app: &mut Cagents, card: CardId) {
        drop(app.update(Message::InspectorToolbar(
            inspector_toolbar::Action::ShowFiles(card),
        )));
    }

    /// Show files opens the folder's files beside a chat, whose inspector
    /// lists none, opened down to the folder the chat works in, and turns
    /// back to them when pressed again.
    #[test]
    fn show_files_opens_a_chats_folder_beside_it() {
        use context_sections::WorkspaceView;
        let (mut app, Panes { chat, .. }) = panes_in(["/repo/main/crates/app", "/repo/main"]);
        let before = app.workspace.order().count();

        show_files(&mut app, chat);
        let editor = app.workspace.focused().unwrap();
        assert_ne!(editor, chat);
        assert_eq!(app.workspace.order().count(), before + 1);
        assert_eq!(
            app.workspace
                .order()
                .skip_while(|card| *card != chat)
                .nth(1),
            Some(editor),
            "it opens beside the chat"
        );
        assert!(app.pane_inspectors.is_open(editor));
        assert_eq!(app.workspace_view_for(editor), WorkspaceView::Files);
        assert!(app.workspace_open(editor));
        let scope = app.work_summary(editor).scope;
        assert_eq!(
            app.pane_worktree_key(editor, &scope),
            Some(crate::sidebar::test_support::main_key())
        );
        assert_eq!(
            app.sidebar_state.expanded_display_paths(),
            ["crates", "crates/app"]
        );

        drop(app.workspace.focus(chat));
        show_files(&mut app, chat);
        assert_eq!(app.workspace.focused(), Some(editor), "the same editor");
        assert_eq!(app.workspace.order().count(), before + 1);
    }

    /// A pane whose own inspector lists its checkout's files shows them
    /// there, though its list was folded away or on the changes.
    #[test]
    fn show_files_turns_a_terminals_own_inspector_to_its_files() {
        use context_sections::WorkspaceView;
        let (mut app, Panes { terminal, .. }) = panes_in(["/repo/main", "/repo/main"]);
        drop(app.workspace.focus(terminal));
        app.sync_pane_inspectors();
        app.open_pane_inspector_now(terminal);
        let before = app.workspace.order().count();
        assert_ne!(app.workspace_view_for(terminal), WorkspaceView::Files);
        app.pane_inspectors.set_workspace_folded(terminal, true);

        show_files(&mut app, terminal);
        assert_eq!(app.workspace_view_for(terminal), WorkspaceView::Files);
        assert!(app.workspace_open(terminal));
        assert_eq!(app.workspace.focused(), Some(terminal));
        assert_eq!(app.workspace.order().count(), before);
    }

    /// A folder outside every project shows its own files the same way, from
    /// a chat and from a terminal, whose inspector would list the project in
    /// front instead. What opens is read as a plain folder, not as a Git
    /// worktree, and is no other folder's.
    #[test]
    fn show_files_reads_a_folder_outside_projects_as_its_own() {
        let (mut app, Panes { chat, terminal, .. }) = panes_in(["/elsewhere/a", "/elsewhere/b"]);
        let mut shown = Vec::new();
        for (card, folder) in [(chat, "/elsewhere/a"), (terminal, "/elsewhere/b")] {
            drop(app.workspace.focus(card));
            show_files(&mut app, card);
            let editor = app.workspace.focused().unwrap();
            assert!(![chat, terminal].contains(&editor), "{folder}");
            let scope = app.work_summary(editor).scope;
            let key = app.pane_worktree_key(editor, &scope).unwrap();
            assert_eq!(key.canonical_path, Path::new(folder));
            assert!(key.is_outside_projects() && app.folder_scope(&key));
            assert!(
                app.needed_secondary_inspector_keys().contains(&key),
                "{folder} is read"
            );
            assert!(app.worktree_shows_files(&key));
            assert!(matches!(
                app.cards.get(&editor),
                Some(CardRuntime::Repository(runtime)) if runtime.is_directory_only()
            ));
            shown.push((editor, key.worktree_id));
        }
        assert_ne!(shown[0].0, shown[1].0);
        assert_ne!(shown[0].1, shown[1].1, "their rows are told apart");

        // A folder in a listed worktree, or in one that was, isn't outside.
        assert!(!app.lies_outside_projects(Path::new("/repo/main/docs")));
        assert!(app.lies_outside_projects(Path::new("/repo")));
        // While Projects is still loading (or waiting on a device), nothing
        // is said to lie outside it.
        app.sidebar_model.projects.clear();
        app.worktree_paths = Default::default();
        app.sidebar_model.data_state = crate::sidebar::SidebarDataState::Loading;
        assert!(!app.lies_outside_projects(Path::new("/elsewhere/a")));
        app.sidebar_model.data_state = crate::sidebar::SidebarDataState::Ready;
        app.sidebar_model.awaiting_device = true;
        assert!(!app.lies_outside_projects(Path::new("/elsewhere/a")));
        // Once Projects is Ready with zero projects, an unowned folder lies
        // outside Projects and Show files opens, binds and reads it.
        app.sidebar_model.awaiting_device = false;
        assert!(app.lies_outside_projects(Path::new("/elsewhere/c")));
        if let CardKind::Chat(session) = &mut app.card_state_mut(chat).unwrap().kind {
            session.launch.recipe.working_directory = PathBuf::from("/elsewhere/c");
        }
        drop(app.workspace.focus(chat));
        show_files(&mut app, chat);
        let editor = app.workspace.focused().unwrap();
        let scope = app.work_summary(editor).scope;
        let key = app.pane_worktree_key(editor, &scope).unwrap();
        assert_eq!(key.canonical_path, Path::new("/elsewhere/c"));
        assert!(key.is_outside_projects() && app.folder_scope(&key));
        assert!(app.needed_secondary_inspector_keys().contains(&key));
        assert!(matches!(
            app.cards.get(&editor),
            Some(CardRuntime::Repository(runtime)) if runtime.is_directory_only()
        ));
    }

    /// Show files on a subdirectory of a checkout other than the active one
    /// opens its folders and keeps them expanded when the inspector moves to
    /// that checkout.
    #[test]
    fn show_files_keeps_folders_open_when_moving_to_another_checkout() {
        let (mut app, Panes { chat, .. }) =
            panes_in(["/repo/fix-sidebar/crates/app", "/repo/main"]);
        app.sidebar_state = crate::sidebar::test_support::panel_state(&app.sidebar_model);
        assert_eq!(
            app.sidebar_state.active_worktree(),
            Some(&crate::sidebar::test_support::main_key())
        );
        drop(app.workspace.focus(chat));

        show_files(&mut app, chat);
        let editor = app.workspace.focused().unwrap();
        let scope = app.work_summary(editor).scope;
        assert_eq!(
            app.pane_worktree_key(editor, &scope),
            Some(crate::sidebar::test_support::fix_key())
        );
        assert_eq!(
            app.sidebar_state.active_worktree(),
            Some(&crate::sidebar::test_support::fix_key())
        );
        assert_eq!(
            app.sidebar_state.expanded_display_paths(),
            ["crates", "crates/app"]
        );
    }

    /// A link to a folder shows its files as Show files does: beside a chat,
    /// whose inspector lists none, and in a terminal's own, which it opens.
    #[test]
    fn a_link_to_a_folder_shows_its_files() {
        use context_sections::WorkspaceView;
        const LINK: &str = "file:///repo/main/crates/app/";
        for from_chat in [true, false] {
            let (mut app, Panes { chat, terminal, .. }) = panes_in(["/repo/main", "/repo/main"]);
            app.sidebar_state = crate::sidebar::test_support::panel_state(&app.sidebar_model);
            let source = if from_chat { chat } else { terminal };
            drop(app.workspace.focus(source));
            app.sync_pane_inspectors();
            drop(app.set_pane_inspector_open(source, false));
            let before = app.workspace.order().count();

            drop(app.open_document_link(Some(source), LINK));
            let shown = app.workspace.focused().unwrap();
            assert_eq!(shown != source, from_chat);
            assert_eq!(
                app.workspace.order().count(),
                before + usize::from(from_chat)
            );
            assert!(app.pane_inspectors.is_open(shown));
            assert!(app.workspace_open(shown));
            assert_eq!(app.workspace_view_for(shown), WorkspaceView::Files);
            assert_eq!(
                app.sidebar_state.expanded_display_paths(),
                ["crates", "crates/app"]
            );
            assert!(!app.device_ui.open);
        }
    }

    /// A worktree whose changes couldn't be read is read again by the next
    /// press on its row. What that press waits for goes with a press for
    /// another worktree's, and with whatever would have answered it, so no
    /// later read opens an editor nobody asked for.
    #[test]
    fn pressing_a_worktree_that_failed_to_load_reads_it_again() {
        use crate::sidebar::{SourceControlModel, test_support};
        let (mut app, Panes { chat, .. }) = working_app(
            &[],
            vec![
                edited("/repo/main", None),
                edited("/repo/fix-sidebar", None),
            ],
        );
        // A press saves what it unfolds and reads the worktree.
        let home = tempfile::tempdir().unwrap();
        app.settings_path = Some(home.path().join("settings.toml"));
        let runtime = super::super::tests::current_thread_runtime();
        let _entered = runtime.enter();
        let fix = test_support::fix_key();
        let open = || Action::OpenChanges {
            card: chat,
            path: fix.canonical_path.clone(),
        };
        drop(app.handle_pull_request_ui(open()));
        let mut unread = SourceControlModel::loading(fix.clone());
        unread.read_failed("No such device");
        app.sidebar_model.source_control = Some(unread);
        drop(app.review_read_changes(&fix));
        assert_eq!(opened_change(&mut app, chat), None);
        assert_eq!(app.pull_request_inspector.unread_review, None);

        let before = app.refresh_ui.source_generation;
        drop(app.handle_pull_request_ui(open()));
        assert_eq!(opened_change(&mut app, chat), None);
        assert!(app.refresh_ui.source_generation > before, "read again");
        let waiting = asked_in(chat, fix.clone());
        assert_eq!(app.pull_request_inspector.unread_review, waiting);

        drop(app.handle_pull_request_ui(Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/repo/main"),
        }));
        let awaited = |app: &Cagents| {
            app.pull_request_inspector
                .awaited_review()
                .map(|worktree| worktree.canonical_path.clone())
        };
        assert_eq!(
            awaited(&app),
            Some(PathBuf::from("/repo/main")),
            "a press for another worktree waits for that one instead"
        );

        app.pull_request_inspector.unread_review = waiting.clone();
        app.drop_unread_review(&fix);
        assert_eq!(
            app.pull_request_inspector.unread_review, waiting,
            "its changes are still being read here"
        );
        app.sidebar_model.source_control = None;
        app.inspector_sources.entries.clear();
        app.drop_unread_review(&fix);
        assert_eq!(app.pull_request_inspector.unread_review, None);
    }

    /// The changes of a worktree Projects doesn't list can't be shown, so a
    /// press on its row says that rather than showing another's.
    #[test]
    fn pressing_a_worktree_not_in_projects_says_so() {
        use context_sections::Section;
        let (mut app, Panes { chat, .. }) = working_app(
            &[],
            vec![
                edited("/repo/fix-sidebar", None),
                edited("/elsewhere/alone", None),
            ],
        );
        app.context_sections.set_open(Section::Workspace, false);
        let before = app.work_summary(chat).scope;
        drop(app.handle_pull_request_ui(Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/elsewhere/alone"),
        }));
        assert_eq!(opened_change(&mut app, chat), None);
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("alone isn't in Projects, so its changes can't be shown here")
        );
        assert_eq!(app.work_summary(chat).scope, before);
        assert!(!app.workspace_open(chat));
        assert_eq!(app.pull_request_inspector.unread_review, None);
    }

    /// A worktree's row is marked while an editor shows a diff of it, not
    /// while one has a file of it open.
    #[test]
    fn a_worktree_is_marked_while_an_editor_shows_its_changes() {
        let (mut app, Panes { chat, terminal, .. }) =
            working_app(&[], vec![edited("/repo/fix-sidebar", None)]);
        let marked = |app: &Cagents| {
            let conversation = app.pull_request_inspector.conversation(chat).unwrap();
            app.work_in_pane(&conversation.work()[0])
        };
        let mut editor = crate::repository_widget::RepositoryRuntime::shown_diff_fixture(terminal);
        editor.descriptor.worktree = "/repo/main".into();
        app.cards
            .insert(terminal, CardRuntime::Repository(Box::new(editor)));
        assert!(!marked(&app), "another worktree's changes");
        let editor = super::super::tests::repository_runtime_mut(&mut app, terminal);
        editor.descriptor.worktree = "/repo/fix-sidebar".into();
        assert!(marked(&app));
        let editor = super::super::tests::repository_runtime_mut(&mut app, terminal);
        drop(editor.update(RepositoryAction::ApplySourceSurface {
            card: terminal,
            diff: false,
        }));
        assert!(!marked(&app), "a file of it, not its changes");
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
        app.pull_request_inspector.unread_review = asked_in(chat, notes.clone());
        drop(app.review_read_changes(&other));
        assert_eq!(
            app.pull_request_inspector.unread_review,
            asked_in(chat, notes.clone()),
            "another worktree's read leaves it waiting"
        );
        drop(app.review_read_changes(&notes));
        assert_eq!(
            app.pull_request_inspector.unread_review, None,
            "its own read settles it, here with nothing read to open"
        );
    }

    /// The user's last press is what opens: one still waiting for a read is
    /// dropped by the next press on any row, and with its pane. Listing a
    /// pull request's checks opens nothing, so it drops nothing.
    #[test]
    fn a_later_press_takes_the_place_of_one_still_waiting() {
        let (mut app, Panes { chat, .. }) = working_app(
            &[(4, Relation::Created)],
            vec![edited("/elsewhere/alone", None)],
        );
        let waiting = asked_in(
            chat,
            sidebar::ActiveWorktreeKey {
                project_id: ProjectId::new(),
                worktree_id: crate::model::WorktreeId::new(),
                canonical_path: PathBuf::from("/repo/other"),
            },
        );
        let elsewhere = Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/elsewhere/alone"),
        };
        for (action, left) in [
            (
                Action::ToggleChecks {
                    card: chat,
                    key: key(4),
                },
                waiting.clone(),
            ),
            (press(4), None),
            (elsewhere, None),
        ] {
            app.pull_request_inspector.unread_review = waiting.clone();
            let said = format!("{action:?}");
            drop(app.handle_pull_request_ui(action));
            assert_eq!(app.pull_request_inspector.unread_review, left, "{said}");
        }

        app.pull_request_inspector.unread_review = waiting;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.retain(|card| card.id != chat);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.sync_pull_request_inspector();
        assert_eq!(app.pull_request_inspector.unread_review, None);
    }

    /// The worktree chosen in a conversation belongs to the conversation,
    /// not to the pane that chose it: closing the pane and showing the
    /// conversation in another keeps it.
    #[test]
    fn a_worktree_chosen_in_a_pane_outlives_the_pane() {
        let worktrees = || {
            vec![
                edited("/repo/fix-sidebar", None),
                edited("/repo/main", None),
            ]
        };
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = working_app(&[], worktrees());
        let shown = |app: &Cagents, card| match app.work_summary(card).scope {
            WorkScope::Worktree { label, .. } => label,
            scope => panic!("{scope:?} names a worktree"),
        };
        assert_eq!(shown(&app, chat), "fix-sidebar");
        drop(app.handle_pull_request_ui(Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/repo/main"),
        }));
        assert_eq!(shown(&app, chat), "main");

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
        drop(app.handle_pull_request_ui(listed_with(conversation, 2, &[], worktrees(), true)));
        assert_eq!(shown(&app, reopened_id), "main");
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
        assert_eq!(app.context_section_order(chat), [Section::Environment]);
        drop(app.handle_pull_request_ui(listed(conversation, 1, &[], false)));
        assert!(!app.work_shown(chat, &app.work_summary(chat)));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment],
            "a chat that has done no work has no Work section"
        );
        // Collapsed while absent, it comes back collapsed.
        app.context_sections.set_open(Section::Work, false);
        drop(app.handle_pull_request_ui(listed(
            conversation,
            2,
            &[(4, Relation::Created), (5, Relation::Mentioned)],
            true,
        )));
        assert_eq!(
            app.context_section_order(chat),
            [Section::Environment, Section::Work]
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
            [Section::Environment, Section::Work, Section::Mentioned]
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
            [Section::Environment, Section::Mentioned]
        );
        app.settings.show_mentioned_pull_requests = false;
        assert!(!app.tracks_mentions(chat));
        assert_eq!(app.work_summary(chat).mentioned, 0);
        assert_eq!(app.context_section_order(chat), [Section::Environment]);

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
        assert_eq!(app.context_section_order(chat), [Section::Environment]);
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

    /// A chat's inspector lists none of its worktree's changes or files, so
    /// unfolding the window's workspace section shows it none either.
    #[test]
    fn a_chats_inspector_shows_no_workspace_section_once_unfolded() {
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
        assert_eq!(app.workspace_view_shown(), None);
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

    /// Focusing a repository pane on a listed non-Git folder project (with its
    /// inspector closed) must not hijack the primary source-control pin away
    /// from another pane's open Git inspector; opening the folder pane's own
    /// inspector still pins it as usual.
    #[test]
    fn a_closed_folder_repository_pane_keeps_an_open_git_inspectors_pin() {
        let (mut app, Panes { chat, terminal, .. }) = conversation_app();
        app.sidebar_model = crate::sidebar::test_support::panel_model();
        let folder_path = PathBuf::from("/notes");
        let folder_project = crate::model::ProjectId::new();
        app.sidebar_model.projects.push(
            crate::sidebar::SidebarProject::new(
                folder_project,
                crate::repository::RepositoryId::new(),
                "Notes".into(),
                folder_path.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(crate::model::ProjectKind::Folder),
        );
        let folder_key = app.sidebar_model.worktree_at(&folder_path).unwrap();
        assert!(app.folder_scope(&folder_key));
        if let Some(card) = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|card| card.id == chat)
            && let CardKind::Chat(session) = &mut card.kind
        {
            session.launch.recipe.working_directory = PathBuf::from("/repo/main");
        }
        if let Some(card) = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|card| card.id == terminal)
        {
            card.kind = CardKind::Repository(RepositoryView {
                project: folder_project,
                repository: folder_path.clone(),
                worktree: folder_path.clone(),
                selected_file: None,
                reveal: None,
            });
        }
        app.index_cards();
        drop(app.refresh_sidebar_worktree_panes());
        app.sync_pull_request_inspector();
        assert!(app.pane_shows_source_control(chat));

        // Focus moves to the folder repository pane whose inspector is closed:
        // the open Git inspector keeps the pin on `/repo/main`.
        drop(app.workspace.focus(terminal));
        app.sync_pane_inspectors();
        assert!(app.pane_shows_source_control(chat));
        assert!(!app.pane_inspectors.is_open(terminal));
        assert_eq!(app.inspector_panel_pin(), Some(PathBuf::from("/repo/main")));

        // Opening the folder pane's own inspector pins it via `owner == focused`.
        app.open_pane_inspector_now(terminal);
        assert!(app.pane_shows_source_control(terminal));
        assert_eq!(app.inspector_panel_pin(), Some(folder_path));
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

    pub(in crate::app) fn edited(
        path: &str,
        pull_request: Option<u64>,
    ) -> crate::work::ConversationWorktree {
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

    /// Source control shows the first of the conversation's worktrees that
    /// Projects lists, until View changes asks for another, and lets go of
    /// it with the inspector.
    #[test]
    fn source_control_follows_the_work_until_a_worktree_is_chosen() {
        let (mut app, Panes { chat, .. }) = working_app(
            &[(4, Relation::Created), (7, Relation::Pushed)],
            vec![
                edited("/elsewhere/on-four", Some(4)),
                edited("/repo/main", None),
                edited("/repo/fix-sidebar", None),
            ],
        );
        app.context_sections
            .set_open(context_sections::Section::Workspace, false);
        // Two pull requests and the worktrees no pull request heads.
        assert_eq!(app.work_summary(chat).count, 4);
        let worktree = |label: &str| WorkScope::Worktree {
            path: PathBuf::from(format!("/repo/{label}")),
            label: label.into(),
        };
        // Not #4's worktree, which Projects doesn't list.
        assert_eq!(app.work_summary(chat).scope, worktree("main"));
        assert_eq!(app.inspector_panel_pin(), Some(PathBuf::from("/repo/main")));

        drop(app.handle_pull_request_ui(Action::OpenChanges {
            card: chat,
            path: PathBuf::from("/repo/fix-sidebar"),
        }));
        assert_eq!(app.work_summary(chat).scope, worktree("fix-sidebar"));

        // A hidden inspector pins nothing, so the rail follows focus again.
        let pinned = Some(PathBuf::from("/repo/fix-sidebar"));
        assert_eq!(app.inspector_panel_pin(), pinned);
        drop(app.rebind_source_control());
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

    /// The daemon lists a chat's work again whenever a pane comes to show it,
    /// mostly with nothing new to say. That projects the workspace only when
    /// a pull request was read since, or when the inspector follows the work
    /// to another worktree.
    #[test]
    fn a_list_projects_the_workspace_only_when_that_reads_something_new() {
        use super::super::terminal_output_tests::projections;
        use crate::work::{PullRequest, PullRequestState, Read};
        let (
            mut app,
            Panes {
                conversation, chat, ..
            },
        ) = working_app(&[], Vec::new());
        let projected = |app: &mut Cagents, watch| {
            let before = projections();
            drop(app.update(Message::PullRequestUi(Action::Conversation(watch))));
            projections() - before
        };
        let mut revision = 1;
        let mut list = |app: &mut Cagents, read_at, worktree| {
            revision += 1;
            let rows = [(4, Relation::Created)];
            let worktrees = vec![edited(worktree, None)];
            let listed = listed_with(conversation, revision, &rows, worktrees, false);
            let Action::Conversation(mut watch) = listed else {
                unreachable!("listed lists");
            };
            let conversation::Watch::Listed { list, .. } = &mut watch else {
                unreachable!("listed lists");
            };
            let row = &mut Arc::get_mut(list).unwrap().pull_requests[0];
            row.pull_request = Some(PullRequest {
                number: 4,
                title: "Fix the parser".into(),
                url: row.url(),
                state: PullRequestState::Open,
                draft: false,
                head_oid: String::new(),
                contains_local_head: true,
                checks: None,
                review: None,
                updated_at: String::new(),
                read: Some(Read::new("me", read_at)),
                size: None,
                created_at: None,
                mergeable: None,
            });
            projected(app, watch)
        };
        let shown = |app: &Cagents| match app.work_summary(chat).scope {
            WorkScope::Worktree { label, .. } => label,
            scope => panic!("{scope:?} is no worktree of the work"),
        };
        assert_eq!(list(&mut app, 1, "/repo/main"), 1, "the first list");
        assert_eq!(shown(&app), "main");
        assert_eq!(list(&mut app, 1, "/repo/main"), 0, "the same again");
        assert_eq!(list(&mut app, 2, "/repo/main"), 1, "read since");
        assert_eq!(list(&mut app, 2, "/repo/fix-sidebar"), 1, "work elsewhere");
        assert_eq!(shown(&app), "fix-sidebar");
        let lost = conversation::Watch::Lost {
            conversation,
            error: "the daemon is restarting".into(),
        };
        assert_eq!(projected(&mut app, lost), 0, "no list at all");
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
    use crate::work::{
        ConversationWorktree,
        PullRequestState::{Merged, Open},
        Relation,
    };
    use cosmic::iced::{
        advanced::{mouse, renderer::Style},
        runtime::{UserInterface, user_interface::Cache},
    };
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    const WORKTREES: usize = 3000;
    const TEAM: u64 = 250;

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
        let theme = cosmic::Theme::dark();
        let surface = RefCell::new((super::super::tests::headless_renderer(), Cache::new()));
        let frame = |app: &Cagents| {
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
            time("sections frame", &|| {
                let (renderer, cache) = &mut *surface.borrow_mut();
                let mut ui = UserInterface::build(
                    app.context_card_view(chat, app.pane_inspector_toggle(chat, true)),
                    iced::Size::new(app.pane_inspector_width(chat), 1000.0),
                    std::mem::take(cache),
                    renderer,
                );
                ui.draw(
                    renderer,
                    &theme,
                    &Style::default(),
                    mouse::Cursor::Unavailable,
                );
                *cache = ui.into_cache();
            });
        };
        frame(&app);

        // A chat whose agents have opened hundreds, nearly all of them merged.
        let rows = (1..=TEAM)
            .map(|number| super::tests::opened(number, if number > 8 { Merged } else { Open }));
        drop(app.handle_pull_request_ui(super::tests::listed_rows(conversation, rows.collect())));
        assert_eq!(app.work_summary(chat).count, TEAM as usize);
        for shown in [false, true] {
            app.context_sections.merged_shown = shown;
            eprintln!("{TEAM} pull requests, the merged ones shown: {shown}");
            frame(&app);
        }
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
