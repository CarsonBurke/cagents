use super::github_avatar::{self as avatar, OwnerKey};
use super::worktree_deletion::{self, Answer, Cause, Checks, Consent, Done, Failure, Subject};
use super::*;
use crate::persistence::add_saved_owners;
use crate::project_sessions::{
    ProjectSessionOwnership, ProjectSessionScope, project_worktrees, shared_project_session_scope,
};
use crate::{
    model::{ChannelId, WorktreeId},
    sidebar::ProjectCommand,
    worktree_cleanup::is_worktree_changed,
    worktree_content::SNAPSHOT_REFS,
};
use std::{
    cell::OnceCell,
    collections::{BTreeSet, hash_map::Entry},
};

mod batch;

const AVATAR_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Captured before the effect; an old path result cannot acquire new editor owners.
#[derive(Debug, Clone)]
pub struct WorktreeRemovalCapture {
    /// A late answer from a given-up deletion cannot settle its retry.
    attempt: Option<worktree_deletion::Start>,
    lsp: crate::lsp::LspWorktreeRemoval,
    cards: Vec<RemovalCard>,
    inventory: Option<u64>,
    device: Option<(String, String, String)>,
}

#[derive(Debug, Clone)]
struct RemovalCard {
    state: CardState,
    document: Option<LspDocumentId>,
    scope: Option<PathBuf>,
    channels: Vec<ChannelId>,
}

/// Terminal status and authenticated host evidence evolve while deletion waits
/// for sessions to close. The terminal ID identifies that source incarnation;
/// the card generation, document, scope and channel fences are checked separately.
/// A model another window chooses for a draft meanwhile is not a new source.
/// Other descriptor contracts remain exact until they define a stable identity.
fn same_removal_source(captured: &CardKind, current: &CardKind) -> bool {
    match (captured, current) {
        (CardKind::Terminal(captured), CardKind::Terminal(current)) => captured.id == current.id,
        _ => crate::workspace_model::views::same_source_kind(captured, current),
    }
}

/// Asks for a folder on this computer, beginning at `start` if it is there and
/// in the home folder otherwise. `None` for a picker that was closed.
pub(super) async fn pick_folder(
    title: &'static str,
    start: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    let mut dialog = file_chooser::open::Dialog::new().title(title);
    if let Some(start) = start
        .filter(|path| path.is_dir())
        .or_else(|| directories::UserDirs::new().map(|dirs| dirs.home_dir().to_owned()))
    {
        dialog = dialog.directory(start);
    }
    match dialog.open_folder().await {
        Ok(response) => response
            .url()
            .to_file_path()
            .map(Some)
            .map_err(|()| "It isn't on this computer.".into()),
        Err(file_chooser::Error::Cancelled) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

impl Cagents {
    /// The folder the latest project is in: projects tend to sit side by
    /// side. `None` before the first one, and in a device's window, whose
    /// projects aren't on this computer.
    pub(super) fn folder_beside_projects(&self) -> Option<PathBuf> {
        (!crate::device::is_remote())
            .then(|| self.sidebar_model.projects.last())
            .flatten()
            .and_then(|project| project.folder().parent())
            .map(Path::to_owned)
    }
}

fn removal_device_key() -> Option<(String, String, String)> {
    crate::device::selected().map(|device| {
        (
            device.name.clone(),
            device.host.clone(),
            device.executable.clone(),
        )
    })
}

fn report_protection_error(result: std::io::Result<()>) {
    if let Err(error) = result {
        tracing::debug!(%error, "automatic worktree cleanup unavailable until window scopes are protected");
    }
}

pub(super) type ProjectCloseObservations =
    HashMap<PathBuf, Option<crate::workspace_model::ProjectCloseObservation>>;

#[derive(Debug)]
pub(super) struct ProjectReopenTarget {
    pub(super) repository: PathBuf,
    pub(super) observed: Option<crate::workspace_model::ProjectCloseObservation>,
}

#[derive(Debug, Default)]
pub struct State {
    avatar_owners: HashMap<OwnerKey, OwnerAvatar>,
    avatar_projects: HashMap<ProjectId, OwnerKey>,
    dialog: Option<Dialog>,
    remove_dialog: Option<ProjectRemoval>,
    /// A confirmed removal awaiting the daemon's shared-model answer.
    pub(super) removing: HashMap<PathBuf, Vec<PathBuf>>,
    remove_requests: HashMap<PathBuf, uuid::Uuid>,
    confirmed_local_channels: HashMap<PathBuf, BTreeSet<ChannelId>>,
    /// Unpublished channels keep their saved project ID until the repository
    /// opens again under a fresh local ID.
    pub(super) parked_channels: HashMap<ProjectId, PathBuf>,
    /// Projects closed by the shared model but still settling their channels.
    pub(super) closing: HashMap<ProjectId, PathBuf>,
    close_started: HashMap<ProjectId, Instant>,
    /// Closing projects whose sessions the daemon is asked to close, or
    /// that wait for a session still starting before asking.
    pub(super) close_in_flight: HashSet<ProjectId>,
    close_failed: HashSet<ProjectId>,
    /// Local confirmation remains relevant through channel and session cleanup.
    close_requested_here: HashSet<ProjectId>,
    close_cancellations: HashMap<ProjectId, CancellationToken>,
    close_registry_channels: HashMap<ProjectId, HashSet<ChannelId>>,
    pub(super) close_generation: HashMap<ProjectId, u64>,
    next_close_generation: u64,
    /// Prevents an older model read or repository load from reopening a close.
    pub(super) closed: HashSet<PathBuf>,
    /// Picker selections resolving their repository, with the closes each saw.
    pub(super) resolving_picks: HashMap<ProjectId, ProjectCloseObservations>,
    /// The identity each pick must still have when its full read returns.
    pub(super) resolved_picks: HashMap<ProjectId, PathBuf>,
    /// A deliberate reopen outranks a cached close until its model edit lands.
    pub(super) reopening: HashMap<ProjectId, ProjectReopenTarget>,
    pub(super) published_reopens: HashMap<PathBuf, Arc<super::workspace_model_sync::ProjectReopen>>,
    /// Repositories a load has opened in this window: those whose open the
    /// window has published, or found the registry already holding.
    pub(super) opened: HashSet<PathBuf>,
    /// Projects the registry calls something else than their checkouts do. The
    /// person named them, so a later read of the checkout doesn't.
    pub(super) given_names: HashSet<PathBuf>,
    pub(super) held_repository_opens: HashMap<ProjectId, super::repository_loaded::HeldOpen>,
    pub(super) held_repository_publications: HashMap<ProjectId, (uuid::Uuid, PathBuf)>,
    /// Deletions the user has confirmed, by worktree, until each resolves. A
    /// failed one stays so its row can say why and offer to run it again.
    deletions: BTreeMap<WorktreeId, Deletion>,
    held_worktree_deletions: HashMap<WorktreeId, HeldDeletion>,
    pub(super) acknowledged_merged_worktree_notices: BTreeMap<WorktreeId, String>,
    /// What the daemon says deleting each worktree would lose.
    deletion_checks: Checks,
    /// Those deleted on one confirmation, until all are done.
    batch: batch::Batch,
    /// The finished deletions, for the notice that reports them, since the
    /// last time none was running.
    pub(super) deleted: Vec<worktree_deletion::Gone>,
    /// Where they saved what they held.
    pub(super) saved_work: Vec<worktree_restore::Deleted>,
    pub(super) restorable: worktree_restore::Offers,
    editors: Vec<crate::external_editor::Editor>,
    startup_protection: Option<u64>,
}

#[derive(Debug)]
struct OwnerAvatar {
    projects: usize,
    load: AvatarLoad,
}

#[derive(Debug)]
enum AvatarLoad {
    Loading(AvatarRequest),
    Loaded(iced::advanced::image::Handle),
    Failed { retry_at: Instant },
}

#[derive(Debug)]
struct AvatarRequest {
    id: uuid::Uuid,
    cancellation: CancellationToken,
}

impl Drop for AvatarRequest {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

/// A confirmed deletion. It runs behind the worktree's row, not a dialog.
#[derive(Debug, Clone)]
struct Deletion {
    target: Target,
    started_at: Instant,
    /// What the person confirmed, which a retry runs on again.
    consent: Consent,
    /// What led to it, which a retry keeps too.
    cause: Cause,
    /// Why the last attempt failed; `None` while one is running.
    failure: Option<Failure>,
    /// What a screen reader hears when the row takes the place of a notice.
    row_report: Option<String>,
    /// Editors detached before waiting for a deletion turn.
    closed_editors: Vec<CardId>,
    /// Whether the daemon was asked for it. One given up before that never is.
    start: worktree_deletion::Start,
}

#[derive(Debug)]
struct HeldDeletion {
    registry: uuid::Uuid,
    started_at: Instant,
    target: Target,
    capture: WorktreeRemovalCapture,
}

impl State {
    fn release_project_avatar(&mut self, project: ProjectId) {
        if let Some(owner) = self.avatar_projects.remove(&project)
            && let Entry::Occupied(mut entry) = self.avatar_owners.entry(owner)
        {
            if entry.get().projects == 1 {
                entry.remove();
            } else {
                entry.get_mut().projects -= 1;
            }
        }
    }

    /// Reconcile the avatar after a repository load or GitHub refresh.
    pub(super) fn project_avatar_task(
        &mut self,
        row: &mut SidebarProject,
        availability: &GitHubAvailability,
        binding: Option<&review_request_ui::RepositoryBinding>,
    ) -> Task<Message> {
        let project = row.id;
        let previous = self.avatar_projects.get(&project);
        let resolved = binding.and_then(|binding| binding.resolved.as_ref());
        let owner = match (availability, availability.repository_key(), resolved) {
            (GitHubAvailability::NotAssociated, _, _) => None,
            (_, Some(key), _) => OwnerKey::from_repository(key),
            // An authenticated resolution can succeed even when listing fails.
            (_, None, Some(resolved)) => {
                let can_load = resolved.authenticated
                    && matches!(
                        availability,
                        GitHubAvailability::Failed { .. }
                            | GitHubAvailability::DeviceDisconnected { .. }
                            | GitHubAvailability::RateLimited { .. }
                    );
                OwnerKey::from_repository(&resolved.key)
                    .filter(|owner| can_load || previous == Some(owner))
            }
            (_, None, None) => previous.cloned(),
        };
        let changed = previous != owner.as_ref();
        if changed {
            self.release_project_avatar(project);
        }
        let Some(owner) = owner else {
            row.avatar = None;
            return Task::none();
        };
        if changed {
            self.avatar_projects.insert(project, owner.clone());
        }
        row.avatar = None;
        let projects = if let Some(avatar) = self.avatar_owners.get_mut(&owner) {
            avatar.projects += usize::from(changed);
            match &avatar.load {
                AvatarLoad::Loaded(image) => {
                    row.avatar = Some(image.clone());
                    return Task::none();
                }
                AvatarLoad::Failed { retry_at }
                    if matches!(availability, GitHubAvailability::Ready { .. })
                        && *retry_at <= Instant::now() => {}
                _ => return Task::none(),
            }
            avatar.projects
        } else {
            1
        };
        let request = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        self.avatar_owners.insert(
            owner.clone(),
            OwnerAvatar {
                projects,
                load: AvatarLoad::Loading(AvatarRequest {
                    id: request,
                    cancellation: cancellation.clone(),
                }),
            },
        );
        cosmic::task::future(async move {
            let key = owner.clone();
            let image = tokio::task::spawn_blocking(move || avatar::load(&key, &cancellation))
                .await
                .ok()
                .flatten();
            Message::ProjectUi(Action::AvatarLoaded {
                owner,
                request,
                image,
            })
        })
    }

    pub(super) fn for_workspace(workspace: &WorkspaceState, projects: &[ProjectState]) -> Self {
        let channel_projects: HashSet<_> = workspace
            .channels
            .iter()
            .map(|channel| channel.project_id)
            .collect();
        Self {
            parked_channels: projects
                .iter()
                .filter(|project| {
                    !project.existence.is_open() && channel_projects.contains(&project.id)
                })
                .map(|project| (project.id, project.repository.clone()))
                .collect(),
            ..Self::default()
        }
    }

    pub(super) fn channel_is_parked(&self, channel: &crate::model::ProjectChannel) -> bool {
        self.parked_channels.contains_key(&channel.project_id)
            || (!channel.shared && self.closing.contains_key(&channel.project_id))
    }

    /// Whether the project at `repository` is closing or being removed.
    pub(super) fn is_closing(&self, repository: &Path) -> bool {
        self.removing.contains_key(repository) || self.closing.values().any(|key| key == repository)
    }

    pub(super) fn is_reopening(&self, repository: &Path) -> bool {
        self.reopening
            .values()
            .any(|target| target.repository == repository)
    }

    /// Says in the open question about one worktree that the others selected
    /// with it stay.
    pub(super) fn leave_out(&mut self, left_out: sidebar_selection_ui::LeftOut) {
        if let Some(dialog) = &mut self.dialog {
            dialog.left_out = left_out;
        }
    }

    pub fn modal_open(&self) -> bool {
        self.dialog.is_some() || self.remove_dialog.is_some()
    }

    fn running(&self) -> impl Iterator<Item = &Target> {
        self.deletions
            .values()
            .filter(|deletion| deletion.failure.is_none())
            .map(|deletion| &deletion.target)
    }

    /// Starts deleting the worktree at `path` as a confirmed deletion does,
    /// for a test of what that refuses.
    #[cfg(test)]
    pub(super) fn begin_deleting(&mut self, path: PathBuf) -> Target {
        let worktree = WorktreeId::new();
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(worktree),
            repository: path.clone(),
            label: String::new(),
            path,
        };
        let start = worktree_deletion::Start::default();
        start.begin().unwrap();
        self.deletions.insert(
            worktree,
            Deletion {
                row_report: None,
                closed_editors: Vec::new(),
                target: target.clone(),
                started_at: Instant::now(),
                consent: Consent::Device(None),
                cause: Cause::Chosen,
                start,
                failure: None,
            },
        );
        target
    }

    /// Lets the open question about a deletion have been up for long enough to
    /// be answered.
    #[cfg(test)]
    pub(super) fn let_deletion_question_be_read(&mut self) {
        if let Some(dialog) = &mut self.dialog {
            dialog.opened -= super::branch_ui::DOUBLE_PRESS;
        }
    }

    /// Answers the question about `worktree`, as the daemon would, for a person
    /// who then reads it.
    #[cfg(test)]
    pub(super) fn answer_deletion_check(&mut self, worktree: WorktreeId, answer: Answer) {
        self.let_deletion_question_be_read();
        let check = self.deletion_checks.ask(worktree);
        self.deletion_checks.answered(worktree, check, answer, None);
    }

    /// Records that deleting `worktree` of `project` failed and may be
    /// retried, as a failed deletion does, for a test of what a retry does.
    #[cfg(test)]
    pub(super) fn fail_deleting(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
        path: PathBuf,
    ) {
        self.deletions.insert(
            worktree,
            Deletion {
                row_report: None,
                closed_editors: Vec::new(),
                target: Target {
                    project,
                    worktree: Some(worktree),
                    repository: path.clone(),
                    label: String::new(),
                    path,
                },
                started_at: Instant::now(),
                consent: Consent::Device(None),
                cause: Cause::Chosen,
                start: Default::default(),
                failure: Some(Failure::retry("failed")),
            },
        );
    }

    /// Whether `directory` is inside a worktree whose deletion is running.
    ///
    /// Nothing may start there: its sessions have been or are being closed,
    /// and Git is about to remove the directory from under whatever did.
    pub(super) fn deleting_directory(&self, directory: &Path) -> bool {
        self.running()
            .any(|target| directory.starts_with(&target.path))
    }

    /// Whether `card` works inside a worktree whose deletion is running.
    pub(super) fn deleting_card(&self, card: &CardState) -> bool {
        self.running()
            .any(|target| card_belongs_to(card, &target.path))
    }

    fn row_deletion(&self, worktree: WorktreeId) -> Option<crate::sidebar::RowDeletion> {
        self.deletions
            .get(&worktree)
            .map(|deletion| match &deletion.failure {
                None => crate::sidebar::RowDeletion::Deleting,
                Some(failure) => crate::sidebar::RowDeletion::Failed {
                    reason: failure.reason.as_str().into(),
                    can_keep: true,
                    review: failure.reconfirm,
                },
            })
    }

    /// Each refusal has its own live region, so two arriving between frames
    /// don't replace each other. A batch has just its one report.
    pub(super) fn deletion_announcements(&self) -> Element<'static, Message> {
        let reports = self.deletions.iter().filter_map(|(id, deletion)| {
            let words = deletion.failure.as_ref().and(deletion.row_report.as_ref());
            if words.is_none() && (deletion.failure.is_some() || self.batch.holds(Some(*id))) {
                return None;
            }
            Some(crate::interaction::said(
                widget::Id::new(format!("worktree.deletion.said.{id}")),
                words.cloned(),
            ))
        });
        widget::column::with_children(reports).into()
    }

    /// What the daemon said deleting `worktree` would lose.
    pub(super) fn deletion_answer(&self, worktree: WorktreeId) -> Option<&Answer> {
        self.deletion_checks.answer(worktree)
    }

    /// Whether it said that something would be lost for good.
    pub(super) fn deletion_loses(&self, worktree: WorktreeId) -> bool {
        self.deletion_checks.loses(worktree)
    }

    /// Whether the deletion of `worktree` is under way.
    pub(super) fn is_deleting(&self, worktree: WorktreeId) -> bool {
        self.deletions
            .get(&worktree)
            .is_some_and(|deletion| deletion.failure.is_none())
    }

    /// Whether any worktree deletion is under way.
    pub(super) fn deletion_running(&self) -> bool {
        self.running().next().is_some()
    }

    /// Whether `leaving` may keep a worktree from being deleted that the
    /// person hasn't given up, one that is held until the workspace is back
    /// included.
    pub(super) fn deletion_lost_by(&self, leaving: LeavingBy) -> bool {
        self.deletions
            .values()
            .any(|deletion| deletion.failure.is_none() && !deletion.start.given_up(leaving))
    }

    /// The worktrees whose last deletion failed.
    pub(super) fn failed_deletions(&self) -> impl Iterator<Item = WorktreeId> + '_ {
        (self.deletions.iter())
            .filter(|(_, deletion)| deletion.failure.is_some())
            .map(|(id, _)| *id)
    }

    pub(super) fn give_up_deletions(&mut self, leaving: LeavingBy) {
        for deletion in self.deletions.values() {
            deletion.start.give_up(leaving);
        }
    }

    /// An earlier attempt might be returning after the window stayed and
    /// the person confirmed a new deletion of the same worktree.
    fn superseded(&self, target: &Target, capture: &WorktreeRemovalCapture) -> bool {
        capture.attempt.as_ref().is_some_and(|attempt| {
            target
                .worktree
                .and_then(|id| self.deletions.get(&id))
                .is_none_or(|deletion| {
                    deletion.failure.is_some() || !attempt.same_attempt(&deletion.start)
                })
        })
    }
}

const REMOVAL: settings::Confirmation = settings::Confirmation::RemoveProject;

fn delete_cancel_id() -> widget::Id {
    widget::Id::new("dialog.project.close")
}

fn delete_confirm_id() -> widget::Id {
    widget::Id::new("dialog.project.confirm")
}

#[derive(Debug, Clone)]
struct ProjectRemoval {
    /// The listed project, or `None` for a shared project whose checkout this
    /// window has not read, which has only its repository.
    project: Option<ProjectId>,
    repository: PathBuf,
    kind: ProjectKind,
    name: String,
    channels: BTreeSet<ChannelId>,
    local_channels: BTreeSet<ChannelId>,
    registry: uuid::Uuid,
    /// Asked again because what goes changed after an answer, so the
    /// question opens on Cancel.
    changed: bool,
}

#[derive(Debug, Clone)]
pub enum ProjectRemovalError {
    ChannelsChanged {
        registry: uuid::Uuid,
        channels: Option<BTreeSet<ChannelId>>,
    },
    Failed(String),
}

/// An agent working in a project being removed while shown in another
/// project's channel (where it stays running).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct KeptElsewhereAgent {
    pub(super) agent: String,
    pub(super) project: String,
    pub(super) channel: String,
}

/// How many rows a question's list shows without scrolling, with what each
/// loses and keeps.
const LISTED_WHOLE: usize = 2;

/// What deleting worktrees loses, keeps and closes, as sentences.
struct Costs {
    /// What the worktrees' own reviews say; for several, how many of them.
    reviewed: worktree_deletion::Consequences,
    lost: Vec<String>,
    closed: Option<String>,
    /// Whether folders go that are taken for ones tools fill again.
    disposable: bool,
}

