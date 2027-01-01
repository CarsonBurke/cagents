//! Deleting many worktrees on one confirmation. What keeps each of them is
//! looked up once for all, their rows and repositories are read once, and what
//! became of them is told once, when the last is done.
use super::*;

/// Worktrees confirmed together, until each is gone or was kept.
#[derive(Debug, Default)]
pub(super) struct Batch {
    waiting: HashSet<WorktreeId>,
    gone: usize,
    /// Those that are still there.
    kept: Vec<Kept>,
    /// The repositories to read again once all are done.
    repositories: HashMap<PathBuf, ProjectId>,
}

#[derive(Debug)]
struct Kept {
    worktree: WorktreeId,
    /// Its name and why it stayed, unless a separate notice names the saved work.
    why: Option<String>,
    /// Whether its row says so: only that of a deletion that began does.
    on_row: bool,
}

impl Batch {
    /// Whether what becomes of `worktree` is told with the others.
    pub(super) fn holds(&self, worktree: Option<WorktreeId>) -> bool {
        worktree.is_some_and(|worktree| self.waiting.contains(&worktree))
    }

    /// Takes what became of a worktree of this batch.
    pub(super) fn finish(&mut self, target: &Target, outcome: Result<(), &Failure>) {
        let Some(id) = target.worktree.filter(|id| self.waiting.remove(id)) else {
            return;
        };
        match outcome {
            Ok(()) => self.gone += 1,
            Err(failure) => self.kept.push(Kept {
                worktree: id,
                why: (!failure.reason.contains(SNAPSHOT_REFS))
                    .then(|| format!("{}: {}", target.label, failure.reason)),
                on_row: true,
            }),
        }
    }

    /// Leaves out a kept worktree whose deletion the person asks for again.
    pub(super) fn retried(&mut self, worktree: WorktreeId) {
        self.kept.retain(|kept| kept.worktree != worktree);
    }

    /// Quote one reason the person can't see, keeping the rest of those in
    /// Details. A row can still say what went wrong on an earlier attempt.
    /// Returns `None` when nothing was deleted and every kept worktree already
    /// raised its own standalone saved-work notice.
    fn report(&self, app: &Cagents) -> Option<TransientNotice> {
        let count = candidates_selection_ui::worktrees;
        if self.kept.is_empty() {
            return Some(TransientNotice::success(
                Raised::Asked,
                format!("Deleted {}", count(self.gone)),
            ));
        }
        if self.gone == 0 && self.kept.iter().all(|kept| kept.why.is_none()) {
            return None;
        }
        let kept = count(self.kept.len());
        let mut summary = if self.gone == 0 {
            format!("Kept {kept}.")
        } else {
            format!("Deleted {}. Kept {kept}.", count(self.gone))
        };
        // Look at the list once even for a selection of thousands.
        let visible: HashSet<_> = if app.candidates_watched() {
            app.candidates_ui.deletion_rows_in_view().collect()
        } else {
            HashSet::new()
        };
        let mut hidden = self.kept.iter().filter_map(|kept| {
            let reason = kept.why.as_deref()?;
            let shown = kept.on_row
                && app
                    .project_ui
                    .deletions
                    .get(&kept.worktree)
                    .is_some_and(|deletion| visible.contains(deletion.target.path.as_path()));
            (!shown).then_some(reason)
        });
        let Some(first) = hidden.next() else {
            let on_rows = self.kept.iter().filter(|kept| kept.why.is_some()).count();
            if on_rows == 1 {
                summary.push_str(" Its row says why.");
            } else if on_rows > 1 {
                summary.push_str(" Their rows say why.");
            }
            return Some(TransientNotice::warning(Raised::Asked, summary));
        };
        summary.push(' ');
        summary.push_str(first);
        let notice = TransientNotice::warning(Raised::Asked, summary);
        let details: Vec<_> = hidden.collect();
        Some(if details.is_empty() {
            notice
        } else {
            notice.with_details(details.join("\n"))
        })
    }
}

/// What can keep worktrees from being deleted, looked up once for all of them.
pub(in crate::app) struct Survey<'a> {
    /// The listed ones, and whether their project is on another computer.
    listed: HashMap<WorktreeId, (&'a SidebarProject, &'a SidebarWorktree, bool)>,
    deleting: HashSet<&'a Path>,
    saving: Vec<&'a Path>,
    /// Where editors hold what a deletion would drop.
    unsaved: Vec<&'a Path>,
}

