use super::shared_views::RetainedEditorBlocker;
use super::*;
use crate::{
    repository::{BranchComparison, HeadState, Oid, ValidatedRefName},
    repository_widget::{DiffBasisRefusal, DiffKeyboard, DiffStart},
    sidebar::{
        BranchChanges, BranchChangesModel, ReviewEntry, ReviewFile, ReviewPosition, ReviewScope,
    },
};
use std::sync::Arc;

/// The fixed shortcut that stages or unstages, which a diff's header action
/// answers to.
const STAGE_SHORTCUT: &str = "Stage / unstage the open file";
/// How soon after a press another is still part of the same double click, and
/// not meant for what the first one brought up.
pub(super) const DOUBLE_PRESS: Duration = Duration::from_millis(400);

/// A "Save and stage" waiting on its save: what to stage when the save
/// lands, and where to go next.
#[derive(Debug)]
pub(super) struct StageAfterSave {
    key: ActiveWorktreeKey,
    selection: PathSelection,
    next: Option<(ActiveWorktreeKey, ReviewScope, ReviewFile)>,
}

/// A file to stage or unstage once Git can.
pub(super) struct HeldStage {
    card: CardId,
    stage: bool,
    at: StageAfterSave,
}

impl HeldStage {
    pub(super) fn key(&self) -> &ActiveWorktreeKey {
        &self.at.key
    }

    /// Whether it stages the file, rather than unstages it.
    pub(super) fn stages(&self) -> bool {
        self.stage
    }

    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.at.key == other.at.key && self.at.selection.path == other.at.selection.path
    }
}

/// A comparison to open in a pane, as a row of Source control names it.
#[derive(Debug, Clone)]
pub(super) enum Comparison {
    Working {
        key: ActiveWorktreeKey,
        path: RepoPath,
        area: ChangeArea,
        opener: Option<CardId>,
    },
    Committed {
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
        stash: bool,
        opener: Option<CardId>,
    },
}

/// What the list a diff's header steps through holds, for its tooltip.
fn review_scope_words(scope: &ReviewScope) -> &'static str {
    match scope {
        ReviewScope::Changes(ChangeArea::Staged) => "staged changes",
        ReviewScope::Changes(ChangeArea::Unstaged) => "unstaged changes",
        ReviewScope::Changes(ChangeArea::Untracked) => "untracked files",
        ReviewScope::Changes(ChangeArea::Conflict) => "conflicted files",
        ReviewScope::Branch => "files the branch changes",
        ReviewScope::Commit(_) => "files the commit changes",
    }
}

/// The branch checked out in `source`, or `None` for a detached `HEAD`.
fn head_branch(source: &SourceControlModel) -> Option<&str> {
    match &source.head {
        HeadState::Branch { name, .. } => Some(name),
        HeadState::Unborn { .. } | HeadState::Detached { .. } | HeadState::Unknown => None,
    }
}

/// What to say of a comparison that isn't of what the list beside it holds:
/// briefly, and in full.
fn comparison_state(
    runtime: &RepositoryRuntime,
    source: Option<&SourceControlModel>,
) -> Option<(&'static str, &'static str)> {
    if runtime.search_failed() {
        return Some((
            "Not checked",
            "Git couldn’t say where this change went, so it may be out of date",
        ));
    }
    let shown = runtime.selected_diff_basis();
    if runtime.reviewed_basis() != shown {
        return Some(match shown {
            DiffBasis::HeadToIndex => ("Staged", "This shows the file’s staged changes now"),
            DiffBasis::IndexToWorktree => {
                ("Unstaged", "This shows the file’s unstaged changes now")
            }
            _ if runtime.followed_commit_is_gone() => (
                "Not on this branch",
                "The commit this change was in isn’t on the branch that’s checked out",
            ),
            _ => ("Committed", "This change is committed now"),
        });
    }
    match (shown, source.map(|source| &source.branch_changes)) {
        (DiffBasis::MergeBaseToHead { base_ref, .. }, Some(BranchChanges::Ready(branch)))
            if branch.base_ref == *base_ref
                && branch.basis() != *shown
                && !runtime.resolves_comparison() =>
        {
            Some((
                "Not the latest",
                "This isn’t the latest comparison of the branch",
            ))
        }
        (
            DiffBasis::MergeBaseToHead { base_ref, .. },
            Some(BranchChanges::Error {
                base_ref: failed, ..
            }),
        ) if failed == base_ref && !runtime.resolves_comparison() => Some((
            "Not checked",
            "The branch couldn’t be compared again, so this may be out of date",
        )),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    key: ActiveWorktreeKey,
    /// The branch checked out, or `None` for a detached `HEAD`.
    branch: Option<String>,
    head: Oid,
    base_ref: ValidatedRefName,
    base_oid: Option<Oid>,
}

#[derive(Debug)]
struct Pending {
    generation: u64,
    identity: Identity,
    cancellation: CancellationToken,
}

#[derive(Debug, Default)]
pub(super) struct State {
    generation: u64,
    pending: HashMap<ActiveWorktreeKey, Pending>,
    /// The comparison last read of each worktree whose changes are loaded.
    cached: HashMap<ActiveWorktreeKey, (Identity, Arc<BranchChangesModel>)>,
    /// The branch last read in each worktree and its comparison, which the
    /// panes showing it go on from once the branch has moved. A rebase
    /// detaches `HEAD` meanwhile.
    named: HashMap<ActiveWorktreeKey, (String, DiffBasis)>,
}

impl State {
    /// Which comparisons are under way, for the projection check: leaving a
    /// worktree cancels its own comparison without disturbing open secondary
    /// inspectors.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "branch {} pending {}",
            self.generation,
            super::projection_oracle::sorted_entries(
                self.pending
                    .iter()
                    .map(|(key, pending)| (key, (pending.generation, &pending.identity)))
            ),
        )
    }

    pub(super) fn is_pending(&self, key: &ActiveWorktreeKey) -> bool {
        self.pending.contains_key(key)
    }

    fn cancel(&mut self) {
        for (_, pending) in self.pending.drain() {
            pending.cancellation.cancel();
        }
    }

    fn cancel_for(&mut self, key: &ActiveWorktreeKey) {
        if let Some(pending) = self.pending.remove(key) {
            pending.cancellation.cancel();
        }
    }

    pub(super) fn retain_only(&mut self, active: &HashSet<ActiveWorktreeKey>) {
        let drop_pending: Vec<ActiveWorktreeKey> = self
            .pending
            .keys()
            .filter(|key| !active.contains(*key))
            .cloned()
            .collect();
        for key in drop_pending {
            self.cancel_for(&key);
        }
        self.cached.retain(|key, _| active.contains(key));
    }

    /// Drops what is kept of a deleted worktree.
    pub(super) fn forget_worktree(&mut self, worktree: crate::model::WorktreeId) {
        self.cached.retain(|key, _| key.worktree_id != worktree);
        self.named.retain(|key, _| key.worktree_id != worktree);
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
        generation: u64,
        identity: Identity,
        result: Result<Box<BranchComparison>, String>,
    },
    /// The comparison in this pane has nothing left to read and nothing has
    /// the keyboard, or `None` where the person has put it somewhere.
    DiffFinished(Option<CardId>),
}

/// Whether the checked-out branch is `base` itself, or the local branch of
/// the same name that tracks it (or tracks nothing): what it changed since it
/// left `base` is then either nothing or only what it hasn't pushed, which
/// the push control already counts. A feature branch started from
/// `origin/main` tracks it too, under its own name, and keeps its view.
fn is_comparison_base(snapshot: &RepositorySnapshot, base: &ValidatedRefName) -> bool {
    let Some(head) = snapshot.local_refs.iter().find(|record| record.head) else {
        return false;
    };
    head.name == *base
        || snapshot
            .remote_refs
            .iter()
            .find(|remote| remote.name == *base)
            .is_some_and(|remote| {
                head.name.short_name() == remote.branch
                    && head
                        .upstream
                        .as_ref()
                        .is_none_or(|upstream| upstream == base)
            })
}

fn comparison_identity(
    key: ActiveWorktreeKey,
    snapshot: &RepositorySnapshot,
    primary_branch: Option<&str>,
) -> Result<Identity, BranchChanges> {
    let unavailable = BranchChanges::Unavailable;
    let head = match &snapshot.status.head {
        HeadState::Branch { oid, .. } | HeadState::Detached { oid } => {
            Oid::parse_object(oid.clone()).map_err(|_| unavailable("HEAD could not be read."))?
        }
        HeadState::Unborn { .. } => return Err(unavailable("No commits yet.")),
        HeadState::Unknown => return Err(unavailable("HEAD could not be read.")),
    };
    let branch = match &snapshot.status.head {
        HeadState::Branch { name, .. } => Some(name.clone()),
        _ => None,
    };
    let base_ref = snapshot
        .comparison_base()
        .cloned()
        .or_else(|| {
            // Sidebar branch labels are shortened; only a matching real local ref
            // may turn a known primary-worktree branch back into a revision.
            let branch = primary_branch?;
            snapshot
                .local_refs
                .iter()
                .find(|record| record.name.short_name() == branch || record.name.as_str() == branch)
                .map(|record| record.name.clone())
        })
        .ok_or(unavailable(
            "No default or primary-worktree branch is known.",
        ))?;
    if is_comparison_base(snapshot, &base_ref) {
        return Err(BranchChanges::OnBase);
    }
    let base_oid = snapshot
        .local_refs
        .iter()
        .find(|record| record.name == base_ref)
        .map(|record| record.oid.clone())
        .or_else(|| {
            snapshot
                .remote_refs
                .iter()
                .find(|record| record.name == base_ref)
                .map(|record| record.oid.clone())
        });
    Ok(Identity {
        key,
        branch,
        head,
        base_ref,
        base_oid,
    })
}