#[derive(Debug, Clone)]
struct Dialog {
    target: Target,
    cause: Cause,
    /// A pre-flight refusal: deletion cannot proceed, so the confirm button
    /// stays disabled until the user resolves it outside the dialog.
    blocker: Option<String>,
    /// Why the last confirmed deletion of this worktree failed, when the
    /// dialog is opened again from its row. Confirming retries it.
    failure: Option<String>,
    /// That deletion stopped because the worktree changed, so this is a
    /// second look at it and opens on Cancel.
    changed: bool,
    /// The person's own answer to whether this branch goes too. Until they
    /// give one, or when the worktree is on another branch now, the review's
    /// default stands.
    delete_branch: Option<(String, bool)>,
    /// The number of the check that was still under way when Delete was
    /// pressed. Its answer, and no other's, carries the deletion out, and only
    /// if there is nothing to show first; see
    /// [`Cagents::settle_deletion_press`].
    delete_when_answered: Option<u64>,
    /// When the question came up, or last answered an early press with something
    /// to read.
    opened: Instant,
    /// Ends the check with the dialog.
    _check: Option<iced::task::Handle>,
    /// What else was selected with this worktree and stays.
    left_out: sidebar_selection_ui::LeftOut,
}

impl Dialog {
    /// Whether a press now can still belong to the double click, or the two
    /// quick Enters, that opened the question, which nobody has read yet.
    fn just_opened(&self) -> bool {
        self.opened.elapsed() < super::branch_ui::DOUBLE_PRESS
    }

    /// `project` knows which branches pull requests merge into. Such a branch,
    /// or any while no list of them has been read, goes only when the person
    /// says so.
    fn deletes_branch(
        &self,
        review: &crate::worktree_deletion::Review,
        project: Option<&SidebarProject>,
    ) -> bool {
        match &self.delete_branch {
            Some((branch, delete))
                if worktree_deletion::landed_branch(review) == Some(branch.as_str()) =>
            {
                *delete
            }
            _ => {
                worktree_deletion::deletes_branch_by_default(review)
                    && worktree_deletion::landed_branch(review)
                        .zip(project)
                        .and_then(|(branch, project)| project.pull_requests_target(branch))
                        == Some(false)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Target {
    project: ProjectId,
    worktree: Option<WorktreeId>,
    repository: PathBuf,
    path: PathBuf,
    label: String,
}

#[derive(Debug, Clone)]
pub enum Action {
    Command {
        project_id: ProjectId,
        worktree_id: Option<WorktreeId>,
        command: ProjectCommand,
    },
    EditorsLoaded(Result<Vec<crate::external_editor::Editor>, String>),
    /// Whether deleting the worktree deletes its branch too.
    DeleteBranchToo(String, bool),
    ConfirmDelete,
    ConfirmRemove,
    RemovedProject {
        repository: PathBuf,
        request: uuid::Uuid,
        result: Result<Box<crate::workspace_model::delta::EditReceipt>, ProjectRemovalError>,
    },
    AwaitClosedProject(ProjectId, u64),
    ProjectSessionsClosed(ProjectId, u64, Result<ProjectSessionClosure, String>),
    /// Runs a failed deletion again. The user confirmed it once already.
    RetryDelete(WorktreeId),
    /// Keeps a worktree whose deletion failed; its row stops asking.
    DismissFailedDelete(WorktreeId),
    AwaitSessions(Target, Box<WorktreeRemovalCapture>),
    Deleted {
        target: Target,
        capture: Box<WorktreeRemovalCapture>,
        result: Result<Box<Done>, Failure>,
    },
    AvatarLoaded {
        owner: OwnerKey,
        request: uuid::Uuid,
        image: Option<iced::advanced::image::Handle>,
    },
    Finished(Result<(), String>),
    Dismiss,
    /// What deleting `worktree` would lose, asked as `check` when a
    /// confirmation opened.
    DeletionChecked {
        check: u64,
        worktree: WorktreeId,
        answer: Answer,
        /// What the person should know of the open candidates filed from it.
        candidates: Option<String>,
    },
    /// Asks again after the open confirmation's question failed.
    CheckDeletionAgain,
}

impl Cagents {
    /// Capture the original registrations before selection, waiting or worker I/O.
    pub(super) fn capture_worktree_removal(&self, target: &Target) -> WorktreeRemovalCapture {
        let channels = self.removal_card_channels();
        let cards = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && (card_belongs_to(card, &target.path)
                        || self
                            .durable
                            .card_scopes
                            .get(&card.id)
                            .is_some_and(|scope| scope.starts_with(&target.path)))
            })
            .map(|card| RemovalCard {
                state: card.clone(),
                document: self.lsp_document(card.id),
                scope: self.durable.card_scopes.get(&card.id).cloned(),
                channels: channels.get(&card.id).cloned().unwrap_or_default(),
            })
            .collect();
        WorktreeRemovalCapture {
            attempt: None,
            lsp: self.lsp_ui.manager.capture_worktree_removal(&target.path),
            cards,
            inventory: self
                .repository_load
                .generations
                .get(&target.project)
                .copied(),
            device: removal_device_key(),
        }
    }

    fn removal_card_channels(&self) -> HashMap<CardId, Vec<ChannelId>> {
        let mut channels = HashMap::<CardId, Vec<ChannelId>>::new();
        for channel in &self.durable.channels {
            for &id in &channel.cards {
                channels.entry(id).or_default().push(channel.id);
            }
        }
        channels
    }

    fn original_removal_cards(
        &self,
        target: &Target,
        capture: &WorktreeRemovalCapture,
    ) -> Vec<CardId> {
        if capture.device != removal_device_key() {
            return Vec::new();
        }
        let channels = self.removal_card_channels();
        capture.cards.iter().filter(|owner| {
            let document_matches = match (self.lsp_document(owner.state.id), owner.document) {
                (current, captured) if current == captured => true,
                // `run_worktree_deletion` closes the worktree's language servers
                // before Git removes the directory so they don't hold it open.
                (None, Some(captured)) => self.lsp_ui.manager.status(captured) == LspStatus::Disabled,
                _ => false,
            };
            self.card_state(owner.state.id).is_some_and(|current| {
                current.existence.is_open() && current.generation == owner.state.generation
                    && same_removal_source(&owner.state.kind, &current.kind)
            })
                && document_matches
                && self.durable.card_scopes.get(&owner.state.id) == owner.scope.as_ref()
                && channels.get(&owner.state.id).map(Vec::as_slice).unwrap_or_default() == owner.channels.as_slice()
                // A path-only empty repository descriptor is not a physical owner.
                && (!matches!(owner.state.kind, CardKind::Repository(_))
                    || self.repository_load.generations.get(&target.project).copied() == capture.inventory)
        }).map(|owner| owner.state.id).collect()
    }

    fn worktree_protection_paths(&self) -> BTreeSet<PathBuf> {
        let mut paths = BTreeSet::new();
        if let Some(path) = &self.active_workspace
            && self.history_workspace().is_none()
        {
            paths.insert(path.clone());
        }
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            // Drafts and parked sessions must not be discarded by an optional
            // cleanup, even before they acquire a daemon-hosted actor.
            if matches!(&card.kind, CardKind::Chat(_) | CardKind::Terminal(_))
                && let Some(scope) = self
                    .worktree_owners
                    .get(&card.id)
                    .or_else(|| self.durable.card_scopes.get(&card.id))
                && !(self.history_workspace() == Some(scope.as_path())
                    && matches!(&card.kind, CardKind::Chat(session)
                        if !session.native_continuity.retains_provider()
                            && session.launch.reads_history_once_gone()))
            {
                paths.insert(scope.clone());
            }
            if let CardKind::Repository(view) = &card.kind {
                if view.selected_file.is_some() {
                    paths.insert(view.worktree.clone());
                }
                if let Some(navigation) = self.durable.repository_navigation.get(&card.id)
                    && navigation.selected_file.is_some()
                {
                    paths.insert(navigation.worktree.clone());
                }
            }
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card.id)
                && runtime.selected_path().is_some()
            {
                paths.insert(runtime.descriptor.worktree.clone());
            }
        }
        paths
    }

    pub(super) fn sync_worktree_protections(&mut self) -> Task<Message> {
        #[cfg(test)]
        super::terminal_output_tests::record_protection();
        let paths = self.worktree_protection_paths();
        #[cfg(any(test, feature = "development"))]
        if super::projection_oracle::enabled() {
            self.projected_protections.clone_from(&paths);
        }
        if self.project_ui.startup_protection.is_some() {
            return Task::none();
        }
        if !paths.is_empty() && self.worktree_protections.can_prepare_initial_sync() {
            let request = crate::revision::next_revision();
            self.project_ui.startup_protection = Some(request);
            return cosmic::task::future(async move {
                let read = tokio::task::spawn_blocking(move || {
                    crate::worktree_cleanup::InitialWindowProtection::read(paths)
                })
                .await
                .ok()
                .flatten();
                Message::InitialWorktreeProtection {
                    request,
                    read: Arc::new(std::sync::Mutex::new(read)),
                }
            });
        }
        self.apply_worktree_protection_paths(paths);
        Task::none()
    }

    /// Lets this computer's worktrees be deleted while the window shows
    /// another computer, except while it still needs a file from here. Every
    /// update asks, since one that attaches a file may project nothing.
    pub(super) fn sync_device_protections(&mut self) {
        if crate::device::is_remote() {
            let holds = self.holds_local_files();
            report_protection_error(self.worktree_protections.sync_device(holds));
        }
    }

    /// Whether a window that shows another computer uses files of this one:
    /// ones on their way to a chat or a terminal there or kept to be sent
    /// again, or panes of this computer's own.
    pub(super) fn holds_local_files(&self) -> bool {
        self.chats_owe_device()
            || !self.terminal_ui.transfers.is_empty()
            || !self.shows_one_device()
    }

    fn apply_worktree_protection_paths(&mut self, paths: BTreeSet<PathBuf>) {
        report_protection_error(self.worktree_protections.sync(paths));
    }

    pub(super) fn finish_initial_protection(
        &mut self,
        request: u64,
        read: &std::sync::Mutex<Option<crate::worktree_cleanup::InitialWindowProtection>>,
    ) -> Task<Message> {
        if self.project_ui.startup_protection != Some(request) {
            return Task::none();
        }
        self.project_ui.startup_protection = None;
        let current = self.worktree_protection_paths();
        let read = read
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        match read {
            Some(read) if !read.matches(&current) || crate::device::selected().is_some() => {
                return self.sync_worktree_protections();
            }
            Some(read) => match self.worktree_protections.install_initial_sync(read) {
                Ok(true) => {}
                Ok(false) => self.apply_worktree_protection_paths(current),
                Err(error) => report_protection_error(Err(error)),
            },
            None => self.apply_worktree_protection_paths(current),
        }
        Task::none()
    }

    /// Records that the person saw or dismissed the notice, or all of them, so
    /// that those said once aren't said again after a restart.
    pub(super) fn acknowledge_notices(&mut self, entry_id: Option<u64>) -> Task<Message> {
        let daemon_ids: Vec<uuid::Uuid> = self
            .notices
            .recent()
            .filter(|entry| entry_id.is_none_or(|id| entry.id == id))
            .filter_map(|entry| entry.notice.daemon_notice_id)
            .collect();
        for id in daemon_ids {
            self.notification_ui.acknowledge(id);
        }
        let acknowledged = &mut self.project_ui.acknowledged_merged_worktree_notices;
        let mut changed = false;
        for (worktree, fingerprint) in self
            .notices
            .recent()
            .filter(|entry| entry_id.is_none_or(|id| entry.id == id))
            .filter_map(|entry| entry.notice.merged_worktree_acknowledgement())
        {
            if acknowledged.get(&worktree).map(String::as_str) != Some(fingerprint) {
                acknowledged.insert(worktree, fingerprint.to_owned());
                changed = true;
            }
        }
        if self
            .notices
            .recent()
            .filter(|entry| entry_id.is_none_or(|id| entry.id == id))
            .any(|entry| entry.notice.key == Some(NoticeKey::DiskNearlyFull))
        {
            changed |= !std::mem::replace(&mut self.device_ui.disk_notice.seen, true);
        }
        if changed {
            self.save_window_view_task()
        } else {
            Task::none()
        }
    }

    pub(super) fn selected_project_removal_blocker(&self, project: ProjectId) -> Option<String> {
        if let Some(reason) = self.workspace_write_hold_reason() {
            return Some(reason.into());
        }
        let Some(row) = self.sidebar_model.project(project) else {
            return Some("The project is no longer open.".into());
        };
        if self.project_ui.removing.contains_key(&row.repository)
            || (self.project_ui.closing.contains_key(&project)
                && !self.project_ui.close_failed.contains(&project))
        {
            return Some("Project removal is already in progress.".into());
        }
        self.project_has_unsaved_editors(project)
            .then(|| "Save or close the files with unsaved changes in this project first.".into())
            .or_else(|| self.project_review_checkout_blocker(project))
    }

    pub(super) fn selected_worktree_deletion_blocker(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<String> {
        let Some(target) = self.project_target(project, Some(worktree)) else {
            return Some("The worktree is no longer open.".into());
        };
        if self.project_ui.is_deleting(worktree) || self.project_ui.deleting_directory(&target.path)
        {
            return Some("Worktree deletion is already in progress.".into());
        }
        self.worktree_deletion_blocker(&target)
    }

    /// Why no worktree of `project` can be deleted while the project can't be
    /// read: what is left of them, and of the work in them, is not known.
    pub(super) fn unreadable_deletion_blocker(&self, project: ProjectId) -> Option<&'static str> {
        self.sidebar_model
            .project(project)?
            .read_failure()
            .map(|_| "This project couldn't be read, so its worktrees can't be deleted now.")
    }

