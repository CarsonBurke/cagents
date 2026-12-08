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
use crate::persistence::{PullRequestMemoryStore, RememberedList};
use crate::work::{CheckState, ConversationPullRequests, TranscriptCoverage};

/// How long after a list changes it is saved: the daemon lists a
/// conversation again as each of its pull requests is read, and those are
/// saved together.
const SAVE_DELAY: Duration = Duration::from_secs(5);
/// Lists not taken again for this long are not used.
const KEPT_FOR_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Rows kept of one conversation's list, in its order: worked-on first.
const KEPT_ROWS: usize = 500;

/// The remembered lists the store held, decoded.
pub type Loaded = Vec<(TerminalId, Arc<ConversationPullRequests>)>;

#[derive(Default)]
pub(in crate::app) struct Memory {
    store: Option<Arc<PullRequestMemoryStore>>,
    /// Each conversation's list, with the revision it took when it came
    /// here, which its chats compare to know to label again.
    lists: HashMap<TerminalId, (u64, Arc<ConversationPullRequests>)>,
    revision: u64,
    /// Conversations whose list changed since the last save.
    unsaved: HashSet<TerminalId>,
    save_scheduled: bool,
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

/// Whether `list` says which pull requests its conversation named: one
/// taken before the daemon read the transcript, as just after it restarts,
/// names nothing yet, which says nothing against an earlier list.
pub(in crate::app) fn names_pull_requests(list: &ConversationPullRequests) -> bool {
    matches!(
        list.transcript,
        TranscriptCoverage::Complete | TranscriptCoverage::Partial
    ) && !list.pull_requests.is_empty()
}

impl Memory {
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
        let Some(store) = self.store.clone() else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let loaded = tokio::task::spawn_blocking(move || {
                store
                    .load()
                    .map(|lists| decoded(&lists))
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|loaded| loaded);
            Message::PullRequestUi(Action::MemoryLoaded(loaded))
        })
    }

    /// Takes what the store held, unless this window has since taken a
    /// newer list for the conversation.
    pub(in crate::app) fn loaded(&mut self, loaded: Loaded) {
        for (conversation, list) in loaded {
            if self
                .lists
                .get(&conversation)
                .is_none_or(|(_, held)| held.generated_at_unix_ms < list.generated_at_unix_ms)
            {
                self.hold(conversation, list);
            }
        }
    }

    fn hold(&mut self, conversation: TerminalId, list: Arc<ConversationPullRequests>) {
        self.revision += 1;
        self.lists.insert(conversation, (self.revision, list));
    }

    /// Changes whenever what is remembered of `conversation` changes, however
    /// late that is, so its chats label again from it: 0 while nothing is.
    pub(in crate::app) fn revision(&self, conversation: TerminalId) -> u64 {
        self.lists
            .get(&conversation)
            .map_or(0, |(revision, _)| *revision)
    }

    /// What `conversation`'s pull requests were last listed as, unless that
    /// was too long ago to be worth showing.
    pub(in crate::app) fn list(
        &self,
        conversation: TerminalId,
        now: u64,
    ) -> Option<Arc<ConversationPullRequests>> {
        self.lists
            .get(&conversation)
            .map(|(_, list)| list)
            .filter(|list| now.saturating_sub(list.generated_at_unix_ms) < KEPT_FOR_MS)
            .cloned()
    }

    /// Remembers what an inspector just listed for `conversation`, and says
    /// whether that changed anything worth saving. A row GitHub couldn't be
    /// read for this time keeps what was remembered of it.
    pub(in crate::app) fn remember(
        &mut self,
        conversation: TerminalId,
        list: &ConversationPullRequests,
    ) -> bool {
        if !names_pull_requests(list) {
            return false;
        }
        let mut list = kept(list);
        if list.pull_requests.is_empty() {
            return false;
        }
        if let Some((_, held)) = self.lists.get(&conversation) {
            for row in &mut list.pull_requests {
                if row.pull_request.is_some() {
                    continue;
                }
                if let Some(earlier) = held.pull_requests.iter().find(|earlier| {
                    earlier.pull_request.is_some()
                        && earlier.number == row.number
                        && earlier.repository.same_repository(&row.repository)
                }) {
                    row.pull_request = earlier.pull_request.clone();
                    row.observed_at_unix_ms = earlier.observed_at_unix_ms;
                    row.checks = earlier.checks.clone();
                }
            }
            if held.pull_requests == list.pull_requests && held.repository == list.repository {
                return false;
            }
        }
        self.hold(conversation, Arc::new(list));
        self.unsaved.insert(conversation);
        true
    }

    /// Asks for the remembered lists to be saved in a little while.
    pub(in crate::app) fn save_soon(&mut self) -> Task<Message> {
        if self.store.is_none() || self.unsaved.is_empty() {
            return Task::none();
        }
        if std::mem::replace(&mut self.save_scheduled, true) {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(SAVE_DELAY).await;
            Message::PullRequestUi(Action::SaveMemory)
        })
    }

    /// Saves the lists that changed, encoding and writing them off the
    /// event loop.
    pub(in crate::app) fn save(&mut self) -> Task<Message> {
        self.save_scheduled = false;
        let Some(store) = self.store.clone() else {
            return Task::none();
        };
        let lists = self.take_unsaved();
        if lists.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                store
                    .save(&encoded(lists)?)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|saved| saved);
            Message::PullRequestUi(Action::MemorySaved(result))
        })
    }

    /// A store that can't be read or written, as one another build made,
    /// isn't asked again this run; what is remembered still labels chats.
    pub(in crate::app) fn store_failed(&mut self, error: &str) {
        tracing::warn!(%error, "Remembered pull request lists are unavailable");
        self.store = None;
        self.unsaved.clear();
    }
}

