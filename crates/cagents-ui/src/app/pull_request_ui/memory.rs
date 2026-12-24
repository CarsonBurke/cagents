//! What each conversation's pull requests were last listed as, remembered
//! across restarts so a chat labels the pull requests it names as soon as it
//! shows, rather than after its inspector has asked the daemon again and the
//! daemon has read the transcript and GitHub.
//!
//! A remembered list stands in only while no inspector holds one for the
//! conversation, and labels as any unwatched list does: titles, and only the
//! states that still hold from when each was read. The store is shared by
//! every window; see [`PullRequestMemoryStore`].

use super::*;
use crate::persistence::{PullRequestMemoryStore, RememberedList, StoreError};
use crate::work::{
    ConversationIssue, ConversationPullRequest, ConversationPullRequests, Read, TranscriptCoverage,
};
use cagents_ui_transcript::chat_ui::pull_request_links::{
    conversation_read_at, named_failing_check, same_conversation_link,
};
use std::{
    cell::RefCell,
    sync::{Mutex, Weak},
};

/// How long after a list changes it is saved: the daemon lists a
/// conversation again as each of its pull requests is read, and those are
/// saved together.
const SAVE_DELAY: Duration = Duration::from_secs(5);
/// The longest a store that failed waits before it is asked again; it
/// waits twice as long after each failure in a row, from [`SAVE_DELAY`].
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
/// Lists not taken again for this long are not used.
const KEPT_FOR_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Rows kept of one conversation's list, in its order: worked-on first.
const KEPT_ROWS: usize = 500;

/// The remembered lists the store held, decoded.
pub type Loaded = Vec<(TerminalId, Arc<ConversationPullRequests>)>;

pub(in crate::app) struct Remembered {
    pub(super) listed_at: u64,
    pub(super) list: Arc<ConversationPullRequests>,
    revision: u64,
    /// The inspector list with unread rows filled from each chat's prior list.
    with_unread: RefCell<Vec<FilledList>>,
}

struct FilledList {
    listed: Weak<ConversationPullRequests>,
    taken: Option<Weak<ConversationPullRequests>>,
    list: Arc<ConversationPullRequests>,
}

impl Remembered {
    pub(super) fn with_unread(
        &self,
        listed: &Arc<ConversationPullRequests>,
        taken: Option<&Arc<ConversationPullRequests>>,
    ) -> Arc<ConversationPullRequests> {
        let taken = taken.filter(|taken| {
            taken.generated_at_unix_ms <= listed.generated_at_unix_ms && !Arc::ptr_eq(taken, listed)
        });
        if taken.is_none() && self.list.generated_at_unix_ms == listed.generated_at_unix_ms {
            return self.list.clone();
        }
        let source = Arc::downgrade(listed);
        let prior = taken.map(Arc::downgrade);
        let mut cache = self.with_unread.borrow_mut();
        cache.retain(|filled| {
            filled.listed.ptr_eq(&source)
                && (filled
                    .taken
                    .as_ref()
                    .is_none_or(|taken| taken.strong_count() > 0)
                    || Arc::strong_count(&filled.list) > 1)
        });
        if let Some(filled) = cache.iter().find(|filled| {
            (filled.taken.as_ref().map(Weak::as_ptr) == taken.map(Arc::as_ptr))
                || taken.is_some_and(|taken| Arc::ptr_eq(taken, &filled.list))
        }) {
            return filled.list.clone();
        }
        let mut list = kept(listed);
        fill_unread(&mut list, &[taken.map(AsRef::as_ref), Some(&self.list)]);
        let list = Arc::new(list);
        cache.push(FilledList {
            listed: source,
            taken: prior,
            list: list.clone(),
        });
        list
    }
}

/// Why the store couldn't be read or written.
#[derive(Debug, Clone)]
pub struct StoreFailure {
    error: String,
    /// The store can't serve this run, rather than this request.
    unusable: bool,
}

impl StoreFailure {
    fn of(error: &StoreError) -> Self {
        Self {
            error: error.to_string(),
            unusable: PullRequestMemoryStore::unusable_after(error),
        }
    }

    fn interrupted(error: impl std::fmt::Display) -> Self {
        Self {
            error: error.to_string(),
            unusable: false,
        }
    }
}

/// The end of a save: the conversations it wrote, and what failed if it did.
#[derive(Debug, Clone)]
pub struct Saved {
    conversations: Vec<TerminalId>,
    failure: Option<StoreFailure>,
}

/// Shared by the background task and shutdown, which may have to finish
/// a save before the task runs or its acknowledgment reaches the window.
struct Save {
    store: Arc<PullRequestMemoryStore>,
    lists: Vec<PendingList>,
    state: Mutex<SaveState>,
}

enum SaveState {
    Pending,
    Finished(Option<StoreFailure>),
    TakenForFlush,
}

struct PendingList {
    conversation: TerminalId,
    listed_at: u64,
    list: Arc<ConversationPullRequests>,
}

impl Save {
    fn run(&self) -> Option<StoreFailure> {
        let mut state = self.state.lock().unwrap();
        match &*state {
            SaveState::Pending => {}
            SaveState::Finished(failure) => return failure.clone(),
            SaveState::TakenForFlush => return None,
        }
        let failure = self
            .store
            .save(&encoded(&self.lists))
            .err()
            .as_ref()
            .map(StoreFailure::of);
        *state = SaveState::Finished(failure.clone());
        failure
    }
}

#[derive(Default)]
pub(in crate::app) struct Memory {
    store: Option<Arc<PullRequestMemoryStore>>,
    /// Each conversation's list, with the revision it took when it came
    /// here, which its chats compare to know to label again.
    lists: HashMap<TerminalId, Remembered>,
    revision: u64,
    /// Conversations whose list changed since the last save.
    unsaved: HashSet<TerminalId>,
    /// The listing time each deferred refresh began from.
    unflushed: HashMap<TerminalId, u64>,
    save_scheduled: bool,
    saving: Option<Arc<Save>>,
    /// Requests the store failed in a row, each waiting longer to ask again.
    failures: u32,
}

impl std::fmt::Debug for Memory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Memory")
            .field("lists", &self.lists.len())
            .field("unsaved", &self.unsaved.len())
            .finish()
    }
}

/// Whether the daemon has read enough to replace the chat's previous list.
/// An empty list needs explicit confirmation from the daemon.
pub(super) fn can_label_links(list: &ConversationPullRequests) -> bool {
    match list.transcript {
        TranscriptCoverage::Empty { .. } => true,
        TranscriptCoverage::Complete | TranscriptCoverage::Partial => {
            !list.pull_requests.is_empty() || !list.issues.is_empty()
        }
        _ => false,
    }
}

impl Memory {
    /// Coarse global revision and entry count so update postludes can detect
    /// any remembered-list change in O(1) without querying per chat.
    pub(in crate::app) fn global_revision(&self) -> (u64, usize) {
        (self.revision, self.lists.len())
    }

    /// The shared store in the data directory, read later by [`Self::load`].
    pub(in crate::app) fn opening() -> Self {
        let Some(dirs) = instance::project_dirs() else {
            return Self::default();
        };
        Self {
            store: Some(Arc::new(PullRequestMemoryStore::at(
                dirs.data_dir().join("pull-request-memory.sqlite3"),
            ))),
            ..Self::default()
        }
    }

    /// Reads and decodes what the store holds off the event loop; chats
    /// already labelled label again from it when it comes.
    pub(in crate::app) fn load(&self) -> Task<Message> {
        self.load_after(Duration::ZERO)
    }