    /// Why the worktree can't go with the group the person selected: what
    /// blocks its own deletion, or that its loss needs its own confirmation.
    pub(super) fn group_deletion_blocker(
        &self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Option<String> {
        self.selected_worktree_deletion_blocker(project, worktree)
            .or_else(|| match self.project_ui.deletion_checks.answer(worktree)? {
                Answer::Reviewed(review) if review.loses_content() => {
                    Some(worktree_deletion::NEEDS_ITS_OWN_CONFIRMATION.into())
                }
                answer => answer.refusal(),
            })
    }

    /// What confirming a group's deletion agrees to for one of its worktrees,
    /// whose branches all stay; `None` until the daemon has said what would
    /// be lost, or while it refuses.
    pub(super) fn worktree_deletion_consent(&self, worktree: WorktreeId) -> Option<Consent> {
        self.project_ui
            .deletion_checks
            .answer(worktree)?
            .consent(false)
    }

    /// Whether the last review of one of `worktrees` keeps it from going with
    /// a group, which asking again may settle.
    pub(super) fn worktree_deletion_refused(
        &self,
        mut worktrees: impl Iterator<Item = WorktreeId>,
    ) -> bool {
        worktrees.any(|worktree| {
            self.project_ui
                .deletion_checks
                .answer(worktree)
                .is_some_and(|answer| {
                    answer.refusal().is_some()
                        || answer.review().is_some_and(|review| review.loses_content())
                })
        })
    }

    /// Why `worktree` stays when its candidate is dismissed, as its last
    /// review says it.
    pub(super) fn worktree_kept(&self, worktree: WorktreeId) -> Option<&str> {
        match self.project_ui.deletion_checks.answer(worktree)? {
            Answer::Kept(reason) => Some(reason),
            _ => None,
        }
    }

    /// Asks the daemon afresh what deleting each worktree would lose. Each
    /// check ends when its handle is dropped, so the question it is for holds
    /// them.
    pub(super) fn check_worktree_deletions(
        &mut self,
        worktrees: impl IntoIterator<Item = (ProjectId, WorktreeId)>,
        cause: &Cause,
    ) -> (Task<Message>, Vec<iced::task::Handle>) {
        let (tasks, checks): (Vec<_>, Vec<_>) = worktrees
            .into_iter()
            .filter_map(|(project, worktree)| {
                let target = self.project_target(project, Some(worktree))?;
                self.check_worktree_deletion(&target, cause)
            })
            .unzip();
        (Task::batch(tasks), checks)
    }

    /// [`Self::check_worktree_deletions`] for one.
    fn check_worktree_deletion(
        &mut self,
        target: &Target,
        cause: &Cause,
    ) -> Option<(Task<Message>, iced::task::Handle)> {
        let worktree = target.worktree?;
        let subject = self.deletion_subject(target)?;
        let check = self.project_ui.deletion_checks.ask(worktree);
        let creations = self.session.as_ref().map(SessionRuntime::operation_store);
        let cause = cause.clone();
        let task: Task<Message> = cosmic::task::future(async move {
            let (answer, candidates) = worktree_deletion::reviewed(subject, creations, cause).await;
            Message::ProjectUi(Action::DeletionChecked {
                check,
                worktree,
                answer,
                candidates,
            })
        });
        let (task, handle) = task.abortable();
        Some((task, handle.abort_on_drop()))
    }

    fn deletion_subject(&self, target: &Target) -> Option<Subject> {
        let project = self.sidebar_model.project(target.project)?;
        Some(Subject {
            repository: target.repository.clone(),
            path: target.path.clone(),
            device_main: crate::device::is_remote()
                .then(|| super::worktree_ui::project_main_checkout(project)),
        })
    }

    pub(super) fn delete_selected_worktree(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
        consent: Consent,
        cause: Cause,
    ) -> Task<Message> {
        if let Some(reason) = self.selected_worktree_deletion_blocker(project, worktree) {
            self.status = Some(TransientNotice::warning(Raised::Asked, reason));
            return Task::none();
        }
        let Some(target) = self.project_target(project, Some(worktree)) else {
            return Task::none();
        };
        self.start_worktree_deletion(target, consent, cause)
    }

    /// Asks to delete the worktree a candidate was just dismissed from, as
    /// its row's own command does. Another open candidate keeps it.
    pub(super) fn ask_dismissed_worktree_deletion(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Task<Message> {
        if self.modal_is_open() || self.refuse_project_elsewhere(project) {
            return Task::none();
        }
        let Some(target) = self.project_target(project, Some(worktree)) else {
            return Task::none();
        };
        if self.project_ui.is_deleting(worktree) || self.project_ui.deleting_directory(&target.path)
        {
            return Task::none();
        }
        self.ask_worktree_deletion(target, Cause::Dismissal(Vec::new()))
    }

    /// Apply a daemon-owned project close in every window. Channels use their
    /// existing checked close path; the project stays visible until those
    /// closes settle, so a refused close remains reachable and retryable.
    pub(super) fn close_shared_project(
        &mut self,
        repository: &Path,
        removed: &[ChannelId],
    ) -> Task<Message> {
        self.forget_shared_checkout(repository);
        if self.project_ui.is_reopening(repository) {
            return Task::none();
        }
        self.project_ui.removing.remove(repository);
        self.project_ui.remove_requests.remove(repository);
        let confirmed_here = self.project_ui.confirmed_local_channels.remove(repository);
        let started = self.project_ui.closed.insert(repository.to_path_buf());
        let Some(project) = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == repository)
            .map(|project| project.id)
        else {
            return Task::none();
        };
        if confirmed_here.is_some() {
            self.project_ui.close_requested_here.insert(project);
        }
        let removed: HashSet<_> = removed.iter().copied().collect();
        if started {
            self.project_ui
                .closing
                .insert(project, repository.to_path_buf());
            self.project_ui
                .close_started
                .insert(project, Instant::now());
            self.repository_load.generations.remove(&project);
            self.project_ui.resolved_picks.remove(&project);
            if self.project_has_unsaved_editors(project) {
                self.status = Some(self.closed_elsewhere_notice(project));
            }
        } else {
            let Some(known) = self.project_ui.close_registry_channels.get(&project) else {
                return Task::none();
            };
            if removed.is_subset(known) {
                return self.complete_closed_projects();
            }
            // A reconnect snapshot can land before the close's exact edge.
            // Invalidate a census taken with only the snapshot's evidence.
            if let Some(cancellation) = self.project_ui.close_cancellations.remove(&project) {
                cancellation.cancel();
            }
            self.project_ui.close_in_flight.remove(&project);
        }
        self.project_ui.next_close_generation =
            self.project_ui.next_close_generation.wrapping_add(1);
        self.project_ui
            .close_generation
            .insert(project, self.project_ui.next_close_generation);
        let channels = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .filter(|channel| {
                channel.project_id == project
                    && ((started && channel.shared)
                        || removed.contains(&channel.id)
                        || confirmed_here
                            .as_ref()
                            .is_some_and(|ids| ids.contains(&channel.id)))
            })
            .map(|channel| {
                // The close names this ID even if its creation receipt has
                // yet to reach the window. A refused cleanup must stay
                // fenced against publication.
                channel.shared = true;
                channel.id
            })
            .collect();
        let parked: Vec<_> = self
            .durable
            .channels
            .iter()
            .filter(|channel| channel.project_id == project && !channel.shared)
            .map(|channel| channel.id)
            .collect();
        for channel in parked {
            self.forget_view_seed(&crate::workspace_model::views::Scope::Channel(channel));
        }
        self.project_ui
            .close_registry_channels
            .entry(project)
            .or_default()
            .extend(removed);
        let close = self.delete_project_channels(channels);
        Task::batch([close, self.complete_closed_projects()])
    }

    pub(super) fn cancel_shared_project_close(&mut self, repository: &Path) {
        let Some(project) = self
            .project_ui
            .closing
            .iter()
            .find(|(_, path)| path.as_path() == repository)
            .map(|(id, _)| *id)
        else {
            return;
        };
        if let Some(cancellation) = self.project_ui.close_cancellations.remove(&project) {
            cancellation.cancel();
        }
        self.project_ui.closing.remove(&project);
        self.project_ui.close_started.remove(&project);
        self.project_ui.close_in_flight.remove(&project);
        self.project_ui.close_failed.remove(&project);
        self.project_ui.close_requested_here.remove(&project);
        self.project_ui.close_generation.remove(&project);
        self.project_ui.close_registry_channels.remove(&project);
        self.project_ui.removing.remove(repository);
    }

    pub(super) fn project_cleanup_requested_here(&self, project: ProjectId) -> bool {
        self.project_ui.close_requested_here.contains(&project)
    }

    pub(super) fn complete_closed_projects(&mut self) -> Task<Message> {
        let ready = self
            .project_ui
            .closing
            .keys()
            .copied()
            .filter(|project| {
                !self.project_has_unsaved_editors(*project)
                    && self.project_review_checkout_blocker(*project).is_none()
                    && !self.project_ui.close_failed.contains(project)
                    && !self.project_ui.close_in_flight.contains(project)
                    && !self
                        .durable
                        .channels
                        .iter()
                        .any(|channel| channel.project_id == *project && channel.shared)
            })
            .collect::<Vec<_>>();
        Task::batch(ready.into_iter().map(|project| {
            let Some(row) = self.sidebar_model.project(project) else {
                return Task::none();
            };
            let generation = self.project_ui.close_generation[&project];
            let repository = row.repository.clone();
            let kind = row.kind;
            let roots = project_worktree_roots(row);
            let scope = self.project_session_scope(project);
            let project_sessions = self.project_session_ownership(project);
            let unpublished = self.unpublished_project_cards(project);
            let owned = self
                .durable
                .cards
                .iter()
                .filter(|card| {
                    card.existence.is_open()
                        && !unpublished.contains(&card.id)
                        && self.project_owns_card(project, card, &scope)
                })
                .map(|card| card.id)
                .collect::<Vec<_>>();
            self.chat_ui.give_up_waiting(owned.iter().copied());
            let pending = owned
                .iter()
                .any(|&card| self.pending_terminal_spawn(card) || self.chat_start_in_flight(card));
            if pending {
                if self.project_ui.close_started[&project].elapsed() > Duration::from_secs(45) {
                    self.project_ui.close_failed.insert(project);
                    self.status = Some(TransientNotice::error(
                        Raised::Asked,
                        "A chat or terminal in this project didn't finish starting. Close it, then remove the project again.",
                    ));
                    return Task::none();
                }
                self.project_ui.close_in_flight.insert(project);
                return cosmic::task::future(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Message::ProjectUi(Action::AwaitClosedProject(project, generation))
                });
            }
            self.project_ui.close_in_flight.insert(project);
            let cancellation = CancellationToken::default();
            let registry = self.workspace_model.identity;
            let removed = self.project_ui.close_registry_channels.get(&project)
                .cloned().unwrap_or_default();
            self.project_ui
                .close_cancellations
                .insert(project, cancellation.clone());
            cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    close_project_sessions(
                        &repository, registry, kind, roots, &project_sessions, &removed, &cancellation,
                    )
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::ProjectUi(Action::ProjectSessionsClosed(project, generation, result))
            })
        }))
    }

    /// Read while the group deletion dialog is drawn, so it asks the
    /// filesystem nothing unless a card that would block is filed only by its
    /// directory.
    fn project_review_checkout_blocker(&self, project: ProjectId) -> Option<String> {
        let scope = OnceCell::new();
        self.cards.iter().find_map(|(id, runtime)| {
            let blocker = self.review_checkout_blocker(*id)?;
            let belongs = matches!(runtime, CardRuntime::PullRequests(pane)
                if pane.project(&self.sidebar_model) == Some(project))
                || self
                    .card_state(*id)
                    .is_some_and(|card| self.project_owns_card_lazily(project, card, &scope));
            belongs.then_some(blocker)
        })
    }

    /// Why a project another window closed is still here: its open files
    /// hold changes that only this window can save or discard.
    fn closed_elsewhere_notice(&self, project: ProjectId) -> TransientNotice {
        let name = self
            .sidebar_model
            .project(project)
            .map_or("This project", |row| row.name.as_str());
        TransientNotice::warning(
            Raised::Background,
            format!(
                "{name} was closed in another window. Save or discard the changes in its open files, or resolve their file warnings, to finish closing it here."
            ),
        )
    }

    /// Read while the group deletion dialog is drawn; see
    /// [`Self::project_review_checkout_blocker`].
    fn project_has_unsaved_editors(&self, project: ProjectId) -> bool {
        let scope = OnceCell::new();
        self.cards.iter().any(|(id, runtime)| {
            matches!(runtime, CardRuntime::Repository(editor)
                if editor.blocks_navigation()
                    && self.card_state(*id).is_some_and(|card| self.project_owns_card_lazily(project, card, &scope)))
        })
    }

    /// [`Self::project_owns_card`], building the project's scope only for a
    /// card filed by nothing but its directory. The scope resolves every
    /// worktree root of every project on disk, and most cards never need it.
    fn project_owns_card_lazily(
        &self,
        project: ProjectId,
        card: &CardState,
        scope: &OnceCell<ProjectSessionScope>,
    ) -> bool {
        self.project_files_card(project, card).unwrap_or_else(|| {
            card_in_scope(
                card,
                self.durable.card_scopes.get(&card.id),
                scope.get_or_init(|| self.project_session_scope(project)),
            )
        })
    }

    fn project_session_scope(&self, project: ProjectId) -> ProjectSessionScope {
        let mut roots = Vec::new();
        let mut protected = Vec::new();
        for row in &self.sidebar_model.projects {
            if row.id == project {
                roots.extend(project_worktree_roots(row));
            } else {
                protected.extend(project_worktree_roots(row));
            }
        }
        ProjectSessionScope::new(roots, protected)
    }

    fn project_owns_card(
        &self,
        project: ProjectId,
        card: &CardState,
        scope: &ProjectSessionScope,
    ) -> bool {
        self.project_files_card(project, card)
            .unwrap_or_else(|| card_in_scope(card, self.durable.card_scopes.get(&card.id), scope))
    }

    /// Open panes belonging to `project`, across every channel and checkout.
    pub(super) fn project_open_panes(&self, project: ProjectId) -> Vec<CardId> {
        self.open_project_panes()
            .filter(|(owner, _)| *owner == project)
            .map(|(_, card)| card)
            .collect()
    }

    /// Closes every open pane belonging to `project_id` without removing the
    /// project from the sidebar or persistence. Dirty editors are prompted
    /// first, and busy agents or terminals go through their normal close
    /// confirmations one by one.
    pub(super) fn close_project_panes(&mut self, project_id: ProjectId) -> Task<Message> {
        let dirty: VecDeque<CardId> = self
            .project_open_panes(project_id)
            .into_iter()
            .filter(|card| {
                self.cards
                    .get(card)
                    .is_some_and(CardRuntime::blocks_navigation)
            })
            .collect();
        self.begin_dirty_close(DirtyCloseIntent::ProjectPanes(project_id), dirty)
    }

    /// Continues closing a project's open panes after any dirty-editor prompts
    /// have settled.
    pub(super) fn finish_close_project_panes(&mut self, project_id: ProjectId) -> Task<Message> {
        let cards = self.project_open_panes(project_id);
        Task::batch(
            cards
                .into_iter()
                .map(|card| self.close_card_in_turn(card))
                .collect::<Vec<_>>(),
        )
    }

    /// Whether `project` owns `card` by a record that names its project: the
    /// channel holding it, or the repository it views. `None` leaves the
    /// answer to the card's directory.
    fn project_files_card(&self, project: ProjectId, card: &CardState) -> Option<bool> {
        if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card.id))
        {
            return Some(channel.project_id == project);
        }
        match &card.kind {
            CardKind::Repository(view) => Some(view.project == project),
            _ => None,
        }
    }

    fn unpublished_project_cards(&self, project: ProjectId) -> HashSet<CardId> {
        self.durable
            .channels
            .iter()
            .filter(|channel| channel.project_id == project && !channel.shared)
            .flat_map(|channel| channel.cards.iter().copied())
            .collect()
    }

    fn project_session_ownership(&self, project: ProjectId) -> ProjectSessionOwnership {
        let mut ownership = ProjectSessionOwnership {
            local_database: self
                .session
                .as_ref()
                .map(|session| session.database_path().to_path_buf()),
            ..Default::default()
        };
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            let channel = self
                .durable
                .channels
                .iter()
                .find(|channel| channel.cards.contains(&card.id));
            let mut record = |id| {
                if let Some(channel) = channel {
                    if channel.project_id == project && channel.shared {
                        ownership.owned.insert(id);
                    } else {
                        ownership.protected.insert(id);
                    }
                } else if let Some(directory) = self.durable.card_scopes.get(&card.id) {
                    ownership
                        .directories
                        .entry(id)
                        .or_default()
                        .push(directory.clone());
                }
            };
            match &card.kind {
                CardKind::Terminal(session) => {
                    record(session.id);
                }
                CardKind::Chat(session) => {
                    record(session.id);
                    if let Some(terminal) = &session.terminal {
                        record(terminal.id);
                    }
                }
                _ => {}
            }
        }
        ownership
    }

    fn finish_closed_project(
        &mut self,
        id: ProjectId,
        closure: ProjectSessionClosure,
    ) -> Task<Message> {
        // Editors remain usable while session cleanup runs. Recheck their
        // navigation fence before retiring any local owner; saving, discarding
        // or recovery resumes the pending close through complete_closed_projects.
        if self.project_has_unsaved_editors(id) {
            self.status = Some(self.closed_elsewhere_notice(id));
            return Task::none();
        }
        // An accepted checkout can begin after session census but before this
        // callback. Keep its owner and the committed close pending until it settles.
        if let Some(reason) = self.project_review_checkout_blocker(id) {
            self.status = Some(TransientNotice::warning(Raised::Asked, reason));
            return Task::none();
        }
        let Some(repository) = self.project_ui.closing.remove(&id) else {
            return Task::none();
        };
        self.project_ui.close_started.remove(&id);
        self.project_ui.close_in_flight.remove(&id);
        self.project_ui.close_failed.remove(&id);
        let requested_here = self.project_ui.close_requested_here.remove(&id);
        self.project_ui.close_cancellations.remove(&id);
        self.project_ui.close_generation.remove(&id);
        self.project_ui.close_registry_channels.remove(&id);
        let Some(index) = self
            .sidebar_model
            .projects
            .iter()
            .position(|project| project.id == id)
        else {
            return Task::none();
        };
        let project = &self.sidebar_model.projects[index];
        let name = project.name.clone();
        let kind = project.kind;
        let worktrees = project.worktrees.clone();
        let roots = project_worktree_roots(project);
        self.forget_project_view_seeds(&repository);
        let scope = &closure.scope;
        let unpublished = self.unpublished_project_cards(id);
        if self
            .durable
            .channels
            .iter()
            .any(|channel| channel.project_id == id && !channel.shared)
        {
            self.project_ui
                .parked_channels
                .insert(id, repository.clone());
        }
        // The session sweep has finished. Retire this window's saved cards
        // now so reopening the project does not revive sessions the close ended.
        let cards = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && !unpublished.contains(&card.id)
                    && match &card.kind {
                        CardKind::Terminal(session) => closure.ownership.contains(
                            session.id,
                            &session.launch.working_directory,
                            scope,
                        ),
                        CardKind::Chat(session) => closure.ownership.contains(
                            session.id,
                            &session.launch.recipe.working_directory,
                            scope,
                        ),
                        _ => self.project_owns_card(id, card, scope),
                    }
            })
            .map(|card| card.id)
            .collect::<Vec<_>>();
        let mut kept = Vec::new();
        for card in cards {
            kept.push((card, self.keep_unsent_on_close(card)));
            self.chat_discard(card);
            self.teardown_removed_card(card);
            if let Some(state) = self.card_state_mut(card) {
                state.existence = removed_existence("project removed by user");
            }
            Arc::make_mut(&mut self.durable).card_scopes.remove(&card);
        }
        self.report_kept_chat_work(&kept);
        let active_here = self.durable.channels.iter().any(|channel| {
            channel.project_id == id && self.durable.active_channel == Some(channel.id)
        }) || self
            .active_workspace
            .as_deref()
            .is_some_and(|active| scope.contains(active));
        let leaving = self.sidebar_rows_of_project(id);
        let beside = self.sidebar_row_beside(&leaving);
        self.sidebar_model.projects.remove(index);
        self.teardown_project_runtime(id);
        self.sync_review_request_tracking();
        self.device_ui.repositories_read.remove(&repository);
        Arc::make_mut(&mut self.durable)
            .project_order
            .retain(|project| *project != id);
        if let Some(session) = &self.session {
            session.save_project(ProjectState {
                kind,
                id,
                generation: 0,
                name,
                repository: repository.clone(),
                existence: removed_existence("project removed by user"),
            });
            session.save_worktrees(worktrees.iter().map(|worktree| WorktreeState {
                id: worktree.id,
                project_id: id,
                generation: 0,
                path: worktree.path.clone(),
                branch: worktree.branch.clone(),
                existence: removed_existence("project removed by user"),
            }));
        }
        for root in &roots {
            self.worktree_offsets.remove(root);
            self.worktree_focus.remove(root);
        }
        let select = if active_here {
            if let Some(next) = self.sidebar_model.projects.first() {
                let path = next.worktrees.first().map_or_else(
                    || {
                        next.repository
                            .parent()
                            .unwrap_or(&next.repository)
                            .to_path_buf()
                    },
                    |worktree| worktree.path.clone(),
                );
                self.unasked(|app| app.select_worktree(path, false))
            } else {
                Arc::make_mut(&mut self.durable).active_channel = None;
                self.active_workspace = None;
                self.set_workspace_surfaces_visible(false);
                // The workspace, if it shows, is installed again from its
                // slots, which keep their panes from other projects.
                self.slots_ui.installed = false;
                self.workspace = Self::rebuild_workspace(&WorkspaceState::default());
                Task::none()
            }
        } else {
            Task::none()
        };
        self.refresh_sidebar_channels();
        let worktree_owners = self.refresh_sidebar_worktree_panes();
        let page = self.close_page_of_gone(id);
        self.persist();
        // The heading had the keyboard while the project's sessions closed.
        // Where that brought another pane to the front, the pane takes it.
        let keyboard = if !requested_here || (active_here && self.workspace.focused().is_some()) {
            Task::none()
        } else if beside.is_some() {
            Self::hand_on_from_sidebar_rows(leaving, beside)
        } else if crate::interaction::pointer_pressed_last() {
            Task::none()
        } else {
            workspace_widget::focus_if_unheld(widget::Id::new(TOOLBAR_FOCUS_ID))
                .map(cosmic::Action::App)
        };
        Task::batch([
            select,
            keyboard,
            page,
            worktree_owners,
            self.lifecycle_sweep(),
            self.sync_chrome(),
            self.update_review_requests(review_request_ui::Action::Tick),
        ])
    }

    /// Clears per-project ephemeral runtime caches, refresh/PR cancellations,
    /// review watches, device probe state, avatar bindings, and retired
    /// worktree mappings for a project ID that is no longer represented in
    /// `sidebar_model`.
    pub(super) fn teardown_project_runtime(&mut self, id: ProjectId) {
        self.refresh_ui.git.forget(id);
        self.refresh_ui.forget_project(id);
        if let Some(cancellation) = self.refresh_ui.projects.remove(&id) {
            cancellation.cancel();
        }
        self.device_github.forget(id);
        self.device_ui.forget_project(id);
        self.project_devices.forget(id);
        self.repository_load.forget_project(id);
        self.project_ui.release_project_avatar(id);
        self.channel_ui
            .retired_worktree_projects
            .retain(|_, owner| *owner != id);
    }

    pub(super) fn editor_discovery_task() -> Task<Message> {
        cosmic::task::future(async {
            let result = tokio::task::spawn_blocking(|| {
                let mut editors = crate::external_editor::installed();
                if crate::device::is_remote() {
                    editors
                        .retain(|editor| crate::external_editor::opens_over_ssh(&editor.choice.id));
                }
                editors
            })
            .await
            .map_err(|error| format!("Could not discover installed editors: {error}"));
            Message::ProjectUi(Action::EditorsLoaded(result))
        })
    }

    /// Opens `item` at `path` in the editor `editor_id` names, on the device
    /// in a device's window.
    pub(super) fn open_file_in_editor(
        &mut self,
        path: PathBuf,
        item: crate::external_editor::Item,
        editor_id: String,
    ) -> Task<Message> {
        if self.modal_is_open() {
            return Task::none();
        }
        self.launch_editor(path, item, &editor_id)
    }

    fn launch_editor(
        &mut self,
        path: PathBuf,
        item: crate::external_editor::Item,
        editor_id: &str,
    ) -> Task<Message> {
        let Some(editor) = self
            .project_ui
            .editors
            .iter()
            .find(|editor| editor.choice.id == editor_id)
            .cloned()
        else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "The selected editor is no longer available.",
            ));
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || match crate::device::selected() {
                Some(device) => {
                    crate::external_editor::launch_over_ssh(&editor, &device.host, &path, item)
                }
                None => crate::external_editor::launch(&editor, &path, item),
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::ProjectUi(Action::Finished(result))
        })
    }

    /// Opens a folder of this computer in the file manager.
    pub(super) fn open_folder(&self, path: PathBuf) -> Task<Message> {
        let opened = self.system_url_opener.open_folder(path);
        cosmic::task::future(async move { Message::ProjectUi(Action::Finished(opened.await)) })
    }

    fn project_target(&self, project: ProjectId, worktree: Option<WorktreeId>) -> Option<Target> {
        let row = self
            .sidebar_model
            .projects
            .iter()
            .find(|row| row.id == project)?;
        let selected = match worktree {
            Some(id) => Some(row.worktrees.iter().find(|worktree| worktree.id == id)?),
            None => None,
        };
        Some(Target {
            project,
            worktree,
            repository: row.repository.clone(),
            // The project's own commands act on the folder its menu names,
            // even before its rows are read.
            path: selected.map_or_else(
                || row.folder().to_path_buf(),
                |worktree| worktree.path.clone(),
            ),
            label: selected
                .map_or_else(|| row.name.clone(), |worktree| worktree.label().to_owned()),
        })
    }

    pub(super) fn handle_project_action(&mut self, action: Action) -> Task<Message> {
        if matches!(
            action,
            Action::ConfirmRemove
                | Action::ConfirmDelete
                | Action::RetryDelete(_)
                | Action::Command {
                    command: ProjectCommand::Rename
                        | ProjectCommand::ResetSidebarOrder
                        | ProjectCommand::MoveUp
                        | ProjectCommand::MoveDown
                        | ProjectCommand::NewTerminal
                        | ProjectCommand::NewChannel,
                    ..
                }
        ) && self.refuse_workspace_write()
        {
            return Task::none();
        }
        match action {
            Action::AwaitClosedProject(project, generation) => {
                if self.project_ui.close_generation.get(&project) != Some(&generation) {
                    return Task::none();
                }
                self.project_ui.close_in_flight.remove(&project);
                return self.complete_closed_projects();
            }
            Action::ProjectSessionsClosed(project, generation, result) => {
                if self.project_ui.close_generation.get(&project) != Some(&generation) {
                    return Task::none();
                }
                self.project_ui.close_in_flight.remove(&project);
                self.project_ui.close_cancellations.remove(&project);
                if !self.project_ui.closing.contains_key(&project) {
                    return Task::none();
                }
                match result {
                    Ok(closure) => return self.finish_closed_project(project, closure),
                    Err(error) => {
                        self.project_ui.close_failed.insert(project);
                        self.status = Some(
                            TransientNotice::error(
                                Raised::asked_if(self.project_cleanup_requested_here(project)),
                                "Could not finish removing project",
                            )
                            .with_workspace_error(error),
                        );
                    }
                }
            }
            Action::AwaitSessions(target, capture) => {
                if self.project_ui.superseded(&target, &capture) {
                    return Task::none();
                }
                let capture = *capture;
                let running = target
                    .worktree
                    .and_then(|id| self.project_ui.deletions.get(&id))
                    .filter(|deletion| {
                        deletion.failure.is_none() && deletion.target.path == target.path
                    });
                if let Some(running) = running {
                    if self.workspace_write_held() {
                        return self.run_worktree_deletion(target, capture);
                    }
                    let given_up = running.start.refusal();
                    let slow = running.started_at.elapsed() > Duration::from_secs(45);
                    // Its folder may have gone since the deletion began.
                    let stopped = self.unreadable_deletion_blocker(target.project).or(slow
                        .then_some("A terminal or chat in it didn't finish starting. Close its pane or start it again, then delete the worktree again."));
                    let stopped =
                        (given_up.map(Failure::reconfirm)).or_else(|| stopped.map(Failure::retry));
                    if let Some(failure) = stopped {
                        self.worktree_deletion_failed(&target, failure);
                        return self.settle_worktree_batch();
                    }
                    return self.run_worktree_deletion(target, capture);
                }
            }
            Action::EditorsLoaded(result) => match result {
                Ok(editors) => {
                    let choices: Vec<_> =
                        editors.iter().map(|editor| editor.choice.clone()).collect();
                    if *self.sidebar_model.external_editors != choices {
                        sidebar::SharedRevisioned::set(
                            &mut self.sidebar_model.external_editors,
                            choices.clone(),
                        );
                    }
                    for runtime in self.cards.values_mut() {
                        if let CardRuntime::Repository(runtime) = runtime {
                            runtime.set_external_editors(choices.clone());
                        }
                    }
                    self.project_ui.editors = editors;
                }
                Err(error) => {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Background,
                            "Couldn't look up the editors installed on this computer.",
                        )
                        .with_details(error),
                    )
                }
            },
            Action::AvatarLoaded {
                owner,
                request,
                image,
            } => {
                let Some(avatar) = self.project_ui.avatar_owners.get_mut(&owner) else {
                    return Task::none();
                };
                // The same owner may have been reopened while this load ran.
                if !matches!(&avatar.load, AvatarLoad::Loading(active) if active.id == request) {
                    return Task::none();
                }
                avatar.load = if let Some(image) = image {
                    for project in &mut self.sidebar_model.projects {
                        if self.project_ui.avatar_projects.get(&project.id) == Some(&owner) {
                            project.avatar = Some(image.clone());
                        }
                    }
                    AvatarLoad::Loaded(image)
                } else {
                    AvatarLoad::Failed {
                        retry_at: Instant::now() + AVATAR_RETRY_DELAY,
                    }
                };
            }
            Action::Command {
                project_id,
                worktree_id,
                command,
            } => {
                if self.modal_is_open() && !self.project_ui.modal_open() {
                    return Task::none();
                }
                // As from the sidebar, so the palette and shortcuts refuse
                // alike.
                if !matches!(
                    command,
                    ProjectCommand::CopyPath | ProjectCommand::CopyBranch
                ) && self.refuse_project_elsewhere(project_id)
                {
                    return Task::none();
                }
                let Some(target) = self.project_target(project_id, worktree_id) else {
                    return Task::none();
                };
                if self
                    .sidebar_model
                    .project(project_id)
                    .is_some_and(|project| project.kind == ProjectKind::Folder)
                    && matches!(
                        command,
                        ProjectCommand::NewWorktree
                            | ProjectCommand::Delete
                            | ProjectCommand::PullRequests
                            | ProjectCommand::RepositoryUrl
                    )
                {
                    return Task::none();
                }
                // The row offers nothing while its worktree is being deleted;
                // a command that raced the deletion is refused the same way,
                // even once a read has moved the row to another path.
                if target
                    .worktree
                    .is_some_and(|id| self.project_ui.is_deleting(id))
                    || (target.worktree.is_some()
                        && self.project_ui.deleting_directory(&target.path))
                {
                    return Task::none();
                }
                match command {
                    ProjectCommand::PullRequests => {
                        return self.dispatch(Message::Sidebar(
                            SidebarAction::BrowsePullRequests { project_id },
                        ));
                    }
                    ProjectCommand::CopyPath => {
                        return chat_ui::copy_saying(
                            target.path.display().to_string(),
                            "Copied path",
                        );
                    }
                    ProjectCommand::CopyBranch
                    | ProjectCommand::NewWorktreeFromBranch
                    | ProjectCommand::PullRequest => {
                        let row = self.sidebar_model.project(project_id).and_then(|project| {
                            project
                                .worktrees
                                .iter()
                                .find(|worktree| Some(worktree.id) == worktree_id)
                        });
                        if matches!(command, ProjectCommand::PullRequest) {
                            if let Some(pr) = row.and_then(|row| row.pull_request()) {
                                let (number, url) = (pr.number, pr.url.clone());
                                return self.dispatch(Message::Sidebar(
                                    SidebarAction::OpenPullRequest {
                                        project_id,
                                        number,
                                        url,
                                    },
                                ));
                            }
                            return self.dispatch(Message::Sidebar(
                                SidebarAction::CreatePullRequest {
                                    project_id,
                                    worktree: Some(target.path),
                                },
                            ));
                        }
                        let Some(branch) = row.and_then(|row| row.branch.clone()) else {
                            return Task::none();
                        };
                        if matches!(command, ProjectCommand::CopyBranch) {
                            let copied = format!("Copied branch {branch}");
                            return chat_ui::copy_saying(branch, copied);
                        }
                        return self.open_worktree_dialog(
                            project_id,
                            target.repository,
                            WorktreeDraft {
                                // Sidebar branches are exact local names, already
                                // stripped once when their repository row is built.
                                base: format!("refs/heads/{branch}"),
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    ProjectCommand::Rename => {
                        return self
                            .update_chrome(super::chrome_ui::Action::RenameProject(project_id));
                    }
                    ProjectCommand::ResetSidebarOrder => {
                        self.publish_model_edit(
                            crate::workspace_model::ModelEdit::ResetNavigation {
                                repository: target.repository,
                            },
                        );
                        return Task::none();
                    }
                    ProjectCommand::MoveUp | ProjectCommand::MoveDown => {
                        let order: Vec<_> = self
                            .sidebar_model
                            .projects
                            .iter()
                            .map(|project| project.id)
                            .collect();
                        let Some(index) = order.iter().position(|id| *id == project_id) else {
                            return Task::none();
                        };
                        let before = if matches!(command, ProjectCommand::MoveUp) {
                            if index == 0 {
                                return Task::none();
                            }
                            Some(order[index - 1])
                        } else {
                            if index + 1 >= order.len() {
                                return Task::none();
                            }
                            order.get(index + 2).copied()
                        };
                        return self.dispatch(Message::Sidebar(SidebarAction::ReorderProject {
                            project: project_id,
                            before,
                        }));
                    }
                    ProjectCommand::OpenEditor(editor_id) => {
                        return self.launch_editor(
                            target.path,
                            crate::external_editor::Item::Folder,
                            &editor_id,
                        );
                    }
                    ProjectCommand::Steward(mode) => {
                        return self.steward_worktree(
                            target.repository,
                            target.path,
                            target.label,
                            mode,
                        );
                    }
                    ProjectCommand::Delete => {
                        return self.ask_worktree_deletion(target, Cause::Chosen);
                    }
                    ProjectCommand::Remove => {
                        return self.remove_project(project_id, self.asks(REMOVAL));
                    }
                    ProjectCommand::Reveal => {
                        self.project_ui.dialog = None;
                        return self.open_folder(target.path);
                    }
                    ProjectCommand::NewTerminal => {
                        self.project_ui.dialog = None;
                        let (opened, scope) =
                            self.open_checkout(target.path, false, DurableChange::Content);
                        if !opened {
                            return scope;
                        }
                        // The checkout's channel, or its strip, is now the
                        // scope, and it names the directory the pane starts in.
                        let directory = self.active_workspace.clone().expect("opened checkout");
                        let terminal = self.add_terminal(directory);
                        return Task::batch([scope, terminal]);
                    }
                    ProjectCommand::NewChannel => {
                        self.project_ui.dialog = None;
                        if target.worktree.is_some() {
                            let (opened, scope) =
                                self.open_checkout(target.path, false, DurableChange::Content);
                            if !opened {
                                return scope;
                            }
                            // Opening commits synchronously, including aliases;
                            // do not reconstruct the target from a later callback.
                            let directory = self.active_workspace.clone().expect("opened checkout");
                            let thread = self.new_native_thread_at(directory);
                            return Task::batch([scope, thread]);
                        }
                        return cosmic::task::message(Message::Sidebar(
                            SidebarAction::NewChannel { project_id },
                        ));
                    }
                    ProjectCommand::NewBot => {
                        self.project_ui.dialog = None;
                        return cosmic::task::message(Message::Sidebar(SidebarAction::NewBot {
                            project: Some(project_id),
                        }));
                    }
                    ProjectCommand::NewWorktree => {
                        self.project_ui.dialog = None;
                        return cosmic::task::message(Message::Sidebar(
                            SidebarAction::NewWorktree {
                                project_id,
                                repository: target.repository,
                            },
                        ));
                    }
                    ProjectCommand::RepositoryUrl => {
                        let url = self
                            .repository_load
                            .github_availability
                            .get(&project_id)
                            .and_then(GitHubAvailability::repository_key)
                            .and_then(|key| {
                                Url::parse(&format!(
                                    "https://{}/{}/{}",
                                    key.authority(),
                                    key.owner,
                                    key.name
                                ))
                                .ok()
                            });
                        self.project_ui.dialog = None;
                        if let Some(url) = url {
                            return self.open_clicked_link(url);
                        }
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            "No GitHub repository URL is available yet. Sign in with gh auth login, or wait for the repository to finish loading.",
                        ));
                    }
                }
            }
            Action::Dismiss => {
                self.project_ui.remove_dialog = None;
                self.dismiss_confirmation(REMOVAL);
                let dismissed = self.project_ui.dialog.take();
                // Declining to run a failed deletion again is the answer to
                // it, so its row stops asking.
                if let Some(id) = dismissed.and_then(|dialog| dialog.target.worktree) {
                    self.dismiss_failed_worktree_deletion(id);
                }
                return self.project_dialog_closed();
            }
            Action::DismissFailedDelete(id) => {
                self.dismiss_failed_worktree_deletion(id);
                return Task::none();
            }
            Action::ConfirmRemove => {
                let Some(removal) = self.project_ui.remove_dialog.take() else {
                    return Task::none();
                };
                let Some(project_id) = removal.project else {
                    return self.confirm_unavailable_project_removal(removal);
                };
                // Removal closes the project by path on the primary, which
                // would close the primary's checkout at that path instead.
                if self.refuse_project_elsewhere(project_id) {
                    return self.project_dialog_closed();
                }
                let Some(project) = self
                    .sidebar_model
                    .project(project_id)
                    .filter(|project| project.repository == removal.repository)
                else {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "The project changed. Try removing it again.",
                    ));
                    return self.project_dialog_closed();
                };
                if let Some(reason) = self.project_review_checkout_blocker(project_id) {
                    self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                    return self.project_dialog_closed();
                }
                if self.project_has_unsaved_editors(project_id) {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "Save or close the files with unsaved changes in this project before removing it.",
                    ));
                    return self.project_dialog_closed();
                }
                if self.project_ui.closing.contains_key(&project_id) {
                    let retry = if self.project_ui.close_failed.remove(&project_id) {
                        let remember = self.commit_confirmation(REMOVAL);
                        self.project_ui.close_requested_here.insert(project_id);
                        self.project_ui
                            .close_started
                            .insert(project_id, Instant::now());
                        Task::batch([remember, self.complete_closed_projects()])
                    } else {
                        Task::none()
                    };
                    return Task::batch([retry, self.project_dialog_closed()]);
                }
                if self.workspace_model.identity != removal.registry
                    || self.local_removal_channels(project_id, &removal.channels)
                        != removal.local_channels
                {
                    let channels = self
                        .workspace_model
                        .project_channels(&removal.repository)
                        .map(|channel| channel.id)
                        .collect();
                    return self.ask_project_removal(project_id, channels, true);
                }
                let worktrees = project_worktree_roots(project);
                self.project_ui.close_failed.remove(&project_id);
                self.project_ui
                    .close_started
                    .insert(project_id, Instant::now());
                return self.start_project_removal(removal, worktrees);
            }
            Action::RemovedProject {
                repository,
                request,
                result,
            } => match result.map(|receipt| *receipt) {
                Ok(receipt) => {
                    let current =
                        self.project_ui.remove_requests.get(&repository) == Some(&request);
                    if current {
                        self.project_ui.remove_requests.remove(&repository);
                        self.project_ui.removing.remove(&repository);
                    }
                    // A later read could include a peer's reopen. Only this
                    // transaction's canonical effects and sequence authorize
                    // its close; the callback never invents a new close edge.
                    let views = crate::workspace_model::delta::ViewChanges {
                        sequence: receipt.sequence,
                        removed: receipt
                            .effects
                            .views
                            .iter()
                            .filter_map(|revision| {
                                revision.after.is_none().then_some(())?;
                                Some((revision.scope.clone(), revision.before?))
                            })
                            .collect(),
                        ..Default::default()
                    };
                    let applied = self.apply_workspace_model_update(
                        super::workspace_model_sync::ModelUpdate::Committed {
                            receipt,
                            edit: crate::workspace_model::ModelEdit::CloseProject {
                                repository: repository.clone(),
                            },
                            views,
                        },
                    );
                    if current
                        && self.workspace_model.project(&repository).is_some()
                        && let Some(project) = self
                            .sidebar_model
                            .projects
                            .iter()
                            .find(|project| project.repository == repository)
                            .map(|project| project.id)
                        && !self.project_ui.closing.contains_key(&project)
                    {
                        self.project_ui.close_started.remove(&project);
                    }
                    if current {
                        self.project_ui.confirmed_local_channels.remove(&repository);
                    }
                    return applied;
                }
                Err(error) => {
                    if self.project_ui.remove_requests.get(&repository) != Some(&request) {
                        return Task::none();
                    }
                    self.project_ui.remove_requests.remove(&repository);
                    self.project_ui.confirmed_local_channels.remove(&repository);
                    self.project_ui.removing.remove(&repository);
                    let project = self
                        .sidebar_model
                        .projects
                        .iter()
                        .find(|project| project.repository == repository)
                        .map(|project| project.id);
                    if let Some(project) = project {
                        self.project_ui.close_started.remove(&project);
                    }
                    match error {
                        ProjectRemovalError::ChannelsChanged { registry, channels } => {
                            self.status = Some(TransientNotice::warning(
                                Raised::Asked,
                                "The project's channels changed. Review them before removing the project.",
                            ));
                            if channels.is_some()
                                && !self.modal_is_open()
                                && (self.workspace_model.identity == registry
                                    || self.workspace_model.identity.is_nil())
                            {
                                match (project, channels) {
                                    (Some(project), Some(channels)) => {
                                        return self.ask_project_removal(project, channels, true);
                                    }
                                    (None, channels) => {
                                        return self.ask_unavailable_project_removal(
                                            &repository,
                                            channels,
                                            true,
                                        );
                                    }
                                    (Some(_), None) => {}
                                }
                            }
                        }
                        ProjectRemovalError::Failed(error) => {
                            self.status = Some(
                                TransientNotice::error(Raised::Asked, "Could not remove project")
                                    .with_workspace_error(error),
                            );
                        }
                    }
                }
            },
            Action::DeletionChecked {
                check,
                worktree,
                answer,
                candidates,
            } => {
                if self
                    .project_ui
                    .deletion_checks
                    .answered(worktree, check, answer, candidates)
                {
                    return self.settle_deletion_press(worktree, check);
                }
            }
            Action::CheckDeletionAgain => {
                if let Some((target, cause)) = self
                    .project_ui
                    .dialog
                    .as_ref()
                    .map(|dialog| (dialog.target.clone(), dialog.cause.clone()))
                {
                    let blocker = self.worktree_deletion_blocker(&target);
                    let blocked = blocker.is_some();
                    if let Some(dialog) = &mut self.project_ui.dialog {
                        dialog.blocker = blocker;
                    }
                    if blocked {
                        return Task::none();
                    }
                    // The button pressed goes away until the answer is in.
                    let focus =
                        iced::widget::operation::focus(delete_cancel_id()).map(cosmic::Action::App);
                    let Some((check, handle)) = self.check_worktree_deletion(&target, &cause)
                    else {
                        return focus;
                    };
                    if let Some(dialog) = &mut self.project_ui.dialog {
                        dialog._check = Some(handle);
                    }
                    return Task::batch([focus, check]);
                }
            }
            Action::DeleteBranchToo(branch, delete) => {
                if let Some(dialog) = &mut self.project_ui.dialog {
                    dialog.delete_branch = Some((branch, delete));
                }
            }
            Action::ConfirmDelete => {
                let Some(dialog) = &self.project_ui.dialog else {
                    return Task::none();
                };
                if dialog.just_opened() {
                    return Task::none();
                }
                let (target, cause) = (dialog.target.clone(), dialog.cause.clone());
                // Git here would remove this computer's checkout at that path.
                if self.refuse_project_elsewhere(target.project) {
                    self.project_ui.dialog = None;
                    return self.project_dialog_closed();
                }
                if let Some(blocker) = self.worktree_deletion_blocker(&target) {
                    let dialog = self.project_ui.dialog.as_mut().unwrap();
                    dialog.blocker = Some(blocker);
                    dialog.failure = None;
                    // Delete can no longer be pressed, nor keep the keyboard.
                    return iced::widget::operation::focus(delete_cancel_id())
                        .map(cosmic::Action::App);
                }
                let consent = self.project_ui.dialog.as_ref().and_then(|dialog| {
                    let checks = &self.project_ui.deletion_checks;
                    let answer = checks.answer(target.worktree?)?;
                    let delete_branch = answer.review().is_some_and(|review| {
                        let project = self.sidebar_model.project(target.project);
                        dialog.deletes_branch(review, project)
                    });
                    answer.consent(delete_branch)
                });
                let Some(consent) = consent else {
                    let pending = self.pending_deletion_check();
                    if let Some(dialog) = &mut self.project_ui.dialog {
                        dialog.delete_when_answered = pending;
                    }
                    return Task::none();
                };
                // Confirmed is registered: the row reports the deletion from
                // here, so the dialog has nothing left to say.
                self.project_ui.dialog = None;
                let (deletion, next) = self.delete_worktree_from_its_row(target, consent, cause);
                return Task::batch([
                    deletion,
                    self.focus_after_dialog().chain(next),
                    self.lifecycle_sweep(),
                    self.sync_chrome(),
                ]);
            }
            Action::RetryDelete(id) => {
                let Some(deletion) = self.project_ui.deletions.get(&id) else {
                    return Task::none();
                };
                let Some(failure) = &deletion.failure else {
                    return Task::none();
                };
                let reconfirm = failure.reconfirm;
                let (consent, cause) = (deletion.consent.clone(), deletion.cause.clone());
                let project = deletion.target.project;
                if self.refuse_project_elsewhere(project) {
                    return Task::none();
                }
                // The row may have been read again since; retry what it lists
                // now, and let a row that is gone take its failure with it.
                let Some(target) = self.project_target(project, Some(id)) else {
                    self.dismiss_failed_worktree_deletion(id);
                    return Task::none();
                };
                if reconfirm {
                    return self.ask_worktree_deletion(target, cause);
                }
                if let Some(blocker) = self.worktree_deletion_blocker(&target) {
                    self.project_ui.batch.retried(id);
                    self.worktree_deletion_failed(&target, Failure::retry(blocker));
                    return Task::none();
                }
                return self.start_worktree_deletion(target, consent, cause);
            }
            Action::Deleted {
                target,
                capture,
                result,
            } => {
                if self.project_ui.superseded(&target, &capture) {
                    return Task::none();
                }
                let capture = *capture;
                // The one report on all of those tells what became of it.
                let batched = self.project_ui.batch.holds(target.worktree);
                match result {
                    Err(failure) => {
                        // A check before asking the daemon may have failed
                        // after the person gave up this deletion. Even if it
                        // answers before the close is cancelled, a retry must
                        // ask again. Keep the daemon's own answer once begun.
                        let failure = capture
                            .attempt
                            .as_ref()
                            .and_then(worktree_deletion::Start::refusal)
                            .map_or(failure, Failure::reconfirm);
                        // What changed since the confirmation needs a new one,
                        // even if a blocker also appeared meanwhile.
                        let failure = match self.worktree_deletion_blocker(&target) {
                            // The daemon's reason may name where work went.
                            Some(blocker) if !failure.reconfirm => Failure::retry(format!(
                                "{}. {blocker}",
                                failure.reason.trim_end_matches('.')
                            )),
                            _ => failure,
                        };
                        let reconfirm = failure.reconfirm;
                        self.worktree_deletion_failed(&target, failure);
                        // The worktree stays, so the cards the sweep held back
                        // while it was going can mount again, and the agents
                        // whose rows waited on it can be attached. Refresh the
                        // project when identity changed so the sidebar reflects
                        // whatever occupies the path now before reconfirmation.
                        let refresh = if reconfirm {
                            self.repository_load_task(
                                target.repository,
                                Some(target.project),
                                false,
                            )
                        } else {
                            Task::none()
                        };
                        let mut tasks = vec![
                            self.lifecycle_sweep(),
                            self.attach_next_restored_agent(),
                            refresh,
                            self.settle_worktree_batch(),
                        ];
                        // Its language servers closed for the deletion; an
                        // editor still open wants its own back.
                        for owner in &capture.cards {
                            if self.lsp_document(owner.state.id).is_none() {
                                tasks.push(self.resync_lsp_document(owner.state.id));
                            }
                        }
                        return Task::batch(tasks);
                    }
                    Ok(done) => {
                        self.forget_view_seed(&crate::workspace_model::views::Scope::Worktree {
                            repository: target.repository.clone(),
                            path: target.path.clone(),
                        });
                        let current = self
                            .original_removal_cards(&target, &capture)
                            .into_iter()
                            .collect::<HashSet<_>>();
                        let ids = capture.cards.iter().filter(|owner| {
                        current.contains(&owner.state.id) && card_belongs_to(&owner.state, &target.path)
                            // Editors with unsaved work or unresolved saves remain open for recovery.
                            && !matches!(self.cards.get(&owner.state.id), Some(CardRuntime::Repository(runtime))
                                if runtime.blocks_navigation())
                    }).map(|owner| owner.state.id).collect::<Vec<_>>();
                        let same_device = capture.device == removal_device_key();
                        if same_device {
                            let closed = self.lsp_ui.manager.remove_captured_worktree(capture.lsp);
                            self.clear_removed_lsp_documents(&closed);
                            // What it was to commit went with it.
                            self.sidebar_state.forget_worktree(&target.path);
                            self.device_ui.forget_saved_commits(&target.path);
                        }
                        if let Some(id) = target.worktree {
                            self.project_ui.deletions.remove(&id);
                        }
                        self.project_ui.batch.finish(&target, Ok(()));
                        // The daemon has already closed every terminal and chat in
                        // the directory, so their cards are tombstoned here without
                        // a second close request: dropping a runtime only detaches.
                        // Their panes are still in the shared views, which takes
                        // a removal from this window.
                        let mut kept = Vec::new();
                        let mut receipts = Vec::new();
                        for &id in &ids {
                            let (work, receipt) = self.retire_deleted_worktree_card(id);
                            kept.push((id, work));
                            receipts.push(receipt);
                        }
                        // A card filed under the worktree without running in it -
                        // an adopted terminal or a provider sign-in, whose
                        // directories no worktree owns - outlives the deletion,
                        // so it moves to the main checkout rather than stay filed
                        // under a row that no longer exists, where no strip would
                        // show it again.
                        let fallback = self.worktree_fallback_checkout(&target);
                        let durable = Arc::make_mut(&mut self.durable);
                        for id in &ids {
                            durable.card_scopes.remove(id);
                        }
                        for owner in &capture.cards {
                            if current.contains(&owner.state.id)
                                && let Some(scope) = durable.card_scopes.get_mut(&owner.state.id)
                                && Some(&*scope) == owner.scope.as_ref()
                                && scope.starts_with(&target.path)
                            {
                                *scope = fallback.clone();
                            }
                        }
                        let (emptied_channels, emptied) = self.close_worktree_emptied_channels(
                            target.project,
                            &target.path,
                            &ids,
                            same_device,
                        );
                        self.worktree_offsets.remove(&target.path);
                        self.worktree_focus.remove(&target.path);
                        let removed =
                            self.sidebar_model
                                .projects
                                .iter_mut()
                                .find(|project| project.id == target.project)
                                .and_then(|project| {
                                    let index = project.worktrees.iter().position(|worktree| {
                                        Some(worktree.id) == target.worktree
                                    })?;
                                    Some(project.worktrees.remove(index))
                                });
                        // Queued behind any save of the open worktree, so the
                        // tombstone is the catalog's last word on it.
                        if let Some(id) = target.worktree {
                            self.refresh_ui.git.forget_worktree(target.project, id);
                            self.branch_ui.forget_worktree(id);
                        }
                        if let (Some(id), Some(session)) = (target.worktree, &self.session) {
                            session.save_worktrees([WorktreeState {
                                id,
                                project_id: target.project,
                                generation: 0,
                                path: target.path.clone(),
                                branch: removed.and_then(|worktree| worktree.branch),
                                existence: removed_existence(WORKTREE_REMOVED),
                            }]);
                        }
                        self.forget_worktree_creation(&target.path);
                        // The window may have moved anywhere while Git worked, a
                        // channel included, so the scope it is on is re-selected
                        // to drop the retired cards rather than replaced.
                        // A window on no worktree shows none of this one's cards,
                        // so it stays where it is: deleting a worktree from a
                        // list, such as the candidates list, never moves the
                        // window into the project.
                        let select =
                            match (self.durable.active_channel, self.active_workspace.clone()) {
                                (Some(channel), _)
                                    if emptied_channels.contains(&channel)
                                        && self.channel_matches_worktree(
                                            channel,
                                            target.project,
                                            &target.path,
                                        ) =>
                                {
                                    self.unasked(|app| {
                                        app.leave_deleted_worktree(&target, DurableChange::Content)
                                    })
                                }
                                (Some(channel), _) => {
                                    self.unasked(|app| app.select_channel(channel))
                                }
                                (None, None) => Task::none(),
                                (None, Some(active)) => {
                                    if active.starts_with(&target.path) {
                                        self.unasked(|app| {
                                            app.leave_deleted_worktree(
                                                &target,
                                                DurableChange::Content,
                                            )
                                        })
                                    } else {
                                        self.unasked(|app| app.select_worktree(active, false))
                                    }
                                }
                            };
                        self.persist();
                        let snapshot = done.saved.as_ref().and_then(|saved| saved.refname.clone());
                        let untold = batched
                            && done.saved.is_none()
                            && matches!(
                                done.branch,
                                worktree_deletion::BranchOutcome::Kept
                                    | worktree_deletion::BranchOutcome::Unstated
                            );
                        self.project_ui.saved_work.extend(done.saved.map(|saved| {
                            worktree_restore::Deleted {
                                project: target.project,
                                repository: target.repository.clone(),
                                label: target.label.clone(),
                                saved,
                            }
                        }));
                        if !untold {
                            let latest = worktree_deletion::Gone {
                                project: target.project,
                                label: target.label.clone(),
                                branch: done.branch,
                                snapshot,
                            };
                            let saved = self.project_ui.saved_work.clone();
                            let notice = worktree_deletion::report(
                                &self.project_ui.deleted,
                                &latest,
                                &worktree_restore::saved(&saved),
                            );
                            self.project_ui.deleted.push(latest);
                            if notice.severity == NoticeSeverity::Success {
                                self.resolve_notice(NoticeKey::WorktreesDeleted);
                            }
                            self.status = Some(self.offer_worktree_restore(notice, saved));
                        }
                        self.report_kept_chat_work(&kept);
                        // Reading a repository lists all its worktrees, so
                        // one that many leave is read once they are gone.
                        let refresh = if batched {
                            self.settle_worktree_batch()
                        } else {
                            self.repository_load_task(
                                target.repository,
                                Some(target.project),
                                false,
                            )
                        };
                        return Task::batch([
                            select,
                            emptied,
                            Task::batch(receipts),
                            refresh,
                            self.lifecycle_sweep(),
                            self.sync_chrome(),
                        ]);
                    }
                }
            }
            Action::Finished(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        "Couldn't open that app.",
                        error,
                    ));
                }
            }
        }
        Task::none()
    }

    /// Forgets the failed deletion of `id`, keeping the worktree. A deletion
    /// still under way is not the user's to dismiss.
    fn dismiss_failed_worktree_deletion(&mut self, id: WorktreeId) {
        if self
            .project_ui
            .deletions
            .get(&id)
            .is_some_and(|deletion| deletion.failure.is_some())
        {
            self.project_ui.deletions.remove(&id);
            self.resolve_notice(NoticeKey::WorktreeDelete(id));
            self.sync_worktree_operation_rows();
        }
    }

    /// Every route to a single worktree's confirmation comes here.
    fn ask_worktree_deletion(&mut self, target: Target, cause: Cause) -> Task<Message> {
        if let Some(reason) = self.unreadable_deletion_blocker(target.project) {
            self.status = Some(TransientNotice::warning(Raised::Asked, reason));
            return Task::none();
        }
        let blocker = self.worktree_deletion_blocker(&target);
        let failed = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get(&id))
            .and_then(|deletion| Some((&deletion.cause, deletion.failure.as_ref()?)));
        let changed = failed.is_some_and(|(_, failure)| failure.reconfirm);
        // What kept it from a dismissal doesn't keep it from the person.
        let failure = failed
            .filter(|(earlier, _)| **earlier == cause)
            .map(|(_, failure)| failure.reason.clone());
        // Confirming again keeps what they said about the branch, if the
        // dialog asked.
        let delete_branch = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get(&id))
            .and_then(|deletion| match &deletion.consent {
                Consent::Review {
                    review,
                    delete_branch,
                } => worktree_deletion::landed_branch(review)
                    .map(|branch| (branch.to_owned(), *delete_branch)),
                Consent::Device(_) => None,
            });
        let (check, handle) = if blocker.is_none() {
            self.check_worktree_deletion(&target, &cause)
        } else {
            None
        }
        .unzip();
        self.project_ui.dialog = Some(Dialog {
            target,
            cause,
            blocker,
            failure,
            changed,
            delete_branch,
            delete_when_answered: None,
            opened: Instant::now(),
            _check: handle,
            left_out: Default::default(),
        });
        let focus =
            iced::widget::operation::focus(self.project_dialog_focus()).map(cosmic::Action::App);
        Task::batch([focus, check.unwrap_or_else(Task::none)])
    }

    /// Starts a deletion asked for on the worktree's row, and takes the
    /// keyboard on to the row beside it, as deleting a channel does: nothing
    /// is left to do on one that is going. Leaving the worktree that is shown
    /// takes it to the pane shown instead.
    fn delete_worktree_from_its_row(
        &mut self,
        target: Target,
        consent: Consent,
        cause: Cause,
    ) -> (Task<Message>, Task<Message>) {
        let Some(worktree) = target.worktree else {
            return (Task::none(), Task::none());
        };
        self.leave_worktree_row(target.project, worktree, |app| {
            app.start_worktree_deletion(target, consent, cause)
        })
    }

    /// Tries a failed deletion again from the worktree's row in the sidebar.
    /// The button that does goes with the failure, so the keyboard goes on as
    /// in [`Self::delete_worktree_from_its_row`].
    pub(super) fn retry_deletion_from_its_row(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> (Task<Message>, Task<Message>) {
        self.leave_worktree_row(project, worktree, |app| {
            app.handle_project_action(Action::RetryDelete(worktree))
        })
    }

    /// Runs `start`, and if `worktree` is being deleted after it, takes the
    /// keyboard from its row in the sidebar to the one beside it.
    fn leave_worktree_row(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
        start: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> (Task<Message>, Task<Message>) {
        let row = crate::sidebar::SelectionRow::Worktree(project, worktree);
        let beside = self.sidebar_row_beside(&[row]);
        let shown = (self.durable.active_channel, self.active_workspace.clone());
        let started = start(self);
        let moved = shown != (self.durable.active_channel, self.active_workspace.clone())
            && self.workspace.focused().is_some();
        let leaves = self.project_ui.is_deleting(worktree) && !moved;
        let next = Self::hand_on_from_sidebar_rows([row], beside.filter(|_| leaves));
        (started, next)
    }

    /// Registers a confirmed deletion on its row and starts it.
    ///
    /// The workspace leaves the worktree now rather than once it is gone, so
    /// nothing the user does in the meantime lands in a directory whose
    /// sessions are being closed.
    fn start_worktree_deletion(
        &mut self,
        target: Target,
        consent: Consent,
        cause: Cause,
    ) -> Task<Message> {
        let Some(capture) = self.register_worktree_deletion(&target, consent, cause) else {
            return Task::none();
        };
        self.sync_worktree_operation_rows();
        self.leave_and_delete_worktree(target, capture)
    }

    /// Registers a confirmed deletion, unless it is refused, and says so.
    fn register_worktree_deletion(
        &mut self,
        target: &Target,
        consent: Consent,
        cause: Cause,
    ) -> Option<WorktreeRemovalCapture> {
        let id = target.worktree?;
        // A pending dismissal can have started deleting the same worktree
        // since the sidebar asked. Its result still owns the row.
        if self.project_ui.is_deleting(id) {
            return None;
        }
        // Git here would remove this computer's checkout at that path; every
        // route to a deletion, a selection's included, meets this.
        if self.refuse_project_elsewhere(target.project) {
            return None;
        }
        self.resolve_notice(NoticeKey::WorktreeDelete(id));
        self.project_ui.batch.retried(id);
        let start = worktree_deletion::Start::default();
        let mut capture = self.capture_worktree_removal(target);
        capture.attempt = Some(start.clone());
        if !self.project_ui.deletion_running() {
            self.project_ui.deleted.clear();
            self.project_ui.saved_work.clear();
        }
        self.project_ui.deletions.insert(
            id,
            Deletion {
                row_report: None,
                closed_editors: Vec::new(),
                target: target.clone(),
                started_at: Instant::now(),
                consent,
                cause,
                start,
                failure: None,
            },
        );
        Some(capture)
    }

    /// Moves the window out of a worktree whose deletion is registered, and
    /// runs that.
    fn leave_and_delete_worktree(
        &mut self,
        target: Target,
        capture: WorktreeRemovalCapture,
    ) -> Task<Message> {
        let on_target_workspace = self
            .active_workspace
            .as_deref()
            .is_some_and(|active| active.starts_with(&target.path));
        let on_target_channel = self.durable.active_channel.is_some_and(|channel| {
            self.channel_matches_worktree(channel, target.project, &target.path)
        });
        let leave = if on_target_workspace || on_target_channel {
            self.leave_deleted_worktree(&target, DurableChange::Navigation)
        } else {
            Task::none()
        };
        Task::batch([leave, self.run_worktree_deletion(target, capture)])
    }

    fn worktree_fallback_checkout(&self, target: &Target) -> PathBuf {
        self.sidebar_model
            .project(target.project)
            .map(super::worktree_ui::project_main_checkout)
            .unwrap_or_else(|| {
                crate::workspace_model::primary_checkout(&target.repository).to_path_buf()
            })
    }

    /// Leaves a worktree that is being deleted or has been deleted, landing in
    /// the project's main checkout channel whenever channels are available for
    /// it and falling back to the main checkout strip otherwise.
    fn leave_deleted_worktree(&mut self, target: &Target, change: DurableChange) -> Task<Message> {
        let fallback = self.worktree_fallback_checkout(target);
        if self.sidebar_model.project(target.project).is_some()
            && !self.awaiting_device_checkouts(target.project)
        {
            let root = self
                .refresh_worktree_owners(Some(&fallback))
                .expect("a fallback checkout resolves to a root");
            if !self.legacy_strip_holds_panes(&root) {
                let target_channel = match self.channel_for_checkout(target.project, None) {
                    Some(channel) => self
                        .worktree_protections
                        .protect_next(&root)
                        .is_ok()
                        .then_some((channel, false)),
                    None if !self.workspace_write_held() => self
                        .create_channel(
                            target.project,
                            String::new(),
                            crate::model::ChannelTitleSource::Manual,
                            None,
                        )
                        .map(|channel| (channel, true)),
                    None => None,
                };
                if let Some((channel, created)) = target_channel {
                    let task = self.show_channel(channel, change);
                    if created {
                        self.persist();
                    }
                    if self.durable.active_channel == Some(channel) {
                        return task;
                    }
                }
            }
        }
        self.show_worktree(fallback, false, change).1
    }

    /// Runs the deletion once no session in the worktree is still starting:
    /// one that is would come up after its directory had been emptied.
    fn run_worktree_deletion(
        &mut self,
        target: Target,
        capture: WorktreeRemovalCapture,
    ) -> Task<Message> {
        if self.workspace_write_held() {
            if let Some(id) = target.worktree
                && let Some(deletion) = self.project_ui.deletions.get(&id)
            {
                self.project_ui.held_worktree_deletions.insert(
                    id,
                    HeldDeletion {
                        registry: self.workspace_model.identity,
                        started_at: deletion.started_at,
                        target,
                        capture,
                    },
                );
            }
            return Task::none();
        }
        let inside = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && card_belongs_to(card, &target.path))
            .map(|card| card.id)
            .collect::<Vec<_>>();
        self.chat_ui.give_up_waiting(inside.iter().copied());
        if inside
            .iter()
            .any(|&card| self.pending_terminal_spawn(card) || self.chat_start_in_flight(card))
        {
            return cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Message::ProjectUi(Action::AwaitSessions(target, Box::new(capture)))
            });
        }
        let Some(Deletion {
            start,
            consent,
            cause,
            ..
        }) = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get(&id))
            .cloned()
        else {
            return Task::none();
        };
        let subject = self.deletion_subject(&target);
        // This window's language servers run in the worktree, and the daemon
        // deletes nothing a program still runs in.
        if capture.device == removal_device_key() {
            let closed = self
                .lsp_ui
                .manager
                .remove_captured_worktree(capture.lsp.clone());
            let editors = self.clear_removed_lsp_documents(&closed);
            if let Some(deletion) = target
                .worktree
                .and_then(|id| self.project_ui.deletions.get_mut(&id))
            {
                deletion.closed_editors = editors;
            }
        }
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        cosmic::task::future(async move {
            let release = move |subject: &Subject, done: &Done| {
                if let Some(store) = store
                    && let Some(removed) = &done.worktree
                    && let Err(errors) = crate::repository::release_deleted_worktree_creations(
                        store.as_ref(),
                        removed,
                    )
                {
                    // The worktree is gone either way; what stays held is
                    // only the chance to create the same one again.
                    for error in errors {
                        tracing::warn!(
                            worktree = %subject.path.display(),
                            %error,
                            "could not release the deleted worktree's creation"
                        );
                    }
                }
            };
            let result = match subject {
                Some(subject) => {
                    worktree_deletion::deleted(start, subject, consent, cause, release).await
                }
                None => Err(Failure::retry("The project is no longer open.")),
            };
            Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result,
            })
        })
    }

    /// Leaving was called off. A deletion that lost the race to begin can
    /// never run, even if its turn comes before we see the cancellation.
    /// Settle it now, without waiting for the workspace or a free turn.
    pub(super) fn keep_worktree_deletions(&mut self, leaving: LeavingBy) -> Task<Message> {
        let mut editors = Vec::new();
        let mut kept = Vec::new();
        for (&id, deletion) in &mut self.project_ui.deletions {
            if let Some(reason) = deletion.start.keep(leaving)
                && deletion.failure.is_none()
            {
                kept.push((id, deletion.target.clone(), reason));
                editors.append(&mut deletion.closed_editors);
            }
        }
        if kept.is_empty() {
            return Task::none();
        }
        for (id, target, reason) in kept {
            self.project_ui.held_worktree_deletions.remove(&id);
            self.record_deletion_failure(&target, Failure::reconfirm(reason));
        }
        self.sync_worktree_operation_rows();
        let mut tasks = vec![
            self.lifecycle_sweep(),
            self.attach_next_restored_agent(),
            self.settle_worktree_batch(),
        ];
        // A failed device switch can have its own refusal in this update.
        self.report_status_notice();
        for card in editors {
            if self.lsp_document(card).is_none() {
                tasks.push(self.resync_lsp_document(card));
            }
        }
        Task::batch(tasks)
    }

    pub(super) fn resume_workspace_worktree_deletions(&mut self) -> Task<Message> {
        let held = std::mem::take(&mut self.project_ui.held_worktree_deletions);
        let mut tasks = Vec::with_capacity(held.len());
        for (id, held) in held {
            let Some(deletion) = self.project_ui.deletions.get(&id) else {
                continue;
            };
            if deletion.started_at != held.started_at || deletion.failure.is_some() {
                continue;
            }
            // What changed while the deletion waited was never confirmed,
            // so its row asks again.
            let refusal = if let Some(reason) = deletion.start.refusal() {
                Some(Failure::reconfirm(reason))
            } else if held.registry != self.workspace_model.identity
                || self
                    .sidebar_model
                    .project(held.target.project)
                    .is_none_or(|project| project.repository != held.target.repository)
                || held.capture.device != removal_device_key()
            {
                Some(Failure::reconfirm(
                    "Your projects changed while the deletion waited, so nothing was deleted.",
                ))
            } else {
                let original = self.original_removal_cards(&held.target, &held.capture);
                self.capture_worktree_removal(&held.target)
                    .cards
                    .iter()
                    .any(|owner| !original.contains(&owner.state.id))
                    .then(|| {
                        Failure::reconfirm(
                            "Panes opened in the worktree while the deletion waited, so \
                             nothing was deleted.",
                        )
                    })
                    .or_else(|| {
                        self.worktree_deletion_blocker(&held.target)
                            .map(Failure::retry)
                    })
            };
            if let Some(failure) = refusal {
                self.worktree_deletion_failed(&held.target, failure);
                tasks.push(self.settle_worktree_batch());
                continue;
            }
            self.project_ui.deletions.get_mut(&id).unwrap().started_at = Instant::now();
            tasks.push(self.run_worktree_deletion(held.target, held.capture));
        }
        Task::batch(tasks)
    }

    /// Refuses, and says so, to start anything in `directory` while the
    /// worktree it is in is being deleted.
    pub(super) fn refuse_in_deleting_worktree(&mut self, directory: &Path) -> bool {
        let Some(reason) = self.deleting_worktree_reason(directory) else {
            return false;
        };
        self.status = Some(TransientNotice::warning(Raised::Asked, reason));
        true
    }

    /// Refuses, and says so, to start an agent in a project whose main
    /// checkout can't be found.
    pub(super) fn refuse_without_main_checkout(&mut self, directory: &Path) -> bool {
        let Some(reason) = self.missing_checkout_reason(directory) else {
            return false;
        };
        self.status = Some(TransientNotice::error(Raised::Asked, reason));
        true
    }

    /// Why no agent may start in `directory`: all it holds is Git's own data
    /// for a project whose main checkout can't be found.
    pub(super) fn missing_checkout_reason(&self, directory: &Path) -> Option<&'static str> {
        (!crate::device::is_remote()
            && self
                .sidebar_model
                .projects
                .iter()
                .any(|project| project.repository == directory && project.lacks_main_checkout()))
        .then_some(crate::project_location::NO_MAIN_CHECKOUT)
    }

    /// Why nothing may start in `directory`: the project or worktree it is
    /// in is being removed.
    pub(super) fn deleting_worktree_reason(&self, directory: &Path) -> Option<&'static str> {
        if self.sidebar_model.projects.iter().any(|project| {
            (self.project_ui.removing.contains_key(&project.repository)
                || self.project_ui.closing.contains_key(&project.id))
                && self.project_session_scope(project.id).contains(directory)
        }) {
            return Some("That project is being removed.");
        }
        self.project_ui
            .deleting_directory(directory)
            .then_some("That worktree is being deleted.")
    }

    /// Refuses, and says so, to start a session for `card` while the
    /// worktree it works in is being deleted.
    pub(super) fn refuse_for_deleting_card(&mut self, card: CardId) -> bool {
        let Some(reason) = self.deleting_card_reason(card) else {
            return false;
        };
        self.status = Some(TransientNotice::warning(Raised::Asked, reason));
        true
    }

    /// Why no session may start for `card`: the project or worktree it works
    /// in is being removed.
    pub(super) fn deleting_card_reason(&self, card: CardId) -> Option<&'static str> {
        let state = self.card_state(card)?;
        if self.sidebar_model.projects.iter().any(|project| {
            (self.project_ui.removing.contains_key(&project.repository)
                || self.project_ui.closing.contains_key(&project.id))
                && self.project_owns_card(
                    project.id,
                    state,
                    &self.project_session_scope(project.id),
                )
        }) {
            return Some("That project is being removed.");
        }
        self.project_ui
            .deleting_card(state)
            .then_some("That worktree is being deleted.")
    }

    /// Removes a listed project, once the person confirms it when `ask`.
    pub(super) fn remove_project(&mut self, id: ProjectId, ask: bool) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(id) else {
            return Task::none();
        };
        if self.project_ui.removing.contains_key(&project.repository) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Project removal is already in progress.",
            ));
            return Task::none();
        }
        let channels = self
            .workspace_model
            .project_channels(&project.repository)
            .map(|channel| channel.id)
            .collect();
        let asked = self.ask_project_removal(id, channels, false);
        self.confirm_removal_unless(ask, asked)
    }

    /// Removes a project whose checkout this window can't read, asking first
    /// unless the person chose not to be asked.
    pub(super) fn remove_unavailable_project(&mut self, repository: &Path) -> Task<Message> {
        let asked = self.ask_unavailable_project_removal(repository, None, false);
        self.confirm_removal_unless(self.asks(REMOVAL), asked)
    }

    /// Leaves the removal just prepared to its question, `asked`, or answers
    /// it as Remove would, with every check that makes.
    fn confirm_removal_unless(&mut self, ask: bool, asked: Task<Message>) -> Task<Message> {
        if ask || self.project_ui.remove_dialog.is_none() || self.workspace_write_held() {
            return asked;
        }
        self.handle_project_action(Action::ConfirmRemove)
    }

    /// Where the open project or worktree question takes the keyboard.
    pub(super) fn project_dialog_focus(&self) -> widget::Id {
        let held = self.workspace_write_held();
        if let Some(removal) = &self.project_ui.remove_dialog {
            super::dialog_ui::Question::RemoveProject.initial_focus_if(
                !held && !removal.changed,
                widget::Id::new("dialog.project.remove.cancel"),
                widget::Id::new("dialog.project.remove.confirm"),
            )
        } else {
            let ready = !held
                && self.project_ui.dialog.as_ref().is_some_and(|dialog| {
                    dialog.blocker.is_none()
                        && !dialog.changed
                        && dialog.target.worktree.is_some_and(|worktree| {
                            self.worktree_deletion_expected(&[(worktree, &dialog.target.path)])
                        })
                });
            super::dialog_ui::Question::DeleteWorktree.initial_focus_if(
                ready,
                delete_cancel_id(),
                delete_confirm_id(),
            )
        }
    }

    fn ask_project_removal(
        &mut self,
        id: ProjectId,
        channels: BTreeSet<ChannelId>,
        changed: bool,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(id) else {
            return Task::none();
        };
        self.project_ui.remove_dialog = Some(ProjectRemoval {
            project: Some(id),
            repository: project.repository.clone(),
            kind: project.kind,
            name: project.name.clone(),
            local_channels: self.local_removal_channels(id, &channels),
            channels,
            registry: self.workspace_model.identity,
            changed,
        });
        self.dismiss_confirmation(REMOVAL);
        iced::widget::operation::focus(self.project_dialog_focus()).map(cosmic::Action::App)
    }

    /// Asks to remove a shared project whose checkout this window cannot
    /// read, from its unavailable row. It has no listed project, and so no
    /// local channels, editors or worktrees to account for; the registry's
    /// channels are all the dialog has to name: `channels` when the registry
    /// has just said which they are, or those this window last heard of.
    fn ask_unavailable_project_removal(
        &mut self,
        repository: &Path,
        channels: Option<BTreeSet<ChannelId>>,
        changed: bool,
    ) -> Task<Message> {
        let Some(row) = self
            .sidebar_model
            .unavailable_projects
            .iter()
            .find(|row| row.repository == repository)
        else {
            return Task::none();
        };
        if self.project_ui.removing.contains_key(repository) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Project removal is already in progress.",
            ));
            return Task::none();
        }
        let name = row.name.clone();
        let model = &self.workspace_model;
        self.project_ui.remove_dialog = Some(ProjectRemoval {
            project: None,
            repository: repository.to_path_buf(),
            kind: model
                .project(repository)
                .map_or_else(Default::default, |project| project.kind),
            name,
            channels: channels.unwrap_or_else(|| {
                model
                    .project_channels(repository)
                    .map(|channel| channel.id)
                    .collect()
            }),
            local_channels: BTreeSet::new(),
            registry: model.identity,
            changed,
        });
        self.dismiss_confirmation(REMOVAL);
        iced::widget::operation::focus(self.project_dialog_focus()).map(cosmic::Action::App)
    }

    /// What removing the project leaves where it is.
    fn project_removal_kept(&self, removal: &ProjectRemoval) -> String {
        // A project that could not be read may have no folder left to
        // keep, so its dialog says why it could not be read and promises
        // only that removing it touches nothing on disk.
        match self.project_removal_read_failure(removal) {
            Some(reason) => format!(
                "Couldn’t read this project. {} Any project files stay {}.",
                crate::ui_controls::sentence(reason),
                files_stay()
            ),
            None => match removal.kind {
                ProjectKind::Folder => {
                    format!("The folder and its files stay {}.", files_stay())
                }
                ProjectKind::Git => format!(
                    "The repository, worktrees, and branches stay {}.",
                    files_stay()
                ),
            },
        }
    }

    /// Why the project a removal names could not be read, as its row says
    /// now: the listed project's failed read, or the unavailable row's.
    fn project_removal_read_failure(&self, removal: &ProjectRemoval) -> Option<&str> {
        match removal.project {
            Some(project) => self.sidebar_model.project(project)?.unreachable.as_deref(),
            None => self
                .sidebar_model
                .unavailable_projects
                .iter()
                .find(|row| row.repository == removal.repository)
                .map(|row| row.reason.as_str()),
        }
    }

    /// Confirms a removal asked for from an unavailable row. A checkout that
    /// loaded meanwhile is a listed project now, with whatever that brings
    /// to confirm, so it is asked about again as one.
    fn confirm_unavailable_project_removal(&mut self, removal: ProjectRemoval) -> Task<Message> {
        if let Some(project) = self.project_for_repository(&removal.repository) {
            let channels = self
                .workspace_model
                .project_channels(&removal.repository)
                .map(|channel| channel.id)
                .collect();
            return self.ask_project_removal(project, channels, true);
        }
        if !self
            .sidebar_model
            .unavailable_projects
            .iter()
            .any(|row| row.repository == removal.repository)
        {
            // Removed elsewhere, or closed, while the dialog was open.
            return self.project_dialog_closed();
        }
        if self.workspace_model.identity != removal.registry {
            return self.ask_unavailable_project_removal(&removal.repository, None, true);
        }
        self.start_project_removal(removal, Vec::new())
    }

    /// Asks the registry to remove a confirmed project, with `worktrees`
    /// marked as being removed until it answers.
    fn start_project_removal(
        &mut self,
        removal: ProjectRemoval,
        worktrees: Vec<PathBuf>,
    ) -> Task<Message> {
        let repository = removal.repository.clone();
        self.project_ui
            .removing
            .insert(repository.clone(), worktrees);
        let request = uuid::Uuid::new_v4();
        self.project_ui
            .remove_requests
            .insert(repository.clone(), request);
        self.project_ui
            .confirmed_local_channels
            .insert(repository.clone(), removal.local_channels.clone());
        let close = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || remove_project_from_cagents(&removal))
                .await
                .map_err(|error| ProjectRemovalError::Failed(error.to_string()))
                .and_then(|result| result);
            Message::ProjectUi(Action::RemovedProject {
                repository,
                request,
                result: result.map(Box::new),
            })
        });
        let remember = self.commit_confirmation(REMOVAL);
        Task::batch([remember, close, self.project_dialog_closed()])
    }

    fn local_removal_channels(
        &self,
        project: ProjectId,
        registered: &BTreeSet<ChannelId>,
    ) -> BTreeSet<ChannelId> {
        self.durable
            .channels
            .iter()
            .filter(|channel| {
                channel.project_id == project
                    && !channel.shared
                    && !registered.contains(&channel.id)
            })
            .map(|channel| channel.id)
            .collect()
    }

    /// Hands focus back to whatever the dialog covered.
    fn project_dialog_closed(&mut self) -> Task<Message> {
        Task::batch([
            self.focus_after_dialog(),
            self.lifecycle_sweep(),
            self.sync_chrome(),
        ])
    }

    /// Shows each deletion on its worktree's row. A read of the checkout
    /// rebuilds the rows, so this runs after every one; a failure whose
    /// worktree the read no longer lists has nothing left to retry.
    pub(super) fn sync_worktree_deletion_rows(&mut self) {
        let projects = &mut self.sidebar_model.projects;
        let mut gone = Vec::new();
        self.project_ui.deletions.retain(|id, deletion| {
            let kept = deletion.failure.is_none()
                || projects
                    .iter()
                    .flat_map(|project| &project.worktrees)
                    .any(|worktree| worktree.id == *id);
            if !kept {
                gone.push(*id);
            }
            kept
        });
        // Few rows are ever being deleted, and one is borrowed to change it
        // only where that changed, so the others aren't copied for it.
        let changed = projects
            .iter()
            .enumerate()
            .flat_map(|(project, entity)| {
                let rows = entity.worktrees.iter().enumerate();
                rows.map(move |(row, worktree)| (project, row, worktree))
            })
            .filter_map(|(project, row, worktree)| {
                let deletion = self.project_ui.row_deletion(worktree.id);
                (worktree.deletion != deletion).then_some((project, row, deletion))
            })
            .collect::<Vec<_>>();
        for (project, row, deletion) in changed {
            projects[project].worktrees[row].deletion = deletion;
        }
        let deletions = &self.project_ui.deletions;
        self.candidates_ui.set_deletions(
            deletions
                .iter()
                .filter_map(|(id, deletion)| {
                    let shown = self.project_ui.row_deletion(*id)?;
                    Some((deletion.target.path.clone(), shown))
                })
                .collect(),
        );
        for id in gone {
            self.resolve_notice(NoticeKey::WorktreeDelete(id));
        }
    }

    fn deletion_row_in_view(&self, target: &Target) -> bool {
        self.candidates_watched() && self.candidates_ui.shows_failed_deletion(&target.path)
    }

    /// Report every refusal through the same path, even one that refused a
    /// retry before it began. A batch speaks once at the end. The location
    /// of saved work always gets a notice, for the row can forget it.
    fn worktree_deletion_failed(&mut self, target: &Target, failure: Failure) {
        self.record_deletion_failure(target, failure);
        self.sync_worktree_operation_rows();
    }

    fn record_deletion_failure(&mut self, target: &Target, failure: Failure) {
        let batched = self.project_ui.batch.holds(target.worktree);
        self.project_ui.batch.finish(target, Err(&failure));
        let saved = failure.reason.contains(SNAPSHOT_REFS);
        let by_row = !batched && !saved && self.deletion_row_in_view(target);
        if by_row && let Some(id) = target.worktree {
            self.resolve_notice(NoticeKey::WorktreeDelete(id));
        } else if !batched || saved {
            let mut notice = worktree_deletion::with_retrieval(
                deletion_notice(target, &failure),
                &worktree_restore::saved(&self.project_ui.saved_work),
            );
            // An immediate sidebar retry can fail with the exact same words
            // in one update. Vary the message so the status live region still
            // announces the new refusal.
            if !failure.reconfirm
                && self
                    .status
                    .as_ref()
                    .is_some_and(|prior| prior.message == notice.message)
            {
                notice.message = format!("Tried again. {}", notice.message);
            }
            self.report_status_notice();
            self.status = Some(notice);
        }
        if let Some(deletion) = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get_mut(&id))
        {
            deletion.row_report = by_row.then(|| {
                let words = deletion_notice(target, &failure).message;
                // A retry can fail in the same update that withdrew the old
                // reason. Give the live region different words each time.
                if !failure.reconfirm && deletion.row_report.as_ref() == Some(&words) {
                    format!("Tried again. {words}")
                } else {
                    words
                }
            });
            deletion.failure = Some(failure);
        }
    }

    fn worktree_deletion_blocker(&self, target: &Target) -> Option<String> {
        if self.session.is_none() {
            return Some("cagents can't save right now, so nothing can be deleted safely.".into());
        }
        let Some(id) = target.worktree else {
            return Some("The primary repository cannot be deleted.".into());
        };
        let Some(project) = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.id == target.project)
        else {
            return Some("The project is no longer open.".into());
        };
        if let Some(reason) = self.unreadable_deletion_blocker(project.id) {
            return Some(reason.into());
        }
        let Some(worktree) = project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == id && worktree.path == target.path)
        else {
            return Some("The worktree changed. Try again once the project updates.".into());
        };
        listed_worktree_blocker(project, worktree, &self.saving_worktrees())
    }

    /// The worktrees of the editors that are saving a file.
    fn saving_worktrees(&self) -> Vec<&Path> {
        self.cards
            .values()
            .filter_map(|runtime| match runtime {
                CardRuntime::Repository(runtime) if runtime.is_saving() => {
                    Some(runtime.descriptor.worktree.as_path())
                }
                _ => None,
            })
            .collect()
    }

    /// What a deletion of `worktrees` means for the work open editors in them
    /// hold: edits, and saves that never finished. Those editors stay open, in
    /// their channel if they are in one. Outside every channel, a worktree
    /// that is gone has no row to show them from.
    fn unsaved_editors_in(&self, worktrees: &[&Path]) -> impl Iterator<Item = &'static str> {
        let worktrees: HashSet<_> = worktrees.iter().copied().collect();
        let (mut edits, mut saves, mut unlisted) = (false, false, false);
        for (id, runtime) in &self.cards {
            let CardRuntime::Repository(runtime) = runtime else {
                continue;
            };
            if !runtime.blocks_navigation() || !is_within(&worktrees, &runtime.descriptor.worktree)
            {
                continue;
            }
            if !self
                .durable
                .channels
                .iter()
                .any(|channel| channel.cards.contains(id))
            {
                unlisted = true;
            } else if runtime.is_dirty() {
                edits = true;
            } else {
                saves = true;
            }
        }
        [
            edits.then_some("Unsaved edits stay in their open editors, but their files are deleted."),
            saves.then_some("An editor whose save didn't finish stays open, but its file is deleted."),
            unlisted.then_some(
                "An editor outside any channel has unsaved work, which may be hard to find afterwards. Save it first.",
            ),
        ]
        .into_iter()
        .flatten()
    }

    /// The terminals and chats this window shows inside `worktrees`.
    pub(super) fn worktree_card_sessions(
        &self,
        worktrees: &[&Path],
    ) -> HashMap<crate::model::TerminalId, crate::worktree_deletion::SessionKind> {
        let worktrees: HashSet<_> = worktrees.iter().copied().collect();
        self.durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && card_directory(card).is_some_and(|path| is_within(&worktrees, path))
            })
            .filter_map(card_session)
            .collect()
    }

    /// What the deletion of `worktrees` keeps, saves, closes and loses;
    /// `None` until every review is in. Several are counted, one is spelled
    /// out as `telling` has it.
    fn worktree_deletion_costs(
        &self,
        worktrees: &[(WorktreeId, &Path)],
        telling: worktree_deletion::Telling,
    ) -> Option<Costs> {
        let answers = worktrees
            .iter()
            .map(|(id, _)| self.project_ui.deletion_checks.answer(*id))
            .collect::<Option<Vec<_>>>()?;
        let reviews = answers
            .iter()
            .filter_map(|answer| answer.review())
            .collect::<Vec<_>>();
        let paths = worktrees.iter().map(|(_, path)| *path).collect::<Vec<_>>();
        let mut shared = worktrees
            .iter()
            .filter_map(|(id, _)| self.project_ui.deletion_checks.candidates(*id))
            .collect::<Vec<_>>();
        // One is named; several are counted.
        let named = (worktrees.len() == 1).then(|| shared.pop()).flatten();
        let mut reviewed = match reviews.as_slice() {
            [review] if worktrees.len() == 1 => worktree_deletion::consequences(review, telling),
            reviews => worktree_deletion::group_consequences(reviews.iter().copied(), shared.len()),
        };
        reviewed.lost.extend(named.map(str::to_owned));
        let mut lost = Vec::new();
        if answers
            .iter()
            .any(|answer| matches!(answer, Answer::DeviceRemovable(_)))
        {
            let several = worktrees.len() > 1;
            lost.push(worktree_deletion::older_device_note(several, telling));
        }
        lost.extend(self.unsaved_editors_in(&paths).map(Into::into));
        let sessions = self.deletion_sessions(&paths, &reviews);
        lost.extend(sessions.stopped);
        Some(Costs {
            reviewed,
            lost,
            closed: sessions.closed,
            disposable: (reviews.iter()).any(|review| worktree_deletion::takes_disposable(review)),
        })
    }

    /// [`Self::worktree_deletion_costs`], as the question about one worktree
    /// shows them: what is lost, what stops and what stays.
    fn worktree_deletion_rows(
        &self,
        worktree: (WorktreeId, &Path),
        branch_offered: bool,
    ) -> Vec<Element<'_, Message>> {
        let telling = worktree_deletion::Telling::Alone { branch_offered };
        Self::cost_rows(self.worktree_deletion_costs(&[worktree], telling))
    }

    /// [`Self::worktree_deletion_costs`], beneath a list that says of each
    /// worktree to delete what its review found and whether its terminals
    /// close, with those that lose or close something in the first `telling`
    /// rows. Totals add to that only when more worktrees are being deleted
    /// than fit without scrolling (`worktrees.len() > LISTED_WHOLE`), so a
    /// single deleted worktree's row warnings are never repeated verbatim
    /// beneath the list even when staying worktrees make the list longer.
    pub(super) fn listed_worktree_deletion_rows(
        &self,
        worktrees: &[(WorktreeId, &Path)],
        telling: usize,
    ) -> Vec<Element<'_, Message>> {
        let mut costs = self.worktree_deletion_costs(worktrees, worktree_deletion::Telling::Listed);
        if let Some(costs) = &mut costs {
            if worktrees.len() <= LISTED_WHOLE {
                costs.reviewed.lost.clear();
            }
            if worktrees.len() <= LISTED_WHOLE || telling <= LISTED_WHOLE {
                costs.reviewed.kept.clear();
                costs.closed = None;
            }
        }
        Self::cost_rows(costs)
    }

    fn cost_rows<'a>(costs: Option<Costs>) -> Vec<Element<'a, Message>> {
        let Some(costs) = costs else {
            return vec![super::notice_detail("Checking what would be lost…")];
        };
        // What can't be undone comes first.
        let reviewed = costs.reviewed;
        reviewed
            .lost
            .into_iter()
            .chain(costs.lost)
            .map(super::notice_warning)
            .chain(reviewed.kept.into_iter().map(super::notice_detail))
            .chain(
                (costs.disposable)
                    .then(|| super::notice_detail(worktree_deletion::TAKES_DISPOSABLE)),
            )
            .chain(costs.closed.map(super::notice_body))
            .collect()
    }

    /// Whether a question about deleting `worktrees` may keep the keyboard on
    /// Delete: nothing would be lost that whoever asked may not know of. So it
    /// may until every review is in: Delete pressed before that goes ahead only
    /// if there is nothing to show.
    fn worktree_deletion_expected(&self, worktrees: &[(WorktreeId, &Path)]) -> bool {
        !self.worktree_deletion_refused(worktrees.iter().map(|(id, _)| *id))
            && self
                .worktree_deletion_costs(worktrees, worktree_deletion::Telling::Listed)
                .is_none_or(|costs| costs.reviewed.lost.is_empty() && costs.lost.is_empty())
    }

    /// [`Self::worktree_deletion_expected`] of worktrees selected to go
    /// together. The question about one names the terminals it closes right
    /// above Delete. Those of a group can be on a row nobody has read, so
    /// they take the keyboard to Cancel, also before the reviews are in.
    pub(super) fn group_deletion_expected(&self, worktrees: &[(WorktreeId, &Path)]) -> bool {
        self.worktree_deletion_expected(worktrees) && self.closing_terminals(worktrees).is_empty()
    }

    /// Those of `worktrees` whose deletion closes a terminal, as far as this
    /// window and the reviews that are in know.
    pub(super) fn closing_terminals(
        &self,
        worktrees: &[(WorktreeId, &Path)],
    ) -> HashSet<WorktreeId> {
        use crate::worktree_deletion::SessionKind;
        let at: HashMap<&Path, WorktreeId> =
            worktrees.iter().map(|(id, path)| (*path, *id)).collect();
        let shown = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && card_session(card).is_some_and(|(_, kind)| kind == SessionKind::Terminal)
            })
            .filter_map(card_directory)
            .flat_map(Path::ancestors)
            .filter_map(|directory| at.get(directory).copied());
        let reviewed = worktrees.iter().map(|(id, _)| *id).filter(|id| {
            (self.project_ui.deletion_checks.answer(*id))
                .and_then(Answer::review)
                .is_some_and(|review| {
                    (review.sessions.iter()).any(|session| session.kind == SessionKind::Terminal)
                })
        });
        shown.chain(reviewed).collect()
    }

    /// Whether a review of `worktrees` is still on its way.
    pub(super) fn worktree_deletion_checking(
        &self,
        mut worktrees: impl Iterator<Item = WorktreeId>,
    ) -> bool {
        worktrees.any(|worktree| self.project_ui.deletion_checks.answer(worktree).is_none())
    }

    /// The check the open question waits for, if Delete may be pressed before
    /// its answer. Not on a second look at a worktree that changed: that one is
    /// for reading.
    fn pending_deletion_check(&self) -> Option<u64> {
        let dialog = self.project_ui.dialog.as_ref()?;
        if dialog.changed || dialog.blocker.is_some() {
            return None;
        }
        self.project_ui
            .deletion_checks
            .pending(dialog.target.worktree?)
    }

    /// Carries out a Delete that was pressed while `check` was under way, now
    /// that it is answered. This deletes someone's folder, so it goes ahead
    /// only if the answer holds nothing they haven't been shown, but for
    /// ignored build and dependency folders: most worktrees have some.
    /// Otherwise the question shows what it found and waits to be pressed
    /// again.
    fn settle_deletion_press(&mut self, worktree: WorktreeId, check: u64) -> Task<Message> {
        let pressed = self
            .project_ui
            .dialog
            .as_mut()
            .filter(|dialog| dialog.target.worktree == Some(worktree))
            .and_then(|dialog| dialog.delete_when_answered.take());
        if pressed != Some(check) {
            return self.yield_deletion_focus();
        }
        if self.deletion_has_nothing_to_show() {
            // It looks at every precondition again.
            return self.handle_project_action(Action::ConfirmDelete);
        }
        // Another press on its way was made before this could be read.
        if let Some(dialog) = &mut self.project_ui.dialog {
            dialog.opened = Instant::now();
        }
        self.yield_deletion_focus()
    }

    /// Whether the finished question would tell the person nothing that they
    /// need to know or decide: neither the daemon's answer nor this window has
    /// something that is lost, stopped or refused.
    fn deletion_has_nothing_to_show(&self) -> bool {
        let Some(dialog) = &self.project_ui.dialog else {
            return false;
        };
        let Some(worktree) = dialog.target.worktree else {
            return false;
        };
        let telling = worktree_deletion::Telling::Alone {
            branch_offered: false,
        };
        !dialog.changed
            && dialog.blocker.is_none()
            && self
                .project_ui
                .deletion_checks
                .answer(worktree)
                .is_some_and(worktree_deletion::nothing_to_show)
            && self
                .worktree_deletion_costs(&[(worktree, &dialog.target.path)], telling)
                .is_some_and(|costs| {
                    costs.reviewed.lost.is_empty()
                        && costs.lost.is_empty()
                        && costs.closed.is_none()
                })
    }

    /// Takes the keyboard from the open question's Delete to its Cancel once a
    /// review shows a loss or refuses. It never moves the other way: an Enter
    /// meant for Cancel may already be on its way.
    fn yield_deletion_focus(&self) -> Task<Message> {
        let (focus, confirm) = if self.project_ui.dialog.is_some() {
            (Some(self.project_dialog_focus()), delete_confirm_id())
        } else if let Some(focus) = self.sidebar_selection_focus() {
            (Some(focus), sidebar_selection_ui::focus_id())
        } else {
            (
                self.candidates_dismissal_focus(),
                candidates_selection_ui::focus_id(),
            )
        };
        focus
            .filter(|focus| *focus != confirm)
            .map_or_else(Task::none, |cancel| {
                crate::workspace_widget::focus_after_loading(confirm, cancel)
            })
    }

    /// What closes with the worktree at `path`, as the question about it alone
    /// says it. `None` until its review is in, or while that keeps it.
    fn group_member_closes(&self, worktree: WorktreeId, path: &Path) -> Option<String> {
        let answer = self.project_ui.deletion_checks.answer(worktree)?;
        answer.consent(false)?;
        let review = answer.review();
        self.deletion_sessions(&[path], review.as_slice()).closed
    }

    /// What deleting `worktree` saves and loses, for its place in a group's
    /// list. One that can't go with the group still says why it can't.
    fn group_member_consequences(&self, worktree: WorktreeId) -> worktree_deletion::Consequences {
        let checks = &self.project_ui.deletion_checks;
        let mut said = checks
            .answer(worktree)
            .and_then(Answer::review)
            .filter(|review| review.refusal().is_none())
            .map(|review| {
                worktree_deletion::consequences(review, worktree_deletion::Telling::Listed)
            })
            .unwrap_or_default();
        said.lost
            .extend(checks.candidates(worktree).map(str::to_owned));
        said
    }

    /// A worktree in a group's list: `name`, then why it can't go with the
    /// others, or `detail`, and what deleting it saves, loses and closes.
    pub(super) fn group_member_view<'a>(
        &self,
        name: &'a str,
        detail: &'a str,
        blocker: Option<String>,
        worktree: Option<(WorktreeId, &Path)>,
    ) -> Element<'a, Message> {
        let warning =
            |text| group_member_line(text, cosmic::theme::Text::Custom(design::warning_text));
        let said = worktree
            .map(|(worktree, _)| self.group_member_consequences(worktree))
            .unwrap_or_default();
        let closes = worktree
            .filter(|_| blocker.is_none())
            .and_then(|(worktree, path)| self.group_member_closes(worktree, path));
        let mut rows = vec![super::notice_body(name)];
        rows.push(match blocker {
            Some(blocker) => warning(blocker),
            None => super::notice_detail(detail),
        });
        rows.extend(said.lost.into_iter().map(warning));
        rows.extend(closes.map(|closes| group_member_line(closes, cosmic::theme::Text::Default)));
        rows.extend(said.kept.into_iter().map(super::notice_detail));
        widget::column::with_children(rows).into()
    }

    /// Agents working in any of `closing_repositories` that are shown in
    /// another (non-closing, non-internal) project's channel and therefore
    /// stay running when those projects close.
    pub(super) fn agents_kept_in_other_projects(
        &self,
        closing_repositories: &[&Path],
    ) -> Vec<KeptElsewhereAgent> {
        if closing_repositories.is_empty() {
            return Vec::new();
        }
        let closing: HashSet<&Path> = closing_repositories.iter().copied().collect();
        let internal = self.internal_channels();
        let mut seen_cards: HashSet<CardId> = HashSet::new();
        let mut seen_sessions: HashSet<crate::model::TerminalId> = HashSet::new();
        let mut kept = Vec::new();

        let channel_place =
            |channel_id: crate::model::ChannelId| -> Option<(PathBuf, String, String)> {
                if internal.contains(&channel_id) {
                    return None;
                }
                if let Some(model_ch) = self.workspace_model.channel(channel_id) {
                    let project = self
                        .workspace_model
                        .project(&model_ch.repository)
                        .map(|p| p.name.clone())
                        .or_else(|| {
                            self.sidebar_model
                                .projects
                                .iter()
                                .find(|p| p.repository == model_ch.repository)
                                .map(|p| p.name.clone())
                        })
                        .unwrap_or_else(|| {
                            crate::workspace_model::repository_display_name(
                                &model_ch.repository,
                                None,
                            )
                        });
                    let title = if model_ch.title.trim().is_empty() {
                        "Untitled".to_owned()
                    } else {
                        model_ch.title.clone()
                    };
                    return Some((model_ch.repository.clone(), project, title));
                }
                let local_ch = self
                    .durable
                    .channels
                    .iter()
                    .find(|ch| ch.id == channel_id)?;
                let project = self.sidebar_model.project(local_ch.project_id)?;
                let title = if local_ch.title.trim().is_empty() {
                    "Untitled".to_owned()
                } else {
                    local_ch.title.clone()
                };
                Some((project.repository.clone(), project.name.clone(), title))
            };

        // 1. Open hosted agents working in a closing repository and placed in
        // another project's channel.
        for agent in &self.workspace_model.agents {
            if agent.closed || !closing.contains(agent.spec.target.repository.as_path()) {
                continue;
            }
            let Some(channel_id) = agent.channel() else {
                continue;
            };
            let Some((other_repo, other_project, channel_title)) = channel_place(channel_id) else {
                continue;
            };
            if closing.contains(other_repo.as_path()) {
                continue;
            }
            let agent_card = CardId::from_uuid(agent.id.as_uuid());
            let view = self.workspace_model.views.iter().find(|view| {
                view.scope == crate::workspace_model::views::Scope::Channel(channel_id)
            });
            let in_view = view.and_then(|view| {
                view.panes.iter().find(|pane| {
                    pane.id == agent_card
                        || match (&pane.kind, &agent.session, &agent.console) {
                            (CardKind::Chat(s), Some(owner), _) => owner.id() == s.id,
                            (
                                CardKind::Terminal(s),
                                Some(crate::agent_execution::HostedSession::Terminal(owner)),
                                _,
                            ) => owner.id == s.id,
                            (CardKind::Terminal(s), _, Some(console)) => console.id == s.id,
                            _ => false,
                        }
                })
            });
            if in_view.is_none() && view.is_some_and(|view| view.retired.contains(&agent_card)) {
                continue;
            }
            let local_card = self.durable.cards.iter().find(|card| {
                card.existence.is_open()
                    && (card.id == agent_card
                        || match (&card.kind, &agent.session, &agent.console) {
                            (CardKind::Chat(s), Some(owner), _) => owner.id() == s.id,
                            (
                                CardKind::Terminal(s),
                                Some(crate::agent_execution::HostedSession::Terminal(owner)),
                                _,
                            ) => owner.id == s.id,
                            (CardKind::Terminal(s), _, Some(console)) => console.id == s.id,
                            _ => false,
                        })
            });
            let name = local_card
                .map(|card| self.card_display_title(card).trim().to_owned())
                .filter(|title| !title.is_empty())
                .or_else(|| {
                    in_view
                        .map(|pane| pane.shown_title().trim())
                        .filter(|title| !title.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    agent
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| agent.spec.provider.label().to_owned());

            seen_cards.insert(agent_card);
            if let Some(card) = local_card {
                seen_cards.insert(card.id);
            }
            if let Some(pane) = in_view {
                seen_cards.insert(pane.id);
            }
            if let Some(owner) = &agent.session {
                seen_sessions.insert(owner.id());
            }
            if let Some(console) = &agent.console {
                seen_sessions.insert(console.id);
            }
            kept.push(KeptElsewhereAgent {
                agent: name,
                project: other_project,
                channel: channel_title,
            });
        }

        // 2. Open moved chat panes working in a closing project but filed in
        // another project's channel (covers chats not tracked in
        // `workspace_model.agents`).
        let closing_project_ids: HashSet<ProjectId> = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| closing.contains(project.repository.as_path()))
            .map(|project| project.id)
            .collect();
        let card_channels: HashMap<CardId, ChannelId> = self
            .durable
            .channels
            .iter()
            .flat_map(|channel| channel.cards.iter().map(move |card| (*card, channel.id)))
            .collect();
        for card in &self.durable.cards {
            if !card.existence.is_open() || seen_cards.contains(&card.id) {
                continue;
            }
            let CardKind::Chat(session) = &card.kind else {
                continue;
            };
            if seen_sessions.contains(&session.id) {
                continue;
            }
            let Some(channel_id) = card_channels.get(&card.id).copied() else {
                continue;
            };
            let Some((other_repo, other_project, channel_title)) = channel_place(channel_id) else {
                continue;
            };
            if closing.contains(other_repo.as_path()) {
                continue;
            }
            let dir = session.launch.recipe.working_directory.as_path();
            let in_closing = self
                .worktree_paths
                .row_above(dir)
                .is_some_and(|(at, project, _)| {
                    closing_project_ids.contains(&project)
                        && !self.worktree_paths.rows(at).iter().any(|(listed, _)| {
                            self.sidebar_model
                                .project(*listed)
                                .is_some_and(|p| p.repository == other_repo)
                        })
                })
                || closing_repositories.iter().any(|repo| {
                    let root = crate::workspace_model::primary_checkout(repo);
                    dir.starts_with(root)
                        && !dir.starts_with(crate::workspace_model::primary_checkout(&other_repo))
                });
            if !in_closing {
                continue;
            }
            seen_cards.insert(card.id);
            seen_sessions.insert(session.id);
            let title = self.card_display_title(card).trim();
            let name = if title.is_empty() {
                session.launch.provider.label().to_owned()
            } else {
                title.to_owned()
            };
            kept.push(KeptElsewhereAgent {
                agent: name,
                project: other_project,
                channel: channel_title,
            });
        }

        kept
    }

    /// Dialog rows explaining which agents working in the project(s) being
    /// closed are shown in another project's channel and will keep running
    /// there.
    pub(super) fn kept_elsewhere_rows<'a>(
        &self,
        kept: &[KeptElsewhereAgent],
        subject: Option<&str>,
    ) -> Vec<Element<'a, Message>> {
        if kept.is_empty() {
            return Vec::new();
        }
        let heading = match (kept.len(), subject) {
            (1, Some(name)) => format!(
                "1 agent works in {name} from another project's channel and will keep running \
                 there:"
            ),
            (count, Some(name)) => format!(
                "{count} agents work in {name} from other projects' channels and will keep \
                 running there:"
            ),
            (1, None) => "1 agent works in these projects from another project's channel and will \
                          keep running there:"
                .to_owned(),
            (count, None) => format!(
                "{count} agents work in these projects from other projects' channels and will \
                 keep running there:"
            ),
        };
        let items = widget::column::with_children(
            kept.iter()
                .map(|item| {
                    super::notice_detail(format!(
                        "• {} — {} · {}",
                        item.agent, item.project, item.channel
                    ))
                })
                .collect::<Vec<_>>(),
        )
        .spacing(space::XS);
        let list: Element<'a, Message> = if kept.len() > LISTED_WHOLE {
            super::dialog_ui::scrolled_region(items, 160.0)
        } else {
            items.into()
        };
        vec![super::notice_body(heading), list]
    }

    pub(super) fn project_dialog_view(&self) -> Option<Element<'_, Message>> {
        let workspace_hold = self.workspace_write_hold_reason();
        if let Some(removal) = &self.project_ui.remove_dialog {
            // The removal deletes an automation's internal channel too, but
            // the person never sees it, so it isn't counted.
            let internal = self.internal_channels();
            let count = removal
                .channels
                .iter()
                .filter(|id| !internal.contains(id))
                .count()
                + removal.local_channels.len();
            let mut rows = vec![
                design::title("Remove project from cagents?").into(),
                super::notice_body(&removal.name),
                super::notice_detail(super::display_path(
                    removal
                        .project
                        .and_then(|id| self.sidebar_model.project(id))
                        .map_or_else(
                            || crate::workspace_model::primary_checkout(&removal.repository),
                            |project| project.folder(),
                        ),
                )),
                super::notice_body(removal_note(1, count)),
            ];
            let kept_elsewhere =
                self.agents_kept_in_other_projects(&[removal.repository.as_path()]);
            rows.extend(self.kept_elsewhere_rows(&kept_elsewhere, Some(&removal.name)));
            rows.push(super::notice_detail(self.project_removal_kept(removal)));
            if let Some(reason) = workspace_hold {
                rows.push(super::notice_detail(reason));
            }
            return Some(super::dialog_ui::confirmation_surface(
                super::dialog_ui::Question::RemoveProject,
                widget::column::with_children(rows).spacing(space::M),
                super::dialog_ui::confirmation_actions_beside(
                    self.asks(REMOVAL)
                        .then(|| self.dont_ask_again_control(REMOVAL, true)),
                    crate::ui_controls::button::secondary("Cancel")
                        .id(widget::Id::new("dialog.project.remove.cancel"))
                        .on_press(Message::ProjectUi(Action::Dismiss)),
                    crate::ui_controls::button::destructive("Remove project")
                        .id(widget::Id::new("dialog.project.remove.confirm"))
                        .on_press_maybe(
                            workspace_hold
                                .is_none()
                                .then_some(Message::ProjectUi(Action::ConfirmRemove)),
                        ),
                ),
                500.0,
            ));
        }
        let dialog = self.project_ui.dialog.as_ref()?;
        let target = &dialog.target;
        let mut rows: Vec<Element<'_, Message>> = vec![
            design::title("Delete worktree?").into(),
            super::notice_body(&target.label),
            super::notice_detail(super::display_path(&target.path)),
        ];
        rows.extend(dialog.left_out.notes().map(super::notice_detail));
        let answer = target
            .worktree
            .and_then(|worktree| self.project_ui.deletion_checks.answer(worktree));
        let pending = self.pending_deletion_check();
        let waiting = pending.is_some() && dialog.delete_when_answered == pending;
        // What a deletion would lose says nothing while it cannot run.
        let refusal = dialog
            .blocker
            .clone()
            .or_else(|| answer.and_then(Answer::refusal));
        if let Some(failure) = dialog.failure.as_deref().filter(|_| refusal.is_none()) {
            rows.push(super::notice_body(failure));
        }
        if let Some(refusal) = refusal {
            // Whatever stands in the way can be put right while this stays
            // open.
            rows.push(super::notice_body(refusal));
            rows.push(check_again_control(Message::ProjectUi(
                Action::CheckDeletionAgain,
            )));
        } else if waiting {
            rows.push(super::notice_detail(
                "Checking what would be lost. The worktree is deleted if there is nothing to tell you.",
            ));
        } else if let Some(worktree) = target.worktree {
            let offered = answer
                .and_then(Answer::review)
                .and_then(|review| Some((worktree_deletion::landed_branch(review)?, review)));
            rows.extend(
                self.worktree_deletion_rows((worktree, target.path.as_path()), offered.is_some()),
            );
            if let Some((branch, review)) = offered {
                let project = self.sidebar_model.project(target.project);
                rows.push(delete_branch_control(
                    branch,
                    dialog.deletes_branch(review, project),
                ));
            }
        }
        if let Some(reason) = workspace_hold {
            rows.push(super::notice_detail(reason));
        }
        // `ConfirmDelete` checks every precondition again first.
        let deletable = workspace_hold.is_none() && dialog.blocker.is_none();
        // Pressed during the check, Delete waits for the answer.
        let ready = deletable
            && match answer {
                Some(answer) => answer.consent(false).is_some(),
                None => pending.is_some() && !waiting,
            };
        let confirm = crate::ui_controls::button::destructive("Delete worktree")
            .instead(
                "Delete permanently",
                answer
                    .and_then(Answer::review)
                    .is_some_and(crate::worktree_deletion::Review::loses_content),
            )
            .id(delete_confirm_id())
            .on_press_maybe(ready.then_some(Message::ProjectUi(Action::ConfirmDelete)))
            .focus_stop(deletable && answer.is_none());
        let actions = super::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(delete_cancel_id())
                .on_press(Message::ProjectUi(Action::Dismiss)),
            confirm,
        );
        // The warning, what else closes and why a delete failed can run
        // long; they scroll, and the answers stay in reach.
        Some(super::dialog_ui::confirmation_surface(
            super::dialog_ui::Question::DeleteWorktree,
            widget::column::with_children(rows).spacing(space::M),
            actions,
            480.0,
        ))
    }
}