/// What a comparison of the file `name` waits for before it can open beside or
/// in place of its editor, if `refusal` ends by itself. `blocker` is what keeps
/// the editor from being put away, for a comparison that needs a pane of its
/// own.
fn comparison_waits_for(
    name: &str,
    refusal: DiffBasisRefusal,
    blocker: Option<RetainedEditorBlocker>,
) -> Option<String> {
    let when = match refusal {
        DiffBasisRefusal::Saving => "is saved",
        // Its Git status is still being read.
        DiffBasisRefusal::Refreshing | DiffBasisRefusal::NotListed => "is up to date",
        DiffBasisRefusal::NoComparisons | DiffBasisRefusal::Renamed => match blocker? {
            RetainedEditorBlocker::Saving => "is saved",
            RetainedEditorBlocker::PendingWork => "has loaded",
            _ => return None,
        },
    };
    Some(format!("The comparison will open once {name} {when}."))
}

/// Why a comparison of the file `name` can't take the place of its editor, and
/// what to do about it: neither can sit beside the buffer, so what holds the
/// buffer open is what to settle. A clean pane is routed normally.
fn comparison_refused(name: &str, blocker: Option<RetainedEditorBlocker>) -> String {
    match blocker {
        Some(RetainedEditorBlocker::Recovery) => {
            format!("Choose Retry file recovery for {name}, then open this comparison again")
        }
        Some(RetainedEditorBlocker::Durability) => {
            format!(
                "The last save of {name} isn't confirmed. Retry it or reload the file, then open this comparison again"
            )
        }
        _ => format!("Save or discard your changes to {name} to open this comparison"),
    }
}

impl Cagents {
    /// Local files/status are already published before this independent task
    /// starts. The per-worktree cache retains immutable presentation rows
    /// across ordinary status refreshes without cloning the file list.
    pub(super) fn refresh_branch_changes(
        &mut self,
        snapshot: &RepositorySnapshot,
    ) -> Task<Message> {
        let Some(key) = self.sidebar_state.active_worktree().cloned() else {
            return Task::none();
        };
        if !self.source_control_is_bound(&key) {
            return Task::none();
        }
        self.refresh_branch_changes_for(&key, snapshot)
    }

