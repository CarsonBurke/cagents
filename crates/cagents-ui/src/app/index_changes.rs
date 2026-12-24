//! Stage and unstage clicks, queued behind the worktree's running mutation.
//!
//! Clicks of one kind that wait together run as one Git command, and the
//! worktree is read again once, after the last of them.

use super::*;
use crate::repository::PathSelection;
use cosmic::app::Task;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IndexChangeKind {
    Stage,
    Unstage,
    /// Staging conflicted paths although conflict markers remain in them,
    /// which the user confirmed.
    MarkResolved,
}

impl IndexChangeKind {
    fn mutation(self) -> MutationKind {
        match self {
            Self::Stage | Self::MarkResolved => MutationKind::Stage,
            Self::Unstage => MutationKind::Unstage,
        }
    }
}

/// One Git command's worth of clicks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IndexChange {
    pub(super) kind: IndexChangeKind,
    /// What each click selected. No path is in two of them.
    pub(super) clicks: Vec<Vec<PathSelection>>,
    /// It has a conflicted path, which Git may refuse. It runs on its own, so
    /// that the refusal doesn't take other files' clicks with it.
    conflicted: bool,
}

impl IndexChange {
    fn joins(&self, next: &Self) -> bool {
        self.kind == next.kind
            && self.kind != IndexChangeKind::MarkResolved
            && !self.conflicted
            && !next.conflicted
    }

    fn selected(&self) -> impl Iterator<Item = &RepoPath> {
        self.clicks
            .iter()
            .flatten()
            .map(|selection| &selection.path)
    }
}

/// The index changes waiting for a worktree's running mutation.
#[derive(Debug, Clone, Default)]
pub(super) struct IndexQueue {
    waiting: VecDeque<IndexChange>,
    running: Option<IndexChange>,
    /// Everything clicked since the worktree was last idle.
    pub(super) clicks: Arc<sidebar::IndexClicks>,
    /// What went wrong with those that already ran.
    failed: Option<MutationReport>,
    /// The mutation that was running when the first of them was clicked,
    /// whose outcome is reported with theirs.
    pub(super) behind: Option<MutationKind>,
    /// Git refused one of them over conflict markers, and the person is being
    /// asked about it rather than told.
    pub(super) questioned: bool,
}

impl IndexQueue {
    fn click(&mut self, change: &IndexChange) {
        Arc::make_mut(&mut self.clicks).extend(
            change.kind == IndexChangeKind::Unstage,
            change.selected().cloned(),
        );
    }

    fn push(&mut self, change: IndexChange) {
        match self.waiting.back_mut() {
            Some(last) if last.joins(&change) => {
                let known: HashSet<_> = last.selected().cloned().collect();
                for mut click in change.clicks {
                    click.retain(|selection| !known.contains(&selection.path));
                    if !click.is_empty() {
                        last.clicks.push(click);
                    }
                }
            }
            _ => self.waiting.push_back(change),
        }
    }

    /// Settles the change that ran, and gives what is left to say of it.
    ///
    /// Git does all of a request or none of it, so one path it refuses, such
    /// as a file deleted since, would take every click made with it. Each of
    /// those then runs by itself.
    fn settle(&mut self, report: Option<MutationReport>) -> Option<MutationReport> {
        let Some(change) = self.running.take() else {
            return report;
        };
        let refused = report.as_ref()?.refused;
        if refused && change.clicks.len() > 1 {
            for click in change.clicks.into_iter().rev() {
                self.waiting.push_front(IndexChange {
                    kind: change.kind,
                    clicks: vec![click],
                    conflicted: change.conflicted,
                });
            }
            return None;
        }
        Arc::make_mut(&mut self.clicks)
            .remove(change.kind == IndexChangeKind::Unstage, change.selected());
        report
    }
}