/// Asks again what a deletion would lose. It stands by the reason and never
/// in Delete's place, where the second click of a double-click would delete.
pub(super) fn check_again_control<'a>(message: Message) -> Element<'a, Message> {
    crate::ui_controls::button::secondary("Check again")
        .id(widget::Id::new("dialog.deletion.check-again"))
        .on_press(message)
        .into()
}

fn group_member_line<'a>(text: String, class: cosmic::theme::Text) -> Element<'a, Message> {
    widget::text::caption(text)
        .class(class)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// A worktree in a group's list that stays while the others go, and `why`.
pub(super) fn staying_member_view<'a>(
    name: &'a str,
    detail: &'a str,
    why: String,
) -> Element<'a, Message> {
    widget::column::with_children(vec![
        super::notice_body(name),
        super::notice_detail(detail),
        group_member_line(why, cosmic::theme::Text::Default),
    ])
    .into()
}

pub(super) const WORKTREE_REMOVED: &str = "worktree removed";

/// The tombstone a card gets when the container it lived in is deleted
/// outright, rather than the card itself being closed.
pub(super) fn removed_existence(reason: &str) -> Existence {
    Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: unix_millis(),
            reason: Some(reason.into()),
        },
    }
}

/// Whether a card lives inside the worktree at `path`: its process runs there,
/// or it views files there.
fn project_worktree_roots(project: &SidebarProject) -> Vec<PathBuf> {
    if project.kind == ProjectKind::Folder {
        return vec![project.repository.clone()];
    }
    let mut roots = project
        .worktrees
        .iter()
        .map(|worktree| worktree.path.clone())
        .collect::<Vec<_>>();
    let primary = project.primary_worktree();
    // Panes from before the main checkout was found name the key.
    let saved = project.is_relocated().then_some(&*project.repository);
    for root in [
        Some(primary).filter(|root| *root != project.repository),
        saved,
    ]
    .into_iter()
    .flatten()
    {
        if !roots.iter().any(|known| known == root) {
            roots.push(root.to_path_buf());
        }
    }
    roots
}

