//! Lazy, cancellable inspection of immutable commits from the history list.
use super::*;
use crate::repository::{DiffEntry, Oid};
use crate::sidebar::CommitChanges;

#[derive(Debug)]
struct PendingCommit {
    generation: u64,
    cancellation: CancellationToken,
}

#[derive(Debug, Default)]
pub(super) struct State {
    generation: u64,
    next_page_generation: u64,
    page_generations: HashMap<ActiveWorktreeKey, u64>,
    pending_commits: HashMap<ActiveWorktreeKey, PendingCommit>,
}

impl State {
    /// Which requests are current and whether any are under way, for the
    /// projection check: leaving a worktree cancels its own requests without
    /// disturbing open secondary inspectors.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "history {} pages {} pending {}",
            self.generation,
            super::projection_oracle::sorted_entries(&self.page_generations),
            super::projection_oracle::sorted_entries(
                self.pending_commits
                    .iter()
                    .map(|(key, pending)| (key, pending.generation))
            ),
        )
    }

    pub(super) fn next_page_request_for(&mut self, key: &ActiveWorktreeKey) -> u64 {
        self.next_page_generation = self.next_page_generation.wrapping_add(1).max(1);
        let next = self.next_page_generation;
        self.page_generations.insert(key.clone(), next);
        next
    }

    pub(super) fn accepts_page_for(&self, key: &ActiveWorktreeKey, generation: u64) -> bool {
        self.page_generations.get(key) == Some(&generation)
    }

    fn begin_commit(&mut self, key: &ActiveWorktreeKey) -> (u64, CancellationToken) {
        self.cancel_commit(key);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancellation = CancellationToken::default();
        self.pending_commits.insert(
            key.clone(),
            PendingCommit {
                generation,
                cancellation: cancellation.clone(),
            },
        );
        (generation, cancellation)
    }

    pub(super) fn cancel_commit(&mut self, key: &ActiveWorktreeKey) {
        if let Some(pending) = self.pending_commits.remove(key) {
            pending.cancellation.cancel();
        }
    }

    fn finish_commit(&mut self, key: &ActiveWorktreeKey, generation: u64) -> bool {
        let current = self
            .pending_commits
            .get(key)
            .is_some_and(|pending| pending.generation == generation);
        if current {
            self.pending_commits.remove(key);
        }
        current
    }

    pub(super) fn retain_only(&mut self, active: &HashSet<ActiveWorktreeKey>) {
        let drop_commits: Vec<ActiveWorktreeKey> = self
            .pending_commits
            .keys()
            .filter(|key| !active.contains(*key))
            .cloned()
            .collect();
        for key in drop_commits {
            self.cancel_commit(&key);
        }
        self.page_generations.retain(|key, _| active.contains(key));
    }

    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for (_, pending) in self.pending_commits.drain() {
            pending.cancellation.cancel();
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Loaded {
        key: ActiveWorktreeKey,
        oid: Oid,
        generation: u64,
        result: Result<Vec<DiffEntry>, String>,
    },
}