    /// Refreshes the branch comparison for any active worktree (the primary
    /// bound panel or an open secondary inspector).
    pub(super) fn refresh_branch_changes_for(
        &mut self,
        key: &ActiveWorktreeKey,
        snapshot: &RepositorySnapshot,
    ) -> Task<Message> {
        if !self.source_control_is_active(key) {
            return Task::none();
        }
        let primary_branch = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.id == key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|worktree| project.is_primary_worktree(&worktree.path))
            })
            .filter(|worktree| !worktree.detached)
            .and_then(|worktree| worktree.branch.as_deref());
        let identity = match comparison_identity(key.clone(), snapshot, primary_branch) {
            Ok(identity) => identity,
            Err(changes) => {
                self.branch_ui.cancel_for(key);
                if let Some(source) = self.source_control_model_mut(key) {
                    source.branch_changes = changes;
                }
                return Task::none();
            }
        };
        if identity.base_oid.is_some()
            && let Some((cached, model)) = self.branch_ui.cached.get(key)
            && cached == &identity
        {
            let model = Arc::clone(model);
            self.branch_ui.cancel_for(key);
            if let Some(source) = self.source_control_model_mut(key) {
                source.branch_changes = BranchChanges::Ready(model);
            }
            return Task::none();
        }
        if let Some(source) = self.source_control_model_mut(key) {
            source.branch_changes = BranchChanges::Loading(identity.base_ref.clone());
        }
        if self
            .branch_ui
            .pending
            .get(key)
            .is_some_and(|pending| pending.identity == identity)
        {
            return Task::none();
        }
        self.branch_ui.cancel_for(key);
        self.branch_ui.generation = self.branch_ui.generation.wrapping_add(1);
        let generation = self.branch_ui.generation;
        let cancellation = CancellationToken::default();
        self.branch_ui.pending.insert(
            key.clone(),
            Pending {
                generation,
                identity: identity.clone(),
                cancellation: cancellation.clone(),
            },
        );
        cosmic::task::future(async move {
            let worktree = identity.key.canonical_path.clone();
            let base_ref = identity.base_ref.clone();
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(
                    RepositoryRequest::BranchComparison { worktree, base_ref },
                    &cancellation,
                )?
                .into_branch_comparison()
            })
            .await
            .map_err(|error| format!("branch comparison reader join failed: {error}"))
            .and_then(|result| result);
            Message::BranchUi(Action::Loaded {
                generation,
                identity,
                result: result.map(Box::new),
            })
        })
    }

    /// Shows Changes in place of a Branch view that turned out to be empty.
    pub(super) fn leave_empty_branch(&mut self) {
        if let Some(source) = self.sidebar_model.source_control.as_ref() {
            self.sidebar_state.leave_empty_branch(source);
        }
    }

    pub(super) fn update_branch_ui(&mut self, action: Action) -> Task<Message> {
        let (generation, identity, result) = match action {
            Action::Loaded {
                generation,
                identity,
                result,
            } => (generation, identity, result),
            Action::DiffFinished(card) => {
                return card.map_or_else(Task::none, |card| self.leave_finished_diff(card));
            }
        };
        let current = self
            .branch_ui
            .pending
            .get(&identity.key)
            .is_some_and(|pending| {
                pending.generation == generation && pending.identity == identity
            });
        if !current {
            return Task::none();
        }
        self.branch_ui.pending.remove(&identity.key);
        let ready = self
            .source_control_model(&identity.key)
            .is_some_and(|source| {
                source.key == identity.key
                    && matches!(source.data_state, sidebar::SidebarDataState::Ready)
                    && source.head_oid.as_deref() == Some(identity.head.as_str())
            });
        if !ready {
            return Task::none();
        }
        match result.map(|comparison| *comparison) {
            Ok(comparison)
                if comparison.head == identity.head
                    && comparison.base_ref == identity.base_ref
                    && identity
                        .base_oid
                        .as_ref()
                        .is_none_or(|base| *base == comparison.base_oid) =>
            {
                let model = Arc::new(BranchChangesModel::new(comparison));
                if let Some(source) = self.source_control_model_mut(&identity.key) {
                    source.branch_changes = BranchChanges::Ready(Arc::clone(&model));
                }
                let follow = self.follow_branch(&identity, &model);
                let key = identity.key.clone();
                self.branch_ui
                    .cached
                    .insert(identity.key.clone(), (identity, model));
                self.leave_empty_branch();
                // Changes asked for while only the branch had any wait for it.
                let reviewed = self.review_read_changes(&key);
                Task::batch([follow, reviewed])
            }
            Ok(_) => {
                // A ref moved between status and the independent Git request.
                // Never cache the new range under the old snapshot's identity.
                if let Some(source) = self.source_control_model_mut(&identity.key) {
                    source.branch_changes = BranchChanges::Unavailable("Branch moved; refreshing…");
                }
                self.reload_source_control(&identity.key)
            }
            Err(message) => {
                if let Some(source) = self.source_control_model_mut(&identity.key) {
                    source.branch_changes = BranchChanges::Error {
                        base_ref: identity.base_ref,
                        message,
                    };
                }
                self.review_read_changes(&identity.key)
            }
        }
    }

    /// Has the panes that compare a file of the branch, as it was last read,
    /// go on to `model`, on the line being read. One whose file the branch no
    /// longer changes, or of a branch that isn't checked out any more, stays
    /// where it is, and its header says so.
    fn follow_branch(&mut self, identity: &Identity, model: &BranchChangesModel) -> Task<Message> {
        let Some(name) = identity.branch.clone() else {
            return Task::none();
        };
        let basis = model.basis();
        let key = &identity.key;
        let Some((before, shown)) =
            (self.branch_ui.named).insert(key.clone(), (name.clone(), basis.clone()))
        else {
            return Task::none();
        };
        let same_base = matches!(&shown, DiffBasis::MergeBaseToHead { base_ref, .. }
            if *base_ref == model.base_ref);
        if before != name || !same_base || shown == basis {
            return Task::none();
        }
        let follow = self.cards.iter_mut().filter_map(|(card, runtime)| {
            let CardRuntime::Repository(runtime) = runtime else {
                return None;
            };
            if runtime.descriptor.worktree != key.canonical_path {
                return None;
            }
            let path = runtime.selected_path()?;
            let row = (model.rows.iter()).find(|row| row.entry.path.as_path() == path)?;
            let old_path = (row.entry.old_path.as_ref()).map(|path| path.as_path().to_owned());
            runtime
                .follow_committed(*card, &shown, basis.clone(), old_path)
                .map(repository_task)
        });
        Task::batch(follow.collect::<Vec<_>>())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_branch_file(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        base_ref: ValidatedRefName,
        head: Oid,
        merge_base: Oid,
    ) -> Task<Message> {
        if self.modal_is_open() || !self.source_control_is_active(&key) {
            return Task::none();
        }
        let current = self.source_control_model(&key).is_some_and(|source| {
            source.key == key && matches!(&source.branch_changes, BranchChanges::Ready(branch)
                if branch.base_ref == base_ref && branch.head == head && branch.merge_base == merge_base
                    && branch.rows.iter().any(|row| row.entry.path == path && row.entry.old_path == old_path))
        });
        if !current {
            return Task::none();
        }
        let opener = self.panel_opener();
        self.open_committed_file(
            key,
            path,
            old_path,
            DiffBasis::MergeBaseToHead {
                base_ref,
                head,
                merge_base,
            },
            opener,
        )
    }

    pub(super) fn open_committed_file(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
        opener: Option<CardId>,
    ) -> Task<Message> {
        self.open_committed_comparison(key, path, old_path, basis, opener)
            .0
    }

    /// [`Self::open_committed_file`], and the pane it opens in unless it is
    /// refused.
    pub(super) fn open_committed_comparison(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
        opener: Option<CardId>,
    ) -> (Task<Message>, Option<CardId>) {
        self.open_committed_or_stash_comparison(key, path, old_path, basis, false, opener)
    }

    /// Opens a comparison of a stash's file, preserving stash identity if
    /// the press has to wait on the file's editor before opening.
    pub(super) fn open_stash_comparison(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
        opener: Option<CardId>,
    ) -> (Task<Message>, Option<CardId>) {
        self.open_committed_or_stash_comparison(key, path, old_path, basis, true, opener)
    }

    fn open_committed_or_stash_comparison(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
        stash: bool,
        opener: Option<CardId>,
    ) -> (Task<Message>, Option<CardId>) {
        let comparison = Comparison::Committed {
            key: key.clone(),
            path: path.clone(),
            old_path: old_path.clone(),
            basis: basis.clone(),
            stash,
            opener,
        };
        let stash_oid = if stash {
            match &basis {
                DiffBasis::CommitToParent { oid, .. } => Some(oid.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (task, card) = self.open_diff_card(
            comparison,
            key,
            path.clone(),
            basis.clone(),
            sits_beside_editor(old_path.as_ref()),
            opener,
            move |card| RepositoryAction::OpenCommittedFile {
                card,
                path,
                old_path,
                basis,
            },
        );
        if let Some(oid) = stash_oid
            && let Some(CardRuntime::Repository(runtime)) =
                card.and_then(|card| self.cards.get_mut(&card))
        {
            runtime.note_stash(oid);
        }
        (task, card)
    }

    pub(super) fn open_working_change(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        area: crate::repository::ChangeArea,
        opener: Option<CardId>,
    ) -> Task<Message> {
        self.open_working_comparison(key, path, area, opener).0
    }

    /// Opens `comparison`, and says in which pane unless it is refused or
    /// waits.
    pub(super) fn open_comparison(
        &mut self,
        comparison: Comparison,
    ) -> (Task<Message>, Option<CardId>) {
        match comparison {
            Comparison::Working {
                key,
                path,
                area,
                opener,
            } => self.open_working_comparison(key, path, area, opener),
            Comparison::Committed {
                key,
                path,
                old_path,
                basis,
                stash,
                opener,
            } => {
                self.open_committed_or_stash_comparison(key, path, old_path, basis, stash, opener)
            }
        }
    }

    /// Whether `comparison` still waits for the editor of its file.
    pub(super) fn comparison_waits(&self, comparison: &Comparison) -> bool {
        let (key, path, basis, in_place, opener) = match comparison {
            Comparison::Working {
                key,
                path,
                area,
                opener,
            } => {
                let Some((_, basis)) = self
                    .source_control_model(key)
                    .and_then(|source| source.working_diff_target(path, *area))
                else {
                    return false;
                };
                (key, path, basis, true, opener)
            }
            Comparison::Committed {
                key,
                path,
                old_path,
                basis,
                stash: _,
                opener,
            } => {
                let beside = sits_beside_editor(old_path.as_ref());
                (key, path, basis.clone(), beside, opener)
            }
        };
        self.repository_editing(&key.canonical_path, path.as_path(), *opener)
            .is_some_and(|card| {
                self.comparison_refusal(card, &basis, in_place)
                    .is_some_and(|refusal| {
                        comparison_waits_for("", refusal, self.retained_editor_blocker(card))
                            .is_some()
                    })
            })
    }

    /// Why the pane `card`, which edits a file, can't show its comparison
    /// with `basis` now. `in_place` says whether it could beside the buffer.
    fn comparison_refusal(
        &self,
        card: CardId,
        basis: &DiffBasis,
        in_place: bool,
    ) -> Option<DiffBasisRefusal> {
        match self.cards.get(&card) {
            Some(CardRuntime::Repository(runtime)) if in_place => runtime.diff_basis_refusal(basis),
            Some(CardRuntime::Repository(runtime)) => Some(runtime.renamed_comparison_refusal()),
            _ => Some(DiffBasisRefusal::NoComparisons),
        }
    }

    /// [`Self::open_working_change`], and the pane it opens in unless it is
    /// refused.
    pub(super) fn open_working_comparison(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        area: crate::repository::ChangeArea,
        opener: Option<CardId>,
    ) -> (Task<Message>, Option<CardId>) {
        if self.modal_is_open() || !self.source_control_is_active(&key) {
            return (Task::none(), None);
        }
        let Some((file, basis)) = self
            .source_control_model(&key)
            .and_then(|source| source.working_diff_target(&path, area))
        else {
            return (Task::none(), None);
        };
        let origin = path.as_path().to_owned();
        if area == ChangeArea::Conflict
            && let Some(card) = self.repository_editing(&key.canonical_path, path.as_path(), opener)
            && let Some(action) = match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) if runtime.has_conflicted_document() => {
                    Some(if runtime.can_edit_conflicts() {
                        RepositoryAction::EditConflicts { card }
                    } else {
                        RepositoryAction::ApplyMarkdownMode {
                            card,
                            preview: false,
                        }
                    })
                }
                _ => None,
            }
        {
            self.pending_panel_open = None;
            self.input_focus.reviewed = None;
            let focus = self.reveal_repository_pane(card, opener);
            self.note_comparison_opener(card, path.as_path(), &basis, opener);
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                runtime.review_origins.insert(origin, area);
            }
            return (
                Task::batch([focus, cosmic::task::message(Message::Repository(action))]),
                Some(card),
            );
        }
        let comparison = Comparison::Working {
            key: key.clone(),
            path: path.clone(),
            area,
            opener,
        };
        let (task, card) = self.open_diff_card(
            comparison,
            key,
            path,
            basis.clone(),
            true,
            opener,
            move |card| RepositoryAction::OpenWorkingDiff { card, file, basis },
        );
        if let Some(CardRuntime::Repository(runtime)) =
            card.and_then(|card| self.cards.get_mut(&card))
        {
            runtime.review_origins.insert(origin, area);
        }
        (task, card)
    }

    /// The list `card`'s comparison steps through, and where its file is in
    /// it: the Changes group the file is in or was opened from, the branch's
    /// changes, or the commit's files, as the source-control panel lists them.
    /// `None` while the pane shows something other than a comparison.
    pub(super) fn review_position(
        &self,
        card: CardId,
    ) -> Option<(ActiveWorktreeKey, ReviewScope, ReviewPosition<'_>)> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        if !runtime.shows_diff() {
            return None;
        }
        self.review_position_as(runtime, runtime.reviewed_basis())
    }

    /// Where `runtime`'s file is among those compared as `basis` is.
    fn review_position_as(
        &self,
        runtime: &RepositoryRuntime,
        basis: &DiffBasis,
    ) -> Option<(ActiveWorktreeKey, ReviewScope, ReviewPosition<'_>)> {
        let source = self.source_control_for_worktree(&runtime.descriptor.worktree)?;
        let selected = runtime.selected_path()?;
        let path = RepoPath::parse(selected).ok()?;
        let scope = match basis {
            DiffBasis::HeadToIndex => ReviewScope::Changes(ChangeArea::Staged),
            DiffBasis::IndexToWorktree => {
                let holds = |area: ChangeArea| {
                    source
                        .group(area)
                        .is_some_and(|group| group.rows().iter().any(|row| row.entry.path == path))
                };
                let origin = runtime
                    .review_origins
                    .get(selected)
                    .copied()
                    .filter(|area| *area != ChangeArea::Staged);
                let area = origin
                    .filter(|area| holds(*area))
                    .or_else(|| {
                        [
                            ChangeArea::Conflict,
                            ChangeArea::Unstaged,
                            ChangeArea::Untracked,
                        ]
                        .into_iter()
                        .find(|area| holds(*area))
                    })
                    .or(origin)
                    .unwrap_or(ChangeArea::Unstaged);
                ReviewScope::Changes(area)
            }
            DiffBasis::CommitToParent { oid, .. } => ReviewScope::Commit(oid.clone()),
            DiffBasis::MergeBaseToHead { base_ref, .. } => {
                // The commits may have moved on; the files are found by name.
                let branch = self
                    .listed_branch(source)
                    .filter(|branch| branch.base_ref == *base_ref)?;
                let position = branch.review_position(&path);
                return Some((source.key.clone(), ReviewScope::Branch, position));
            }
            DiffBasis::PullRequest { .. } | DiffBasis::PullRequestSince { .. } => return None,
        };
        let position = source.review_position(&scope, &path)?;
        Some((source.key.clone(), scope, position))
    }

    /// The branch's changes, or those last read while they are read again
    /// after a commit or can't be. A worktree the panel isn't on is compared
    /// again only once it is, so its branch keeps those until then.
    pub(super) fn listed_branch<'a>(
        &'a self,
        source: &'a SourceControlModel,
    ) -> Option<&'a BranchChangesModel> {
        let cached = self.branch_ui.cached.get(&source.key);
        match &source.branch_changes {
            BranchChanges::Ready(branch) => return Some(branch),
            BranchChanges::Loading(_) | BranchChanges::Error { .. } => cached,
            BranchChanges::Unavailable(_) if !self.source_control_is_bound(&source.key) => cached
                .filter(|(compared, _)| {
                    compared.branch.is_some() && compared.branch.as_deref() == head_branch(source)
                }),
            BranchChanges::Unavailable(_) | BranchChanges::OnBase => None,
        }
        .map(|(_, branch)| branch.as_ref())
    }

    /// Notes that the row of `path` in the panel in `opener` has just opened
    /// its comparison, now in the focused pane. One opened with the pointer
    /// leaves nothing to go back to: the keyboard was not on the row. Nor
    /// does one a chat's View changes opened, whose inspector has no rows.
    pub(super) fn note_review_opener(&mut self, opener: Option<CardId>, path: &RepoPath) {
        let opener = opener.filter(|opener| {
            !crate::interaction::pointer_pressed_last() && self.inspects_checkout(*opener)
        });
        self.set_review_opener(opener, path);
    }

    fn set_review_opener(&mut self, opener: Option<CardId>, path: &RepoPath) {
        self.input_focus.reviewed =
            self.workspace
                .focused()
                .zip(opener)
                .map(|(card, opener)| keyboard_focus::Reviewed {
                    card,
                    paths: vec![path.clone()],
                    opener,
                    edit: None,
                });
    }

    /// Notes that `edit`, a card in the transcript of `chat`, has just opened
    /// its comparison, now in the focused pane. The pointer opens it for
    /// someone reading the transcript too, so that leaves a place to go back
    /// to as well.
    pub(super) fn note_edit_opener(&mut self, chat: CardId, edit: chat_ui::OpenedEdit) {
        let Some(card) = self.workspace.focused() else {
            return;
        };
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return;
        };
        let Some(path) = runtime
            .opened_from
            .as_ref()
            .filter(|from| from.chat == chat)
            .and_then(|from| RepoPath::parse(&from.file).ok())
        else {
            return;
        };
        self.input_focus.reviewed = Some(keyboard_focus::Reviewed {
            card,
            paths: vec![path.clone()],
            opener: chat,
            edit: Some(keyboard_focus::ReviewedEdit {
                path,
                opened: edit,
                places: None,
            }),
        });
    }

    /// The pane whose panel the comparison `card` shows was opened from with
    /// the keyboard, or the chat it was opened from by an edit card. That goes
    /// for every comparison stepped to from it, also once its reader goes back
    /// through them. A file opened there since, or the same one to edit, was
    /// not, so Escape in it stays there; so does Escape in a file whose change
    /// has gone, which the pane shows to edit.
    pub(super) fn review_opener(&self, card: CardId) -> Option<CardId> {
        let reviewed = self
            .input_focus
            .reviewed
            .as_ref()
            .filter(|reviewed| reviewed.card == card)?;
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let shown = runtime.selected_path()?;
        (runtime.shows_diff() && reviewed.paths.iter().any(|path| path.as_path() == shown))
            .then_some(reviewed.opener)
    }

    /// The chat with the edit card that the comparison `card` shows was opened
    /// from, or stepped to from, while it shows the transcript with that edit.
    fn edit_opener(&self, card: CardId) -> Option<CardId> {
        self.edit_opener_if(card, chat_ui::Runtime::shows_transcript_of)
    }

    /// The chat that closing the comparison `card` brings back to the edit
    /// card it was opened from. Nobody asks for the edit by closing, so a
    /// reader who has carried on in the chat since stays where they are;
    /// Escape and Back do ask for it.
    pub(super) fn edit_to_close_to(&self, card: CardId) -> Option<CardId> {
        self.edit_opener_if(card, chat_ui::Runtime::is_still_at)
    }

    fn edit_opener_if(
        &self,
        card: CardId,
        holds: fn(&chat_ui::Runtime, &chat_ui::OpenedEdit) -> bool,
    ) -> Option<CardId> {
        let chat = self.review_opener(card)?;
        let edit = self.input_focus.reviewed.as_ref()?.edit.as_ref()?;
        matches!(self.cards.get(&chat), Some(CardRuntime::Chat(runtime))
            if holds(runtime, &edit.opened))
        .then_some(chat)
    }

    /// Whether `card` shows the very comparison an edit card opened, which
    /// leaves the chat as the place before it. One stepped to since has that
    /// comparison before it, and so has the same file where its reader came to
    /// it again from another.
    pub(super) fn is_back_to_edit_card(&self, card: CardId) -> bool {
        self.edit_opener(card).is_some()
            && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if (self.input_focus.reviewed.as_ref())
                .and_then(|reviewed| reviewed.edit.as_ref())
                .is_some_and(|edit| {
                    runtime.selected_path() == Some(edit.path.as_path())
                        && edit.places.is_none_or(|places| runtime.places_behind() <= places)
                }))
    }

    /// Goes back to the edit card the focused comparison was opened from, and
    /// to where its chat was being read. The comparison stays open.
    pub(super) fn return_to_edit_card(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let chat = self.edit_opener(card)?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let update = self.workspace.focus(chat).ok()?;
        // The card takes the keyboard rather than the message box. A chat yet
        // to be mounted has no card to take it, so the strip's request stays.
        if self
            .workspace
            .visibility(chat)
            .is_some_and(VisibilityClass::is_mounted)
        {
            self.workspace.discard_widget_focus_request(chat);
        }
        let viewport = self.apply_viewport(update, true, DurableChange::None);
        // Where the card is no longer drawn the message box keeps the keyboard,
        // and a second Escape must not stop the agent.
        self.rest_after_answer_key(chat);
        let pane =
            iced::widget::operation::focus(self.card_keyboard_focus(chat)).map(cosmic::Action::App);
        let edit = self.show_opened_edit(chat);
        Some(Task::batch([viewport, pane.chain(edit)]))
    }

    /// Brings the reader of `chat`, which has the keyboard, back to the edit
    /// card they opened the comparison noted last from.
    pub(super) fn show_opened_edit(&mut self, chat: CardId) -> Task<Message> {
        self.input_focus
            .reviewed
            .take()
            .and_then(|reviewed| reviewed.edit)
            .map_or_else(Task::none, |edit| self.return_to_edit(chat, edit.opened))
    }

    /// Moves the keyboard on once the diff's text that had it has left the
    /// screen: back into the text where the pane shows some again, as after a
    /// step to another file, or else to the pane. A file with nothing left to
    /// read gives it to the row it was opened from.
    pub(super) fn settle_diff_keyboard(&mut self) -> Task<Message> {
        let focused = self.workspace.focused();
        for (card, runtime) in &self.cards {
            if focused != Some(*card)
                && let CardRuntime::Repository(runtime) = runtime
            {
                runtime.release_diff_keyboard();
            }
        }
        let Some(card) = focused.filter(|card| self.card_holds_keyboard(*card)) else {
            return Task::none();
        };
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let text = repository_widget::diff_focus_id(card);
        match runtime.settle_diff_keyboard() {
            None => Task::none(),
            Some(DiffKeyboard::Text) => {
                workspace_widget::focus_after_loading(self.card_header_widget_id(card), text)
                    .map(cosmic::Action::App)
            }
            // The person may have chosen a control while Git was answering.
            Some(DiffKeyboard::Finished) if self.row_opener(card).is_some() => {
                workspace_widget::offer_focus(
                    [text.clone(), text],
                    self.card_keyboard_focus(card),
                    Message::BranchUi(Action::DiffFinished(Some(card))),
                    Message::BranchUi(Action::DiffFinished(None)),
                )
                .map(cosmic::Action::App)
            }
            Some(DiffKeyboard::Finished | DiffKeyboard::Pane) => {
                workspace_widget::focus_if_unheld(self.card_keyboard_focus(card))
                    .map(cosmic::Action::App)
            }
        }
    }

    /// Goes back to the row the comparison in `card` was opened from, now
    /// that it has nothing left to read and nothing has the keyboard.
    fn leave_finished_diff(&mut self, card: CardId) -> Task<Message> {
        if self.workspace.focused() != Some(card) || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        let shows_text = matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if runtime.diff_focus_target(card).is_some());
        let row = if shows_text {
            None
        } else {
            self.return_to_review_row()
        };
        row.unwrap_or_else(|| {
            workspace_widget::focus_if_unheld(self.card_keyboard_focus(card))
                .map(cosmic::Action::App)
        })
    }

    /// The pane whose list the comparison `card` shows was opened from. Not a
    /// chat with an edit card, which its reader goes back to only by asking.
    pub(super) fn row_opener(&self, card: CardId) -> Option<CardId> {
        self.review_opener(card).filter(|_| {
            (self.input_focus.reviewed.as_ref()).is_some_and(|reviewed| reviewed.edit.is_none())
        })
    }

    /// Gives the keyboard back to what the focused comparison was opened from:
    /// an edit card in a chat, or the row of the file it shows now, which
    /// stepping through the list may have changed, under **Staged** once it
    /// compares what was staged. Until the pane has read that a file left its
    /// list, the row that took its place there. `None` where there is no such
    /// row, or the chat shows another transcript than the one with the edit.
    pub(super) fn return_to_review_row(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        if self.edit_opener(card).is_some() {
            return self.return_to_edit_card();
        }
        let opener = self.row_opener(card)?;
        // The list may have stepped aside for the comparison; see
        // `reveal_repository_pane`. One the person closed stays closed.
        let aside =
            self.pane_inspectors.is_deferred(opener) && !self.pane_inspectors.is_open(opener);
        if self.pane_content_inputs_blocked(card)
            || !(aside || self.pane_inspectors.is_open(opener))
        {
            return None;
        }
        let (key, scope, position) = self.review_row(card)?;
        let path = position.current()?.path.clone();
        let update = self.workspace.focus(opener).ok()?;
        // The row takes the keyboard rather than the pane's own control, which
        // has it only while the list draws no such row.
        self.workspace.discard_widget_focus_request(opener);
        self.input_focus.reviewed = None;
        let viewport = self.apply_viewport(update, true, DurableChange::None);
        let uncover = aside
            .then(|| self.uncover_inspector(opener))
            .flatten()
            .unwrap_or_else(Task::none);
        let pane = iced::widget::operation::focus(self.card_keyboard_focus(opener))
            .map(cosmic::Action::App);
        let row = sidebar::focus_review_row(
            pane_inspector::card_sections_id(opener),
            &key,
            &scope,
            &path,
        )
        .map(cosmic::Action::App);
        Some(Task::batch([viewport, uncover, pane, row]))
    }

    /// The list with the row of the file `card` compares, and where it is in
    /// it. An agent's staging moves the row to **Staged**, though stepping
    /// goes on through the list the file was opened from.
    fn review_row(
        &self,
        card: CardId,
    ) -> Option<(ActiveWorktreeKey, ReviewScope, ReviewPosition<'_>)> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let source = self.source_control_for_worktree(&runtime.descriptor.worktree)?;
        // The panel may have gone back from the commit since.
        let drawn = |scope: &ReviewScope| match scope {
            ReviewScope::Commit(oid) => {
                (source.commit_changes.as_ref()).is_some_and(|changes| changes.commit.oid == *oid)
            }
            _ => true,
        };
        self.review_position_as(runtime, runtime.selected_diff_basis())
            .filter(|(_, scope, position)| position.at.is_ok() && drawn(scope))
            .or_else(|| self.review_position(card))
            .filter(|(_, scope, _)| drawn(scope))
    }

    /// Has the comparison of `path` being opened in `card`, if one is, start
    /// at `start`.
    pub(super) fn start_comparison_at(
        &mut self,
        card: Option<CardId>,
        path: &RepoPath,
        start: DiffStart,
    ) {
        if let Some(CardRuntime::Repository(runtime)) =
            card.and_then(|card| self.cards.get_mut(&card))
        {
            runtime.open_at(path.as_path().to_owned(), start);
        }
    }

    /// The file the next change is in, or with `forward` false the one
    /// before, once `card`'s has none left that way.
    pub(super) fn file_past_changes(
        &self,
        card: CardId,
        forward: bool,
    ) -> Option<(ActiveWorktreeKey, ReviewScope, ReviewFile)> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        if !runtime.ends_changes(forward) || runtime.blocks_navigation() {
            return None;
        }
        let (key, scope, position) = self.review_position(card)?;
        let (scope, file) = self.review_neighbor(&key, &scope, &position, forward)?;
        Some((key, scope, file))
    }

    /// Whether the next change, or with `forward` false the one before, is in
    /// another file than the one `card` shows.
    pub(super) fn goes_past_changes(&self, card: CardId, forward: bool) -> bool {
        match self.cards.get(&card) {
            Some(CardRuntime::PullRequests(pane)) => {
                pane.review.goes_past_changes(&pane.runtime, forward)
            }
            _ => self.file_past_changes(card, forward).is_some(),
        }
    }

    /// Goes on from the last change of `card`'s file to the first of the next
    /// file, or back from its first to the last of the one before. `None`
    /// while the file has another change to go to, and at the list's ends.
    pub(super) fn step_past_changes(
        &mut self,
        card: CardId,
        forward: bool,
    ) -> Option<Task<Message>> {
        if matches!(self.cards.get(&card), Some(CardRuntime::PullRequests(_))) {
            // The review knows its files, and what is being written on them.
            let action = if forward {
                pull_request_review::Action::NextChange
            } else {
                pull_request_review::Action::PreviousChange
            };
            return self
                .goes_past_changes(card, forward)
                .then(|| self.apply_pull_request_review(card, action));
        }
        let (key, scope, file) = self.file_past_changes(card, forward)?;
        self.review_advanced = None;
        let path = file.path.clone();
        let (open, opened) = self.go_to_review_file(key, scope, file, card);
        self.start_comparison_at(
            opened,
            &path,
            if forward {
                DiffStart::FirstChange
            } else {
                DiffStart::LastChange
            },
        );
        Some(open)
    }

    /// Opens the first file there is to review in `card`, which shows none:
    /// what isn't staged yet, then what is, then what the branch changes.
    pub(super) fn open_first_review_file(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let Some(source) = self.source_control_for_worktree(&runtime.descriptor.worktree) else {
            return Task::none();
        };
        let changed = [
            ChangeArea::Conflict,
            ChangeArea::Unstaged,
            ChangeArea::Untracked,
            ChangeArea::Staged,
        ]
        .into_iter()
        .find_map(|area| {
            let row = source.group(area)?.listed().next()?;
            Some((ReviewScope::Changes(area), ReviewEntry::from(&row.entry)))
        });
        let first = changed.or_else(|| {
            let row = self.listed_branch(source)?.listed().next()?;
            Some((ReviewScope::Branch, ReviewEntry::from(&row.entry)))
        });
        let Some((scope, file)) = first else {
            return Task::none();
        };
        let (key, file) = (source.key.clone(), file.into());
        self.go_to_review_file(key, scope, file, card).0
    }

    /// Opens the file before or after `card`'s in its review list, in the
    /// same pane, and marks it in the panel as a click on its row would. It
    /// stays part of the review the pane was opened for.
    pub(super) fn step_review_file(&mut self, card: CardId, forward: bool) -> Task<Message> {
        let Some((key, scope, position)) = self.review_position(card) else {
            return Task::none();
        };
        let Some((scope, file)) = self.review_neighbor(&key, &scope, &position, forward) else {
            return Task::none();
        };
        self.review_advanced = None;
        self.go_to_review_file(key, scope, file, card).0
    }

    /// The file before or after a pane's in what it reviews. New files come
    /// after the changed ones: they are the rest of what there is to stage.
    fn review_neighbor(
        &self,
        key: &ActiveWorktreeKey,
        scope: &ReviewScope,
        position: &ReviewPosition<'_>,
        forward: bool,
    ) -> Option<(ReviewScope, ReviewFile)> {
        if let Some(file) = position.neighbor(forward) {
            return Some((scope.clone(), file.into()));
        }
        let area = match (scope, forward) {
            (ReviewScope::Changes(ChangeArea::Unstaged), true) => ChangeArea::Untracked,
            (ReviewScope::Changes(ChangeArea::Untracked), false) => ChangeArea::Unstaged,
            _ => return None,
        };
        let mut listed = self.source_control_model(key)?.group(area)?.listed();
        let row = if forward {
            listed.next()
        } else {
            listed.last()
        }?;
        Some((
            ReviewScope::Changes(area),
            ReviewEntry::from(&row.entry).into(),
        ))
    }

    /// Opens another file of the review `card` was opened for, which it stays
    /// part of.
    fn go_to_review_file(
        &mut self,
        key: ActiveWorktreeKey,
        scope: ReviewScope,
        file: ReviewFile,
        card: CardId,
    ) -> (Task<Message>, Option<CardId>) {
        let path = file.path.clone();
        // A step repeated before the pane has shown the last one goes to the
        // same file, which is noted already.
        let opener = self.review_opener(card).or_else(|| {
            self.input_focus
                .reviewed
                .as_ref()
                .filter(|reviewed| reviewed.card == card && reviewed.paths.last() == Some(&path))
                .map(|reviewed| reviewed.opener)
        });
        let steps_from_edit = self.is_back_to_edit_card(card);
        let mut before = self.input_focus.reviewed.take();
        if steps_from_edit
            && let Some(edit) = before.as_mut().and_then(|before| before.edit.as_mut())
            && let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card)
        {
            edit.places = Some(runtime.places_behind());
        }
        let opened = self.open_review_file(key, scope, file, card);
        self.set_review_opener(opener, &path);
        if let Some(reviewed) = &mut self.input_focus.reviewed
            && let Some(mut before) = before
        {
            before.paths.retain(|earlier| *earlier != path);
            before.paths.push(path);
            reviewed.paths = before.paths;
            reviewed.edit = before.edit;
        }
        opened
    }

    /// Whether `card`'s diff offers to stage or unstage its file.
    pub(super) fn finishes_file(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
            if !runtime.resolves_comparison()
                && matches!(
                    runtime.selected_diff_basis(),
                    DiffBasis::IndexToWorktree | DiffBasis::HeadToIndex
                )
                && self
                    .source_control_for_worktree(&runtime.descriptor.worktree)
                    .is_some())
    }

    /// The header a pane's diff shows: where its file is among the changes
    /// it steps through, and staging it.
    pub(super) fn diff_review(
        &self,
        card: CardId,
        chords: &crate::shortcut_hints::EditorChords,
    ) -> repository_widget::DiffReview<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return repository_widget::DiffReview::default();
        };
        let review = self.review_position(card);
        let modal_open = self.modal_is_open();
        let stepper = review.as_ref().and_then(|(key, scope, position)| {
            let count = position.files.len();
            let [previous, next] =
                [false, true].map(|forward| self.review_neighbor(key, scope, position, forward));
            if count == 0 && previous.is_none() && next.is_none() {
                return None;
            }
            let list = review_scope_words(scope);
            let (label, mut description) = match position.at {
                Ok(index) => (
                    format!("{}/{count}", index + 1),
                    format!("File {} of {count} {list}", index + 1),
                ),
                Err(_) => (
                    format!("{count} left"),
                    format!("This file is no longer among the {count} {list}"),
                ),
            };
            let blocked = runtime.blocks_navigation();
            if blocked {
                description.push_str(". Save or discard your edits to move to another file");
            }
            let step = |to: Option<_>, forward: bool| {
                to.filter(|_| !blocked && !modal_open)
                    .map(|_| Message::ReviewStepFile { card, forward })
            };
            Some(repository_widget::FileStepper {
                position: label,
                description,
                previous: step(previous, false),
                next: step(next, true),
                previous_chord: chords.previous_file.clone(),
                next_chord: chords.next_file.clone(),
            })
        });
        let source = self.source_control_for_worktree(&runtime.descriptor.worktree);
        let note = comparison_state(runtime, source)
            .map(|(label, description)| repository_widget::ComparisonNote { label, description });
        let source = source.filter(|_| !runtime.resolves_comparison());
        // An agent that staged the file being read leaves the button as it
        // was, with nothing to do: a press meant to stage must not unstage.
        let shown = runtime.selected_diff_basis();
        let offered = if shown.is_immutable() {
            shown
        } else {
            runtime.reviewed_basis()
        };
        let stage = match (offered, source) {
            (DiffBasis::IndexToWorktree, Some(_)) => true,
            (DiffBasis::HeadToIndex, Some(_)) => false,
            _ => {
                return repository_widget::DiffReview {
                    stepper,
                    action: None,
                    note,
                    files: [false; 2],
                };
            }
        };
        let conflict = matches!(
            review,
            Some((_, ReviewScope::Changes(ChangeArea::Conflict), _))
        );
        let save_first = stage && runtime.is_dirty();
        let (label, short) = if !stage {
            ("Unstage file", "Unstage")
        } else if save_first {
            // The button stays as wide as it was: its tooltip says that
            // staging saves the edits first.
            ("Save and stage", "Stage")
        } else if conflict {
            ("Mark resolved", "Mark resolved")
        } else {
            ("Stage file", "Stage")
        };
        let disabled_reason = if source.is_some_and(|source| !source.accepts_index_changes()) {
            Some("Waiting for Git to finish the last change")
        } else if let Some(reason) = runtime.followed_refusal() {
            Some(reason)
        } else if runtime.is_saving() {
            Some("Waiting for the save to finish")
        } else if save_first {
            (!saves_as_read(runtime)).then_some("Resolve the file's save problem first")
        } else if runtime.is_dirty() {
            Some("Save or discard your edits first")
        } else if runtime.blocks_navigation() {
            Some("Resolve the file's save problem first")
        } else if !runtime.subject_has_changes(!stage) {
            Some(if stage {
                "This file has no unstaged changes"
            } else {
                "This file has no staged changes"
            })
        } else if !runtime.shows_comparison() {
            Some("Waiting for the file's changes to load")
        } else if runtime.selected_staging_selection(stage).is_none() {
            Some("Waiting for the file's Git status to refresh")
        } else {
            None
        };
        let message = (disabled_reason.is_none() && !modal_open)
            .then_some(Message::ReviewFinishFile { card });
        repository_widget::DiffReview {
            stepper,
            action: Some(repository_widget::ReviewAction {
                label,
                short,
                message,
                disabled_reason: disabled_reason.map(str::to_owned),
                chord: crate::shortcut_hints::fixed_chord(STAGE_SHORTCUT).map(str::to_owned),
            }),
            note,
            files: [false; 2],
        }
    }

    /// Stages or unstages the file `card`'s diff compares, as its header's
    /// action does, then goes on to the next file in its list. After the last
    /// one the pane stays, and says so. A file with unsaved edits is saved
    /// first and staged once the save lands. A conflicted file stays on
    /// screen, as marking it resolved may first ask about its markers.
    pub(super) fn finish_review_file(&mut self, card: CardId) -> Task<Message> {
        // The second press of a double click was meant for the file before.
        if self.modal_is_open()
            || self
                .review_advanced
                .is_some_and(|at| at.elapsed() < DOUBLE_PRESS)
        {
            return Task::none();
        }
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if !runtime.shows_comparison() || runtime.reviewed_basis() != runtime.selected_diff_basis()
        {
            return Task::none();
        }
        let stage = match runtime.selected_diff_basis() {
            DiffBasis::IndexToWorktree => true,
            DiffBasis::HeadToIndex => false,
            _ => return Task::none(),
        };
        let Some(key) = self
            .source_control_for_worktree(&runtime.descriptor.worktree)
            .filter(|source| source.accepts_index_changes())
            .map(|source| source.key.clone())
        else {
            return Task::none();
        };
        let review = self.review_position(card);
        let next = review.and_then(|(key, scope, position)| {
            if scope == ReviewScope::Changes(ChangeArea::Conflict) {
                return None;
            }
            let (scope, file) = self.review_neighbor(&key, &scope, &position, true)?;
            Some((key, scope, file))
        });
        if stage && runtime.is_dirty() {
            let Some(selection) = saves_as_read(runtime)
                .then(|| runtime.subject_selection(true))
                .flatten()
            else {
                return Task::none();
            };
            self.stage_after_save.insert(
                card,
                StageAfterSave {
                    key,
                    selection,
                    next,
                },
            );
            let save = self.dispatch(Message::Repository(RepositoryAction::Save {
                card,
                overwrite: false,
            }));
            // A save that didn't start must not have a later one stage it.
            if !matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime)) if runtime.is_saving())
            {
                self.stage_after_save.remove(&card);
            }
            return save;
        }
        let Some(selection) = runtime.selected_staging_selection(stage) else {
            return Task::none();
        };
        self.stage_and_advance(card, stage, key, selection, next)
    }

    /// Runs the stage the header asked for, then opens the next file. The
    /// selection was taken from the file on screen before anything moved.
    fn stage_and_advance(
        &mut self,
        card: CardId,
        stage: bool,
        key: ActiveWorktreeKey,
        selection: PathSelection,
        next: Option<(ActiveWorktreeKey, ReviewScope, ReviewFile)>,
    ) -> Task<Message> {
        // Behind a commit or a pull that has started since it waits, and the
        // file stays where it was, on screen.
        if self.index_change_waits(&key) {
            let name = selection.path.as_path().file_name().map_or_else(
                || selection.path.to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            let change = if stage { "staged" } else { "unstaged" };
            self.hold_press(
                held_press::Press::Stage(HeldStage {
                    card,
                    stage,
                    at: StageAfterSave {
                        key,
                        selection,
                        next,
                    },
                }),
                format!("{name} will be {change} once Git is free."),
            );
            return Task::none();
        }
        let selection = vec![selection];
        // For the last file, and for one whose successor can't be opened.
        if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
            runtime.keep_comparison();
        }
        self.review_advanced = Some(Instant::now());
        let staging = self.dispatch(Message::Sidebar(if stage {
            SidebarAction::Stage { key, selection }
        } else {
            SidebarAction::Unstage { key, selection }
        }));
        let advance = match next {
            Some((key, scope, file)) => self.go_to_review_file(key, scope, file, card).0,
            None => Task::none(),
        };
        Task::batch([staging, advance])
    }

    /// Stages the file a "Save and stage" saved, now that the save has
    /// finished, and goes on to the next one. Unless the save `landed`, the
    /// file is left unstaged, with its edits and the failure on screen: on
    /// disk is then what someone else wrote.
    pub(super) fn stage_after_save_finished(
        &mut self,
        card: CardId,
        landed: bool,
    ) -> Task<Message> {
        // An answer that isn't of the save it waits for leaves a conflict.
        let landed = landed
            && matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                if !runtime.is_saving() && !runtime.has_save_conflict());
        let Some(StageAfterSave {
            key,
            selection,
            next,
        }) = self.stage_after_save.remove(&card)
        else {
            return Task::none();
        };
        if !landed {
            return Task::none();
        }
        self.stage_held(HeldStage {
            card,
            stage: true,
            at: StageAfterSave {
                key,
                selection,
                next,
            },
        })
    }

    /// Stages or unstages a file that waited, and goes on to the next one if
    /// its pane still shows it.
    pub(super) fn stage_held(&mut self, held: HeldStage) -> Task<Message> {
        let HeldStage {
            card,
            stage,
            at:
                StageAfterSave {
                    key,
                    selection,
                    next,
                },
        } = held;
        // What was typed since, or a file opened since, stays on screen.
        let next = next.filter(|_| {
            matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                if !runtime.blocks_navigation()
                    && runtime.subject_selection(stage).as_ref() == Some(&selection))
        });
        self.stage_and_advance(card, stage, key, selection, next)
    }

    /// Whether staging in `key`'s worktree has to wait for the Git command
    /// running there. Behind most it queues instead.
    pub(super) fn index_change_waits(&self, key: &ActiveWorktreeKey) -> bool {
        self.source_control_mutations
            .get(&key.canonical_path)
            .is_some_and(|running| !running.kind.queues_index_changes())
            || self
                .source_control_model(key)
                .is_some_and(|source| !source.accepts_index_changes())
    }

    fn open_review_file(
        &mut self,
        key: ActiveWorktreeKey,
        scope: ReviewScope,
        file: ReviewFile,
        card: CardId,
    ) -> (Task<Message>, Option<CardId>) {
        let ReviewFile { path, old_path } = file;
        match scope {
            ReviewScope::Changes(area) => {
                self.sidebar_state.apply(&SidebarAction::OpenChange {
                    key: key.clone(),
                    path: path.clone(),
                    area,
                });
                self.open_working_comparison(key, path, area, Some(card))
            }
            ReviewScope::Commit(oid) => {
                let Some(parent) = self
                    .source_control_model(&key)
                    .and_then(|source| source.commit_files(&oid))
                    .map(|changes| changes.commit.parent.clone())
                else {
                    return (Task::none(), None);
                };
                self.sidebar_state.apply(&SidebarAction::OpenCommitFile {
                    key: key.clone(),
                    oid: oid.clone(),
                    path: path.clone(),
                });
                self.open_committed_comparison(
                    key,
                    path,
                    old_path,
                    DiffBasis::CommitToParent { oid, parent },
                    Some(card),
                )
            }
            ReviewScope::Branch => {
                let Some(branch) = self
                    .source_control_model(&key)
                    .and_then(|source| self.listed_branch(source))
                else {
                    return (Task::none(), None);
                };
                let (base_ref, head, merge_base) = (
                    branch.base_ref.clone(),
                    branch.head.clone(),
                    branch.merge_base.clone(),
                );
                self.sidebar_state.apply(&SidebarAction::OpenBranchFile {
                    key: key.clone(),
                    path: path.clone(),
                    old_path: old_path.clone(),
                    base_ref: base_ref.clone(),
                    head: head.clone(),
                    merge_base: merge_base.clone(),
                });
                self.open_committed_comparison(
                    key,
                    path,
                    old_path,
                    DiffBasis::MergeBaseToHead {
                        base_ref,
                        head,
                        merge_base,
                    },
                    Some(card),
                )
            }
        }
    }

    /// Opens a comparison of `path` in a repository browser that can take it.
    ///
    /// A browser holding unsaved work on `path` itself is focused instead of
    /// opening a second, stale copy of that file. It switches to `basis` in
    /// place when it can (`in_place` says whether its own comparison would be
    /// faithful), as its toolbar would, comparing the live buffer. Otherwise
    /// `comparison`, which this opens, waits if the editor is only busy, or the
    /// notice says why it did not open. Any other comparison
    /// opens where [`Self::repository_panel_destination`] places a row opened
    /// from `opener`: beside it, never in a browser further along the strip.
    #[allow(clippy::too_many_arguments)]
    fn open_diff_card(
        &mut self,
        comparison: Comparison,
        key: ActiveWorktreeKey,
        path: RepoPath,
        basis: DiffBasis,
        in_place: bool,
        opener: Option<CardId>,
        open: impl FnOnce(CardId) -> RepositoryAction,
    ) -> (Task<Message>, Option<CardId>) {
        // A historical path may be deleted, renamed, or never exist in the
        // working file list. Do not park behind or emit OpenFile/RefreshFiles.
        self.pending_panel_open = None;
        self.input_focus.reviewed = None;
        crate::ui_trace::opening("comparison shown");
        if let Some(card) = self.repository_editing(&key.canonical_path, path.as_path(), opener) {
            let focus = self.focus_pane_for(card, opener);
            let Some(refusal) = self.comparison_refusal(card, &basis, in_place) else {
                self.note_comparison_opener(card, path.as_path(), &basis, opener);
                let show = Message::Repository(RepositoryAction::ApplyDiffBasis { card, basis });
                return (
                    Task::batch([focus, cosmic::task::message(show)]),
                    Some(card),
                );
            };
            let name = path.as_path().file_name().map_or_else(
                || path.to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            let blocker = self.retained_editor_blocker(card);
            if let Some(waits) = comparison_waits_for(&name, refusal, blocker) {
                let focused = self.workspace.focused();
                self.hold_press(
                    held_press::Press::Compare {
                        comparison,
                        focused,
                    },
                    waits,
                );
            } else {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    comparison_refused(&name, blocker),
                ));
            }
            return (focus, None);
        }
        let (card, prepare) =
            match self.repository_panel_destination(&key.canonical_path, path.as_path(), opener) {
                Some(card) => (card, self.reveal_repository_pane(card, opener)),
                None => self.add_repository_card(
                    key.project_id,
                    key.canonical_path.clone(),
                    key.canonical_path.clone(),
                    opener,
                ),
            };
        self.note_comparison_opener(card, path.as_path(), &basis, opener);
        let open = cosmic::task::message(Message::Repository(open(card)));
        (Task::batch([prepare, open]), Some(card))
    }

    /// Records in `card` which chat the comparison of `path` it is about to
    /// show was opened from, for questions about its lines. A file opened
    /// from `card` itself, as stepping through a review does, is still that
    /// review, so the chat stays, unless it is of another commit: that is the
    /// person looking through the history.
    fn note_comparison_opener(
        &mut self,
        card: CardId,
        path: &Path,
        basis: &DiffBasis,
        opener: Option<CardId>,
    ) {
        let from_chat =
            opener.filter(|opener| matches!(self.cards.get(opener), Some(CardRuntime::Chat(_))));
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        runtime.opened_from = if opener == Some(card) {
            let same_commit = commit_of(runtime.reviewed_basis()) == commit_of(basis);
            // The pane may not show yet what the press before opened.
            let shown = runtime.selected_path();
            runtime
                .opened_from
                .as_ref()
                .filter(|from| {
                    same_commit && (from.file == path || shown == Some(from.file.as_path()))
                })
                .map(|from| repository_widget::OpenedFrom {
                    file: path.to_owned(),
                    // The chat reported that one file, not those beside it.
                    reported: from.reported && from.file == path,
                    ..from.clone()
                })
        } else {
            from_chat.map(|chat| repository_widget::OpenedFrom {
                file: path.to_owned(),
                chat,
                reported: false,
            })
        };
    }
}