/// Whether `scope` holds `card` by its explicit filing, or else by where its
/// process works.
fn card_in_scope(card: &CardState, filed: Option<&PathBuf>, scope: &ProjectSessionScope) -> bool {
    if let Some(directory) = filed {
        return scope.contains(directory);
    }
    match &card.kind {
        CardKind::Terminal(session) => scope.contains(&session.launch.working_directory),
        CardKind::Chat(session) => scope.contains(&session.launch.recipe.working_directory),
        _ => false,
    }
}

fn card_belongs_to(card: &CardState, path: &Path) -> bool {
    card_directory(card).is_some_and(|directory| directory.starts_with(path))
}

/// Where `card` works, for one that works in a directory.
fn card_directory(card: &CardState) -> Option<&Path> {
    match &card.kind {
        CardKind::Terminal(session) => Some(&session.launch.working_directory),
        CardKind::Chat(session) => Some(&session.launch.recipe.working_directory),
        CardKind::Repository(view) => Some(&view.worktree),
        _ => None,
    }
}

/// The session `card` shows, as a review would list it. An agent's terminal
/// shows its chat, under the chat's id, so it closes as one.
pub(super) fn card_session(
    card: &CardState,
) -> Option<(
    crate::model::TerminalId,
    crate::worktree_deletion::SessionKind,
)> {
    use crate::worktree_deletion::SessionKind;
    match &card.kind {
        CardKind::Terminal(session)
            if crate::agent_execution::console_agent(&session.launch).is_none() =>
        {
            Some((session.id, SessionKind::Terminal))
        }
        CardKind::Terminal(session) => Some((session.id, SessionKind::Chat)),
        CardKind::Chat(session) => Some((session.id, SessionKind::Chat)),
        _ => None,
    }
}