impl Cagents {
    pub(super) fn open_history_commit(
        &mut self,
        key: ActiveWorktreeKey,
        oid: Oid,
    ) -> Task<Message> {
        if self.modal_is_open() || !self.source_control_is_active(&key) {
            return Task::none();
        }
        let reading = self.reads_open_commit(&key);
        let Some(source) = self.source_control_model_mut(&key) else {
            return Task::none();
        };
        let Some(commit) = source
            .history
            .iter()
            .find(|row| row.oid == oid)
            .cloned()
            .or_else(|| {
                source
                    .commit_changes
                    .as_ref()
                    .filter(|changes| changes.commit.oid == oid)
                    .map(|changes| changes.commit.clone())
            })
        else {
            return Task::none();
        };
        let parent = commit.parent.clone();
        source.close_commit(reading);
        source.commit_changes = Some(CommitChanges {
            visible_files: 200,
            commit,
            result: None,
        });
        let (generation, cancellation) = self.history_ui.begin_commit(&key);
        cosmic::task::future(async move {
            let worktree = key.canonical_path.clone();
            let revision = oid.clone();
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(
                    RepositoryRequest::CommitFiles {
                        worktree,
                        oid: revision,
                        parent,
                    },
                    &cancellation,
                )?
                .into_files()
            })
            .await
            .map_err(|error| format!("Commit reader failed: {error}"))
            .and_then(|result| result);
            Message::CommitUi(Action::Loaded {
                key,
                oid,
                generation,
                result,
            })
        })
    }

    /// Whether a pane shows a file of the commit `key`'s panel has open.
    pub(super) fn reads_open_commit(&self, key: &ActiveWorktreeKey) -> bool {
        let Some(open) = self
            .source_control_model(key)
            .and_then(|source| source.commit_changes.as_ref())
        else {
            return false;
        };
        self.cards.values().any(|card| {
            matches!(card, CardRuntime::Repository(runtime)
                if runtime.descriptor.worktree == key.canonical_path
                    && matches!(runtime.selected_diff_basis(), DiffBasis::CommitToParent { oid, .. }
                        if *oid == open.commit.oid))
        })
    }

    pub(super) fn update_commit_ui(&mut self, action: Action) -> Task<Message> {
        let Action::Loaded {
            key,
            oid,
            generation,
            result,
        } = action;
        if !self.history_ui.finish_commit(&key, generation) || !self.source_control_is_active(&key)
        {
            return Task::none();
        }
        if let Some(changes) = self
            .source_control_model_mut(&key)
            .and_then(|source| source.commit_changes.as_mut())
            && changes.commit.oid == oid
        {
            changes.result = Some(result);
        }
        Task::none()
    }

    pub(super) fn open_commit_file(
        &mut self,
        key: ActiveWorktreeKey,
        oid: Oid,
        path: RepoPath,
    ) -> Task<Message> {
        if self.modal_is_open() || !self.source_control_is_active(&key) {
            return Task::none();
        }
        let Some(changes) = self
            .source_control_model(&key)
            .and_then(|source| source.commit_changes.as_ref())
            .filter(|changes| changes.commit.oid == oid)
        else {
            return Task::none();
        };
        let Some(Ok(entries)) = &changes.result else {
            return Task::none();
        };
        let Some(entry) = entries.iter().find(|entry| entry.path == path) else {
            return Task::none();
        };
        let old_path = entry.old_path.clone();
        let basis = DiffBasis::CommitToParent {
            oid,
            parent: changes.commit.parent.clone(),
        };
        let opener = self.panel_opener();
        self.open_committed_file(key, path, old_path, basis, opener)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::CommitIdentity;

    fn fixture() -> (Cagents, ActiveWorktreeKey, Oid, Oid) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let key = ActiveWorktreeKey {
            project_id: crate::model::ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: "/repo".into(),
        };
        let first = Oid::parse_object("11".repeat(20)).unwrap();
        let second = Oid::parse_object("22".repeat(20)).unwrap();
        let author = CommitIdentity {
            name: "Author".into(),
            email: "author@example.invalid".into(),
            timestamp: 0,
            offset_minutes: 0,
        };
        let mut source = SourceControlModel::loading(key.clone());
        source.append_history(&[
            CommitSummary {
                oid: first.clone(),
                parents: vec![],
                author: author.clone(),
                committer: author.clone(),
                subject: "Root".into(),
                body: String::new(),
            },
            CommitSummary {
                oid: second.clone(),
                parents: vec![first.clone()],
                author: author.clone(),
                committer: author,
                subject: "Next".into(),
                body: String::new(),
            },
        ]);
        app.sidebar_model.source_control = Some(source);
        (app, key, first, second)
    }

    #[test]
    fn switching_commits_cancels_the_old_read_and_rejects_its_completion() {
        let (mut app, key, first, second) = fixture();
        drop(app.open_history_commit(key.clone(), first.clone()));
        let generation = app.history_ui.pending_commits[&key].generation;
        let cancellation = app.history_ui.pending_commits[&key].cancellation.clone();
        assert_eq!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .commit_changes
                .as_ref()
                .unwrap()
                .commit
                .parent,
            None
        );
        drop(app.open_history_commit(key.clone(), second.clone()));
        assert!(cancellation.is_cancelled());
        drop(app.update_commit_ui(Action::Loaded {
            key: key.clone(),
            oid: first.clone(),
            generation,
            result: Ok(vec![]),
        }));
        let changes = app
            .sidebar_model
            .source_control
            .as_ref()
            .unwrap()
            .commit_changes
            .as_ref()
            .unwrap();
        assert_eq!(changes.commit.oid, second);
        assert_eq!(changes.commit.parent, Some(first));
        assert!(changes.result.is_none());
        let generation = app.history_ui.pending_commits[&key].generation;
        drop(app.update_commit_ui(Action::Loaded {
            key,
            oid: second,
            generation,
            result: Ok(vec![]),
        }));
        assert!(matches!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .commit_changes
                .as_ref()
                .unwrap()
                .result,
            Some(Ok(_))
        ));
    }

    /// The commit a worktree was left showing is open again on return, once.
    #[test]
    fn an_open_commit_waits_for_its_worktree_to_be_shown_again() {
        let (mut app, key, first, _) = fixture();
        drop(app.open_history_commit(key.clone(), first.clone()));
        let generation = app.history_ui.generation;
        drop(app.update_commit_ui(Action::Loaded {
            key: key.clone(),
            oid: first.clone(),
            generation,
            result: Ok(vec![]),
        }));
        let left = app.sidebar_model.source_control.take().unwrap();
        app.inspector_sources
            .store_demoted(key.clone(), left, false);
        app.inspector_sources
            .retain_only(&std::collections::HashSet::new());

        let back = app.unread_source(&key).commit_changes.expect("open again");
        assert_eq!(back.commit.oid, first);
        assert!(app.unread_source(&key).commit_changes.is_none());
    }

    #[test]
    fn an_abandoned_history_error_cannot_replace_a_new_page_request() {
        let (mut app, key, head, _) = fixture();
        let old = app.history_ui.next_page_request_for(&key);
        app.history_ui.next_page_request_for(&key);
        let source = app.sidebar_model.source_control.as_mut().unwrap();
        source.head_oid = Some(head.to_string().into());
        source.mark_history_requested();
        drop(app.update(Message::SourceControlHistory {
            generation: old,
            key,
            page: 0,
            head,
            result: Err("abandoned request".into()),
        }));
        let source = app.sidebar_model.source_control.as_ref().unwrap();
        assert!(source.history_loading);
        assert!(source.history_error.is_none());
    }

    #[test]
    fn leaving_and_returning_to_the_same_commit_rejects_the_previous_read() {
        let (mut app, key, first, _) = fixture();
        drop(app.open_history_commit(key.clone(), first.clone()));
        let generation = app.history_ui.pending_commits[&key].generation;
        app.history_ui.cancel();
        drop(app.open_history_commit(key.clone(), first.clone()));
        drop(app.update_commit_ui(Action::Loaded {
            key,
            oid: first,
            generation,
            result: Err("obsolete failure".into()),
        }));
        assert!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .commit_changes
                .as_ref()
                .unwrap()
                .result
                .is_none()
        );
    }

    #[test]
    fn concurrent_primary_and_secondary_history_requests_are_isolated() {
        let (mut app, key_a, first, second) = fixture();
        let key_b = ActiveWorktreeKey {
            project_id: key_a.project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: "/repo-b".into(),
        };
        let mut source_b = app.sidebar_model.source_control.clone().unwrap();
        source_b.key = key_b.clone();
        app.inspector_sources.entries.insert(
            key_b.clone(),
            source_control_ui::SecondarySource {
                model: source_b,
                generation: 1,
                cancel: None,
                dirty: false,
                read_for: None,
            },
        );

        // Opening or closing a commit in secondary worktree B must not cancel
        // primary worktree A's in-flight commit read.
        drop(app.open_history_commit(key_a.clone(), first.clone()));
        let gen_a = app.history_ui.pending_commits[&key_a].generation;
        let cancel_a = app.history_ui.pending_commits[&key_a].cancellation.clone();

        drop(app.open_history_commit(key_b.clone(), second.clone()));
        let gen_b = app.history_ui.pending_commits[&key_b].generation;
        let cancel_b = app.history_ui.pending_commits[&key_b].cancellation.clone();
        assert!(!cancel_a.is_cancelled());
        assert_ne!(gen_a, gen_b);

        app.history_ui.cancel_commit(&key_b);
        assert!(cancel_b.is_cancelled());
        assert!(!cancel_a.is_cancelled());

        drop(app.update_commit_ui(Action::Loaded {
            key: key_a.clone(),
            oid: first,
            generation: gen_a,
            result: Ok(vec![]),
        }));
        assert!(matches!(
            app.sidebar_model
                .source_control
                .as_ref()
                .unwrap()
                .commit_changes
                .as_ref()
                .unwrap()
                .result,
            Some(Ok(_))
        ));

        // Page generations are globally monotonic and scoped per worktree so an
        // abandoned generation from one worktree cannot match another.
        let page_a = app.history_ui.next_page_request_for(&key_a);
        let page_b = app.history_ui.next_page_request_for(&key_b);
        assert_ne!(page_a, page_b);
        assert!(app.history_ui.accepts_page_for(&key_a, page_a));
        assert!(!app.history_ui.accepts_page_for(&key_b, page_a));
        assert!(app.history_ui.accepts_page_for(&key_b, page_b));
        assert!(!app.history_ui.accepts_page_for(&key_a, page_b));
    }
}
