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

/// One conversation's list, read from the store only when a chat of it
/// first asks.
enum Held {
    Stored(String),
    Read(Option<Arc<ConversationPullRequests>>),
}

#[derive(Default)]
pub(in crate::app) struct Memory {
    store: Option<Arc<PullRequestMemoryStore>>,
    /// Each conversation's list, with the revision it took when it came
    /// here, which its chats compare to know to label again.
    lists: HashMap<TerminalId, (u64, Held)>,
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

impl Memory {
    /// The shared store, in the data directory, with what it holds. Run
    /// before the window's event loop starts; each list is decoded only
    /// when its conversation's chat first labels from it.
    pub(in crate::app) fn load() -> Self {
        let Some(dirs) = instance::project_dirs() else {
            return Self::default();
        };
        let store = PullRequestMemoryStore::at(dirs.data_dir().join("pull-request-memory.sqlite3"));
        let lists = store.load().unwrap_or_else(|error| {
            tracing::warn!(%error, "Remembered pull request lists could not be read");
            Vec::new()
        });
        Self::holding(Some(Arc::new(store)), lists)
    }

    fn holding(store: Option<Arc<PullRequestMemoryStore>>, lists: Vec<RememberedList>) -> Self {
        let mut memory = Self {
            store,
            ..Self::default()
        };
        for remembered in lists {
            memory.hold(remembered.conversation, Held::Stored(remembered.list));
        }
        memory
    }

    fn hold(&mut self, conversation: TerminalId, held: Held) {
        self.revision += 1;
        self.lists.insert(conversation, (self.revision, held));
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
        &mut self,
        conversation: TerminalId,
        now: u64,
    ) -> Option<Arc<ConversationPullRequests>> {
        let (_, held) = self.lists.get_mut(&conversation)?;
        if let Held::Stored(stored) = held {
            let list = serde_json::from_str::<ConversationPullRequests>(stored)
                .ok()
                .map(|list| kept(&list))
                .filter(|list| !list.pull_requests.is_empty())
                .map(Arc::new);
            *held = Held::Read(list);
        }
        let Held::Read(list) = held else {
            unreachable!("read above")
        };
        list.as_ref()
            .filter(|list| now.saturating_sub(list.generated_at_unix_ms) < KEPT_FOR_MS)
            .cloned()
    }

    /// Remembers what an inspector just listed for `conversation`, and says
    /// whether that changed anything worth saving.
    pub(in crate::app) fn remember(
        &mut self,
        conversation: TerminalId,
        list: &ConversationPullRequests,
    ) -> bool {
        // A list taken before the transcript was read names nothing yet,
        // which says nothing against what was remembered.
        if !matches!(
            list.transcript,
            TranscriptCoverage::Complete | TranscriptCoverage::Partial
        ) {
            return false;
        }
        let list = kept(list);
        if list.pull_requests.is_empty() {
            return false;
        }
        if let Some((_, Held::Read(Some(held)))) = self.lists.get(&conversation)
            && held.pull_requests == list.pull_requests
            && held.repository == list.repository
        {
            return false;
        }
        self.hold(conversation, Held::Read(Some(Arc::new(list))));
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
}

impl Memory {
    /// The lists that changed since the last save, which are then saved.
    fn take_unsaved(&mut self) -> Vec<(TerminalId, Arc<ConversationPullRequests>)> {
        std::mem::take(&mut self.unsaved)
            .into_iter()
            .filter_map(|conversation| match self.lists.get(&conversation) {
                Some((_, Held::Read(Some(list)))) => Some((conversation, Arc::clone(list))),
                _ => None,
            })
            .collect()
    }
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

        let mut restarted = Memory::holding(None, store.load().unwrap());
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
        // Nothing to save without a store.
        assert!(memory.list(conversation, 1).is_none());
        let mut stored = Memory::holding(
            None,
            vec![RememberedList {
                conversation,
                listed_at_unix_ms: 1,
                list: "{\"not\": \"a list\"}".into(),
            }],
        );
        assert!(stored.list(conversation, 1).is_none());
    }
}