/// Whether `path` is one of `directories` or inside one.
fn is_within(directories: &HashSet<&Path>, path: &Path) -> bool {
    path.ancestors()
        .any(|directory| directories.contains(directory))
}

/// What keeps a listed `worktree` from being deleted, while the editors of
/// the worktrees `saving` write their files.
fn listed_worktree_blocker(
    project: &SidebarProject,
    worktree: &SidebarWorktree,
    saving: &[&Path],
) -> Option<String> {
    if project.is_primary_worktree(&worktree.path) {
        return Some("The main checkout cannot be deleted.".into());
    }
    saving
        .iter()
        .any(|editor| editor.starts_with(&worktree.path))
        .then(|| "Wait for this worktree’s pending file saves before deleting it.".into())
}

fn close_sessions_in_scope(
    worktrees: &[PathBuf],
    project: Option<(&Path, uuid::Uuid)>,
    project_sessions: &ProjectSessionOwnership,
    removed: &HashSet<ChannelId>,
    cancellation: Option<&CancellationToken>,
) -> Result<ProjectSessionClosure, String> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err("Project removal was cancelled.".into());
    }
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    let mut client = match crate::control::ControlClient::connect(&socket) {
        Ok(client) => client,
        // No daemon means no sessions to close.
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return if project.is_some() {
                Err(
                    "cagents can't check what is running in this project while the background service is unavailable."
                        .into(),
                )
            } else {
                Ok(ProjectSessionClosure {
                    scope: ProjectSessionScope::new(worktrees.to_vec(), Vec::new()),
                    ownership: project_sessions.clone(),
                })
            };
        }
        Err(error) => {
            return Err(format!(
                "Cannot reach the background service to close its chats and terminals: {error}"
            ));
        }
    };
    let chats = client
        .list_chats()
        .map_err(|error| format!("Cannot list the worktree's chats: {error}"))?;
    // Project removal leaves every directory in place, unlike deleting a
    // worktree. Independently registered descendant projects keep their live
    // sessions, including those opened in another window.
    let mut project_sessions = project_sessions.clone();
    let scope = if let Some((project, registry)) = project {
        let projects = projects_for_session_close(&mut client, project, registry)?;
        let scope = shared_project_session_scope(worktrees, project, &projects, project_worktrees)?;
        add_saved_owners(
            &mut project_sessions,
            project,
            crate::instance::window_database_paths(),
            |id| Ok(removed.contains(&id)),
        )?;
        scope
    } else {
        ProjectSessionScope::new(worktrees.to_vec(), Vec::new())
    };
    for session in chats {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err("Project removal was cancelled.".into());
        }
        if !project_sessions.contains(session.id, &session.launch.recipe.working_directory, &scope)
        {
            continue;
        }
        let (closing, closed) = super::channel_ui::close_followed(&mut client, &socket, session);
        if let Err(error) = closed {
            client = crate::control::ControlClient::connect(&socket)
                .map_err(|reconnect| format!("Could not check that a chat closed: {reconnect}"))?;
            let live = client
                .list_chats()
                .map_err(|list| format!("Could not check that a chat closed: {list}"))?;
            if closing.still_runs(&live) {
                return Err(format!("Could not close a chat: {error}"));
            }
        }
    }
    // A native chat may retain its source PTY. Close the actor first, then
    // inventory terminals again because that close may have retired the PTY.
    let terminals = client
        .list()
        .map_err(|error| format!("Cannot list the worktree's terminals: {error}"))?;
    if !terminals.is_empty()
        && let Some((project, registry)) = project
    {
        projects_for_session_close(&mut client, project, registry)?;
    }
    for terminal in terminals {
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err("Project removal was cancelled.".into());
        }
        if !project_sessions.contains(
            terminal.session.id,
            &terminal.session.launch.working_directory,
            &scope,
        ) {
            continue;
        }
        let id = terminal.session.id;
        let result = if matches!(
            terminal.session.continuity,
            TerminalContinuity::Exited { .. }
                | TerminalContinuity::RelaunchAvailable {
                    last_exit: Some(_),
                    ..
                }
        ) {
            client
                .release_completed_terminal(terminal.session, true)
                .map_err(|error| error.to_string())
                .and_then(|outcome| match outcome {
                    crate::terminal::ipc::TerminalCloseResult::Closed => Ok(()),
                    other => Err(terminal_close_refusal(other)),
                })
        } else {
            client
                .close_terminal_checked(id, true)
                .map_err(|error| error.to_string())
                .and_then(|outcome| match outcome {
                    crate::terminal::ipc::TerminalCloseResult::Closed => Ok(()),
                    other => Err(terminal_close_refusal(other)),
                })
        };
        if let Err(error) = result {
            // Another window or a natural exit may have won the race. Query a
            // fresh connection; a failed request can desynchronize this one.
            client = crate::control::ControlClient::connect(&socket).map_err(|reconnect| {
                format!("Could not check that a terminal closed: {reconnect}")
            })?;
            if client
                .list()
                .map_err(|list| format!("Could not check that a terminal closed: {list}"))?
                .iter()
                .any(|live| live.session.id == id)
            {
                return Err(format!("Could not close a terminal: {error}"));
            }
        }
    }
    Ok(ProjectSessionClosure {
        scope,
        ownership: project_sessions,
    })
}