impl Cagents {
    pub(in crate::app) fn survey_worktree_deletions(&self) -> Survey<'_> {
        let projects = self.sidebar_model.projects.iter();
        Survey {
            listed: projects
                .flat_map(|project| {
                    let elsewhere = self.project_elsewhere(project.id);
                    (project.worktrees.iter())
                        .map(move |worktree| (worktree.id, (project, worktree, elsewhere)))
                })
                .collect(),
            deleting: (self.project_ui.running())
                .map(|target| target.path.as_path())
                .collect(),
            saving: self.saving_worktrees(),
            unsaved: self
                .cards
                .values()
                .filter_map(|runtime| match runtime {
                    CardRuntime::Repository(runtime)
                        if runtime.is_dirty() || runtime.blocks_navigation() =>
                    {
                        Some(runtime.descriptor.worktree.as_path())
                    }
                    _ => None,
                })
                .collect(),
        }
    }

    /// What keeps the worktree the person saw at `path` from being deleted
    /// with others, but for what its review says.
    pub(in crate::app) fn surveyed_blocker(
        &self,
        survey: &Survey<'_>,
        worktree: WorktreeId,
        path: &Path,
    ) -> Option<String> {
        if self.session.is_none() {
            return Some("cagents can't save right now, so nothing can be deleted safely.".into());
        }
        let Some((project, worktree, elsewhere)) = survey.listed.get(&worktree) else {
            return Some("The worktree is no longer open.".into());
        };
        if let Some(reason) = self.unreadable_deletion_blocker(project.id) {
            return Some(reason.into());
        }
        if worktree.path != path {
            return Some("The worktree changed. Try again once the project updates.".into());
        }
        if *elsewhere {
            return Some("It is on another computer.".into());
        }
        if is_within(&survey.deleting, path) {
            return Some("Worktree deletion is already in progress.".into());
        }
        listed_worktree_blocker(project, worktree, &survey.saving).or_else(|| {
            let unsaved = |editor: &&Path| editor.starts_with(path);
            survey
                .unsaved
                .iter()
                .any(unsaved)
                .then(|| "A file open in an editor has unsaved changes.".into())
        })
    }

    /// Deletes worktrees the person confirmed together, telling once what
    /// became of all of them, but for those that something keeps by now.
    pub(in crate::app) fn delete_worktrees_together(
        &mut self,
        confirmed: Vec<(candidates_selection_ui::Listed, Consent)>,
    ) -> Task<Message> {
        let survey = self.survey_worktree_deletions();
        let (mut going, mut kept) = (Vec::with_capacity(confirmed.len()), Vec::new());
        for ((project, worktree, path), consent) in confirmed {
            match self.surveyed_blocker(&survey, worktree, &path) {
                Some(blocker) => kept.push((worktree, path, blocker)),
                None => going.push((project, worktree, consent)),
            }
        }
        // Nobody weighs each of many, so an open candidate keeps its worktree.
        let cause = Cause::Dismissal(Vec::new());
        let mut started = Vec::with_capacity(going.len());
        for (project, worktree, consent) in going {
            let Some(target) = self.project_target(project, Some(worktree)) else {
                continue;
            };
            if let Some(capture) = self.register_worktree_deletion(&target, consent, cause.clone())
            {
                self.project_ui.batch.waiting.insert(worktree);
                (self.project_ui.batch.repositories).insert(target.repository.clone(), project);
                started.push((target, capture));
            }
        }
        for (worktree, path, blocker) in kept {
            let name = path.file_name().unwrap_or(path.as_os_str());
            let why = format!("{}: {blocker}", name.display());
            self.project_ui.batch.retried(worktree);
            self.project_ui.batch.kept.push(Kept {
                worktree,
                why: Some(why),
                on_row: false,
            });
        }
        if started.is_empty() {
            return self.settle_worktree_batch();
        }
        self.status = Some(TransientNotice::success(
            Raised::Asked,
            format!(
                "Deleting {}…",
                candidates_selection_ui::worktrees(started.len())
            ),
        ));
        self.sync_worktree_operation_rows();
        let tasks: Vec<_> = started
            .into_iter()
            .map(|(target, capture)| self.leave_and_delete_worktree(target, capture))
            .collect();
        Task::batch(tasks)
    }

    /// Once every worktree of a batch is done, says what became of them and
    /// reads their repositories again.
    pub(super) fn settle_worktree_batch(&mut self) -> Task<Message> {
        if !self.project_ui.batch.waiting.is_empty() {
            return Task::none();
        }
        let batch = std::mem::take(&mut self.project_ui.batch);
        if (batch.gone > 0 || !batch.kept.is_empty())
            && let Some(report) = batch.report(self)
        {
            // What was told of the last one, such as where its work went,
            // stands beside the report.
            if let Some(told) = self.status.replace(report) {
                self.notices.record(told);
            }
        }
        let reads: Vec<_> = batch
            .repositories
            .into_iter()
            .map(|(repository, project)| {
                self.repository_load_task(repository, Some(project), false)
            })
            .collect();
        Task::batch(reads)
    }
}