    fn load_after(&self, delay: Duration) -> Task<Message> {
        let Some(store) = self.store.clone() else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            let loaded = tokio::task::spawn_blocking(move || {
                store
                    .load()
                    .map(|lists| decoded(&lists))
                    .map_err(|error| StoreFailure::of(&error))
            })
            .await
            .map_err(StoreFailure::interrupted)
            .and_then(|loaded| loaded);
            Message::PullRequestUi(Action::MemoryLoaded(loaded))
        })
    }

    /// Takes what the store held, unless this window has since taken a
    /// newer list for the conversation; a newer list's rows GitHub couldn't
    /// be read for keep what the store held of them.
    pub(in crate::app) fn loaded(&mut self, loaded: Loaded) -> Task<Message> {
        self.failures = 0;
        for (conversation, stored) in loaded {
            match self.lists.get(&conversation) {
                Some(held) if held.listed_at >= stored.generated_at_unix_ms => {
                    let mut list = (*held.list).clone();
                    if fill_unread(&mut list, &[Some(&stored)]) {
                        list.generated_at_unix_ms = held.listed_at;
                        self.hold(conversation, Arc::new(list));
                        self.unsaved.insert(conversation);
                    }
                }
                _ => {
                    self.hold(conversation, stored);
                    self.unflushed.remove(&conversation);
                }
            }
        }
        self.save_soon()
    }

    /// Asks a store that couldn't be read again later, unless it can't serve
    /// this run at all.
    pub(in crate::app) fn load_failed(&mut self, failure: StoreFailure) -> Task<Message> {
        if self.give_up_on(&failure) {
            return Task::none();
        }
        self.load_after(self.retry_delay())
    }

    fn hold(&mut self, conversation: TerminalId, list: Arc<ConversationPullRequests>) {
        self.revision += 1;
        self.lists.insert(
            conversation,
            Remembered {
                listed_at: list.generated_at_unix_ms,
                list,
                revision: self.revision,
                with_unread: Default::default(),
            },
        );
    }

    /// Changes whenever what is remembered of `conversation` changes, however
    /// late that is, so its chats label again from it: 0 while nothing is.
    pub(in crate::app) fn revision(&self, conversation: TerminalId) -> u64 {
        if self.lists.is_empty() {
            return 0;
        }
        self.lists
            .get(&conversation)
            .map_or(0, |held| held.revision)
    }

    /// What `conversation`'s pull requests were last listed as, unless that
    /// was too long ago to be worth showing.
    pub(in crate::app) fn list(&self, conversation: TerminalId, now: u64) -> Option<&Remembered> {
        self.lists
            .get(&conversation)
            .filter(|held| now.saturating_sub(held.listed_at) < KEPT_FOR_MS)
    }

    /// The pull request `conversation` last worked on most, when it opened,
    /// pushed or edited one. Only a finished one's state still holds without
    /// a later read.
    pub(in crate::app) fn worked_on(
        &self,
        conversation: TerminalId,
        now: u64,
    ) -> Option<crate::agents_ui::PullRequest> {
        use crate::{ui_controls::WorktreePullRequestState as State, work::Relation};
        let row = self
            .list(conversation, now)?
            .list
            .pull_requests
            .iter()
            .find(|row| {
                matches!(
                    row.relation,
                    Relation::Created | Relation::Pushed | Relation::Edited
                )
            })?;
        Some(crate::agents_ui::PullRequest {
            number: row.number,
            state: row
                .pull_request
                .as_ref()
                .map(State::from_work)
                .filter(|state| matches!(state, State::Merged | State::Closed)),
        })
    }

    /// How `conversation` works on the pull request, when it wrote its changes
    /// or has its branch checked out.
    pub(in crate::app) fn works_on(
        &self,
        conversation: TerminalId,
        repository: &GitHubRepoKey,
        number: u64,
        now: u64,
    ) -> Option<crate::work::Relation> {
        use crate::work::Relation;
        let list = &self.list(conversation, now)?.list;
        let row = list
            .pull_requests
            .iter()
            .find(|row| row.number == number && row.repository == *repository)?;
        if row.relation.holds() {
            Some(row.relation)
        } else {
            row.current_branch.then_some(Relation::CheckedOut)
        }
    }

    /// Remembers what an inspector just listed for `conversation`, and says
    /// whether that changed anything worth saving. A row GitHub couldn't be
    /// read for this time keeps what was remembered of it.
    pub(in crate::app) fn remember(
        &mut self,
        conversation: TerminalId,
        list: &ConversationPullRequests,
    ) -> bool {
        if !can_label_links(list) {
            return false;
        }
        let held = self.lists.get_mut(&conversation);
        if let Some(held) = held {
            if held.listed_at > list.generated_at_unix_ms {
                return false;
            }
            let mut issues = kept_issues(list);
            if !matches!(list.transcript, TranscriptCoverage::Empty { .. }) {
                carry_issues(&mut issues, &list.pull_requests, &[Some(&held.list)]);
            }
            if held.list.repository == list.repository
                && issues_alike(&held.list.issues, &issues)
                && let Some(refreshes) =
                    unchanged_rows(&held.list.pull_requests, &list.pull_requests)
            {
                let reread =
                    held.list.issues.iter().zip(&issues).any(|(held, listed)| {
                        listed.observed_at_unix_ms > held.observed_at_unix_ms
                    });
                let refreshed = !refreshes.is_empty() || reread;
                if refreshed {
                    let remembered = Arc::make_mut(&mut held.list);
                    remembered.generated_at_unix_ms = list.generated_at_unix_ms;
                    for refresh in refreshes {
                        refresh.apply(&mut remembered.pull_requests);
                    }
                    for (held, listed) in remembered.issues.iter_mut().zip(&issues) {
                        held.observed_at_unix_ms =
                            held.observed_at_unix_ms.max(listed.observed_at_unix_ms);
                    }
                    self.revision += 1;
                    held.revision = self.revision;
                }
                if refreshed || held.listed_at < list.generated_at_unix_ms {
                    held.with_unread.get_mut().clear();
                    self.unflushed.entry(conversation).or_insert(held.listed_at);
                }
                held.listed_at = list.generated_at_unix_ms;
                return false;
            }
        }
        let mut list = kept(list);
        if !can_label_links(&list) {
            return false;
        }
        if let Some(held) = self.lists.get(&conversation) {
            fill_unread(&mut list, &[Some(&held.list)]);
        }
        self.hold(conversation, Arc::new(list));
        self.unsaved.insert(conversation);
        true
    }

    /// Asks for the remembered lists to be saved in a little while.
    pub(in crate::app) fn save_soon(&mut self) -> Task<Message> {
        if self.store.is_none() || self.unsaved.is_empty() || self.saving.is_some() {
            return Task::none();
        }
        if std::mem::replace(&mut self.save_scheduled, true) {
            return Task::none();
        }
        let delay = self.retry_delay();
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            Message::PullRequestUi(Action::SaveMemory)
        })
    }

    /// Saves the lists that changed, encoding and writing them off the
    /// event loop.
    pub(in crate::app) fn save(&mut self) -> Task<Message> {
        self.save_scheduled = false;
        if self.saving.is_some() {
            return Task::none();
        }
        let Some(store) = self.store.clone() else {
            return Task::none();
        };
        let lists = self.take_unsaved();
        if lists.is_empty() {
            return Task::none();
        }
        let conversations = lists.iter().map(|pending| pending.conversation).collect();
        let save = Arc::new(Save {
            store,
            lists,
            state: Mutex::new(SaveState::Pending),
        });
        self.saving = Some(save.clone());
        cosmic::task::future(async move {
            let failure = tokio::task::spawn_blocking(move || save.run())
                .await
                .unwrap_or_else(|error| Some(StoreFailure::interrupted(error)));
            Message::PullRequestUi(Action::MemorySaved(Saved {
                conversations,
                failure,
            }))
        })
    }

    /// A save that failed is tried again later, with whatever changed
    /// since, unless the store can't serve this run at all.
    pub(in crate::app) fn saved(&mut self, saved: Saved) -> Task<Message> {
        self.saving = None;
        self.finish_save(saved.failure, saved.conversations);
        self.save_soon()
    }

    fn finish_save(
        &mut self,
        failure: Option<StoreFailure>,
        conversations: impl IntoIterator<Item = TerminalId>,
    ) {
        let Some(failure) = failure else {
            self.failures = 0;
            return;
        };
        if self.give_up_on(&failure) {
            return;
        }
        self.unsaved.extend(
            conversations
                .into_iter()
                .filter(|conversation| self.lists.contains_key(conversation)),
        );
    }

    /// Final best-effort save, part of the app's last-chance persistence.
    pub(in crate::app) fn flush(&mut self) {
        let mut lists = Vec::new();
        if let Some(save) = self.saving.take() {
            // Treat a running local save as contention, even if it is still
            // encoding. Its older snapshot could otherwise write after ours.
            let Ok(mut state) = save.state.try_lock() else {
                return;
            };
            let conversations = save.lists.iter().map(|pending| pending.conversation);
            match std::mem::replace(&mut *state, SaveState::TakenForFlush) {
                SaveState::Pending => lists = encoded(&save.lists),
                SaveState::Finished(failure) => self.finish_save(failure, conversations),
                SaveState::TakenForFlush => {}
            }
        }
        if let Some(store) = self.store.clone() {
            lists.extend(self.take_unsaved().iter().filter_map(encode));
            let refreshes = std::mem::take(&mut self.unflushed)
                .into_iter()
                .filter_map(|(conversation, previous)| {
                    let pending = self.pending(conversation)?;
                    Some((encode(&pending)?, previous))
                })
                .collect::<Vec<_>>();
            if (!lists.is_empty() || !refreshes.is_empty())
                && let Err(error) = store.flush(&lists, &refreshes)
            {
                self.give_up_on(&StoreFailure::of(&error));
            }
        }
    }
}