/// Verify the close after inventorying sessions so a peer that already
/// reopened the project cannot contribute fresh sessions to this sweep.
fn projects_for_session_close(
    client: &mut crate::control::ControlClient,
    repository: &Path,
    registry: uuid::Uuid,
) -> Result<Vec<crate::workspace_model::ModelProject>, String> {
    let (identity, projects) = client.read_workspace_projects().map_err(|error| {
        format!("Couldn't check what is running in this project before closing it: {error}")
    })?;
    if !registry.is_nil() && identity != registry {
        return Err(
            "Your projects changed before this project's chats and terminals had closed.".into(),
        );
    }
    if projects
        .iter()
        .any(|project| project.repository == repository)
    {
        return Err("The project was reopened before its chats and terminals had closed.".into());
    }
    Ok(projects)
}

pub use crate::project_sessions::ProjectSessionClosure;

/// Why the daemon did not close a terminal, in words rather than its reply.
/// An unconfirmed close's reason describes the daemon's own bookkeeping, so
/// it goes to the log, not the person.
pub(super) fn terminal_close_refusal(result: crate::terminal::ipc::TerminalCloseResult) -> String {
    match result {
        crate::terminal::ipc::TerminalCloseResult::Active => "it is still running".into(),
        crate::terminal::ipc::TerminalCloseResult::Closed
        | crate::terminal::ipc::TerminalCloseResult::Unknown(_)
        | crate::terminal::ipc::TerminalCloseResult::Unconfirmed { .. } => {
            tracing::warn!(?result, "a terminal close was not confirmed");
            "the app could not confirm that it stopped".into()
        }
    }
}