/// What a stage refused for conflict markers in `paths` says where it can't
/// ask whether to mark them resolved.
pub(super) fn markers_remain(paths: &[RepoPath]) -> String {
    match paths {
        [path] => format!(
            "{} still has conflict markers. Stage it in the Changes panel to mark it resolved.",
            path.display()
        ),
        paths => format!(
            "{} still have conflict markers. Stage them in the Changes panel to mark them resolved.",
            paths
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

impl Cagents {
    /// Whether the index changes running in `key` were held back by a command
    /// that waits on a remote, which can take minutes.
    pub(super) fn waited_on_remote(&self, key: &ActiveWorktreeKey) -> bool {
        self.source_control_mutations
            .get(&key.canonical_path)
            .and_then(|mutation| mutation.queue.behind)
            .is_some_and(MutationKind::runs_long)
    }

    /// Notes that `operation` in `key` ends in a question, having staged
    /// nothing.
    pub(super) fn index_change_questioned(
        &mut self,
        key: &ActiveWorktreeKey,
        operation: uuid::Uuid,
    ) {
        if let Some(running) = self
            .source_control_mutations
            .get_mut(&key.canonical_path)
            .filter(|running| running.id == operation)
        {
            running.queue.questioned = true;
        }
    }

    /// Stages or unstages `selection`, now or behind the mutation that is
    /// running.
    pub(super) fn change_index(
        &mut self,
        key: ActiveWorktreeKey,
        kind: IndexChangeKind,
        selection: Vec<PathSelection>,
    ) -> Task<Message> {
        let conflicted = self.source_control_model(&key).is_some_and(|source| {
            selection
                .iter()
                .any(|selection| source.is_conflicted(&selection.path))
        });
        let change = IndexChange {
            kind,
            clicks: vec![selection],
            conflicted,
        };
        let queues = self.stages_from_open(&key) && !self.folder_scope(&key);
        if let Some(running) = self
            .source_control_mutations
            .get_mut(&key.canonical_path)
            .filter(|running| queues && running.kind.queues_index_changes())
        {
            running.queue.behind.get_or_insert(running.kind);
            running.queue.click(&change);
            running.queue.push(change);
            self.show_mutation(&key.canonical_path);
            return Task::none();
        }
        let Some(operation) = self.begin_mutation(&key, kind.mutation(), None) else {
            return Task::none();
        };
        if let Some(running) = self.source_control_mutations.get_mut(&key.canonical_path) {
            running.queue.click(&change);
            running.queue.running = Some(change.clone());
        }
        self.show_mutation(&key.canonical_path);
        self.run_index_change(key, operation, change)
    }

    fn run_index_change(
        &self,
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        IndexChange { kind, clicks, .. }: IndexChange,
    ) -> Task<Message> {
        let selection: Vec<_> = clicks.into_iter().flatten().collect();
        let worktree = key.canonical_path.clone();
        let (action, request) = match kind {
            IndexChangeKind::Stage => return Self::stage_task(key, operation, selection),
            IndexChangeKind::MarkResolved => (
                MutationOperation::MarkResolved,
                RepositoryRequest::StageWithConflictMarkers(StageRequest {
                    worktree,
                    selection,
                }),
            ),
            IndexChangeKind::Unstage => (
                MutationOperation::Unstage,
                RepositoryRequest::Unstage(UnstageRequest {
                    worktree,
                    selection,
                }),
            ),
        };
        self.mutation_task(key, operation, action, request, move |reply| {
            (
                mutation_report(action, reply.and_then(RepositoryReply::into_mutation)),
                false,
            )
        })
    }

    /// Hands the worktree from the mutation that ended with `report` to the
    /// next queued index change, if there is one. Otherwise gives the report
    /// of everything that ran.
    pub(super) fn next_index_change(
        &mut self,
        key: &ActiveWorktreeKey,
        report: Option<MutationReport>,
    ) -> Result<Task<Message>, Option<MutationReport>> {
        let Some(running) = self.source_control_mutations.get_mut(&key.canonical_path) else {
            return Err(report);
        };
        let report = running.queue.settle(report);
        let report = match (running.queue.failed.take(), report) {
            (Some(earlier), Some(later)) => Some(earlier.and(later)),
            (earlier, later) => earlier.or(later),
        };
        let Some(next) = running.queue.waiting.pop_front() else {
            self.show_mutation(&key.canonical_path);
            return Err(report);
        };
        running.queue.failed = report;
        running.queue.running = Some(next.clone());
        running.id = uuid::Uuid::new_v4();
        running.kind = next.kind.mutation();
        running.wait = sidebar::MutationWait::Brief;
        running.cancellation = CancellationToken::default();
        let operation = running.id;
        self.show_mutation(&key.canonical_path);
        Ok(self.run_index_change(key.clone(), operation, next))
    }
}

#[cfg(test)]
#[path = "index_changes/tests.rs"]
mod tests;