impl Memory {
    /// The lists that changed since the last save, which are then saved.
    fn take_unsaved(&mut self) -> Vec<(TerminalId, Arc<ConversationPullRequests>)> {
        std::mem::take(&mut self.unsaved)
            .into_iter()
            .filter_map(|conversation| {
                self.lists
                    .get(&conversation)
                    .map(|(_, list)| (conversation, Arc::clone(list)))
            })
            .collect()
    }
}

/// The stored lists this build can read, as they are kept.
fn decoded(lists: &[RememberedList]) -> Loaded {
    lists
        .iter()
        .filter_map(|remembered| {
            let list = serde_json::from_str::<ConversationPullRequests>(&remembered.list).ok()?;
            let list = kept(&list);
            (!list.pull_requests.is_empty()).then(|| (remembered.conversation, Arc::new(list)))
        })
        .collect()
}

fn encoded(
    lists: Vec<(TerminalId, Arc<ConversationPullRequests>)>,
) -> Result<Vec<RememberedList>, String> {
    lists
        .into_iter()
        .map(|(conversation, list)| {
            Ok(RememberedList {
                conversation,
                listed_at_unix_ms: list.generated_at_unix_ms,
                list: serde_json::to_string(&*list).map_err(|error| error.to_string())?,
            })
        })
        .collect()
}

/// What of `list` is kept: the rows chats label from, each checked against
/// its own address, without the worktrees or every check, which only the
/// inspector shows and reads afresh.
fn kept(list: &ConversationPullRequests) -> ConversationPullRequests {
    ConversationPullRequests {
        generated_at_unix_ms: list.generated_at_unix_ms,
        repository: list.repository.clone(),
        pull_requests: list
            .pull_requests
            .iter()
            .filter(|row| consistent(row))
            .take(KEPT_ROWS)
            .map(|row| {
                let mut row = row.clone();
                // A link's card names the failing check when it is the only
                // one; see `card::Details::of_conversation`.
                if let Some(failing) = row
                    .checks
                    .iter()
                    .position(|check| check.state == CheckState::Failed)
                {
                    row.checks.swap(0, failing);
                    row.checks.truncate(1);
                } else {
                    row.checks.clear();
                }
                row
            })
            .collect(),
        transcript: list.transcript.clone(),
        forge_error: None,
        worktrees: Vec::new(),
    }
}

/// Whether what a row says of its pull request is of the pull request it
/// names, so a link never leads somewhere its label does not.
fn consistent(row: &crate::work::ConversationPullRequest) -> bool {
    row.repository.validate().is_ok()
        && row.number > 0
        && row.pull_request.as_ref().is_none_or(|pull_request| {
            pull_request.number == row.number
                && crate::github::PullRequestKey::from_url(&pull_request.url).is_ok_and(|key| {
                    key.number == row.number && key.repository.same_repository(&row.repository)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::{Check, ConversationPullRequest, PullRequest, PullRequestState, Relation};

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
                checks: None,
                review: None,
                updated_at: "2026-12-01T00:00:00Z".into(),
                read: None,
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
        }
    }

    fn list(at: u64, rows: Vec<ConversationPullRequest>) -> ConversationPullRequests {
        ConversationPullRequests {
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
        // Listed again with nothing new, as each pass relists it.
        assert!(!memory.remember(conversation, &list(2_000, listed.pull_requests.clone())));
        let store = PullRequestMemoryStore::at(&path);
        store
            .save(&encoded(memory.take_unsaved()).unwrap())
            .unwrap();
        assert!(memory.take_unsaved().is_empty());

        let mut restarted = Memory::default();
        restarted.loaded(decoded(&store.load().unwrap()));
        let restored = restarted.list(conversation, 5_000).unwrap();
        assert_eq!(restored.pull_requests.len(), 1);
        assert_eq!(restored.pull_requests[0].number, 7);
        assert_eq!(restored.pull_requests[0].checks.len(), 1);
        assert_eq!(restored.pull_requests[0].checks[0].name, "test");
        assert_eq!(restored.forge_error, None);
        // Too old to show, and never another conversation's.
        assert!(restarted.list(conversation, 1_000 + KEPT_FOR_MS).is_none());
        assert!(restarted.list(TerminalId::new(), 5_000).is_none());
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
        let held = memory.list(conversation, 3).unwrap();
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
        memory.loaded(vec![(newer, stored(10)), (older, stored(10))]);
        assert_eq!(memory.revision(newer), revision);
        assert_eq!(memory.list(newer, 60).unwrap().pull_requests[0].number, 7);
        assert!(memory.revision(older) > revision);
        assert_eq!(memory.list(older, 60).unwrap().pull_requests[0].number, 8);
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
            labelling_list(inspector, taken, conversation, remembered)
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
}