impl Memory {
    /// Notes a failed request, and gives the store up when it can't serve
    /// this run, as one another build made: what is remembered still labels
    /// chats.
    fn give_up_on(&mut self, failure: &StoreFailure) -> bool {
        tracing::warn!(
            error = %failure.error,
            unusable = failure.unusable,
            "Remembered pull request lists couldn't be read or saved"
        );
        if failure.unusable {
            self.store = None;
            self.unsaved.clear();
            self.unflushed.clear();
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        failure.unusable
    }

    /// How long until the store is asked next: a little while, and longer
    /// after each failure in a row.
    fn retry_delay(&self) -> Duration {
        SAVE_DELAY
            .saturating_mul(1 << self.failures.min(8))
            .min(MAX_RETRY_DELAY)
    }

    /// The lists that changed since the last save, which are then saved.
    fn take_unsaved(&mut self) -> Vec<PendingList> {
        std::mem::take(&mut self.unsaved)
            .into_iter()
            .filter_map(|conversation| {
                self.unflushed.remove(&conversation);
                self.pending(conversation)
            })
            .collect()
    }

    fn pending(&self, conversation: TerminalId) -> Option<PendingList> {
        self.lists.get(&conversation).map(|held| PendingList {
            conversation,
            listed_at: held.listed_at,
            list: held.list.clone(),
        })
    }
}

/// Compares the retained rows and collects any newer confirmations of their facts.
/// A row with the exact identity of a kept row has already been validated.
fn unchanged_rows(
    held: &[ConversationPullRequest],
    incoming: &[ConversationPullRequest],
) -> Option<Vec<RowRefresh>> {
    let mut refreshes = Vec::new();
    let mut incoming = incoming.iter();
    for (index, held) in held.iter().enumerate() {
        let same_identity = |row: &ConversationPullRequest| {
            row.repository == held.repository
                && row.number == held.number
                && row.pull_request.as_ref().is_none_or(|pr| {
                    held.pull_request
                        .as_ref()
                        .is_some_and(|known| pr.number == known.number && pr.url == known.url)
                })
        };
        let row = incoming.find(|row| same_identity(row) || consistent(row))?;
        if !same_identity(row)
            || !same_conversation_link(held, row)
            || held.current_branch != row.current_branch
        {
            return None;
        }
        if let (Some(incoming), Some(known)) = (&row.pull_request, &held.pull_request) {
            let read = incoming
                .read
                .filter(|read| Some(read.at_unix_ms) > known.read.map(|known| known.at_unix_ms));
            let observed_at = row
                .observed_at_unix_ms
                .filter(|at| Some(*at) > held.observed_at_unix_ms);
            if read.is_some() || observed_at.is_some() {
                refreshes.push(RowRefresh {
                    index,
                    read,
                    observed_at,
                });
            }
        }
    }
    (held.len() == KEPT_ROWS || !incoming.any(consistent)).then_some(refreshes)
}

struct RowRefresh {
    index: usize,
    read: Option<Read>,
    observed_at: Option<u64>,
}

impl RowRefresh {
    fn apply(self, rows: &mut [ConversationPullRequest]) {
        let row = &mut rows[self.index];
        if let Some(read) = self.read {
            row.pull_request.as_mut().expect("confirmed row").read = Some(read);
        }
        if let Some(at) = self.observed_at {
            row.observed_at_unix_ms = Some(at);
        }
    }
}

/// The stored lists this build can read, as they are kept.
fn decoded(lists: &[RememberedList]) -> Loaded {
    lists
        .iter()
        .filter_map(|remembered| {
            let list = serde_json::from_str::<ConversationPullRequests>(&remembered.list).ok()?;
            let mut list = kept(&list);
            list.generated_at_unix_ms = remembered.listed_at_unix_ms;
            can_label_links(&list).then(|| (remembered.conversation, Arc::new(list)))
        })
        .collect()
}

fn encoded(lists: &[PendingList]) -> Vec<RememberedList> {
    lists.iter().filter_map(encode).collect()
}

fn encode(pending: &PendingList) -> Option<RememberedList> {
    let list = serde_json::to_string(pending.list.as_ref())
        .inspect_err(|error| {
            tracing::warn!(%error, "A pull request list couldn't be remembered");
        })
        .ok()?;
    Some(RememberedList {
        conversation: pending.conversation,
        listed_at_unix_ms: pending.listed_at,
        list,
    })
}

/// Fills unread rows from the newest earlier read of each pull request, and
/// carries the issues earlier lists read.
fn fill_unread(
    list: &mut ConversationPullRequests,
    earlier: &[Option<&ConversationPullRequests>],
) -> bool {
    if matches!(list.transcript, TranscriptCoverage::Empty { .. }) {
        return false;
    }
    let mut filled = false;
    for row in list
        .pull_requests
        .iter_mut()
        .filter(|row| row.pull_request.is_none())
    {
        if let Some(earlier) = earlier
            .iter()
            .flatten()
            .filter_map(|list| {
                list.pull_requests.iter().find(|earlier| {
                    earlier.pull_request.is_some()
                        && earlier.number == row.number
                        && earlier.repository.same_repository(&row.repository)
                        && consistent(earlier)
                })
            })
            .max_by_key(|row| conversation_read_at(row))
        {
            row.pull_request = earlier.pull_request.clone();
            row.observed_at_unix_ms = earlier.observed_at_unix_ms;
            row.checks = earlier.checks.clone();
            row.diff = row.diff.or(earlier.diff);
            row.changed_files = row.changed_files.or(earlier.changed_files);
            filled = true;
        }
    }
    carry_issues(&mut list.issues, &list.pull_requests, earlier) || filled
}

/// Carries into `issues` each issue an earlier list read that `issues` lacks,
/// as the first of `earlier` to read it said, unless a row now names its number as a
/// pull request. The daemon lists an issue only once it has read it, so a
/// list from a daemon that has just started would otherwise forget them.
fn carry_issues(
    issues: &mut Vec<ConversationIssue>,
    rows: &[ConversationPullRequest],
    earlier: &[Option<&ConversationPullRequests>],
) -> bool {
    let named = |issue: &ConversationIssue, other: &ConversationIssue| {
        issue.number == other.number && issue.repository.same_repository(&other.repository)
    };
    let mut carried = false;
    for list in earlier.iter().flatten() {
        for earlier in list.issues.iter().filter(|issue| consistent_issue(issue)) {
            if issues.len() >= KEPT_ROWS
                || rows.iter().any(|row| {
                    row.number == earlier.number
                        && row.repository.same_repository(&earlier.repository)
                })
            {
                continue;
            }
            if !issues.iter().any(|issue| named(issue, earlier)) {
                issues.push(earlier.clone());
                carried = true;
            }
        }
    }
    carried
}

/// What of `list` is kept: the rows chats label from, each checked against
/// its own address, without the worktrees or every check, which only the
/// inspector shows and reads afresh.
fn kept(list: &ConversationPullRequests) -> ConversationPullRequests {
    ConversationPullRequests {
        issues: kept_issues(list),
        generated_at_unix_ms: list.generated_at_unix_ms,
        repository: list.repository.clone(),
        pull_requests: list
            .pull_requests
            .iter()
            .filter(|row| consistent(row))
            .take(KEPT_ROWS)
            .map(|row| {
                // A link's card names the failing check when it is the only
                // one.
                ConversationPullRequest {
                    repository: row.repository.clone(),
                    pull_request: row.pull_request.clone(),
                    checks: named_failing_check(row).cloned().into_iter().collect(),
                    ..*row
                }
            })
            .collect(),
        transcript: list.transcript.clone(),
        forge_error: None,
        worktrees: Vec::new(),
    }
}

/// Whether what a row says of its pull request is of the pull request it
/// names, so a link never leads somewhere its label does not.
fn consistent(row: &ConversationPullRequest) -> bool {
    row.repository.validate().is_ok()
        && row.number > 0
        && row.pull_request.as_ref().is_none_or(|pull_request| {
            pull_request.number == row.number
                && crate::github::PullRequestKey::from_url(&pull_request.url).is_ok_and(|key| {
                    key.number == row.number && key.repository.same_repository(&row.repository)
                })
        })
}

/// The issues of `list` kept, as [`kept`] keeps its rows.
fn kept_issues(list: &ConversationPullRequests) -> Vec<ConversationIssue> {
    list.issues
        .iter()
        .filter(|issue| consistent_issue(issue))
        .take(KEPT_ROWS)
        .cloned()
        .collect()
}

/// Whether `held` and `listed` say the same of the same issues, apart from
/// when each was read, which saves nothing new.
fn issues_alike(held: &[ConversationIssue], listed: &[ConversationIssue]) -> bool {
    held.len() == listed.len()
        && held.iter().zip(listed).all(|(held, listed)| {
            ConversationIssue {
                observed_at_unix_ms: listed.observed_at_unix_ms,
                ..held.clone()
            } == *listed
        })
}

/// As [`consistent`], for an issue and its address.
fn consistent_issue(issue: &ConversationIssue) -> bool {
    issue.repository.validate().is_ok()
        && crate::github::PullRequestKey::from_issue_url(&issue.url).is_ok_and(|key| {
            key.number == issue.number && key.repository.same_repository(&issue.repository)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::{ReferenceState, WorktreePullRequestState};
    use crate::work::{
        Check, CheckOutcome, CheckState, DiffStat, PullRequest, PullRequestState, Relation, Review,
    };
    use cagents_ui_transcript::chat_ui::pull_request_links::{Board, Inspected, Tooled};

    fn repository() -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap()
    }

    fn row(number: u64, url: &str) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: repository(),
            number,
            relation: Relation::Mentioned,
            by_subagent: false,
            current_branch: false,
            pull_request: Some(PullRequest {
                number,
                title: format!("Change {number}"),
                url: url.into(),
                state: PullRequestState::Merged,
                draft: false,
                head_oid: String::new(),
                contains_local_head: false,
                checks: Some(crate::work::Checks {
                    passed: 1,
                    failed: 1,
                    ..Default::default()
                }),
                review: None,
                updated_at: "2026-12-01T00:00:00Z".into(),
                read: None,
                size: None,
                created_at: None,
                mergeable: None,
            }),
            observed_at_unix_ms: Some(1),
            diff: None,
            checks: vec![
                Check {
                    name: "lint".into(),
                    workflow: String::new(),
                    state: CheckState::Passed,
                    url: String::new(),
                },
                Check {
                    name: "test".into(),
                    workflow: String::new(),
                    state: CheckState::Failed,
                    url: String::new(),
                },
            ],
            changed_files: None,
        }
    }