#[cfg(test)]
pub(super) use crate::project_sessions::scope_resolutions;

#[cfg(test)]
pub(super) fn device_aware_scope_contains(roots: &[PathBuf], directory: &Path) -> bool {
    ProjectSessionScope::new(roots.to_vec(), Vec::new()).contains(directory)
}

/// What removing `projects` projects, with `channels` channels between them,
/// closes, and where their chats can be opened again.
pub(super) fn removal_note(projects: usize, channels: usize) -> String {
    let (this, its) = if projects == 1 {
        ("this project", "its")
    } else {
        ("these projects", "their")
    };
    let channels = match channels {
        0 => String::new(),
        1 => format!(" and removes {its} channel from every window"),
        channels => format!(" and removes {its} {channels} channels from every window"),
    };
    format!(
        "This stops and closes every chat and terminal in {this}{channels}. \
         You can open the chats again {}.",
        super::channel_ui::REOPENING_CHATS
    )
}

/// Where a removed project's files stay: on this computer's disk, or on the
/// device a device window shows.
pub(super) fn files_stay() -> String {
    match crate::device::selected() {
        Some(device) => format!("on {}", device.name),
        None => "on disk".to_owned(),
    }
}

/// Whether `action` works in a device window, which refuses the rest of
/// this computer's project and Git work. Removing a project edits the
/// device's registry and deleting a worktree runs the device's Git, so their
/// confirmations and results run there. An editor here opens what is on the
/// device over SSH.
pub(super) fn runs_in_device_window(action: &Action) -> bool {
    match action {
        Action::ConfirmRemove
        | Action::RemovedProject { .. }
        | Action::AwaitClosedProject(..)
        | Action::ProjectSessionsClosed(..)
        | Action::ConfirmDelete
        | Action::RetryDelete(_)
        | Action::DismissFailedDelete(_)
        | Action::AwaitSessions(..)
        | Action::Deleted { .. }
        | Action::DeletionChecked { .. }
        | Action::CheckDeletionAgain
        | Action::DeleteBranchToo(..)
        | Action::Dismiss
        | Action::EditorsLoaded(_)
        // An owner's picture is public, and comes from GitHub to this
        // computer whichever computer the project is on.
        | Action::AvatarLoaded { .. }
        | Action::Finished(_) => true,
        // Commands arrive through the sidebar.
        Action::Command { .. } => false,
    }
}

fn delete_branch_control<'a>(branch: &str, ticked: bool) -> Element<'a, Message> {
    let name = branch.to_owned();
    crate::ui_controls::field::checkbox(ticked)
        .label(format!("Delete the branch {branch} too"))
        .break_words()
        .id(widget::Id::new("dialog.project.branch"))
        .on_toggle(move |ticked| Message::ProjectUi(Action::DeleteBranchToo(name, ticked)))
        .into()
}

fn project_session_roots(
    repository: &Path,
    kind: ProjectKind,
    mut roots: Vec<PathBuf>,
) -> Vec<PathBuf> {
    if kind == ProjectKind::Folder {
        return roots;
    }
    // A missing checkout must still be removable using its saved roots.
    if let Ok(worktrees) = project_worktrees(repository) {
        for path in worktrees {
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
    }
    roots
}

fn close_project_sessions(
    repository: &Path,
    registry: uuid::Uuid,
    kind: ProjectKind,
    roots: Vec<PathBuf>,
    ownership: &ProjectSessionOwnership,
    removed: &HashSet<ChannelId>,
    cancellation: &CancellationToken,
) -> Result<ProjectSessionClosure, String> {
    if crate::device::is_remote() {
        use crate::device_service::{Operation, Reply, SessionCloseScope, request_for_reader};
        if cancellation.is_cancelled() {
            return Err("Project removal was cancelled.".into());
        }
        return match request_for_reader(Operation::CloseSessions(SessionCloseScope::Project {
            repository: repository.to_path_buf(),
            kind,
            roots,
            ownership: ownership.clone(),
            only_if_closed: true,
        }))? {
            Reply::SessionsClosed(Some(closure)) => Ok(closure),
            _ => Err("The background service gave an answer cagents doesn't understand".into()),
        };
    }
    let roots = project_session_roots(repository, kind, roots);
    close_sessions_in_scope(
        &roots,
        Some((repository, registry)),
        ownership,
        removed,
        Some(cancellation),
    )
}

/// Admit the registry close before ending any sessions. The committed close
/// drives the same checked teardown in every window, including this one.
fn remove_project_from_cagents(
    removal: &ProjectRemoval,
) -> Result<crate::workspace_model::delta::EditReceipt, ProjectRemovalError> {
    let failed =
        |error: crate::control::ControlError| ProjectRemovalError::Failed(error.to_string());
    let mut client = crate::terminal::connect_ready_daemon()
        .map_err(|error| ProjectRemovalError::Failed(error.to_string()))?
        .client;
    if !removal.registry.is_nil()
        && client.workspace_registry_identity().map_err(failed)? != removal.registry
    {
        return Err(ProjectRemovalError::Failed(
            "Your projects changed meanwhile. Try removing the project again.".into(),
        ));
    }
    match client.apply_workspace_edit(crate::workspace_model::ModelEdit::CloseConfirmedProject {
        repository: removal.repository.clone(),
        channels: removal.channels.clone(),
    }) {
        Err(crate::control::ControlError::Remote {
            code: crate::terminal::ipc::ProtocolErrorCode::ViewConflict,
            ..
        }) => {
            let model = client.read_workspace_model().map_err(failed)?;
            Err(ProjectRemovalError::ChannelsChanged {
                registry: model.identity,
                channels: model.project(&removal.repository).map(|_| {
                    model
                        .project_channels(&removal.repository)
                        .map(|channel| channel.id)
                        .collect()
                }),
            })
        }
        result => result.map_err(failed),
    }
}

pub(super) const DEVICE_WORKTREE_OUTSIDE: &str = "This device's cagents is older and only deletes a worktree directly in \
     the project's .worktrees folder, named with letters, digits, dots, hyphens or underscores. \
     Use git worktree remove in a terminal on the device.";

/// The name a device knows a removable worktree by: its folder directly in
/// the main checkout's `.worktrees`, the only place a device removes one,
/// named as the device accepts.
pub(super) fn device_worktree_name(main: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(main.join(".worktrees"))
        .ok()
        .filter(|name| name.components().count() == 1)
        .and_then(|name| name.to_str())
        .filter(|name| crate::device_service::worktree_name(name).is_ok())
        .map(str::to_owned)
}

/// Asks a device from before [`crate::worktree_deletion`] to delete the
/// worktree. It checks the checkout before closing sessions and reserves it
/// until Git finishes removing it.
pub(super) fn delete_device_worktree(
    subject: &Subject,
    main: &Path,
    expected: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    remove: impl FnOnce(
        PathBuf,
        String,
        Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    ) -> Result<(), String>,
    is_listed: impl FnOnce(&Subject) -> Result<bool, String>,
) -> Result<(), String> {
    let name = device_worktree_name(main, &subject.path).ok_or(DEVICE_WORKTREE_OUTSIDE)?;
    match remove(main.to_path_buf(), name, expected) {
        Ok(()) => Ok(()),
        Err(error) if is_worktree_changed(&error) => Err(error),
        // A lost reply may follow a removal. Reconcile before saying it
        // failed.
        Err(_) if is_listed(subject) == Ok(false) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Whether Git still lists the worktree, on the computer this window shows.
pub(super) fn worktree_is_listed(subject: &Subject) -> Result<bool, String> {
    use crate::device_service::{Operation, Reply};
    match crate::device_service::request_for_reader(Operation::ProjectNavigation {
        repository: subject.repository.clone(),
        kind: ProjectKind::Git,
    })? {
        Reply::ProjectNavigation(navigation) => Ok(navigation
            .worktrees
            .iter()
            .any(|worktree| worktree.path == subject.path)),
        _ => Err("Unexpected project navigation reply".into()),
    }
}

/// The device a device window shows, by name.
pub(super) fn device_label() -> &'static str {
    crate::device::selected().map_or("the device", |device| device.name.as_str())
}

/// Why a deletion that hadn't begun when the person left in these `ways` is
/// not to begin any more.
pub(super) fn given_up_reason(ways: u8) -> Option<&'static str> {
    if ways & LeavingBy::Close.mark() != 0 {
        Some("You chose to close the window first.")
    } else if ways & LeavingBy::SwitchDevice.mark() != 0 {
        Some("You chose to switch devices first.")
    } else {
        None
    }
}

/// What the notices say once deleting `target` stopped on `failure`. Only what
/// went wrong is an error: a worktree that changed was kept on purpose.
fn deletion_notice(target: &Target, failure: &Failure) -> TransientNotice {
    let Target { label, .. } = target;
    let notice = if failure.reconfirm {
        TransientNotice::warning(
            Raised::Asked,
            format!("{label} was kept. {}", failure.reason),
        )
    } else {
        TransientNotice::error(
            Raised::Asked,
            format!("Could not delete {label}: {}", failure.reason),
        )
    };
    match target.worktree {
        // The reason may be all that names where the unsaved work went, which
        // trying again doesn't change.
        Some(id) if !failure.reason.contains(SNAPSHOT_REFS) => {
            notice.with_key(NoticeKey::WorktreeDelete(id))
        }
        _ => notice,
    }
}

/// `reason` as a sentence of its own: refusals are worded to follow
/// "Could not delete …:".
pub(super) fn sentence(reason: &str) -> String {
    let mut characters = reason.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

#[cfg(all(test, unix))]
#[path = "project_ui/close_edit_regression.rs"]
mod close_edit_regression;

#[cfg(test)]
pub(in crate::app) mod tests;
