use super::shared_views::RetainedEditorBlocker;
use super::*;
use crate::{
    repository::{BranchComparison, HeadState, Oid, ValidatedRefName},
    repository_widget::DiffBasisRefusal,
    sidebar::{
        BranchChanges, BranchChangesModel, ReviewEntry, ReviewFile, ReviewPosition, ReviewScope,
    },
};
use std::sync::Arc;

/// The fixed shortcut that stages or unstages, which a diff's header action
/// answers to.
const STAGE_SHORTCUT: &str = "Stage / unstage the open file";
/// How soon after the last file a press is still part of the click that
/// staged it.
const DOUBLE_PRESS: Duration = Duration::from_millis(400);

/// A "Save and stage" waiting on its save: what to stage when the save
/// lands, and where to go next.
#[derive(Debug)]
pub(super) struct StageAfterSave {
    key: ActiveWorktreeKey,
    selection: PathSelection,
    next: Option<(ActiveWorktreeKey, ReviewScope, ReviewFile)>,
}

/// How a diff's header names the list it steps through: briefly, as in
/// "2 of 5 unstaged", and in full, for its tooltip.
fn review_scope_words(scope: &ReviewScope) -> (&'static str, &'static str) {
    match scope {
        ReviewScope::Changes(ChangeArea::Staged) => ("staged", "staged changes"),
        ReviewScope::Changes(ChangeArea::Unstaged) => ("unstaged", "unstaged changes"),
        ReviewScope::Changes(ChangeArea::Untracked) => ("untracked", "untracked files"),
        ReviewScope::Changes(ChangeArea::Conflict) => ("conflicted", "conflicted files"),
        ReviewScope::Branch => ("on branch", "files the branch changes"),
        ReviewScope::Commit(_) => ("in commit", "files the commit changes"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    key: ActiveWorktreeKey,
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
    pending: Option<Pending>,
    cached: Option<(Identity, Arc<BranchChangesModel>)>,
}

impl State {
    /// Which comparison is under way, for the projection check: rebinding
    /// the source control cancels it.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "branch {} pending {:?}",
            self.generation,
            self.pending
                .as_ref()
                .map(|pending| (pending.generation, &pending.identity))
        )
    }

    fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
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
        generation: u64,
        identity: Identity,
        result: Result<Box<BranchComparison>, String>,
    },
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
        head,
        base_ref,
        base_oid,
    })
}

/// Why a comparison of the file `name` didn't open beside its editor, and what
/// to do about it. `blocker` is what keeps the editor from being put away, for
/// a comparison that needs a pane of its own.
fn comparison_refused(
    name: &str,
    refusal: DiffBasisRefusal,
    blocker: Option<RetainedEditorBlocker>,
) -> String {
    let saving = || format!("{name} is saving. Open this comparison again when the save finishes");
    match refusal {
        DiffBasisRefusal::Saving => saving(),
        DiffBasisRefusal::Refreshing => format!(
            "The Git status of {name} is refreshing. Open this comparison again in a moment"
        ),
        DiffBasisRefusal::NotListed => format!(
            "The pane editing {name} is waiting for its Git status. Open this comparison again in a moment"
        ),
        // Neither can sit beside the buffer, so what holds the buffer open is
        // what to settle; a clean pane is routed normally.
        DiffBasisRefusal::NoComparisons | DiffBasisRefusal::Renamed => match blocker {
            Some(RetainedEditorBlocker::Saving) => saving(),
            Some(RetainedEditorBlocker::Recovery) => {
                format!("Choose Retry file recovery for {name}, then open this comparison again")
            }
            Some(RetainedEditorBlocker::Durability) => {
                format!(
                    "The last save of {name} isn't confirmed. Retry it or reload the file, then open this comparison again"
                )
            }
            Some(RetainedEditorBlocker::PendingWork) => {
                format!("{name} is loading. Open this comparison again when it finishes")
            }
            Some(RetainedEditorBlocker::UnsavedEdits) | None => {
                format!("Save or discard your changes to {name} to open this comparison")
            }
        },
    }
}

impl Cagents {
    /// Called as soon as the sidebar changes binding, before the new status
    /// load. No old worktree's Git process survives merely to be discarded.
    pub(super) fn cancel_branch_changes(&mut self) {
        self.branch_ui.cancel();
    }