    fn list(at: u64, rows: Vec<ConversationPullRequest>) -> ConversationPullRequests {
        ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: at,
            repository: Some(repository()),
            pull_requests: rows,
            transcript: TranscriptCoverage::Complete,
            forge_error: Some("rate limited".into()),
            worktrees: Vec::new(),
        }
    }

    #[test]
    fn a_list_survives_a_restart_without_what_only_the_inspector_shows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        let listed = list(
            1_000,
            vec![
                row(7, "https://github.com/owner/repo/pull/7"),
                // A row whose address is another pull request's is not
                // kept.
                row(8, "https://github.com/owner/other/pull/8"),
            ],
        );
        assert!(memory.remember(conversation, &listed));
        // Listed again with nothing new, as each pass relists it: still
        // remembered, as of then.
        assert!(!memory.remember(conversation, &list(2_000, listed.pull_requests.clone())));
        let store = PullRequestMemoryStore::at(&path);
        store.save(&encoded(&memory.take_unsaved())).unwrap();
        assert!(memory.take_unsaved().is_empty());

        let mut restarted = Memory::default();
        drop(restarted.loaded(decoded(&store.load().unwrap())));
        let restored = &restarted.list(conversation, 5_000).unwrap().list;
        assert_eq!(restored.pull_requests.len(), 1);
        assert_eq!(restored.pull_requests[0].number, 7);
        assert_eq!(restored.pull_requests[0].checks.len(), 1);
        assert_eq!(restored.pull_requests[0].checks[0].name, "test");
        assert_eq!(restored.forge_error, None);
        // Too old to show, and never another conversation's.
        assert!(restarted.list(conversation, 1_000 + KEPT_FOR_MS).is_some());
        assert!(restarted.list(conversation, 2_000 + KEPT_FOR_MS).is_none());
        assert!(restarted.list(TerminalId::new(), 5_000).is_none());
    }

    #[test]
    fn a_reread_refreshes_glyphs_without_a_background_save() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut memory = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let conversation = TerminalId::new();
        let address = "https://github.com/owner/repo/pull/7";
        let key = crate::github::PullRequestKey::from_url(address).unwrap();
        let mut listed = list(1, vec![row(7, address)]);
        let pr = listed.pull_requests[0].pull_request.as_mut().unwrap();
        pr.state = PullRequestState::Open;
        pr.draft = true;
        pr.read = Some(Read {
            at_unix_ms: 1,
            reader: 2,
            checks_at_unix_ms: 1,
        });
        assert!(memory.remember(conversation, &listed));
        memory.flush();
        let written = store.load().unwrap();
        let snapshot = memory.list(conversation, 1).unwrap().list.clone();
        let revision = memory.revision(conversation);

        let refreshed_at = 15 * 60 * 1000;
        listed.generated_at_unix_ms = refreshed_at;
        let reread = &mut listed.pull_requests[0];
        reread.observed_at_unix_ms = Some(refreshed_at);
        reread
            .pull_request
            .as_mut()
            .unwrap()
            .read
            .as_mut()
            .unwrap()
            .at_unix_ms = refreshed_at - 1;
        reread.checks[0].state = CheckState::Pending;
        assert!(!memory.remember(conversation, &listed));
        let now = 1 + 20 * 60 * 1000;
        let held = memory.list(conversation, now).unwrap();
        assert_eq!(held.listed_at, refreshed_at);
        assert_eq!(
            held.list.pull_requests[0]
                .pull_request
                .as_ref()
                .unwrap()
                .read
                .unwrap()
                .at_unix_ms,
            refreshed_at - 1
        );
        assert!(memory.revision(conversation) > revision);
        let mut inspected = Inspected::default();
        let glyph = |inspected: &Inspected| {
            Board::default()
                .labels(None, inspected, &Tooled::default(), true)
                .label(&key, crate::ui_controls::ReferenceKind::PullRequest)
                .glyph
        };
        inspected.accept(conversation, &snapshot, now);
        assert_eq!(glyph(&inspected), None);
        inspected.accept(conversation, &held.list, now);
        assert_eq!(
            glyph(&inspected),
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Draft))
        );
        assert_eq!(inspected.lapses_at(), Some(refreshed_at + 20 * 60 * 1000));
        assert!(memory.unsaved.is_empty());
        drop(memory.save());
        assert_eq!(store.load().unwrap(), written);
        memory.flush();
        let saved = decoded(&store.load().unwrap());
        assert_eq!(
            conversation_read_at(&saved[0].1.pull_requests[0]),
            Some(refreshed_at)
        );
    }

    #[test]
    fn quitting_saves_a_new_listing_time_even_when_the_payload_is_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut memory = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let conversation = TerminalId::new();
        let mut listed = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        assert!(memory.remember(conversation, &listed));
        memory.flush();
        let written = store.load().unwrap();
        let snapshot = memory.list(conversation, 1).unwrap().list.clone();
        let revision = memory.revision(conversation);

        listed.generated_at_unix_ms = 2;
        assert!(!memory.remember(conversation, &listed));
        let held = memory.list(conversation, 1 + KEPT_FOR_MS).unwrap();
        assert!(Arc::ptr_eq(&held.list, &snapshot));
        assert_eq!(memory.revision(conversation), revision);
        drop(memory.save());
        assert_eq!(store.load().unwrap(), written);

        memory.flush();
        let saved = store.load().unwrap();
        assert_eq!(saved[0].list, written[0].list);
        let mut restarted = Memory::default();
        drop(restarted.loaded(decoded(&saved)));
        assert!(restarted.list(conversation, 1 + KEPT_FOR_MS).is_some());
        assert!(restarted.list(conversation, 2 + KEPT_FOR_MS).is_none());
    }

    #[test]
    fn quitting_with_a_timestamp_only_refresh_keeps_another_windows_newer_facts() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut first = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let mut second = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let conversation = TerminalId::new();
        let mut listed = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        assert!(first.remember(conversation, &listed));
        first.flush();
        drop(second.loaded(decoded(&store.load().unwrap())));

        listed.generated_at_unix_ms = 2;
        listed.pull_requests[0]
            .pull_request
            .as_mut()
            .unwrap()
            .review = Some(Review::Approved);
        assert!(second.remember(conversation, &listed));
        second.flush();

        assert!(!first.remember(conversation, &list(3, vec![unread(7)])));
        assert_eq!(first.list(conversation, 3).unwrap().listed_at, 3);
        first.flush();

        let kept = decoded(&store.load().unwrap());
        assert_eq!(kept[0].1.generated_at_unix_ms, 2);
        assert_eq!(
            kept[0].1.pull_requests[0]
                .pull_request
                .as_ref()
                .unwrap()
                .review,
            Some(Review::Approved)
        );
    }

    #[test]
    fn quitting_with_a_queued_save_keeps_its_original_listing_time() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut memory = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let (conversation, new_conversation) = (TerminalId::new(), TerminalId::new());
        let mut listed = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        assert!(memory.remember(conversation, &listed));
        assert!(memory.remember(new_conversation, &listed));
        drop(memory.save());
        let queued = memory.saving.clone().unwrap();

        listed.generated_at_unix_ms = 2;
        listed.pull_requests[0]
            .pull_request
            .as_mut()
            .unwrap()
            .review = Some(Review::Approved);
        let newer = encode(&PendingList {
            conversation,
            listed_at: 2,
            list: Arc::new(listed),
        })
        .unwrap();
        store.save(std::slice::from_ref(&newer)).unwrap();
        assert!(!memory.remember(conversation, &list(3, vec![unread(7)])));

        memory.flush();
        let written = store.load().unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(written[0], newer);
        assert_eq!(written[1].conversation, new_conversation);
        assert_eq!(written[1].listed_at_unix_ms, 1);
        assert!(matches!(
            *queued.state.lock().unwrap(),
            SaveState::TakenForFlush
        ));
    }

    #[test]
    fn each_hover_card_change_is_saved_and_shown_after_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut memory = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let conversation = TerminalId::new();
        let address = "https://github.com/owner/repo/pull/7";
        let key = crate::github::PullRequestKey::from_url(address).unwrap();
        let mut listed = list(1, vec![row(7, address)]);
        let initial = &mut listed.pull_requests[0];
        initial.pull_request.as_mut().unwrap().state = PullRequestState::Open;
        initial.relation = Relation::Created;
        assert!(memory.remember(conversation, &listed));
        memory.flush();

        let check_link = "https://github.com/owner/repo/actions/runs/1";
        let changes: [fn(&mut ConversationPullRequest); 8] = [
            |row| row.checks[1].url = "https://github.com/owner/repo/actions/runs/1".into(),
            |row| {
                row.pull_request
                    .as_mut()
                    .unwrap()
                    .checks
                    .as_mut()
                    .unwrap()
                    .passed = 2
            },
            |row| {
                row.pull_request.as_mut().unwrap().checks = Some(crate::work::Checks {
                    pending: 1,
                    ..Default::default()
                })
            },
            |row| {
                row.pull_request.as_mut().unwrap().checks = Some(crate::work::Checks {
                    passed: 1,
                    ..Default::default()
                })
            },
            |row| row.pull_request.as_mut().unwrap().review = Some(Review::Approved),
            |row| row.pull_request.as_mut().unwrap().updated_at = "2026-12-02T00:00:00Z".into(),
            |row| {
                row.diff = Some(DiffStat {
                    additions: 6,
                    deletions: 2,
                })
            },
            |row| row.relation = Relation::Updated,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            listed.generated_at_unix_ms += 1;
            change(&mut listed.pull_requests[0]);
            assert!(memory.remember(conversation, &listed), "change {index}");
            assert_eq!(memory.unsaved.len(), 1);
            memory.flush();
            let restored = decoded(&store.load().unwrap());
            let mut inspected = Inspected::default();
            inspected.accept(conversation, &restored[0].1, listed.generated_at_unix_ms);
            let card = Board::default()
                .labels(None, &inspected, &Tooled::default(), true)
                .card(
                    &key,
                    crate::ui_controls::ReferenceKind::PullRequest,
                    address,
                );
            let checks = card.status.checks.unwrap();
            match index {
                0 => assert!(
                    matches!(checks, cagents_ui_transcript::chat_ui::pull_request_links::Checks::Counted { failing: Some(check), .. } if check.url.as_deref() == Some(check_link))
                ),
                1 => assert!(
                    matches!(checks, cagents_ui_transcript::chat_ui::pull_request_links::Checks::Counted { counts, .. } if counts.passed == 2)
                ),
                2 => assert_eq!(checks.outcome(), Some(CheckOutcome::Pending)),
                3 => assert_eq!(checks.outcome(), Some(CheckOutcome::Passing)),
                4 => assert_eq!(card.status.review, Some(Review::Approved)),
                5 => assert_eq!(card.updated_at, Some(1_796_169_600_000)),
                6 => assert_eq!(card.size.unwrap().additions, 6),
                7 => assert_eq!(card.relation, Some(Relation::Updated)),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn a_conversation_worked_on_what_it_opened_rather_than_what_it_named() {
        let mut memory = Memory::default();
        let conversation = TerminalId::new();
        let mut mentioned = row(7, "https://github.com/owner/repo/pull/7");
        assert!(memory.remember(conversation, &list(1, vec![mentioned.clone()])));
        assert_eq!(memory.worked_on(conversation, 2), None);

        mentioned.relation = Relation::Reviewed;
        let mut opened = row(8, "https://github.com/owner/repo/pull/8");
        opened.relation = Relation::Created;
        assert!(memory.remember(
            conversation,
            &list(2, vec![mentioned.clone(), opened.clone()])
        ));
        let on = memory.worked_on(conversation, 3).unwrap();
        assert_eq!(
            (on.number, on.state),
            (8, Some(WorktreePullRequestState::Merged))
        );

        // An open one may have closed since.
        opened.pull_request.as_mut().unwrap().state = PullRequestState::Open;
        assert!(memory.remember(conversation, &list(3, vec![mentioned, opened])));
        let on = memory.worked_on(conversation, 4).unwrap();
        assert_eq!((on.number, on.state), (8, None));
    }

    #[test]
    fn a_conversation_works_on_what_it_wrote_or_has_checked_out() {
        let mut memory = Memory::default();
        let conversation = TerminalId::new();
        let mut named = row(7, "https://github.com/owner/repo/pull/7");
        let mut pushed = row(8, "https://github.com/owner/repo/pull/8");
        pushed.relation = Relation::Pushed;
        let repository = named.repository.clone();
        assert!(memory.remember(conversation, &list(1, vec![named.clone(), pushed.clone()])));
        let on = |memory: &Memory, number| memory.works_on(conversation, &repository, number, 2);
        assert_eq!(on(&memory, 7), None);
        assert_eq!(on(&memory, 8), Some(Relation::Pushed));
        assert_eq!(on(&memory, 9), None);

        named.current_branch = true;
        assert!(memory.remember(conversation, &list(2, vec![named, pushed])));
        assert_eq!(on(&memory, 7), Some(Relation::CheckedOut));
    }

    #[test]
    fn quitting_flushes_the_scheduled_changes_after_an_unacknowledged_save() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(PullRequestMemoryStore::at(
            directory.path().join("memory.sqlite3"),
        ));
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.pull_request_memory = Memory {
            store: Some(store.clone()),
            ..Memory::default()
        };
        let memory = &mut app.pull_request_memory;
        let conversation = TerminalId::new();
        let other = TerminalId::new();
        let earlier = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        assert!(memory.remember(conversation, &earlier));
        // The task has captured its batch but may never run before exit.
        let save = memory.save();
        let later = list(2, vec![row(9, "https://github.com/owner/repo/pull/9")]);
        assert!(memory.remember(conversation, &later));
        assert!(memory.remember(other, &earlier));
        drop(app);
        drop(save);

        let restored = decoded(&store.load().unwrap());
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].0, conversation);
        assert_eq!(restored[0].1.pull_requests[0].number, 9);
        assert_eq!(restored[1].0, other);
    }

    #[test]
    fn an_unread_or_unreadable_list_is_not_remembered() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        let mut pending = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        pending.transcript = TranscriptCoverage::Pending;
        assert!(!memory.remember(conversation, &pending));
        assert!(!memory.remember(conversation, &list(1, vec![])));
        assert!(memory.list(conversation, 1).is_none());
        let stored = decoded(&[RememberedList {
            conversation,
            listed_at_unix_ms: 1,
            list: "{\"not\": \"a list\"}".into(),
        }]);
        assert!(stored.is_empty());
    }

    fn issue(number: u64, url: &str, observed_at: u64) -> ConversationIssue {
        ConversationIssue {
            repository: repository(),
            number,
            title: format!("Report {number}"),
            url: url.into(),
            state: crate::work::IssueState::Open,
            author: Some("reporter".into()),
            updated_at: "2026-12-01T00:00:00Z".into(),
            observed_at_unix_ms: Some(observed_at),
        }
    }

    /// The daemon lists an issue only once it has read it, so one that has
    /// just started lists none; what was remembered of them stays until it
    /// reads them again or finds the number is a pull request.
    #[test]
    fn issues_are_remembered_until_reread_or_a_pull_request_takes_the_number() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("memory.sqlite3");
        let conversation = TerminalId::new();
        let pr = || row(7, "https://github.com/owner/repo/pull/7");
        let only_issues = ConversationPullRequests {
            issues: vec![issue(31, "https://github.com/owner/repo/issues/31", 1)],
            ..list(1, vec![])
        };
        assert!(can_label_links(&only_issues));
        assert!(!can_label_links(&list(1, vec![])));

        let mut memory = Memory::default();
        let mut listed = list(1_000, vec![pr()]);
        listed.issues = vec![
            issue(31, "https://github.com/owner/repo/issues/31", 1_000),
            // An address that is another number's is not kept.
            issue(32, "https://github.com/owner/repo/issues/33", 1_000),
        ];
        assert!(memory.remember(conversation, &listed));
        let store = PullRequestMemoryStore::at(&path);
        store.save(&encoded(&memory.take_unsaved())).unwrap();
        let mut restarted = Memory::default();
        drop(restarted.loaded(decoded(&store.load().unwrap())));
        let numbers = |memory: &Memory, at| {
            memory
                .list(conversation, at)
                .unwrap()
                .list
                .issues
                .iter()
                .map(|issue| (issue.number, issue.observed_at_unix_ms))
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(&restarted, 1_000), [(31, Some(1_000))]);

        // A daemon that has just started has read the pull request again but
        // not yet the issue: nothing changes worth saving.
        let revision = restarted.revision(conversation);
        assert!(!restarted.remember(conversation, &list(2_000, vec![pr()])));
        assert_eq!(numbers(&restarted, 2_000), [(31, Some(1_000))]);
        assert_eq!(restarted.revision(conversation), revision);

        // Read again, it is as of then; a slower window's older read doesn't
        // step it back.
        let mut reread = list(3_000, vec![pr()]);
        reread.issues = vec![issue(31, "https://github.com/owner/repo/issues/31", 3_000)];
        assert!(!restarted.remember(conversation, &reread));
        assert_eq!(numbers(&restarted, 3_000), [(31, Some(3_000))]);
        assert!(restarted.revision(conversation) > revision);
        let mut older = list(4_000, vec![pr()]);
        older.issues = vec![issue(31, "https://github.com/owner/repo/issues/31", 2_000)];
        assert!(!restarted.remember(conversation, &older));
        assert_eq!(numbers(&restarted, 4_000), [(31, Some(3_000))]);

        // Once a row names #31 as a pull request, the issue is not carried.
        let transferred = list(
            5_000,
            vec![pr(), row(31, "https://github.com/owner/repo/pull/31")],
        );
        assert!(restarted.remember(conversation, &transferred));
        assert_eq!(numbers(&restarted, 5_000), []);
    }

    /// A list read while GitHub failed names the pull requests without
    /// saying what they are; what was remembered of them stays.
    #[test]
    fn a_row_github_failed_to_read_keeps_what_was_remembered() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        assert!(memory.remember(
            conversation,
            &list(1, vec![row(7, "https://github.com/owner/repo/pull/7")])
        ));
        let mut unread = row(7, "https://github.com/owner/repo/pull/7");
        unread.pull_request = None;
        unread.observed_at_unix_ms = None;
        let mut later = list(
            2,
            vec![unread, row(9, "https://github.com/owner/repo/pull/9")],
        );
        later.forge_error = Some("GitHub is unavailable".into());
        assert!(memory.remember(conversation, &later));
        let held = &memory.list(conversation, 3).unwrap().list;
        assert_eq!(
            held.pull_requests[0].pull_request.as_ref().unwrap().title,
            "Change 7"
        );
        assert_eq!(held.pull_requests[1].number, 9);
    }

    /// What the store held comes after the window may have taken a newer
    /// list itself, which it doesn't replace.
    #[test]
    fn a_late_load_keeps_a_newer_list_the_window_took() {
        let (newer, older) = (TerminalId::new(), TerminalId::new());
        let mut memory = Memory::default();
        memory.remember(
            newer,
            &list(50, vec![row(7, "https://github.com/owner/repo/pull/7")]),
        );
        let revision = memory.revision(newer);
        let stored = |at| {
            Arc::new(kept(&list(
                at,
                vec![row(8, "https://github.com/owner/repo/pull/8")],
            )))
        };
        drop(memory.loaded(vec![(newer, stored(10)), (older, stored(10))]));
        assert_eq!(memory.revision(newer), revision);
        assert_eq!(
            memory.list(newer, 60).unwrap().list.pull_requests[0].number,
            7
        );
        assert!(memory.revision(older) > revision);
        assert_eq!(
            memory.list(older, 60).unwrap().list.pull_requests[0].number,
            8
        );
        // A newer stored list, as another window saved, replaces an older
        // one the window took.
        let revision = memory.revision(newer);
        drop(memory.loaded(vec![(newer, stored(60))]));
        assert!(memory.revision(newer) > revision);
        assert_eq!(
            memory.list(newer, 70).unwrap().list.pull_requests[0].number,
            8
        );
    }

    fn unread(number: u64) -> ConversationPullRequest {
        let mut unread = row(
            number,
            &format!("https://github.com/owner/repo/pull/{number}"),
        );
        unread.pull_request = None;
        unread.observed_at_unix_ms = None;
        unread
    }

    /// A list GitHub failed to read, taken before the store was, keeps
    /// what the store held of its pull requests, and saves that.
    #[test]
    fn a_list_taken_before_the_load_keeps_what_the_store_held() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        assert!(memory.remember(conversation, &list(50, vec![unread(7)])));
        drop(memory.take_unsaved());
        let revision = memory.revision(conversation);
        drop(memory.loaded(vec![(
            conversation,
            Arc::new(kept(&list(
                10,
                vec![row(7, "https://github.com/owner/repo/pull/7")],
            ))),
        )]));
        assert!(memory.revision(conversation) > revision);
        let held = &memory.list(conversation, 60).unwrap().list;
        assert_eq!(held.generated_at_unix_ms, 50);
        assert_eq!(
            held.pull_requests[0].pull_request.as_ref().unwrap().title,
            "Change 7"
        );
        assert_eq!(memory.take_unsaved().len(), 1);
    }

    /// While GitHub fails, a chat labels from the inspector's list with
    /// what was remembered of the rows it couldn't read.
    #[test]
    fn a_chat_keeps_titles_github_failed_to_read_again() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        assert!(memory.remember(
            conversation,
            &list(1, vec![row(7, "https://github.com/owner/repo/pull/7")])
        ));
        let taken = cagents_ui_transcript::chat_ui::pull_request_links::Inspected::default();
        let title = |memory: &Memory, listed: &Arc<ConversationPullRequests>| {
            labelling_list(
                Some(listed),
                &taken,
                conversation,
                memory.list(conversation, 9),
            )
            .unwrap()
            .pull_requests[0]
                .pull_request
                .as_ref()
                .map(|pull_request| pull_request.title.clone())
        };
        // Nothing new: remembered as of this list.
        let failed = Arc::new(list(2, vec![unread(7)]));
        assert!(!memory.remember(conversation, &failed));
        assert_eq!(title(&memory, &failed).as_deref(), Some("Change 7"));
        // Something new: remembered with what was kept of the rest.
        let failed = Arc::new(list(3, vec![unread(7), unread(9)]));
        assert!(memory.remember(conversation, &failed));
        assert_eq!(title(&memory, &failed).as_deref(), Some("Change 7"));
        // A list the memory didn't take labels as it is.
        let other = Arc::new(list(4, vec![unread(7)]));
        assert_eq!(title(&memory, &other), None);
    }

    #[test]
    fn a_mixed_read_keeps_fresh_details_and_fills_unread_rows() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        let mut taken = cagents_ui_transcript::chat_ui::pull_request_links::Inspected::default();
        let mut listed = list(
            1,
            vec![
                row(7, "https://github.com/owner/repo/pull/7"),
                row(9, "https://github.com/owner/repo/pull/9"),
            ],
        );
        assert!(memory.remember(conversation, &listed));
        drop(memory.take_unsaved());

        listed.generated_at_unix_ms = 2;
        listed.pull_requests[1].observed_at_unix_ms = Some(2);
        listed.pull_requests[1].diff = Some(DiffStat {
            additions: 3,
            deletions: 1,
        });
        let listed = Arc::new(listed);
        assert!(memory.remember(conversation, &listed));
        drop(memory.take_unsaved());
        taken.accept(conversation, &listed, 2);

        let mut fresh = row(7, "https://github.com/owner/repo/pull/7");
        fresh.observed_at_unix_ms = Some(3);
        fresh.pull_request.as_mut().unwrap().review = Some(crate::work::Review::Approved);
        let mixed = Arc::new(list(3, vec![fresh, unread(9)]));
        assert!(memory.remember(conversation, &mixed));
        let labelled = labelling_list(
            Some(&mixed),
            &taken,
            conversation,
            memory.list(conversation, 3),
        )
        .unwrap();
        assert_eq!(labelled.pull_requests[0].observed_at_unix_ms, Some(3));
        assert_eq!(
            labelled.pull_requests[0]
                .pull_request
                .as_ref()
                .unwrap()
                .review,
            Some(crate::work::Review::Approved)
        );
        assert_eq!(labelled.pull_requests[1].observed_at_unix_ms, Some(2));
        assert_eq!(
            labelled.pull_requests[1]
                .pull_request
                .as_ref()
                .unwrap()
                .title,
            "Change 9"
        );
        assert_eq!(labelled.pull_requests[1].diff, listed.pull_requests[1].diff);
        assert!(memory.unsaved.contains(&conversation));

        let mut changed = (*mixed).clone();
        changed.generated_at_unix_ms = 4;
        changed.pull_requests[0]
            .pull_request
            .as_mut()
            .unwrap()
            .title = "Renamed".into();
        let changed = Arc::new(changed);
        assert!(memory.remember(conversation, &changed));
        let labelled = labelling_list(
            Some(&changed),
            &taken,
            conversation,
            memory.list(conversation, 4),
        )
        .unwrap();
        assert_eq!(labelled.pull_requests[1].observed_at_unix_ms, Some(2));
    }

    #[test]
    fn chats_of_one_conversation_reuse_only_their_own_filled_lists() {
        let conversation = TerminalId::new();
        let mut memory = Memory::default();
        let mut first = Inspected::default();
        let mut second = Inspected::default();
        for (inspected, title, observed_at) in [
            (&mut first, "First chat", 1),
            (&mut second, "Second chat", 2),
        ] {
            let mut known = row(7, "https://github.com/owner/repo/pull/7");
            known.pull_request.as_mut().unwrap().title = title.into();
            known.observed_at_unix_ms = Some(observed_at);
            inspected.accept(conversation, &Arc::new(list(2, vec![known])), 2);
        }

        let listed = Arc::new(list(3, vec![unread(7)]));
        assert!(memory.remember(conversation, &listed));
        let held = memory.list(conversation, 3);
        let label = |inspected: &Inspected| {
            labelling_list(Some(&listed), inspected, conversation, held).unwrap()
        };
        for (inspected, title) in [(&mut first, "First chat"), (&mut second, "Second chat")] {
            let filled = label(inspected);
            assert_eq!(
                filled.pull_requests[0].pull_request.as_ref().unwrap().title,
                title
            );
            assert!(Arc::ptr_eq(&filled, &label(inspected)));
            inspected.accept(conversation, &filled, 3);
            assert!(Arc::ptr_eq(&filled, &label(inspected)));
        }
    }

    fn failure(unusable: bool) -> Saved {
        Saved {
            conversations: Vec::new(),
            failure: Some(StoreFailure {
                error: "store failed".into(),
                unusable,
            }),
        }
    }

    /// A save that fails because the store is busy, or the disk briefly
    /// full, is tried again later; only a store that can't serve this run
    /// is given up.
    #[test]
    fn a_failed_save_is_tried_again_unless_the_store_is_unusable() {
        let directory = tempfile::tempdir().unwrap();
        let conversation = TerminalId::new();
        let mut memory = Memory {
            store: Some(Arc::new(PullRequestMemoryStore::at(
                directory.path().join("memory.sqlite3"),
            ))),
            ..Memory::default()
        };
        memory.remember(
            conversation,
            &list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]),
        );
        let conversations = memory
            .take_unsaved()
            .into_iter()
            .map(|pending| pending.conversation)
            .collect::<Vec<_>>();
        let delay = memory.retry_delay();
        drop(memory.saved(Saved {
            conversations,
            ..failure(false)
        }));
        assert!(memory.store.is_some());
        assert!(memory.save_scheduled);
        assert_eq!(memory.take_unsaved().len(), 1);
        assert!(memory.retry_delay() > delay);
        for _ in 0..20 {
            drop(memory.saved(failure(false)));
        }
        assert_eq!(memory.retry_delay(), MAX_RETRY_DELAY);
        drop(memory.saved(Saved {
            conversations: Vec::new(),
            failure: None,
        }));
        assert_eq!(memory.retry_delay(), SAVE_DELAY);

        drop(memory.saved(failure(true)));
        assert!(memory.store.is_none());
        assert!(memory.unsaved.is_empty());
    }

    /// A chat labels from the inspector's list once it names anything, and
    /// otherwise never trades what it took for an older or emptier list.
    #[test]
    fn a_chat_labels_from_the_newest_list_that_names_its_pull_requests() {
        let conversation = TerminalId::new();
        let named = |at| {
            Arc::new(list(
                at,
                vec![row(7, "https://github.com/owner/repo/pull/7")],
            ))
        };
        let mut unread = list(30, Vec::new());
        unread.transcript = TranscriptCoverage::Pending;
        let unread = Arc::new(unread);
        let mut taken = cagents_ui_transcript::chat_ui::pull_request_links::Inspected::default();
        let chosen = |inspector: Option<&Arc<ConversationPullRequests>>,
                      taken: &cagents_ui_transcript::chat_ui::pull_request_links::Inspected,
                      remembered: Option<Arc<ConversationPullRequests>>| {
            let remembered = remembered.map(|list| Remembered {
                listed_at: list.generated_at_unix_ms,
                list,
                revision: 1,
                with_unread: Default::default(),
            });
            labelling_list(inspector, taken, conversation, remembered.as_ref())
                .map(|list| list.generated_at_unix_ms)
        };
        // Nothing taken yet: the remembered list, then the inspector's.
        assert_eq!(chosen(Some(&unread), &taken, Some(named(10))), Some(10));
        assert_eq!(chosen(Some(&unread), &taken, None), Some(30));
        assert_eq!(chosen(Some(&named(20)), &taken, Some(named(10))), Some(20));
        taken.accept(conversation, &named(20), 0);
        // An unread or absent inspector list keeps what was taken over an
        // older remembered one, and a newer remembered one replaces it.
        assert_eq!(chosen(Some(&unread), &taken, Some(named(10))), Some(20));
        assert_eq!(chosen(None, &taken, Some(named(10))), Some(20));
        assert_eq!(chosen(None, &taken, Some(named(25))), Some(25));
        // What was taken for another conversation counts for nothing.
        let mut elsewhere =
            cagents_ui_transcript::chat_ui::pull_request_links::Inspected::default();
        elsewhere.accept(TerminalId::new(), &named(40), 0);
        assert_eq!(chosen(None, &elsewhere, Some(named(10))), Some(10));
    }

    #[test]
    fn a_confirmed_empty_list_clears_labels_across_delayed_load_and_restart() {
        let directory = tempfile::tempdir().unwrap();
        let store = PullRequestMemoryStore::at(directory.path().join("memory.sqlite3"));
        let conversation = TerminalId::new();
        let mut named = list(1, vec![row(7, "https://github.com/owner/repo/pull/7")]);
        named
            .issues
            .push(issue(8, "https://github.com/owner/repo/issues/8", 1));
        let named = Arc::new(named);
        let empty = Arc::new(ConversationPullRequests {
            repository: None,
            transcript: TranscriptCoverage::Empty { partial: true },
            forge_error: None,
            ..list(2, vec![])
        });
        let mut memory = Memory::default();
        assert!(memory.remember(conversation, &named));
        store.save(&encoded(&memory.take_unsaved())).unwrap();
        let previous = decoded(&store.load().unwrap());
        let mut fresh = Memory::default();
        assert!(fresh.remember(conversation, &empty));
        drop(fresh.loaded(previous.clone()));
        assert_eq!(fresh.list(conversation, 3).unwrap().list, empty);

        assert!(memory.remember(conversation, &empty));
        drop(memory.loaded(previous));
        assert!(!memory.remember(conversation, &named));
        assert!(!memory.remember(conversation, &list(3, vec![])));
        assert!(memory.list(conversation, 3).unwrap().list.issues.is_empty());
        store.save(&encoded(&memory.take_unsaved())).unwrap();

        let mut restarted = Memory::default();
        drop(restarted.loaded(decoded(&store.load().unwrap())));
        let mut taken = Inspected::default();
        taken.accept(conversation, &named, 1);
        for (inspector, remembered) in [
            (Some(&empty), memory.list(conversation, 3)),
            (Some(&named), restarted.list(conversation, 3)),
            (None, restarted.list(conversation, 3)),
        ] {
            let labelled = labelling_list(inspector, &taken, conversation, remembered).unwrap();
            assert_eq!(labelled, empty);
        }
    }
}
