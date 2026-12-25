//! Lazy, cancellable inspection of immutable commits from the history list.
use super::*;
use crate::repository::{DiffEntry, Oid};
use crate::sidebar::CommitChanges;

#[derive(Debug, Default)]
pub(super) struct State {
    generation: u64,
    page_generation: u64,
    secondary_page_generations: HashMap<ActiveWorktreeKey, u64>,
    cancellation: Option<CancellationToken>,
}

impl State {
    /// Which requests are current and whether one is under way, for the
    /// projection check: rebinding the source control cancels them.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "history {} page {} running {}",
            self.generation,
            self.page_generation,
            self.cancellation.is_some()
        )
    }

    pub(super) fn next_page_request(&mut self) -> u64 {
        self.page_generation = self.page_generation.wrapping_add(1);
        self.page_generation
    }

    pub(super) fn next_page_request_for(&mut self, key: &ActiveWorktreeKey) -> u64 {
        let next = self
            .secondary_page_generations
            .get(key)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        self.secondary_page_generations.insert(key.clone(), next);
        next
    }

    pub(super) fn accepts_page(&self, generation: u64) -> bool {
        self.page_generation == generation
    }

    pub(super) fn accepts_page_for(&self, key: &ActiveWorktreeKey, generation: u64) -> bool {
        self.accepts_page(generation)
            || self.secondary_page_generations.get(key) == Some(&generation)
    }

    pub(super) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.cancel();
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
        self.history_ui.cancel();
        let generation = self.history_ui.generation;
        let cancellation = CancellationToken::default();
        self.history_ui.cancellation = Some(cancellation.clone());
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
        if generation != self.history_ui.generation || !self.source_control_is_active(&key) {
            return Task::none();
        }
        self.history_ui.cancellation = None;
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
        let generation = app.history_ui.generation;
        let cancellation = app.history_ui.cancellation.clone().unwrap();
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
        let generation = app.history_ui.generation;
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
        app.inspector_sources.store_demoted(key.clone(), left);
        app.inspector_sources
            .retain_only(&std::collections::HashSet::new());

        let back = app.unread_source(&key).commit_changes.expect("open again");
        assert_eq!(back.commit.oid, first);
        assert!(app.unread_source(&key).commit_changes.is_none());
    }

    #[test]
    fn an_abandoned_history_error_cannot_replace_a_new_page_request() {
        let (mut app, key, head, _) = fixture();
        let old = app.history_ui.next_page_request();
        app.history_ui.next_page_request();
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
        let generation = app.history_ui.generation;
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
}