    /// Local files/status are already published before this independent task
    /// starts. The single-entry cache retains immutable presentation rows across
    /// ordinary status refreshes without cloning the file list.
    pub(super) fn refresh_branch_changes(
        &mut self,
        snapshot: &RepositorySnapshot,
    ) -> Task<Message> {
        let Some(key) = self.sidebar_state.active_worktree().cloned() else {
            self.branch_ui.cancel();
            return Task::none();
        };
        if !self.source_control_is_bound(&key) {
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
        let identity = match comparison_identity(key, snapshot, primary_branch) {
            Ok(identity) => identity,
            Err(changes) => {
                self.branch_ui.cancel();
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.branch_changes = changes;
                }
                return Task::none();
            }
        };
        if identity.base_oid.is_some()
            && let Some((cached, model)) = self.branch_ui.cached.as_ref()
            && cached == &identity
        {
            let model = Arc::clone(model);
            self.branch_ui.cancel();
            if let Some(source) = self.sidebar_model.source_control.as_mut() {
                source.branch_changes = BranchChanges::Ready(model);
            }
            return Task::none();
        }
        if let Some(source) = self.sidebar_model.source_control.as_mut() {
            source.branch_changes = BranchChanges::Loading(identity.base_ref.clone());
        }
        if self
            .branch_ui
            .pending
            .as_ref()
            .is_some_and(|pending| pending.identity == identity)
        {
            return Task::none();
        }
        self.branch_ui.cancel();
        self.branch_ui.generation = self.branch_ui.generation.wrapping_add(1);
        let generation = self.branch_ui.generation;
        let cancellation = CancellationToken::default();
        self.branch_ui.pending = Some(Pending {
            generation,
            identity: identity.clone(),
            cancellation: cancellation.clone(),
        });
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
        let Action::Loaded {
            generation,
            identity,
            result,
        } = action;
        let current = self.branch_ui.pending.as_ref().is_some_and(|pending| {
            pending.generation == generation && pending.identity == identity
        });
        if !current {
            return Task::none();
        }
        self.branch_ui.pending = None;
        let Some(source) = self.sidebar_model.source_control.as_mut().filter(|source| {
            source.key == identity.key
                && self.sidebar_state.active_worktree() == Some(&identity.key)
                && matches!(source.data_state, sidebar::SidebarDataState::Ready)
                && source.head_oid.as_deref() == Some(identity.head.as_str())
        }) else {
            return Task::none();
        };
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
                source.branch_changes = BranchChanges::Ready(Arc::clone(&model));
                self.branch_ui.cached = Some((identity, model));
                self.leave_empty_branch();
                Task::none()
            }
            Ok(_) => {
                // A ref moved between status and the independent Git request.
                // Never cache the new range under the old snapshot's identity.
                source.branch_changes = BranchChanges::Unavailable("Branch moved; refreshing…");
                self.reload_source_control(&identity.key)
            }
            Err(message) => {
                source.branch_changes = BranchChanges::Error {
                    base_ref: identity.base_ref,
                    message,
                };
                Task::none()
            }
        }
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
        // A pane derives a committed comparison's rename source only from a
        // committed selection, so a rename cannot be shown beside an open
        // buffer.
        let in_place = old_path.is_none();
        self.open_diff_card(
            key,
            path.clone(),
            basis.clone(),
            in_place,
            opener,
            move |card| RepositoryAction::OpenCommittedFile {
                card,
                path,
                old_path,
                basis,
            },
        )
        .0
    }

    pub(super) fn open_working_change(
        &mut self,
        key: ActiveWorktreeKey,
        path: RepoPath,
        area: crate::repository::ChangeArea,
        opener: Option<CardId>,
    ) -> Task<Message> {
        if self.modal_is_open() || !self.source_control_is_active(&key) {
            return Task::none();
        }
        let Some((file, basis)) = self
            .source_control_model(&key)
            .and_then(|source| source.working_diff_target(&path, area))
        else {
            return Task::none();
        };
        let origin = path.as_path().to_owned();
        let (task, card) =
            self.open_diff_card(key, path, basis.clone(), true, opener, move |card| {
                RepositoryAction::OpenWorkingDiff { card, file, basis }
            });
        if let Some(CardRuntime::Repository(runtime)) =
            card.and_then(|card| self.cards.get_mut(&card))
        {
            runtime.review_origin = Some((origin, area));
        }
        task
    }

    /// The list `card`'s comparison steps through, and where its file is in
    /// it: the Changes group the file is in or was opened from, the branch's
    /// changes, or the commit's files, as the source-control panel lists them.
    pub(super) fn review_position(
        &self,
        card: CardId,
    ) -> Option<(ActiveWorktreeKey, ReviewScope, ReviewPosition<'_>)> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let source = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key.canonical_path == runtime.descriptor.worktree)?;
        let selected = runtime.selected_path()?;
        let path = RepoPath::parse(selected).ok()?;
        let scope = match runtime.selected_diff_basis() {
            DiffBasis::HeadToIndex => ReviewScope::Changes(ChangeArea::Staged),
            DiffBasis::IndexToWorktree => {
                let holds = |area: ChangeArea| {
                    source
                        .group(area)
                        .is_some_and(|group| group.rows().iter().any(|row| row.entry.path == path))
                };
                let origin = runtime
                    .review_origin
                    .as_ref()
                    .filter(|(origin, area)| origin == selected && *area != ChangeArea::Staged)
                    .map(|(_, area)| *area);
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
            DiffBasis::MergeBaseToHead {
                head, merge_base, ..
            } => match &source.branch_changes {
                BranchChanges::Ready(branch)
                    if branch.head == *head && branch.merge_base == *merge_base =>
                {
                    ReviewScope::Branch
                }
                _ => return None,
            },
            DiffBasis::PullRequest { .. } | DiffBasis::PullRequestSince { .. } => return None,
        };
        let position = source.review_position(&scope, &path)?;
        Some((source.key.clone(), scope, position))
    }

    /// Notes that the row of `path` in the panel in `opener` has just opened
    /// its comparison, now in the focused pane. One opened with the pointer
    /// leaves nothing to go back to: the keyboard was not on the row.
    pub(super) fn note_review_opener(&mut self, opener: Option<CardId>, path: &RepoPath) {
        let opener = opener.filter(|_| !crate::interaction::pointer_pressed_last());
        self.set_review_opener(opener, path);
    }

    fn set_review_opener(&mut self, opener: Option<CardId>, path: &RepoPath) {
        self.input_focus.reviewed =
            self.workspace
                .focused()
                .zip(opener)
                .map(|(card, opener)| keyboard_focus::Reviewed {
                    card,
                    path: path.clone(),
                    opener,
                });
    }

    /// The pane whose panel the comparison `card` shows was opened from with
    /// the keyboard. A file opened there since, or the same one to edit, was
    /// not, so Escape in it stays there; so does Escape in a file whose
    /// change has gone, which the pane shows to edit.
    pub(super) fn review_opener(&self, card: CardId) -> Option<CardId> {
        let reviewed = self
            .input_focus
            .reviewed
            .as_ref()
            .filter(|reviewed| reviewed.card == card)?;
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return None;
        };
        (runtime.shows_diff() && runtime.selected_path() == Some(reviewed.path.as_path()))
            .then_some(reviewed.opener)
    }

    /// Gives the keyboard back to the row the focused comparison was opened
    /// from: the row of the file it shows now, which stepping through the
    /// list may have changed, under **Staged** once it compares what was
    /// staged. Until the pane has read that a file left its list, the row
    /// that took its place there. `None` where there is no such row.
    pub(super) fn return_to_review_row(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let opener = self.review_opener(card)?;
        // The list may have stepped aside for the comparison; see
        // `reveal_repository_pane`. One the person closed stays closed.
        let aside =
            self.pane_inspectors.is_deferred(opener) && !self.pane_inspectors.is_open(opener);
        if self.pane_content_inputs_blocked(card)
            || !(aside || self.pane_inspectors.is_open(opener))
        {
            return None;
        }
        let (key, scope, position) = self.review_position(card)?;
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

    /// Opens the file before or after `card`'s in its review list, in the
    /// same pane, and marks it in the panel as a click on its row would. It
    /// stays part of the review the pane was opened for.
    pub(super) fn step_review_file(&mut self, card: CardId, forward: bool) -> Task<Message> {
        let Some((key, scope, position)) = self.review_position(card) else {
            return Task::none();
        };
        let Some((scope, file)) = self.review_neighbor(&scope, &position, forward) else {
            return Task::none();
        };
        self.review_advanced = None;
        self.go_to_review_file(key, scope, file, card)
    }

    /// The file before or after a pane's in what it reviews. New files come
    /// after the changed ones: they are the rest of what there is to stage.
    fn review_neighbor(
        &self,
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
        let mut listed = (self.sidebar_model.source_control.as_ref()?)
            .group(area)?
            .listed();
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
    ) -> Task<Message> {
        let path = file.path.clone();
        // A step repeated before the pane has shown the last one goes to the
        // same file, which is noted already.
        let opener = self.review_opener(card).or_else(|| {
            self.input_focus
                .reviewed
                .as_ref()
                .filter(|reviewed| reviewed.card == card && reviewed.path == path)
                .map(|reviewed| reviewed.opener)
        });
        let open = self.open_review_file(key, scope, file, card);
        self.set_review_opener(opener, &path);
        open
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
                .sidebar_model
                .source_control
                .as_ref()
                .is_some_and(|source| source.key.canonical_path == runtime.descriptor.worktree))
    }

    /// The header a pane's diff shows: where its file is among the changes
    /// it steps through, and staging it.
    pub(super) fn diff_review(
        &self,
        card: CardId,
        chords: &crate::shortcut_hints::EditorChords,
    ) -> repository_widget::DiffReview<Message> {
        let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card) else {
            return repository_widget::DiffReview {
                stepper: None,
                action: None,
            };
        };
        let review = self.review_position(card);
        let modal_open = self.modal_is_open();
        let stepper = review.as_ref().and_then(|(_, scope, position)| {
            let count = position.files.len();
            let [previous, next] =
                [false, true].map(|forward| self.review_neighbor(scope, position, forward));
            if count == 0 && previous.is_none() && next.is_none() {
                return None;
            }
            let (short, long) = review_scope_words(scope);
            let (label, mut description) = match position.at {
                Ok(index) => (
                    format!("{} of {count} {short}", index + 1),
                    format!("File {} of {count} {long}", index + 1),
                ),
                Err(_) => (
                    format!("{count} {short}"),
                    format!("This file is no longer among the {count} {long}"),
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
        let source = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| source.key.canonical_path == runtime.descriptor.worktree)
            .filter(|_| !runtime.resolves_comparison());
        let stage = match (runtime.selected_diff_basis(), source) {
            (DiffBasis::IndexToWorktree, Some(_)) => true,
            (DiffBasis::HeadToIndex, Some(_)) => false,
            _ => {
                return repository_widget::DiffReview {
                    stepper,
                    action: None,
                };
            }
        };
        let conflict = matches!(
            review,
            Some((_, ReviewScope::Changes(ChangeArea::Conflict), _))
        );
        let save_first = stage && runtime.is_dirty();
        let label = if !stage {
            "Unstage file"
        } else if save_first {
            "Save and stage"
        } else if conflict {
            "Mark resolved"
        } else {
            "Stage file"
        };
        let disabled_reason = if source.is_some_and(|source| !source.accepts_index_changes()) {
            Some("Waiting for Git to finish the last change")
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
                labels: &[
                    "Stage file",
                    "Save and stage",
                    "Mark resolved",
                    "Unstage file",
                ],
                message,
                disabled_reason: disabled_reason.map(str::to_owned),
                chord: crate::shortcut_hints::fixed_chord(STAGE_SHORTCUT).map(str::to_owned),
            }),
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
        if !runtime.shows_comparison() {
            return Task::none();
        }
        let stage = match runtime.selected_diff_basis() {
            DiffBasis::IndexToWorktree => true,
            DiffBasis::HeadToIndex => false,
            _ => return Task::none(),
        };
        let Some(key) = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| {
                source.key.canonical_path == runtime.descriptor.worktree
                    && source.accepts_index_changes()
            })
            .map(|source| source.key.clone())
        else {
            return Task::none();
        };
        let review = self.review_position(card);
        let next = review.and_then(|(key, scope, position)| {
            if scope == ReviewScope::Changes(ChangeArea::Conflict) {
                return None;
            }
            let (scope, file) = self.review_neighbor(&scope, &position, true)?;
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
        let selection = vec![selection];
        // A commit or pull that has started since refuses it, and the file
        // stays where it was, on screen.
        let accepted = self
            .sidebar_model
            .source_control
            .as_ref()
            .is_some_and(|source| source.key == key && source.accepts_index_changes());
        if !accepted {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                if stage {
                    "The file wasn’t staged: its changes were loading or Git was busy. Try again."
                } else {
                    "The file wasn’t unstaged: its changes were loading or Git was busy. Try again."
                },
            ));
            return Task::none();
        }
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
            Some((key, scope, file)) => self.go_to_review_file(key, scope, file, card),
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
        // What was typed since, or a file opened since, stays on screen.
        let next = next.filter(|_| {
            matches!(self.cards.get(&card), Some(CardRuntime::Repository(runtime))
                if !runtime.blocks_navigation()
                    && runtime.subject_selection(true).as_ref() == Some(&selection))
        });
        self.stage_and_advance(card, true, key, selection, next)
    }

    fn open_review_file(
        &mut self,
        key: ActiveWorktreeKey,
        scope: ReviewScope,
        file: ReviewFile,
        card: CardId,
    ) -> Task<Message> {
        let ReviewFile { path, old_path } = file;
        match scope {
            ReviewScope::Changes(area) => {
                self.sidebar_state.apply(&SidebarAction::OpenChange {
                    key: key.clone(),
                    path: path.clone(),
                    area,
                });
                self.open_working_change(key, path, area, Some(card))
            }
            ReviewScope::Commit(oid) => {
                let Some(parent) = self
                    .sidebar_model
                    .source_control
                    .as_ref()
                    .and_then(|source| source.commit_changes.as_ref())
                    .filter(|changes| changes.commit.oid == oid)
                    .map(|changes| changes.commit.parent.clone())
                else {
                    return Task::none();
                };
                self.sidebar_state.apply(&SidebarAction::OpenCommitFile {
                    key: key.clone(),
                    oid: oid.clone(),
                    path: path.clone(),
                });
                self.open_committed_file(
                    key,
                    path,
                    old_path,
                    DiffBasis::CommitToParent { oid, parent },
                    Some(card),
                )
            }
            ReviewScope::Branch => {
                let Some(BranchChanges::Ready(branch)) = self
                    .sidebar_model
                    .source_control
                    .as_ref()
                    .map(|source| &source.branch_changes)
                else {
                    return Task::none();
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
                self.open_committed_file(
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
    /// the notice says why the comparison did not open. Any other comparison
    /// opens where [`Self::repository_panel_destination`] places a row opened
    /// from `opener`: beside it, never in a browser further along the strip.
    fn open_diff_card(
        &mut self,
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
        if let Some(card) = self.repository_editing(&key.canonical_path, path.as_path()) {
            let focus = self.focus_pane(card);
            let refusal = match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) if in_place => {
                    runtime.diff_basis_refusal(&basis)
                }
                Some(CardRuntime::Repository(runtime)) => {
                    Some(runtime.renamed_comparison_refusal())
                }
                _ => Some(DiffBasisRefusal::NoComparisons),
            };
            let Some(refusal) = refusal else {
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
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                comparison_refused(&name, refusal, self.retained_editor_blocker(card)),
            ));
            return (focus, None);
        }
        let (card, prepare) =
            match self.repository_panel_destination(&key.canonical_path, path.as_path(), opener) {
                Some(card) => (card, self.reveal_repository_pane(card)),
                None => self.add_repository_card(
                    key.project_id,
                    key.canonical_path.clone(),
                    key.canonical_path.clone(),
                    opener,
                ),
            };
        let open = cosmic::task::message(Message::Repository(open(card)));
        (Task::batch([prepare, open]), Some(card))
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

    /// A comparison that can't sit beside an editor names what holds the
    /// editor open: there is nothing to save or discard in one that is loading
    /// or warning about its last save.
    #[test]
    fn a_refused_comparison_names_what_to_settle() {
        use DiffBasisRefusal::{NoComparisons, NotListed, Renamed, Saving};
        use RetainedEditorBlocker as Blocker;
        let said = |refusal, blocker| comparison_refused("notes.md", refusal, blocker);
        let saving = "notes.md is saving. Open this comparison again when the save finishes";
        assert_eq!(said(Saving, Some(Blocker::Saving)), saving);
        for refusal in [Renamed, NoComparisons] {
            for (blocker, expected) in [
                (Blocker::Saving, saving),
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
                (
                    Blocker::PendingWork,
                    "notes.md is loading. Open this comparison again when it finishes",
                ),
            ] {
                assert_eq!(said(refusal, Some(blocker)), expected);
            }
        }
        assert_eq!(
            said(NotListed, Some(Blocker::UnsavedEdits)),
            "The pane editing notes.md is waiting for its Git status. Open this comparison again in a moment"
        );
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