/// Whether a committed comparison of a file that was at `old_path` before can
/// be shown beside its open buffer. A pane derives the source of a rename only
/// from a committed selection, so one can't.
fn sits_beside_editor(old_path: Option<&RepoPath>) -> bool {
    old_path.is_none()
}

/// The commit whose own changes `basis` compares, if it is of one.
fn commit_of(basis: &DiffBasis) -> Option<&Oid> {
    match basis {
        DiffBasis::CommitToParent { oid, .. } => Some(oid),
        _ => None,
    }
}

/// Whether saving the open file would write what is on screen over the
/// version it was read from, with nothing to settle first.
fn saves_as_read(runtime: &RepositoryRuntime) -> bool {
    runtime.can_save() && !runtime.has_save_conflict() && !runtime.has_editor_recovery()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A diff whose commit Git couldn't be asked about says so once the quick
    /// retries are over, and until one succeeds, not only between them.
    #[test]
    fn a_failed_search_is_said_until_one_succeeds() {
        use crate::repository_widget::test_support::{follow_commit, move_head, search_answer};

        let card = CardId::new();
        let mut runtime = RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: "/repo/.git".into(),
            worktree: "/repo".into(),
            selected_file: None,
            reveal: None,
        });
        follow_commit(&mut runtime);
        let said = |runtime: &RepositoryRuntime| comparison_state(runtime, None).unwrap().0;
        move_head(&mut runtime, "3");
        for then in ["Committed", "Committed", "Not checked"] {
            drop(runtime.recheck_change(card));
            assert_eq!(said(&runtime), "Committed");
            let answer = search_answer(&runtime, card, false);
            drop(runtime.update(answer));
            assert_eq!(said(&runtime), then);
        }
        for (head, found, then) in [("4", false, "Not checked"), ("5", true, "Committed")] {
            move_head(&mut runtime, head);
            drop(runtime.recheck_change(card));
            assert_eq!(said(&runtime), "Not checked", "while it is asked again");
            let answer = search_answer(&runtime, card, found);
            drop(runtime.update(answer));
            assert_eq!(said(&runtime), then);
        }
    }

    /// A comparison that can't sit beside an editor names what holds the
    /// editor open: there is nothing to save or discard in one that is loading
    /// or warning about its last save.
    #[test]
    fn a_comparison_waits_for_its_editor_or_names_what_to_settle() {
        use DiffBasisRefusal::{NoComparisons, NotListed, Refreshing, Renamed, Saving};
        use RetainedEditorBlocker as Blocker;
        let waits = |refusal, blocker| comparison_waits_for("notes.md", refusal, blocker);
        let saved = "The comparison will open once notes.md is saved.";
        let loaded = "The comparison will open once notes.md has loaded.";
        let read = "The comparison will open once notes.md is up to date.";
        assert_eq!(waits(Saving, Some(Blocker::Saving)).unwrap(), saved);
        for refusal in [Refreshing, NotListed] {
            assert_eq!(waits(refusal, Some(Blocker::UnsavedEdits)).unwrap(), read);
        }
        for refusal in [Renamed, NoComparisons] {
            assert_eq!(waits(refusal, Some(Blocker::Saving)).unwrap(), saved);
            assert_eq!(waits(refusal, Some(Blocker::PendingWork)).unwrap(), loaded);
            for (blocker, expected) in [
                (
                    Blocker::UnsavedEdits,
                    "Save or discard your changes to notes.md to open this comparison",
                ),
                (
                    Blocker::Recovery,
                    "Choose Retry file recovery for notes.md, then open this comparison again",
                ),
                (
                    Blocker::Durability,
                    "The last save of notes.md isn't confirmed. Retry it or reload the file, then open this comparison again",
                ),
            ] {
                assert_eq!(waits(refusal, Some(blocker)), None);
                assert_eq!(comparison_refused("notes.md", Some(blocker)), expected);
            }
        }
    }
    use crate::repository::{LocalRefRecord, RemoteHead, RemoteRefRecord, WorkingFiles};

    fn key() -> ActiveWorktreeKey {
        ActiveWorktreeKey {
            project_id: crate::model::ProjectId::new(),
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/repo/feature"),
        }
    }

    fn snapshot() -> RepositorySnapshot {
        RepositorySnapshot {
            status: StatusSnapshot {
                head: HeadState::Detached {
                    oid: "ab".repeat(20),
                },
                ..StatusSnapshot::default()
            },
            files: WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: vec![LocalRefRecord {
                name: ValidatedRefName::parse("refs/heads/trunk").unwrap(),
                oid: Oid::parse_object("cd".repeat(20)).unwrap(),
                upstream: None,
                head: false,
            }],
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        }
    }

    #[test]
    fn known_primary_is_a_fallback_not_an_invented_default() {
        let snapshot = snapshot();
        assert!(comparison_identity(key(), &snapshot, None).is_err());
        assert!(comparison_identity(key(), &snapshot, Some("main")).is_err());
        assert_eq!(
            comparison_identity(key(), &snapshot, Some("trunk"))
                .unwrap()
                .base_ref
                .as_str(),
            "refs/heads/trunk",
        );
    }

    #[test]
    fn remote_default_takes_precedence_and_moving_base_invalidates_cache() {
        let key = key();
        let mut snapshot = snapshot();
        let reference = ValidatedRefName::parse("refs/remotes/origin/release").unwrap();
        snapshot.remote_heads.push(RemoteHead {
            remote: "origin".into(),
            target: reference.clone(),
        });
        snapshot.remote_refs.push(RemoteRefRecord {
            name: reference.clone(),
            oid: Oid::parse_object("ef".repeat(20)).unwrap(),
            remote: "origin".into(),
            branch: "release".into(),
        });
        let before = comparison_identity(key.clone(), &snapshot, Some("trunk")).unwrap();
        assert_eq!(before.base_ref, reference);
        snapshot.remote_refs[0].oid = Oid::parse_object("12".repeat(20)).unwrap();
        let after = comparison_identity(key, &snapshot, Some("trunk")).unwrap();
        assert_ne!(before, after);
    }

    /// `main` measured against `origin/main`, the remote default it tracks,
    /// is no branch of its own: every commit it hasn't pushed would read as
    /// the branch's changes, as over 999 files once it's far ahead.
    #[test]
    fn the_base_branch_and_the_branch_tracking_it_have_no_branch_view() {
        let base = ValidatedRefName::parse("refs/remotes/origin/main").unwrap();
        let mut snapshot = snapshot();
        snapshot.status.head = HeadState::Branch {
            name: "main".into(),
            oid: "ab".repeat(20),
        };
        snapshot.remote_heads.push(RemoteHead {
            remote: "origin".into(),
            target: base.clone(),
        });
        snapshot.remote_refs.push(RemoteRefRecord {
            name: base.clone(),
            oid: Oid::parse_object("ef".repeat(20)).unwrap(),
            remote: "origin".into(),
            branch: "main".into(),
        });
        snapshot.local_refs.push(LocalRefRecord {
            name: ValidatedRefName::parse("refs/heads/main").unwrap(),
            oid: Oid::parse_object("ab".repeat(20)).unwrap(),
            upstream: Some(base.clone()),
            head: true,
        });
        assert!(matches!(
            comparison_identity(key(), &snapshot, None),
            Err(BranchChanges::OnBase)
        ));

        // The checked-out branch with no upstream that is itself the base.
        let mut local = snapshot.clone();
        local.remote_heads.clear();
        local.local_refs.last_mut().unwrap().upstream = None;
        assert!(matches!(
            comparison_identity(key(), &local, Some("main")),
            Err(BranchChanges::OnBase)
        ));

        // The base's local namesake made before the remote was added.
        let mut untracked = snapshot.clone();
        untracked.local_refs.last_mut().unwrap().upstream = None;
        assert!(matches!(
            comparison_identity(key(), &untracked, None),
            Err(BranchChanges::OnBase)
        ));

        // A feature branch started from origin/main tracks it, as git sets
        // up by default, and keeps the view.
        let mut started = snapshot.clone();
        started.local_refs.last_mut().unwrap().name =
            ValidatedRefName::parse("refs/heads/fix").unwrap();
        assert_eq!(
            comparison_identity(key(), &started, None).unwrap().base_ref,
            base
        );

        // A feature branch tracking its own remote branch keeps the view.
        let feature = ValidatedRefName::parse("refs/remotes/origin/feature").unwrap();
        let head = snapshot.local_refs.last_mut().unwrap();
        head.name = ValidatedRefName::parse("refs/heads/feature").unwrap();
        head.upstream = Some(feature.clone());
        snapshot.remote_refs.push(RemoteRefRecord {
            name: feature,
            oid: Oid::parse_object("ab".repeat(20)).unwrap(),
            remote: "origin".into(),
            branch: "feature".into(),
        });
        assert_eq!(
            comparison_identity(key(), &snapshot, None)
                .unwrap()
                .base_ref,
            base
        );
    }
}
