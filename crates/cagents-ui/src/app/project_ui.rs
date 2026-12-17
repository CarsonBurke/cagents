use super::github_avatar::{self as avatar, OwnerKey};
use super::*;
use crate::persistence::add_saved_owners;
use crate::project_sessions::{
    ProjectSessionOwnership, ProjectSessionScope, shared_project_session_scope,
};
use crate::repository::{CommandSpec, ProcessExecutor, RemovedWorktree, refuse_nested_worktrees};
use crate::{
    model::{ChannelId, WorktreeId},
    sidebar::ProjectCommand,
    worktree_cleanup::{WORKTREE_CHANGED, is_worktree_changed},
};
use std::{
    cell::OnceCell,
    collections::{BTreeSet, hash_map::Entry},
};

const AVATAR_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct AutomaticAttempt {
    project: ProjectId,
    generation: u64,
    at: Instant,
    request: crate::worktree_cleanup::RemovalRequest,
    created_at_unix_ms: Option<i64>,
    retained: bool,
}

/// What only an explicitly confirmed deletion of a merged worktree would discard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedWorktreeContents {
    pub uncommitted: bool,
    /// Ignored user files, excluding disposable build directories.
    pub ignored: Vec<String>,
}

/// Result of comparing an inspected checkout against the previously reported state.
#[derive(Debug, Clone)]
pub enum MergedWorktreeInspection {
    Changed,
    Unavailable,
    Checked {
        contents: MergedWorktreeContents,
        fingerprint: String,
    },
}

/// Captured before the effect; an old path result cannot acquire new editor owners.
#[derive(Debug, Clone)]
pub struct WorktreeRemovalCapture {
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
    pub(super) held_repository_opens: HashMap<ProjectId, super::repository_loaded::HeldOpen>,
    pub(super) held_repository_publications: HashMap<ProjectId, (uuid::Uuid, PathBuf)>,
    /// Deletions the user has confirmed, by worktree, until each resolves. A
    /// failed one stays so its row can say why and offer to run it again.
    deletions: HashMap<WorktreeId, Deletion>,
    held_worktree_deletions: HashMap<WorktreeId, HeldDeletion>,
    automatic_attempts: HashMap<WorktreeId, AutomaticAttempt>,
    next_automatic_attempt: u64,
    pub(super) acknowledged_merged_worktree_notices: BTreeMap<WorktreeId, String>,
    /// Numbers each device check a deletion dialog asks, for its answer.
    next_device_check: u64,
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
    /// Why the last attempt failed; `None` while one is running.
    failure: Option<DeletionFailure>,
}

/// Why a confirmed deletion stopped, and whether its row may simply run it
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeletionFailure {
    reason: String,
    /// What the user confirmed may no longer be what is there, so its row
    /// asks again rather than retrying on the old confirmation.
    reconfirm: bool,
}

impl DeletionFailure {
    fn retry(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            reconfirm: false,
        }
    }

    fn reconfirm(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            reconfirm: true,
        }
    }

    /// As the notice and the row beside its Retry delete say it.
    fn described(&self) -> String {
        if self.reconfirm {
            format!("{} Retry delete asks you to confirm again.", self.reason)
        } else {
            self.reason.clone()
        }
    }

    /// As the confirmation reopened from its row says it.
    fn confirming(&self) -> String {
        if self.reconfirm {
            format!("{} Confirm again to delete what is there now.", self.reason)
        } else {
            self.reason.clone()
        }
    }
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
                        GitHubAvailability::Failed { .. } | GitHubAvailability::RateLimited { .. }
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

    pub(super) fn is_reopening(&self, repository: &Path) -> bool {
        self.reopening
            .values()
            .any(|target| target.repository == repository)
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
        self.deletions.insert(
            worktree,
            Deletion {
                target: target.clone(),
                started_at: Instant::now(),
                failure: None,
            },
        );
        target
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
                target: Target {
                    project,
                    worktree: Some(worktree),
                    repository: path.clone(),
                    label: String::new(),
                    path,
                },
                started_at: Instant::now(),
                failure: Some(DeletionFailure::retry("failed")),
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
                    reason: failure.described().into(),
                    can_keep: true,
                },
            })
    }

    /// Whether the deletion of `worktree` is under way.
    fn is_deleting(&self, worktree: WorktreeId) -> bool {
        self.deletions
            .get(&worktree)
            .is_some_and(|deletion| deletion.failure.is_none())
    }

    /// Whether any worktree deletion is under way.
    pub(super) fn deletion_running(&self) -> bool {
        self.running().next().is_some()
    }

    pub(super) fn focus_target(&self) -> widget::Id {
        if self.remove_dialog.is_some() {
            super::dialog_ui::Question::RemoveProject.initial_focus(
                widget::Id::new("dialog.project.remove.cancel"),
                widget::Id::new("dialog.project.remove.confirm"),
            )
        } else {
            super::dialog_ui::Question::DeleteWorktree.initial_focus(
                widget::Id::new("dialog.project.close"),
                widget::Id::new("dialog.project.confirm"),
            )
        }
    }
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
}

#[derive(Debug, Clone)]
pub enum ProjectRemovalError {
    ChannelsChanged {
        registry: uuid::Uuid,
        channels: Option<BTreeSet<ChannelId>>,
    },
    Failed(String),
}

#[derive(Debug, Clone)]
struct Dialog {
    target: Target,
    /// A pre-flight refusal: deletion cannot proceed, so the confirm button
    /// stays disabled until the user resolves it outside the dialog.
    blocker: Option<String>,
    /// Why the last confirmed deletion of this worktree failed, when the
    /// dialog is opened again from its row. Confirming retries it.
    failure: Option<String>,
    /// The device check a device window awaits, asking the device whether
    /// it would remove the worktree; confirming waits for the answer, which
    /// can be a blocker.
    checking: Option<u64>,
    /// The blocker is the device's refusal, which only reopening the dialog
    /// asks again.
    device_refusal: bool,
    /// Why the device could not be asked. Confirming stays open: the
    /// deletion asks again before anything closes.
    unchecked: Option<String>,
}

impl Dialog {
    fn message(&self) -> Option<&str> {
        self.blocker.as_deref().or(self.failure.as_deref())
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
    /// A merged worktree was inspected for its notice; it is always kept.
    MergedWorktreeKept {
        target: Target,
        generation: u64,
        request: Box<crate::worktree_cleanup::RemovalRequest>,
        inspection: Box<MergedWorktreeInspection>,
    },
    Deleted {
        target: Target,
        capture: Box<WorktreeRemovalCapture>,
        result: Result<(), String>,
    },
    AvatarLoaded {
        owner: OwnerKey,
        request: uuid::Uuid,
        image: Option<iced::advanced::image::Handle>,
    },
    Finished(Result<(), String>),
    Dismiss,
    /// The device's answer to device check `check`, asked when a deletion
    /// dialog opened.
    DeviceRemovalChecked {
        check: u64,
        answer: DeviceRemoval,
    },
}

/// A device's answer to whether it would remove one of its worktrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceRemoval {
    Removable,
    /// The device's refusal, worded to follow "Could not delete …:".
    Refused(String),
    /// The device could not be asked.
    Unasked(String),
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
            lsp: self.lsp.capture_worktree_removal(&target.path),
            cards,
            inventory: self.repository_generations.get(&target.project).copied(),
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
            self.card_state(owner.state.id).is_some_and(|current| {
                current.existence.is_open() && current.generation == owner.state.generation
                    && same_removal_source(&owner.state.kind, &current.kind)
            })
                && self.lsp_document(owner.state.id) == owner.document
                && self.durable.card_scopes.get(&owner.state.id) == owner.scope.as_ref()
                && channels.get(&owner.state.id).map(Vec::as_slice).unwrap_or_default() == owner.channels.as_slice()
                // A path-only empty repository descriptor is not a physical owner.
                && (!matches!(owner.state.kind, CardKind::Repository(_))
                    || self.repository_generations.get(&target.project).copied() == capture.inventory)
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

    /// Sidebar discovery may notify about a merged checkout. Automatic checks
    /// retain all files and never authorize a physical removal.
    pub(super) fn cleanup_merged_worktree_task<'a>(
        &mut self,
        project_id: ProjectId,
        records: Option<&[(WorktreeRecord, Option<StatusSnapshot>)]>,
        recent: impl IntoIterator<Item = &'a crate::github::PullRequest>,
        archived: &'a [ArchivedWorktreePr],
    ) -> Task<Message> {
        if !self.settings.auto_delete_merged_worktrees
            || crate::device::selected().is_some()
            || self.project_ui.deletion_running()
        {
            return Task::none();
        }
        if self.session.is_none() {
            return Task::none();
        }
        let Some(repository) = self.review_repositories.get(&project_id).cloned() else {
            return Task::none();
        };
        let inventory = self.refresh_ui.git.worktrees(project_id);
        let Some(records) = records.or(inventory) else {
            return Task::none();
        };
        // Distinct checkouts can prove the same PR. Prefer the recent page
        // when the PR is also there.
        let pull_requests = archived
            .iter()
            .map(|association| &association.pull_request)
            .chain(recent)
            .map(|pr| (pr.number, pr))
            .collect::<HashMap<_, _>>();
        // Initial enrichment can offer only some rows from the project.
        // Only its full inventory can say which prior attempts are obsolete.
        if let Some(inventory) = inventory {
            let current_ids = inventory
                .iter()
                .map(|(record, _)| record.id)
                .collect::<HashSet<_>>();
            self.project_ui
                .automatic_attempts
                .retain(|id, attempt| attempt.project != project_id || current_ids.contains(id));
        }
        let candidate = records
            .iter()
            .filter_map(|(record, _)| {
                let source = self
                    .sidebar_model
                    .project(project_id)?
                    .worktrees
                    .iter()
                    .find(|row| row.id == record.id && row.path == record.path)?
                    .head_repository
                    .as_ref()?;
                let pr = matching_attached_pr(record, source, pull_requests.values().copied())?;
                // Nothing is removed, so open chats, terminals and editors in the
                // worktree need no protection from this notice.
                if pr.state.0 != "MERGED"
                    || record.head_oid.as_deref() != Some(pr.head_ref_oid.as_str())
                    || record.lock.locked
                    || record.prunable_reason.is_some()
                {
                    return None;
                }
                let target = self.project_target(project_id, Some(record.id))?;
                if self.worktree_deletion_blocker(&target).is_some() {
                    return None;
                }
                let branch = record
                    .branch
                    .as_deref()?
                    .strip_prefix("refs/heads/")?
                    .to_owned();
                let request = crate::worktree_cleanup::RemovalRequest {
                    repository: self.sidebar_model.project(project_id)?.repository.clone(),
                    path: record.path.clone(),
                    branch,
                    head_oid: record.head_oid.clone()?,
                    source_repository: source.clone(),
                    pull_request: crate::github::PullRequestKey {
                        repository: repository.clone(),
                        number: pr.number,
                    },
                };
                if self
                    .project_ui
                    .automatic_attempts
                    .get(&record.id)
                    .is_some_and(|attempt| {
                        attempt.project == project_id
                            && attempt.request == request
                            && attempt.created_at_unix_ms == record.created_at_unix_ms
                            && (attempt.retained || attempt.at.elapsed() < Duration::from_secs(30))
                    })
                {
                    return None;
                }
                Some((target, request, record.created_at_unix_ms))
            })
            // A refused candidate must not monopolize every later refresh. Prefer
            // unseen candidates, then those whose last attempt is oldest.
            .min_by_key(|(target, _, _)| {
                target.worktree.and_then(|id| {
                    self.project_ui
                        .automatic_attempts
                        .get(&id)
                        .map(|attempt| attempt.at)
                })
            });
        let Some((target, request, created_at_unix_ms)) = candidate else {
            return Task::none();
        };
        let Some(generation) = self.project_ui.next_automatic_attempt.checked_add(1) else {
            return Task::none();
        };
        self.project_ui.next_automatic_attempt = generation;
        let started_at = Instant::now();
        let id = target.worktree.unwrap();
        self.project_ui.automatic_attempts.insert(
            id,
            AutomaticAttempt {
                project: project_id,
                generation,
                at: started_at,
                request: request.clone(),
                created_at_unix_ms,
                retained: false,
            },
        );
        cosmic::task::future(async move {
            let inspected = request.clone();
            let inspection = tokio::task::spawn_blocking(move || {
                inspect_merged_worktree_notice(&inspected, created_at_unix_ms)
            })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "merged worktree inspection task failed");
                MergedWorktreeInspection::Unavailable
            });
            Message::ProjectUi(Action::MergedWorktreeKept {
                target,
                generation,
                request: Box::new(request),
                inspection: Box::new(inspection),
            })
        })
    }

    pub(super) fn acknowledge_merged_worktree_notices(
        &mut self,
        entry_id: Option<u64>,
    ) -> Task<Message> {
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
        if changed && self.session.is_some() && !self.settings_write_blocked {
            return self.save_settings_task(false);
        }
        Task::none()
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
            .then(|| "Save or close this project's unsaved editor buffers first.".into())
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

    pub(super) fn delete_selected_worktree(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Task<Message> {
        if let Some(reason) = self.selected_worktree_deletion_blocker(project, worktree) {
            self.status = Some(TransientNotice::warning(reason));
            return Task::none();
        }
        let Some(target) = self.project_target(project, Some(worktree)) else {
            return Task::none();
        };
        self.start_worktree_deletion(target)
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
            self.repository_generations.remove(&project);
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
            let pending = self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && !unpublished.contains(&card.id)
                    && self.project_owns_card(project, card, &scope)
                    && (self.pending_terminal_spawn(card.id) || self.chat_start_in_flight(card.id))
            });
            if pending {
                if self.project_ui.close_started[&project].elapsed() > Duration::from_secs(45) {
                    self.project_ui.close_failed.insert(project);
                    self.status = Some(TransientNotice::error(
                        "A project session did not finish starting. Retry removal after resolving its card.",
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
        TransientNotice::warning(format!(
            "{name} was closed in another window. Save or discard the changes in its open files, or resolve their file warnings, to finish closing it here."
        ))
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
            self.status = Some(TransientNotice::warning(reason));
            return Task::none();
        }
        let Some(repository) = self.project_ui.closing.remove(&id) else {
            return Task::none();
        };
        self.project_ui.close_started.remove(&id);
        self.project_ui.close_in_flight.remove(&id);
        self.project_ui.close_failed.remove(&id);
        self.project_ui.close_requested_here.remove(&id);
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
        let mut kept = false;
        for card in cards {
            self.retire_lsp_card(card);
            self.sidebar_state.forget_card_attention(card);
            kept |= self.keep_unsent_on_close(card);
            self.chat_discard(card);
            self.cards.remove(&card);
            self.lifecycle.remove(card);
            if let Some(state) = self.card_state_mut(card) {
                state.existence = removed_existence("project removed by user");
            }
            Arc::make_mut(&mut self.durable).card_scopes.remove(&card);
        }
        if kept {
            self.report_kept_chat_work();
        }
        let active_here = self.durable.channels.iter().any(|channel| {
            channel.project_id == id && self.durable.active_channel == Some(channel.id)
        }) || self
            .active_workspace
            .as_deref()
            .is_some_and(|active| scope.contains(active));
        self.sidebar_model.projects.remove(index);
        self.refresh_ui.git.forget(id);
        if let Some(cancellation) = self.refresh_ui.projects.remove(&id) {
            cancellation.cancel();
        }
        self.github_availability.remove(&id);
        self.device_github.forget(id);
        self.review_repositories.remove(&id);
        self.review_watches.remove(&id);
        self.sync_review_request_tracking();
        self.project_ui.release_project_avatar(id);
        self.repository_generations.remove(&id);
        if let Some(cancellation) = self.repository_pr_cancellations.remove(&id) {
            cancellation.cancel();
        }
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
                self.select_worktree(path, false)
            } else {
                Arc::make_mut(&mut self.durable).active_channel = None;
                self.active_workspace = None;
                self.set_workspace_surfaces_visible(false);
                // The workspace, if it shows, is installed again from its
                // slots, which keep their panes from other projects.
                self.slots_installed = false;
                self.workspace = Self::rebuild_workspace(&WorkspaceState::default());
                Task::none()
            }
        } else {
            Task::none()
        };
        self.refresh_sidebar_channels();
        let worktree_owners = self.refresh_sidebar_worktree_panes();
        self.persist();
        Task::batch([
            select,
            worktree_owners,
            self.lifecycle_sweep(),
            self.sync_chrome(),
            self.update_review_requests(review_request_ui::Action::Tick),
        ])
    }

    pub(super) fn editor_discovery_task() -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        cosmic::task::future(async {
            let result = tokio::task::spawn_blocking(crate::external_editor::installed)
                .await
                .map_err(|error| format!("Could not discover installed editors: {error}"));
            Message::ProjectUi(Action::EditorsLoaded(result))
        })
    }

    /// Opens `path` in the editor `editor_id` names, at `caret` when the
    /// file is open here and that editor can be told where.
    pub(super) fn open_file_in_editor(
        &mut self,
        path: PathBuf,
        caret: Option<crate::external_editor::Caret>,
        editor_id: String,
    ) -> Task<Message> {
        if self.modal_is_open() {
            return Task::none();
        }
        self.launch_editor(path, caret, &editor_id)
    }

    fn launch_editor(
        &mut self,
        path: PathBuf,
        caret: Option<crate::external_editor::Caret>,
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
                "The selected editor is no longer available.",
            ));
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::external_editor::launch(&editor, &path, caret)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::ProjectUi(Action::Finished(result))
        })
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
                    command: ProjectCommand::ResetSidebarOrder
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
                            TransientNotice::error("Could not finish removing project")
                                .with_workspace_error(error)
                                .answering_request_if(self.project_cleanup_requested_here(project)),
                        );
                    }
                }
            }
            Action::AwaitSessions(target, capture) => {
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
                    if running.started_at.elapsed() > Duration::from_secs(45) {
                        let reason = "A terminal or chat did not finish starting; close or retry its card, then retry deletion.".to_owned();
                        self.status = Some(TransientNotice::error(format!(
                            "Could not delete {}: {reason}",
                            target.label
                        )));
                        if let Some(id) = target.worktree
                            && let Some(deletion) = self.project_ui.deletions.get_mut(&id)
                        {
                            deletion.failure = Some(DeletionFailure::retry(reason));
                        }
                        self.sync_worktree_operation_rows();
                        return Task::none();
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
                Err(error) => self.status = Some(TransientNotice::warning(error)),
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
                    ProjectCommand::CopyPath => {
                        chat_ui::invalidate_copy_intent();
                        return iced::clipboard::write(target.path.display().to_string());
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
                                return self.open_clicked_link(pr.url.clone());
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
                            chat_ui::invalidate_copy_intent();
                            return iced::clipboard::write(branch);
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
                        return self.launch_editor(target.path, None, &editor_id);
                    }
                    ProjectCommand::Delete => {
                        return self.ask_worktree_deletion(target);
                    }
                    ProjectCommand::Remove => {
                        let Some(project) = self.sidebar_model.project(project_id) else {
                            return Task::none();
                        };
                        if self.project_ui.removing.contains_key(&project.repository) {
                            self.status = Some(TransientNotice::warning(
                                "Project removal is already in progress.",
                            ));
                            return Task::none();
                        }
                        let channels = self
                            .workspace_model
                            .project_channels(&project.repository)
                            .map(|channel| channel.id)
                            .collect();
                        return self.ask_project_removal(project_id, channels);
                    }
                    ProjectCommand::Reveal => {
                        self.project_ui.dialog = None;
                        return launch_task(
                            PathBuf::from(file_manager::FOLDER_OPENER),
                            target.path,
                            false,
                        );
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
                            "No GitHub repository URL is available. Refresh the repository after authenticating gh.",
                        ));
                    }
                }
            }
            Action::Dismiss => {
                self.project_ui.remove_dialog = None;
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
                        "The project changed. Try removing it again.",
                    ));
                    return self.project_dialog_closed();
                };
                if let Some(reason) = self.project_review_checkout_blocker(project_id) {
                    self.status = Some(TransientNotice::warning(reason));
                    return self.project_dialog_closed();
                }
                if self.project_has_unsaved_editors(project_id) {
                    self.status = Some(TransientNotice::warning(
                        "Save or close this project's unsaved editor buffers before removing it.",
                    ));
                    return self.project_dialog_closed();
                }
                if self.project_ui.closing.contains_key(&project_id) {
                    let retry = if self.project_ui.close_failed.remove(&project_id) {
                        self.project_ui.close_requested_here.insert(project_id);
                        self.project_ui
                            .close_started
                            .insert(project_id, Instant::now());
                        self.complete_closed_projects()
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
                    return self.ask_project_removal(project_id, channels);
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
                                "The project's channels changed. Review them before removing the project.",
                            ));
                            if channels.is_some()
                                && !self.modal_is_open()
                                && (self.workspace_model.identity == registry
                                    || self.workspace_model.identity.is_nil())
                            {
                                match (project, channels) {
                                    (Some(project), Some(channels)) => {
                                        return self.ask_project_removal(project, channels);
                                    }
                                    (None, channels) => {
                                        return self.ask_unavailable_project_removal(
                                            &repository,
                                            channels,
                                        );
                                    }
                                    (Some(_), None) => {}
                                }
                            }
                        }
                        ProjectRemovalError::Failed(error) => {
                            self.status = Some(
                                TransientNotice::error("Could not remove project")
                                    .with_workspace_error(error)
                                    .answering_request(),
                            );
                        }
                    }
                }
            },
            Action::DeviceRemovalChecked { check, answer } => {
                if let Some(dialog) = self.project_ui.dialog.as_mut()
                    && dialog.checking == Some(check)
                {
                    dialog.checking = None;
                    let device = device_label();
                    match answer {
                        DeviceRemoval::Removable => {}
                        DeviceRemoval::Refused(refusal) => {
                            dialog.blocker = Some(format!(
                                "{device} won't delete this worktree. {}",
                                sentence(&refusal)
                            ));
                            dialog.device_refusal = true;
                        }
                        DeviceRemoval::Unasked(error) => {
                            dialog.unchecked = Some(format!(
                                "Couldn't check the worktree on {device}: {}. Deleting \
                                 asks {device} again before anything closes.",
                                error.trim_end_matches('.')
                            ));
                        }
                    }
                }
            }
            Action::ConfirmDelete => {
                let Some(dialog) = &self.project_ui.dialog else {
                    return Task::none();
                };
                // The device's answer is not re-asked here: while it is due
                // or refused, there is nothing to confirm.
                if dialog.checking.is_some() || dialog.device_refusal {
                    return Task::none();
                }
                let target = dialog.target.clone();
                // Git here would remove this computer's checkout at that path.
                if self.refuse_project_elsewhere(target.project) {
                    self.project_ui.dialog = None;
                    return self.project_dialog_closed();
                }
                if let Some(blocker) = self.worktree_deletion_blocker(&target) {
                    let dialog = self.project_ui.dialog.as_mut().unwrap();
                    dialog.blocker = Some(blocker);
                    dialog.failure = None;
                    return Task::none();
                }
                // Confirmed is registered: the row reports the deletion from
                // here, so the dialog has nothing left to say.
                self.project_ui.dialog = None;
                let deletion = self.start_worktree_deletion(target);
                return Task::batch([deletion, self.project_dialog_closed()]);
            }
            Action::RetryDelete(id) => {
                let Some(deletion) = self.project_ui.deletions.get(&id) else {
                    return Task::none();
                };
                let Some(failure) = &deletion.failure else {
                    return Task::none();
                };
                let reconfirm = failure.reconfirm;
                let project = deletion.target.project;
                if self.refuse_project_elsewhere(project) {
                    return Task::none();
                }
                // The row may have been read again since; retry what it lists
                // now, and let a row that is gone take its failure with it.
                let Some(target) = self.project_target(project, Some(id)) else {
                    self.project_ui.deletions.remove(&id);
                    self.sync_worktree_operation_rows();
                    return Task::none();
                };
                if reconfirm {
                    return self.ask_worktree_deletion(target);
                }
                if let Some(blocker) = self.worktree_deletion_blocker(&target) {
                    self.status = Some(TransientNotice::warning(format!(
                        "Could not delete {}: {blocker}",
                        target.label
                    )));
                    if let Some(deletion) = self.project_ui.deletions.get_mut(&id) {
                        deletion.failure = Some(DeletionFailure::retry(blocker));
                    }
                    self.sync_worktree_operation_rows();
                    return Task::none();
                }
                return self.start_worktree_deletion(target);
            }
            Action::MergedWorktreeKept {
                target,
                generation,
                request,
                inspection,
            } => {
                let (request, inspection) = (*request, *inspection);
                let Some(id) = target.worktree else {
                    return Task::none();
                };
                let Some(attempt) = self.project_ui.automatic_attempts.get_mut(&id) else {
                    return Task::none();
                };
                let Some(project) = self.sidebar_model.project(target.project) else {
                    return Task::none();
                };
                let current_row = project.worktrees.iter().any(|row| {
                    row.id == id
                        && row.path == request.path
                        && row.branch.as_deref().is_some_and(|branch| {
                            branch == request.branch
                                || branch.strip_prefix("refs/heads/")
                                    == Some(request.branch.as_str())
                        })
                        && row.head_repository.as_ref().is_some_and(|source| {
                            source.same_repository(&request.source_repository)
                        })
                });
                let current_head =
                    self.refresh_ui
                        .git
                        .worktrees(target.project)
                        .is_none_or(|records| {
                            records.iter().any(|(record, _)| {
                                record.id == id
                                    && record.path == request.path
                                    && record.created_at_unix_ms == attempt.created_at_unix_ms
                                    && record.head_oid.as_deref() == Some(request.head_oid.as_str())
                                    && !record.lock.locked
                                    && record.prunable_reason.is_none()
                            })
                        });
                if attempt.generation != generation
                    || attempt.project != target.project
                    || attempt.request != request
                    || attempt.retained
                    || !current_row
                    || !current_head
                    || self.project_ui.deletions.contains_key(&id)
                    || target.path != request.path
                    || project.repository != request.repository
                    || target.repository != request.repository
                {
                    return Task::none();
                }
                attempt.retained = !matches!(inspection, MergedWorktreeInspection::Changed);
                // Automatic notices carry no authority to retry deletion.
                match inspection {
                    MergedWorktreeInspection::Changed => {}
                    MergedWorktreeInspection::Unavailable => {
                        self.status = Some(
                            merged_worktree_notice(&target.label, None)
                                .with_key(NoticeKey::MergedWorktree(id)),
                        );
                    }
                    MergedWorktreeInspection::Checked {
                        contents,
                        fingerprint,
                    } => {
                        if self
                            .project_ui
                            .acknowledged_merged_worktree_notices
                            .get(&id)
                            != Some(&fingerprint)
                        {
                            let notice = merged_worktree_notice(&target.label, Some(&contents))
                                .with_key(NoticeKey::MergedWorktree(id));
                            self.status = Some(TransientNotice {
                                merged_worktree_fingerprint: Some(fingerprint),
                                ..notice
                            });
                        }
                    }
                }
                return Task::none();
            }
            Action::Deleted {
                target,
                capture,
                result,
            } => {
                let capture = *capture;
                match result {
                    Err(failure) => {
                        // An identity refusal requires new consent even if a
                        // blocker also appeared while the deletion was running.
                        // A device daemon may word it as an older release did.
                        let failure = if is_worktree_changed(&failure) {
                            DeletionFailure::reconfirm(WORKTREE_CHANGED)
                        } else {
                            DeletionFailure::retry(
                                self.worktree_deletion_blocker(&target).unwrap_or(failure),
                            )
                        };
                        self.status = Some(
                            TransientNotice::error(format!(
                                "Could not delete {}: {}",
                                target.label,
                                failure.described()
                            ))
                            .answering_request(),
                        );
                        if let Some(deletion) = target
                            .worktree
                            .and_then(|id| self.project_ui.deletions.get_mut(&id))
                        {
                            deletion.failure = Some(failure);
                        }
                        self.sync_worktree_operation_rows();
                        // The worktree stays, so the cards the sweep held back
                        // while it was going can mount again, and the agents
                        // whose rows waited on it can be attached.
                        let sweep = self.lifecycle_sweep();
                        return Task::batch([sweep, self.attach_next_restored_agent()]);
                    }
                    Ok(()) => {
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
                            // Loaded and dirty buffers remain available for recovery.
                            && !matches!(self.cards.get(&owner.state.id), Some(CardRuntime::Repository(runtime))
                                if runtime.selected_path().is_some() || runtime.blocks_navigation())
                    }).map(|owner| owner.state.id).collect::<Vec<_>>();
                        if capture.device == removal_device_key() {
                            let closed = self.lsp.remove_captured_worktree(capture.lsp);
                            self.clear_removed_lsp_documents(&closed);
                        }
                        if let Some(id) = target.worktree {
                            self.project_ui.deletions.remove(&id);
                        }
                        // The daemon has already closed every terminal and chat in
                        // the directory, so their cards are tombstoned here without
                        // a second close request: dropping a runtime only detaches.
                        let mut kept = false;
                        for &id in &ids {
                            self.sidebar_state.forget_card_attention(id);
                            kept |= self.keep_unsent_on_close(id);
                            self.chat_discard(id);
                            self.cards.remove(&id);
                            self.lifecycle.remove(id);
                            if let Some(card) = self.card_state_mut(id) {
                                card.existence = removed_existence(WORKTREE_REMOVED);
                            }
                        }
                        // A card filed under the worktree without running in it -
                        // an adopted terminal or a provider sign-in, whose
                        // directories no worktree owns - outlives the deletion,
                        // so it moves to the repository rather than stay filed
                        // under a row that no longer exists, where no strip would
                        // show it again.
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
                                *scope = target.repository.clone();
                            }
                        }
                        let emptied = self.close_emptied_channels(&ids);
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
                                (Some(channel), _) => self.select_channel(channel),
                                (None, None) => Task::none(),
                                (None, Some(active)) => {
                                    let scope = if active.starts_with(&target.path) {
                                        target.repository.clone()
                                    } else {
                                        active
                                    };
                                    self.select_worktree(scope, false)
                                }
                            };
                        self.persist();
                        self.status = Some(TransientNotice::success(
                            "Worktree deleted; branch retained.",
                        ));
                        if kept {
                            self.report_kept_chat_work();
                        }
                        let refresh = self.repository_load_task(
                            target.repository,
                            Some(target.project),
                            false,
                        );
                        return Task::batch([
                            select,
                            emptied,
                            refresh,
                            self.lifecycle_sweep(),
                            self.sync_chrome(),
                        ]);
                    }
                }
            }
            Action::Finished(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::error(error));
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
            self.sync_worktree_operation_rows();
        }
    }

    fn ask_worktree_deletion(&mut self, target: Target) -> Task<Message> {
        let blocker = self.worktree_deletion_blocker(&target);
        let failure = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get(&id))
            .and_then(|deletion| deletion.failure.as_ref())
            .map(DeletionFailure::confirming);
        // The device gives its own removal preflight before confirmation.
        let check = blocker
            .is_none()
            .then(|| self.check_device_worktree_removal(&target))
            .flatten();
        let (checking, check) = check.unzip();
        self.project_ui.dialog = Some(Dialog {
            target,
            blocker,
            failure,
            checking,
            device_refusal: false,
            unchecked: None,
        });
        let focus =
            iced::widget::operation::focus(self.project_ui.focus_target()).map(cosmic::Action::App);
        Task::batch([focus, check.unwrap_or_else(Task::none)])
    }

    /// Registers a confirmed deletion on its row and starts it.
    ///
    /// The workspace leaves the worktree now rather than once it is gone, so
    /// nothing the user does in the meantime lands in a directory whose
    /// sessions are being closed.
    fn start_worktree_deletion(&mut self, target: Target) -> Task<Message> {
        let Some(id) = target.worktree else {
            return Task::none();
        };
        // Git here would remove this computer's checkout at that path; every
        // route to a deletion, a selection's included, meets this.
        if self.refuse_project_elsewhere(target.project) {
            return Task::none();
        }
        let capture = self.capture_worktree_removal(&target);
        // A user confirmation supersedes any queued automatic notice.
        self.project_ui.automatic_attempts.remove(&id);
        self.project_ui.deletions.insert(
            id,
            Deletion {
                target: target.clone(),
                started_at: Instant::now(),
                failure: None,
            },
        );
        self.sync_worktree_operation_rows();
        let leave = if self
            .active_workspace
            .as_deref()
            .is_some_and(|active| active.starts_with(&target.path))
        {
            self.select_worktree(target.repository.clone(), false)
        } else {
            Task::none()
        };
        Task::batch([leave, self.run_worktree_deletion(target, capture)])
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
        if self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && card_belongs_to(card, &target.path)
                && (self.pending_terminal_spawn(card.id) || self.chat_start_in_flight(card.id))
        }) {
            return cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Message::ProjectUi(Action::AwaitSessions(target, Box::new(capture)))
            });
        }
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        // A device's worktree goes through the device's own Git. Its main
        // checkout, where `.worktrees/` is, is known only from its rows.
        let device_main = crate::device::is_remote().then(|| {
            self.sidebar_model
                .project(target.project)
                .map(super::worktree_ui::project_main_checkout)
        });
        cosmic::task::future(async move {
            let request = target.clone();
            let result = tokio::task::spawn_blocking(move || {
                let removed = match device_main {
                    Some(Some(main)) => delete_device_worktree(&request, &main).map(|()| None)?,
                    Some(None) => {
                        return Err("The project disappeared. Refresh before deleting.".into());
                    }
                    None => delete_worktree(&request)?,
                };
                if let Some(store) = store
                    && let Some(removed) = removed
                    && let Err(errors) = crate::repository::release_deleted_worktree_creations(
                        store.as_ref(),
                        &removed,
                    )
                {
                    // The worktree is gone either way; what stays held is
                    // only the chance to create the same one again.
                    for error in errors {
                        tracing::warn!(
                            worktree = %request.path.display(),
                            %error,
                            "could not release the deleted worktree's creation"
                        );
                    }
                }
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result,
            })
        })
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
            let refusal = if held.registry != self.workspace_model.identity
                || self
                    .sidebar_model
                    .project(held.target.project)
                    .is_none_or(|project| project.repository != held.target.repository)
                || held.capture.device != removal_device_key()
            {
                Some(DeletionFailure::reconfirm(
                    "The workspace changed while the deletion waited, so nothing was deleted.",
                ))
            } else {
                let original = self.original_removal_cards(&held.target, &held.capture);
                self.capture_worktree_removal(&held.target)
                    .cards
                    .iter()
                    .any(|owner| !original.contains(&owner.state.id))
                    .then(|| {
                        DeletionFailure::reconfirm(
                            "Panes opened in the worktree while the deletion waited, so \
                             nothing was deleted.",
                        )
                    })
                    .or_else(|| {
                        self.worktree_deletion_blocker(&held.target)
                            .map(DeletionFailure::retry)
                    })
            };
            let deletion = self.project_ui.deletions.get_mut(&id).unwrap();
            if let Some(failure) = refusal {
                self.status = Some(TransientNotice::warning(failure.described()));
                deletion.failure = Some(failure);
                self.sync_worktree_operation_rows();
                continue;
            }
            deletion.started_at = Instant::now();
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
        self.status = Some(TransientNotice::warning(reason));
        true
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
        self.status = Some(TransientNotice::warning(reason));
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

    fn ask_project_removal(
        &mut self,
        id: ProjectId,
        channels: BTreeSet<ChannelId>,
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
        });
        iced::widget::operation::focus(self.project_ui.focus_target()).map(cosmic::Action::App)
    }

    /// Asks to remove a shared project whose checkout this window cannot
    /// read, from its unavailable row. It has no listed project, and so no
    /// local channels, editors or worktrees to account for; the registry's
    /// channels are all the dialog has to name: `channels` when the registry
    /// has just said which they are, or those this window last heard of.
    pub(super) fn ask_unavailable_project_removal(
        &mut self,
        repository: &Path,
        channels: Option<BTreeSet<ChannelId>>,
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
        });
        iced::widget::operation::focus(self.project_ui.focus_target()).map(cosmic::Action::App)
    }

    /// What removing the project closes, and what it leaves where it is.
    fn project_removal_note(&self, removal: &ProjectRemoval) -> String {
        let sessions = match removal.kind {
            ProjectKind::Folder => {
                "Terminals and chats in this folder, including detached sessions, will close."
            }
            ProjectKind::Git => {
                "Terminals and chats in its worktrees, including detached sessions, will close."
            }
        };
        // A project that could not be read may have no folder left to
        // keep, so its dialog says why it could not be read and promises
        // only that removing it touches nothing on disk.
        let kept = match self.project_removal_read_failure(removal) {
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
        };
        format!("{sessions} {kept}")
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
            return self.ask_project_removal(project, channels);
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
            return self.ask_unavailable_project_removal(&removal.repository, None);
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
        Task::batch([close, self.project_dialog_closed()])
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
        let focus = self.nested_modal_focus_target().unwrap_or_else(|| {
            self.workspace
                .focused()
                .map(|card| self.card_keyboard_focus(card))
                .unwrap_or_else(|| widget::Id::new(TOOLBAR_FOCUS_ID))
        });
        Task::batch([
            iced::widget::operation::focus(focus).map(cosmic::Action::App),
            self.lifecycle_sweep(),
            self.sync_chrome(),
        ])
    }

    /// Shows each deletion on its worktree's row. A read of the checkout
    /// rebuilds the rows, so this runs after every one; a failure whose
    /// worktree the read no longer lists has nothing left to retry.
    pub(super) fn sync_worktree_deletion_rows(&mut self) {
        let projects = &mut self.sidebar_model.projects;
        self.project_ui.deletions.retain(|id, deletion| {
            deletion.failure.is_none()
                || projects
                    .iter()
                    .flat_map(|project| &project.worktrees)
                    .any(|worktree| worktree.id == *id)
        });
        for worktree in projects
            .iter_mut()
            .flat_map(|project| &mut project.worktrees)
        {
            worktree.deletion = self.project_ui.row_deletion(worktree.id);
        }
    }

    /// In a device window, asks the device whether it would remove the
    /// worktree `target`, for its deletion dialog to say before confirming.
    /// Returns the check's number, which its answer carries, so an answer
    /// meant for an earlier dialog is not taken for this one's.
    fn check_device_worktree_removal(&mut self, target: &Target) -> Option<(u64, Task<Message>)> {
        if !crate::device::is_remote() {
            return None;
        }
        let main =
            super::worktree_ui::project_main_checkout(self.sidebar_model.project(target.project)?);
        let name = device_worktree_name(&main, &target.path)?;
        self.project_ui.next_device_check += 1;
        let check = self.project_ui.next_device_check;
        Some((
            check,
            cosmic::task::future(async move {
                let answer =
                    tokio::task::spawn_blocking(move || device_worktree_removable(&main, &name))
                        .await
                        .unwrap_or_else(|error| DeviceRemoval::Unasked(error.to_string()));
                Message::ProjectUi(Action::DeviceRemovalChecked { check, answer })
            }),
        ))
    }

    fn worktree_deletion_blocker(&self, target: &Target) -> Option<String> {
        if self.session.is_none() {
            return Some(
                "Session storage is unavailable; deletion cannot be recorded safely.".into(),
            );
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
            return Some("The project disappeared. Refresh before deleting.".into());
        };
        let Some(worktree) = project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == id && worktree.path == target.path)
        else {
            return Some("The worktree changed. Refresh before deleting.".into());
        };
        if worktree.path == project.repository
            || project.repository.parent() == Some(worktree.path.as_path())
        {
            return Some("The primary worktree cannot be deleted.".into());
        }
        if worktree.locked {
            return Some("This worktree is locked. Unlock it explicitly in Git first.".into());
        }
        if crate::device::is_remote()
            && device_worktree_name(
                &super::worktree_ui::project_main_checkout(project),
                &target.path,
            )
            .is_none()
        {
            return Some(DEVICE_WORKTREE_OUTSIDE.into());
        }
        if self.cards.values().any(|runtime| {
            matches!(runtime, CardRuntime::Repository(runtime)
            if runtime.descriptor.worktree.starts_with(&target.path) && runtime.is_saving())
        }) {
            return Some("Wait for this worktree’s pending file saves before deleting it.".into());
        }
        None
    }

    fn deletion_target_row(&self, target: &Target) -> Option<&SidebarWorktree> {
        self.sidebar_model
            .projects
            .iter()
            .find(|project| project.id == target.project)?
            .worktrees
            .iter()
            .find(|worktree| Some(worktree.id) == target.worktree)
    }

    /// The sentence naming the branch a deletion keeps. A detached HEAD has
    /// none to name, and its commits are guarded when deletion runs instead.
    fn worktree_retained_branch(&self, target: &Target) -> Option<String> {
        let row = self.deletion_target_row(target)?;
        let branch = row.branch.as_deref().filter(|_| !row.detached)?;
        Some(format!("The branch {branch} is kept."))
    }

    fn worktree_deletion_warning(&self, target: &Target) -> Option<String> {
        let dirty = self
            .deletion_target_row(target)
            .and_then(|worktree| worktree.dirty.as_ref())
            .is_some_and(crate::repository::DirtyState::is_dirty)
            // A device keeps a dirty worktree instead, as its note says.
            && !crate::device::is_remote();
        let unsaved = self.cards.values().any(|runtime| {
            matches!(runtime, CardRuntime::Repository(runtime)
                if runtime.descriptor.worktree.starts_with(&target.path) && runtime.is_dirty())
        });
        match (dirty, unsaved) {
            (true, true) => Some("Uncommitted changes and unsaved editor changes in this worktree will be discarded.".into()),
            (true, false) => Some("Uncommitted changes in this worktree will be discarded.".into()),
            (false, true) => Some("Unsaved editor changes in this worktree will be discarded.".into()),
            (false, false) => None,
        }
    }

    /// What the deletion takes with it: the open terminal and chat cards
    /// inside the worktree, counted so the user knows before confirming.
    fn worktree_cascade_summary(&self, target: &Target) -> Option<String> {
        self.worktree_session_cascade(&[target.path.as_path()], "the worktree")
    }

    /// The open terminal and chat cards inside any of `worktrees`, as the
    /// sentence a deletion confirmation shows; `None` when nothing is open.
    /// `place` names the worktrees in that sentence.
    pub(super) fn worktree_session_cascade(
        &self,
        worktrees: &[&Path],
        place: &str,
    ) -> Option<String> {
        let (mut terminals, mut chats) = (0, 0);
        for card in &self.durable.cards {
            if !card.existence.is_open()
                || !worktrees.iter().any(|path| card_belongs_to(card, path))
            {
                continue;
            }
            match &card.kind {
                CardKind::Terminal(_) => terminals += 1,
                CardKind::Chat(_) => chats += 1,
                _ => {}
            }
        }
        let count =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let parts = match (terminals, chats) {
            (0, 0) => return None,
            (t, 0) => count(t, "terminal", "terminals"),
            (0, c) => count(c, "chat", "chats"),
            (t, c) => format!(
                "{} and {}",
                count(t, "terminal", "terminals"),
                count(c, "chat", "chats")
            ),
        };
        Some(format!(
            "This closes {parts} in {place} and ends their sessions."
        ))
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
            let detail = if count == 0 {
                "No channels are attached to this project.".to_owned()
            } else {
                format!(
                    "Its {} channel{} will be removed from every window.",
                    count,
                    if count == 1 { "" } else { "s" }
                )
            };
            let mut rows = vec![
                design::title("Remove project from cagents?").into(),
                super::notice_body(&removal.name),
                super::notice_detail(
                    crate::workspace_model::primary_checkout(&removal.repository)
                        .display()
                        .to_string(),
                ),
                super::notice_body(detail),
                super::notice_detail(self.project_removal_note(removal)),
            ];
            if let Some(reason) = workspace_hold {
                rows.push(super::notice_detail(reason));
            }
            return Some(super::dialog_ui::confirmation_surface(
                super::dialog_ui::Question::RemoveProject,
                widget::column::with_children(rows).spacing(space::M),
                super::dialog_ui::confirmation_actions(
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
            super::notice_detail(target.path.display().to_string()),
            super::notice_detail(worktree_deletion_note(false)),
        ];
        if let Some(branch) = self.worktree_retained_branch(target) {
            rows.push(super::notice_detail(branch));
        }
        if let Some(warning) = self.worktree_deletion_warning(target) {
            rows.push(super::notice_body(warning));
        }
        // What a deletion would close says nothing while it cannot run.
        if dialog.blocker.is_none()
            && let Some(cascade) = self.worktree_cascade_summary(target)
        {
            rows.push(super::notice_body(cascade));
        }
        if let Some(message) = dialog.message() {
            rows.push(super::notice_body(message));
        }
        if dialog.checking.is_some() {
            rows.push(super::notice_detail(format!(
                "Checking the worktree on {}…",
                device_label()
            )));
        }
        if let Some(unchecked) = &dialog.unchecked {
            rows.push(super::notice_detail(unchecked.clone()));
        }
        if let Some(reason) = workspace_hold {
            rows.push(super::notice_detail(reason));
        }
        // Reopened from a row whose deletion failed, the dialog says why and
        // confirming runs it again; `ConfirmDelete` re-checks every
        // precondition first either way.
        let confirm =
            (workspace_hold.is_none() && dialog.blocker.is_none() && dialog.checking.is_none())
                .then_some(Message::ProjectUi(Action::ConfirmDelete));
        let actions = super::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(widget::Id::new("dialog.project.close"))
                .on_press(Message::ProjectUi(Action::Dismiss)),
            crate::ui_controls::button::destructive("Delete worktree")
                .instead("Retry delete", dialog.failure.is_some())
                .id(widget::Id::new("dialog.project.confirm"))
                .on_press_maybe(confirm),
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

/// The fingerprint names what the notice warns about without reading the
/// contents of any user files.
fn inspect_merged_worktree_notice(
    request: &crate::worktree_cleanup::RemovalRequest,
    created_at_unix_ms: Option<i64>,
) -> MergedWorktreeInspection {
    let (status, ignored) = match inspect_merged_worktree(&request.path) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, "could not inspect merged worktree");
            return MergedWorktreeInspection::Unavailable;
        }
    };
    if !matches!(&status.head, crate::repository::HeadState::Branch { name, oid }
        if name == &request.branch && oid == &request.head_oid)
    {
        return MergedWorktreeInspection::Changed;
    }
    let mut hasher = blake3::Hasher::new();
    let basis = (
        request.repository.as_os_str().as_encoded_bytes(),
        &request.branch,
        &request.head_oid,
        &request.source_repository,
        &request.pull_request,
        created_at_unix_ms,
        &status.entries,
        &ignored,
    );
    if let Err(error) = serde_json::to_writer(&mut hasher, &basis) {
        tracing::warn!(%error, "could not identify the inspected merged worktree");
        return MergedWorktreeInspection::Unavailable;
    }
    let fingerprint = hasher.finalize().to_hex().to_string();
    MergedWorktreeInspection::Checked {
        contents: MergedWorktreeContents {
            uncommitted: status.dirty.is_dirty(),
            ignored: ignored.iter().map(ToString::to_string).collect(),
        },
        fingerprint,
    }
}

fn inspect_merged_worktree(
    path: &Path,
) -> Result<(StatusSnapshot, Vec<crate::repository::RepoPath>), crate::repository::RepositoryError>
{
    let repository = crate::repository::RepositoryService::system("git");
    let cancellation = crate::process::CancellationToken::new();
    let status = repository.status(path, &cancellation)?;
    let ignored = repository.notable_ignored_files(path, &cancellation)?;
    Ok((status, ignored))
}

/// Says what deleting a merged worktree would discard. A few ignored files are
/// named inline; when more remain, the details list a bounded number of them.
fn merged_worktree_notice(
    label: &str,
    contents: Option<&MergedWorktreeContents>,
) -> TransientNotice {
    const INLINE: usize = 3;
    const DETAILED: usize = 50;
    let Some(MergedWorktreeContents {
        uncommitted,
        ignored: files,
    }) = contents
    else {
        return TransientNotice::warning(format!(
            "{label} is merged. Its worktree could not be checked for uncommitted changes or ignored files; review it before deleting it."
        ));
    };
    if files.is_empty() && !uncommitted {
        return TransientNotice::warning(format!(
            "{label} is merged. You can delete its worktree from its menu in Projects when you no longer need it."
        ));
    }
    let mut held = Vec::new();
    if *uncommitted {
        held.push("uncommitted changes".to_owned());
    }
    if !files.is_empty() {
        let mut names = files[..files.len().min(INLINE)].join(", ");
        if files.len() > INLINE {
            names.push_str(&format!(" and {} more", files.len() - INLINE));
        }
        held.push(format!("ignored files ({names})"));
    }
    let notice = TransientNotice::warning(format!(
        "{label} is merged. Its worktree still has {}, which deleting it would discard.",
        held.join(" and ")
    ));
    if files.len() <= INLINE {
        return notice;
    }
    let mut details = files[..files.len().min(DETAILED)].join("\n");
    if files.len() > DETAILED {
        details.push_str(&format!("\n… and {} more", files.len() - DETAILED));
    }
    notice.with_details(details)
}

pub(super) fn launch_task(executable: PathBuf, path: PathBuf, editor: bool) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(executable);
            if editor {
                command.arg("--");
            }
            let child = command
                .arg(&path)
                .current_dir(if path.is_file() {
                    path.parent().unwrap_or(&path)
                } else {
                    &path
                })
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|error| format!("Could not open {}: {error}", path.display()))?;
            // Reap the launcher without waiting for a long-lived editor on the UI thread.
            std::thread::spawn(move || {
                let _ = {
                    let mut child = child;
                    child.wait()
                };
            });
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        Message::ProjectUi(Action::Finished(result))
    })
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
    if let Some(primary) = project
        .repository
        .parent()
        .filter(|parent| sidebar::is_primary_worktree(&project.repository, parent))
        && !roots.iter().any(|root| root == primary)
    {
        roots.push(primary.to_path_buf());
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
    match &card.kind {
        CardKind::Terminal(session) => session.launch.working_directory.starts_with(path),
        CardKind::Chat(session) => session.launch.recipe.working_directory.starts_with(path),
        CardKind::Repository(view) => view.worktree.starts_with(path),
        _ => false,
    }
}

/// Ends every daemon terminal and chat running inside the worktree, the
/// detached and hidden ones included, so the directory can go.
///
/// Deleting a worktree is a decision about everything in it; a session that
/// survived would be a shell in a directory that no longer exists. The
/// terminals are closed through the checked path with active work allowed,
/// which is the same request the close dialog sends once the user has
/// confirmed. A close the daemon cannot confirm stops the deletion: the
/// directory is not removed from under a process whose fate is unknown.
fn close_worktree_sessions(target: &Target) -> Result<(), String> {
    close_sessions_in_worktrees(std::slice::from_ref(&target.path))
}

fn close_sessions_in_worktrees(worktrees: &[PathBuf]) -> Result<(), String> {
    close_sessions_in_scope(
        worktrees,
        None,
        &ProjectSessionOwnership::default(),
        &HashSet::new(),
        None,
    )
    .map(|_| ())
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
                Err("Cannot verify project ownership while the daemon is unavailable.".into())
            } else {
                Ok(ProjectSessionClosure {
                    scope: ProjectSessionScope::new(worktrees.to_vec(), Vec::new()),
                    ownership: project_sessions.clone(),
                })
            };
        }
        Err(error) => {
            return Err(format!(
                "Cannot reach the daemon to close sessions: {error}"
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
        let scope =
            shared_project_session_scope(worktrees, project, &projects, list_worktree_paths)?;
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
        let id = session.id;
        if let Err(error) = client.close_chat(session) {
            client = crate::control::ControlClient::connect(&socket)
                .map_err(|reconnect| format!("Could not check that a chat closed: {reconnect}"))?;
            if client
                .list_chats()
                .map_err(|list| format!("Could not check that a chat closed: {list}"))?
                .iter()
                .any(|live| live.id == id)
            {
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
        format!("Could not verify project ownership before closing sessions: {error}")
    })?;
    if !registry.is_nil() && identity != registry {
        return Err("The workspace registry changed before session cleanup finished.".into());
    }
    if projects
        .iter()
        .any(|project| project.repository == repository)
    {
        return Err("The project was reopened before session cleanup finished.".into());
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
        | crate::terminal::ipc::TerminalCloseResult::Unknown(_) => {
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
/// confirmations and results run there.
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
        | Action::DeviceRemovalChecked { .. }
        | Action::Dismiss => true,
        // Opening an editor or file manager and inspecting a merged
        // worktree use this computer; commands arrive through the sidebar.
        Action::Command { .. }
        | Action::EditorsLoaded(_)
        | Action::MergedWorktreeKept { .. }
        | Action::AvatarLoaded { .. }
        | Action::Finished(_) => false,
    }
}

fn list_worktree_paths(repository: &Path) -> Result<Vec<PathBuf>, String> {
    RepositoryService::system("git")
        .list_worktrees(repository, &CancellationToken::default())
        .map(|records| records.into_iter().map(|record| record.path).collect())
        .map_err(|error| error.to_string())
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
    if let Ok(worktrees) = list_worktree_paths(repository) {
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
            _ => Err("Unexpected project session close reply".into()),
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
            "The workspace registry changed. Try removing the project again.".into(),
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

/// Removes the worktree through Git once Git confirms it is the one the user
/// chose and is safe to remove.
///
/// Git's listing is the authority here, not the window's catalog: the catalog
/// is written behind the UI and may not have caught up with a worktree created
/// moments ago. The deletion is recorded in the catalog afterwards, on the same
/// ordered lane as every other catalog write.
///
/// Returns what was removed, by which its creation is released, or `None`
/// when Git could not say where the worktree's administrative files were.
fn delete_worktree(target: &Target) -> Result<Option<RemovedWorktree>, String> {
    delete_worktree_with(
        target,
        &RepositoryService::system("git"),
        close_worktree_sessions,
    )
}

fn delete_worktree_with(
    target: &Target,
    service: &RepositoryService<impl ProcessExecutor>,
    close_sessions: impl FnOnce(&Target) -> Result<(), String>,
) -> Result<Option<RemovedWorktree>, String> {
    use cagents::fs_safety::Root;
    use std::io::ErrorKind;

    // A symbolic link or file now at a registered path means it changed.
    let changed_or = |error: &std::io::Error| {
        if cagents::fs_safety::names_no_directory(error) {
            WORKTREE_CHANGED.to_owned()
        } else {
            error.to_string()
        }
    };
    let id = target
        .worktree
        .ok_or("The primary repository cannot be deleted.")?;
    let checkout = match Root::open(&target.path) {
        Ok(checkout) => Some(checkout),
        // Git can still retire the registration of a missing directory.
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(changed_or(&error)),
    };
    let cancellation = CancellationToken::default();
    let records = service
        .list_worktrees(&target.repository, &cancellation)
        .map_err(|error| error.to_string())?;
    let record = records
        .iter()
        .find(|record| record.id == id && record.path == target.path)
        .ok_or(WORKTREE_CHANGED)?;
    if records.first().is_some_and(|primary| primary.id == id) || record.bare {
        return Err("The primary worktree cannot be deleted.".into());
    }
    if record.lock.locked {
        return Err("The worktree is locked; unlock it explicitly in Git first.".into());
    }
    refuse_nested_worktrees(&target.path, &records)?;
    let directories = match checkout {
        Some(checkout) => {
            if !checkout.is_current() {
                return Err(WORKTREE_CHANGED.into());
            }
            let admin = service
                .git_dir(&target.path, &cancellation)
                .map_err(|error| {
                    if checkout.is_current() {
                        error.to_string()
                    } else {
                        WORKTREE_CHANGED.into()
                    }
                })?;
            Some((
                checkout,
                Root::open(&admin).map_err(|error| changed_or(&error))?,
            ))
        }
        None => None,
    };
    let ensure_directories_current = || {
        let current = match &directories {
            Some((checkout, admin)) => admin.is_current() && checkout.is_current(),
            None => {
                matches!(target.path.symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
            }
        };
        current
            .then_some(())
            .ok_or_else(|| WORKTREE_CHANGED.to_owned())
    };
    ensure_directories_current()?;
    // Checked before any session closes, so a refusal leaves everything
    // running. The dialog's consent covers files, not commits it never named.
    service.refuse_losing_detached_commits(&target.repository, record, &cancellation)?;
    let removed = directories.as_ref().and_then(|(_, admin)| {
        service
            .common_dir(&target.repository, &cancellation)
            .map(|common_dir| RemovedWorktree {
                common_dir,
                admin_dir: admin.path().to_owned(),
                path: target.path.clone(),
                branch: record.branch.clone(),
            })
            .inspect_err(|error| {
                tracing::warn!(
                    worktree = %target.path.display(),
                    %error,
                    "could not identify a worktree being deleted"
                );
            })
            .ok()
    });
    ensure_directories_current()?;
    close_sessions(target)?;
    let current = || {
        service
            .list_worktrees(&target.repository, &cancellation)
            .map(|records| {
                records
                    .into_iter()
                    .find(|record| record.id == id && record.path == target.path)
            })
            .map_err(|error| error.to_string())
    };
    let Some(mut record) = current()? else {
        return Ok(removed);
    };
    ensure_directories_current()?;
    // A checkout can acquire more detached work while its sessions close.
    // Capture the final tip under the same Git ref lock as device removal.
    let mut head = directories
        .as_ref()
        .filter(|_| record.detached)
        .map(|(_, admin)| service.lock_worktree_head(&target.path, admin, &cancellation))
        .transpose()?;
    if head.is_some() {
        record = current()?.ok_or(WORKTREE_CHANGED)?;
    }
    service.refuse_losing_detached_commits(&target.repository, &record, &cancellation)?;
    if record.detached
        && let Some(oid) = record.head_oid.as_deref()
    {
        service.preserve_detached_removal_head(
            &target.repository,
            oid,
            Duration::from_secs(30),
            &cancellation,
        )?;
    }
    ensure_directories_current()?;
    if let Some(head) = &head {
        head.check()?;
    }
    let records = service
        .list_worktrees(&target.repository, &cancellation)
        .map_err(|error| error.to_string())?;
    refuse_nested_worktrees(&target.path, &records)?;
    if let Some((_, admin)) = &directories {
        match service.git_dir(&target.path, &cancellation) {
            Ok(path) if path == admin.path() => {}
            Ok(_) => return Err(WORKTREE_CHANGED.into()),
            Err(error) => {
                ensure_directories_current()?;
                return Err(error.to_string());
            }
        }
    }
    // Confirmation authorizes discarding this worktree's changes. Git owns
    // directory removal and still refuses locked worktrees with one --force.
    let command = worktree_removal_command(target);
    // The registration can survive a directory replacement at the same path.
    ensure_directories_current()?;
    let result = service
        .executor()
        .execute(&command, &cancellation)
        .and_then(|output| output.require_success(&command.program));
    if result.is_ok()
        && let Some(head) = &mut head
    {
        head.retired_with_directory();
    }
    if let Err(error) = result {
        // A timeout may happen after removal. Reconcile before saying it failed.
        // Git's own account is what the row and the notice report: a bare
        // exit status gives the user nothing to act on before a retry.
        let records = service
            .list_worktrees(&target.repository, &cancellation)
            .map_err(|_| error.reported_detail())?;
        if records.iter().any(|record| record.id == id) {
            return Err(error.reported_detail());
        }
    }
    Ok(removed)
}

/// What a worktree's deletion removes, as its confirmation says it. A device
/// removes only a clean worktree, so its window says that instead of
/// promising to discard changes.
pub(super) fn worktree_deletion_note(several: bool) -> String {
    let (these, them) = if several {
        ("these worktree directories", "them")
    } else {
        ("this worktree directory", "it")
    };
    match crate::device::selected() {
        Some(device) => format!(
            "Git on {} will remove {these}, including ignored files such as .env. A worktree \
             with uncommitted or untracked changes is kept: commit or remove them first. \
             Terminals and chats running in {them}, including detached ones, are closed first.",
            device.name
        ),
        None => format!(
            "Git will remove {these}, including uncommitted, untracked and ignored files such \
             as .env. Terminals and chats running in {them}, including detached ones, are \
             closed first."
        ),
    }
}

const DEVICE_WORKTREE_OUTSIDE: &str = "A device window can only delete a worktree directly in \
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

/// The device checks the checkout before closing sessions and reserves it
/// until Git finishes removing it.
fn delete_device_worktree(target: &Target, main: &Path) -> Result<(), String> {
    delete_device_worktree_with(target, main, crate::device_service::request_for_reader)
}

fn delete_device_worktree_with(
    target: &Target,
    main: &Path,
    request: impl Fn(crate::device_service::Operation) -> Result<crate::device_service::Reply, String>,
) -> Result<(), String> {
    use crate::device_service::{GitOperation, Operation, Reply};
    let name = device_worktree_name(main, &target.path).ok_or(DEVICE_WORKTREE_OUTSIDE)?;
    let error = match request(Operation::Git {
        root: main.to_path_buf(),
        operation: GitOperation::CloseAndRemoveWorktree { name },
    }) {
        Ok(Reply::Text(_)) => return Ok(()),
        Ok(_) => return Err("Unexpected worktree removal reply".into()),
        Err(error) if is_worktree_changed(&error) => return Err(error),
        Err(error) => error,
    };
    // A lost reply may follow a removal. Reconcile before saying it
    // failed, as a local deletion does.
    if matches!(
        request(Operation::ProjectNavigation {
            repository: target.repository.clone(),
            kind: ProjectKind::Git,
        }),
        Ok(Reply::ProjectNavigation(navigation))
            if !navigation.worktrees.iter().any(|worktree| worktree.path == target.path)
    ) {
        return Ok(());
    }
    Err(error)
}

/// Asks the device whether it would remove its worktree `name` of the
/// project whose main checkout is `main`, changing nothing. The refusal is
/// the device's, worded for the person deleting.
pub(super) fn device_worktree_removable(main: &Path, name: &str) -> DeviceRemoval {
    use crate::device_service::{GitOperation, Operation, Reply, request_for_reader};
    match request_for_reader(Operation::Git {
        root: main.to_path_buf(),
        operation: GitOperation::CheckWorktreeRemoval {
            name: name.to_owned(),
        },
    }) {
        Ok(Reply::Text(refusal)) if refusal.is_empty() => DeviceRemoval::Removable,
        Ok(Reply::Text(refusal)) => DeviceRemoval::Refused(refusal),
        Ok(_) => DeviceRemoval::Unasked("the device gave an unexpected answer".into()),
        Err(error) => DeviceRemoval::Unasked(error),
    }
}

/// The device a device window shows, by name.
pub(super) fn device_label() -> &'static str {
    crate::device::selected().map_or("the device", |device| device.name.as_str())
}

/// `reason` as a sentence of its own: refusals are worded to follow
/// "Could not delete …:".
pub(super) fn sentence(reason: &str) -> String {
    let mut characters = reason.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

fn worktree_removal_command(target: &Target) -> CommandSpec {
    CommandSpec::new("git")
        .cwd(&target.repository)
        .args(["worktree", "remove", "--force", "--"])
        .arg(target.path.as_os_str())
        .timeout(Duration::from_secs(30))
        .output_limits(64 * 1024, 64 * 1024)
}

#[cfg(all(test, unix))]
#[path = "project_ui/close_edit_regression.rs"]
mod close_edit_regression;

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;
    use crate::repository::SystemProcessExecutor;
    use crate::sidebar::RowDeletion;

    #[test]
    fn a_device_worktree_is_named_by_its_folder() {
        let main = Path::new("/srv/device-only/demo");
        assert_eq!(
            device_worktree_name(main, &main.join(".worktrees/feature")).as_deref(),
            Some("feature")
        );
        for outside in [
            main.to_path_buf(),
            main.join(".worktrees"),
            main.join(".worktrees/nested/deeper"),
            PathBuf::from("/srv/device-only/elsewhere"),
            // Names the device refuses are refused before any session closes.
            main.join(".worktrees/my wt"),
            main.join(".worktrees/-flag"),
            main.join(format!(".worktrees/{}", "a".repeat(81))),
        ] {
            assert_eq!(device_worktree_name(main, &outside), None, "{outside:?}");
        }
    }

    fn removal_callback_test(case: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async move { case() });
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn avatar_availability(owner: &str, repository: &str) -> GitHubAvailability {
        GitHubAvailability::Ready {
            repository_key: GitHubRepoKey::new("github.com", None, owner, repository).unwrap(),
            pull_requests: vec![],
            read: None,
        }
    }

    fn add_avatar_project(app: &mut Cagents, repository: &str) -> ProjectId {
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            repository.into(),
            PathBuf::from("/fixture").join(repository).join(".git"),
            vec![],
            vec![],
        ));
        project
    }

    fn load_avatar(app: &mut Cagents, project: ProjectId) -> usize {
        let row = app
            .sidebar_model
            .projects
            .iter_mut()
            .find(|row| row.id == project)
            .unwrap();
        let availability = avatar_availability("octocat", &row.name);
        app.project_ui
            .project_avatar_task(row, &availability, None)
            .units()
    }

    fn close_avatar_project(app: &mut Cagents, project: ProjectId) {
        let repository = app
            .sidebar_model
            .project(project)
            .unwrap()
            .repository
            .clone();
        app.project_ui.closing.insert(project, repository.clone());
        drop(
            app.finish_closed_project(project, ProjectSessionClosure::for_roots(vec![repository])),
        );
        assert!(app.sidebar_model.project(project).is_none());
    }

    fn avatar_request<'a>(app: &'a Cagents, owner: &OwnerKey) -> &'a AvatarRequest {
        let AvatarLoad::Loading(request) = &app.project_ui.avatar_owners[owner].load else {
            panic!("expected an in-flight avatar request");
        };
        request
    }

    fn refresh_avatar_project(
        app: &mut Cagents,
        project: ProjectId,
        availability: GitHubAvailability,
        binding: Option<review_request_ui::RepositoryBinding>,
    ) {
        app.repository_generations.insert(project, 1);
        drop(app.update_git(git_ui::Action::Remote {
            project,
            generation: 1,
            result: Ok(git_ui::RemoteRead {
                availability,
                archived: Default::default(),
                binding: binding.map(Box::new),
            }),
        }));
    }

    #[test]
    fn avatar_lifetime_follows_the_last_project_and_rejects_abandoned_loads() {
        removal_callback_test(|| {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let first = add_avatar_project(&mut app, "first");
            let second = add_avatar_project(&mut app, "second");
            assert_eq!(load_avatar(&mut app, first), 1);
            let owner = app.project_ui.avatar_projects[&first].clone();
            let pending = avatar_request(&app, &owner);
            let request = pending.id;
            let cancellation = pending.cancellation.clone();
            assert_eq!(load_avatar(&mut app, second), 0);
            assert_eq!(load_avatar(&mut app, second), 0);

            close_avatar_project(&mut app, first);
            assert!(!cancellation.is_cancelled());
            let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request,
                image: Some(image.clone()),
            }));
            assert_eq!(
                app.sidebar_model.project(second).unwrap().avatar,
                Some(image.clone())
            );
            assert_eq!(load_avatar(&mut app, second), 0);
            close_avatar_project(&mut app, second);
            assert!(!app.project_ui.avatar_owners.contains_key(&owner));

            let pending = add_avatar_project(&mut app, "pending");
            assert_eq!(load_avatar(&mut app, pending), 1);
            let request = avatar_request(&app, &owner);
            let abandoned = request.id;
            let cancellation = request.cancellation.clone();
            close_avatar_project(&mut app, pending);
            assert!(cancellation.is_cancelled());
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request: abandoned,
                image: Some(image.clone()),
            }));
            assert!(!app.project_ui.avatar_owners.contains_key(&owner));

            let closing = add_avatar_project(&mut app, "pending");
            assert_eq!(load_avatar(&mut app, closing), 1);
            let abandoned = avatar_request(&app, &owner).id;
            close_avatar_project(&mut app, closing);
            let reopened = add_avatar_project(&mut app, "pending");
            assert_eq!(load_avatar(&mut app, reopened), 1);
            let active = avatar_request(&app, &owner).id;
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request: abandoned,
                image: Some(image),
            }));
            assert_eq!(avatar_request(&app, &owner).id, active);
            assert!(
                app.sidebar_model
                    .project(reopened)
                    .unwrap()
                    .avatar
                    .is_none()
            );

            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request: active,
                image: None,
            }));
            assert_eq!(load_avatar(&mut app, reopened), 0);
            close_avatar_project(&mut app, reopened);
            assert!(app.project_ui.avatar_owners.is_empty());
            assert!(app.project_ui.avatar_projects.is_empty());
        });
    }

    #[test]
    fn avatar_failure_retries_once_per_owner_after_backoff_on_ready_refresh() {
        removal_callback_test(|| {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let first = add_avatar_project(&mut app, "first");
            let second = add_avatar_project(&mut app, "second");
            assert_eq!(load_avatar(&mut app, first), 1);
            assert_eq!(load_avatar(&mut app, second), 0);
            let owner = app.project_ui.avatar_projects[&first].clone();
            let failed = avatar_request(&app, &owner).id;
            let before_failure = Instant::now();
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request: failed,
                image: None,
            }));
            let ready = avatar_availability("octocat", "first");
            refresh_avatar_project(&mut app, first, ready.clone(), None);
            let AvatarLoad::Failed { retry_at } =
                &mut app.project_ui.avatar_owners.get_mut(&owner).unwrap().load
            else {
                panic!("refresh retried during backoff");
            };
            assert!(*retry_at >= before_failure + AVATAR_RETRY_DELAY);
            *retry_at = before_failure;
            refresh_avatar_project(
                &mut app,
                first,
                GitHubAvailability::Failed {
                    detail: "offline".into(),
                },
                None,
            );
            assert!(matches!(
                app.project_ui.avatar_owners[&owner].load,
                AvatarLoad::Failed { .. }
            ));
            refresh_avatar_project(&mut app, first, ready, None);
            let retry = avatar_request(&app, &owner).id;
            assert_ne!(retry, failed);
            refresh_avatar_project(
                &mut app,
                second,
                avatar_availability("octocat", "second"),
                None,
            );
            assert_eq!(avatar_request(&app, &owner).id, retry);
            assert_eq!(app.project_ui.avatar_owners[&owner].projects, 2);

            let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner,
                request: retry,
                image: Some(image.clone()),
            }));
            for project in [first, second] {
                assert_eq!(
                    app.sidebar_model.project(project).unwrap().avatar,
                    Some(image.clone())
                );
            }
        });
    }

    #[test]
    fn avatar_binding_follows_confirmed_owner_changes_on_github_refresh() {
        removal_callback_test(|| {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let project = add_avatar_project(&mut app, "repo");
            assert_eq!(load_avatar(&mut app, project), 1);
            let old_owner = app.project_ui.avatar_projects[&project].clone();
            let request = avatar_request(&app, &old_owner).id;
            let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: old_owner.clone(),
                request,
                image: Some(image.clone()),
            }));
            refresh_avatar_project(
                &mut app,
                project,
                GitHubAvailability::Failed {
                    detail: "offline".into(),
                },
                None,
            );
            assert_eq!(
                app.sidebar_model.project(project).unwrap().avatar,
                Some(image)
            );
            let ready = avatar_availability("new-owner", "repo");
            let mut binding =
                review_request_ui::RepositoryBinding::from_remotes(Path::new("/fixture/repo"), &[]);
            binding.resolved = Some(review_request_ui::ResolvedRepository {
                key: ready.repository_key().unwrap().clone(),
                authenticated: true,
            });
            refresh_avatar_project(
                &mut app,
                project,
                GitHubAvailability::Failed {
                    detail: "listing failed".into(),
                },
                Some(binding.clone()),
            );
            assert!(!app.project_ui.avatar_owners.contains_key(&old_owner));
            assert!(app.sidebar_model.project(project).unwrap().avatar.is_none());

            let new_owner = app.project_ui.avatar_projects[&project].clone();
            assert_ne!(old_owner, new_owner);
            let request = avatar_request(&app, &new_owner);
            let (id, cancellation) = (request.id, request.cancellation.clone());

            refresh_avatar_project(&mut app, project, GitHubAvailability::NotAssociated, None);
            assert!(cancellation.is_cancelled());
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: new_owner,
                request: id,
                image: None,
            }));
            assert!(app.project_ui.avatar_projects.is_empty());
            assert!(app.project_ui.avatar_owners.is_empty());

            for (authenticated, availability) in [
                (true, GitHubAvailability::Unauthenticated),
                (
                    false,
                    GitHubAvailability::Failed {
                        detail: "auth check failed".into(),
                    },
                ),
            ] {
                let mut binding = binding.clone();
                binding.resolved.as_mut().unwrap().authenticated = authenticated;
                refresh_avatar_project(&mut app, project, availability, Some(binding));
                assert!(app.project_ui.avatar_projects.is_empty());
                assert!(app.project_ui.avatar_owners.is_empty());
            }
        });
    }

    #[test]
    fn repository_loaded_preserves_the_owner_avatar_and_project_count_on_reload() {
        removal_callback_test(|| {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let project = ProjectId::new();
            let mut loaded = load_project(
                directory.path(),
                Some(project),
                CancellationToken::new(),
                true,
                Some(ProjectKind::Folder),
                |_| None,
            )
            .unwrap();
            loaded.github = avatar_availability("octocat", "repo");
            let load = |app: &mut Cagents, generation| {
                app.repository_generations.insert(project, generation);
                drop(app.update(Message::RepositoryLoaded {
                    open_cards: false,
                    project_id: project,
                    generation,
                    result: Ok(Box::new(loaded.clone())),
                }));
            };
            load(&mut app, 1);
            let owner = app.project_ui.avatar_projects[&project].clone();
            let request = avatar_request(&app, &owner).id;
            let image = iced::advanced::image::Handle::from_rgba(1, 1, vec![0, 0, 0, 255]);
            drop(app.handle_project_action(Action::AvatarLoaded {
                owner: owner.clone(),
                request,
                image: Some(image.clone()),
            }));

            load(&mut app, 2);
            assert_eq!(
                app.sidebar_model.project(project).unwrap().avatar,
                Some(image)
            );
            assert_eq!(app.project_ui.avatar_owners[&owner].projects, 1);
            close_avatar_project(&mut app, project);
            assert!(!app.project_ui.avatar_owners.contains_key(&owner));
        });
    }

    fn removal_receipt_app() -> (
        Cagents,
        PathBuf,
        uuid::Uuid,
        crate::workspace_model::views::Scope,
    ) {
        use crate::workspace_model::{
            ModelProject, WorkspaceModel,
            views::{Scope, View},
        };
        let mut app = super::super::tests::context_inspector_test_app(false);
        let repository = PathBuf::from("/repo/.git");
        let project = ProjectId::new();
        let identity = uuid::Uuid::new_v4();
        let scope = Scope::Worktree {
            repository: repository.clone(),
            path: "/repo".into(),
        };
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.clone(),
            vec![],
            vec![],
        ));
        let model = WorkspaceModel {
            identity,
            sequence: 10,
            projects: vec![ModelProject {
                repository: repository.clone(),
                name: "repo".into(),
                kind: ProjectKind::Git,
                ordinal: 0,
            }],
            views: vec![View {
                revision: 10,
                ..View::empty(scope.clone())
            }],
            ..Default::default()
        };
        drop(app.apply_workspace_model_update(
            super::super::workspace_model_sync::ModelUpdate::ConnectedClosed {
                proof: None,
                model,
                closed: vec![],
            },
        ));
        (app, repository, identity, scope)
    }

    /// Remove on an unavailable row asks as a listed project's Remove does,
    /// naming the registry's channels, and a project that loads while the
    /// dialog is open is asked about again as a listed one (#6523).
    #[test]
    fn an_unavailable_shared_project_is_removed_through_the_same_confirmation() {
        use crate::workspace_model::{ModelChannel, ModelProject, WorkspaceModel};

        let mut app = super::super::tests::context_inspector_test_app(false);
        let repository = PathBuf::from("/mnt/docs");
        let channel = ChannelId::new();
        app.workspace_model = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            projects: vec![ModelProject {
                repository: repository.clone(),
                name: "docs".into(),
                kind: ProjectKind::Folder,
                ordinal: 1,
            }],
            channels: vec![ModelChannel {
                id: channel,
                repository: repository.clone(),
                title: "Notes".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            }],
            ..Default::default()
        }
        .into();
        app.sidebar_model
            .unavailable_projects
            .push(crate::sidebar::UnavailableProject {
                name: "docs".into(),
                repository: repository.clone(),
                reason: "No folder found at /mnt/docs".into(),
                reloading: false,
            });

        drop(
            app.update(Message::Sidebar(SidebarAction::RemoveUnavailableProject(
                repository.clone(),
            ))),
        );
        let removal = app
            .project_ui
            .remove_dialog
            .as_ref()
            .expect("Remove asks first");
        assert_eq!(removal.project, None);
        assert_eq!(removal.repository, repository);
        assert_eq!(removal.name, "docs");
        assert_eq!(removal.kind, ProjectKind::Folder);
        assert_eq!(removal.channels, BTreeSet::from([channel]));
        assert!(removal.local_channels.is_empty());
        assert_eq!(removal.registry, app.workspace_model.identity);
        // The folder is gone, so the dialog says so rather than promising
        // that it stays on disk (#7465).
        assert_eq!(
            app.project_removal_note(removal),
            "Terminals and chats in this folder, including detached sessions, will close. \
             Couldn’t read this project. No folder found at /mnt/docs. Any project files stay on disk."
        );

        // The checkout loads while the dialog is open.
        let project = ProjectId::new();
        app.sidebar_model.unavailable_projects.clear();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "docs".into(),
            repository.clone(),
            vec![],
            vec![],
        ));
        assert_eq!(
            app.project_removal_note(app.project_ui.remove_dialog.as_ref().unwrap()),
            "Terminals and chats in this folder, including detached sessions, will close. \
             The folder and its files stay on disk.",
            "a folder that loaded is kept again"
        );
        drop(app.handle_project_action(Action::ConfirmRemove));
        let removal = app
            .project_ui
            .remove_dialog
            .as_ref()
            .expect("asked again about the listed project");
        assert_eq!(removal.project, Some(project));
        assert!(
            app.project_ui.removing.is_empty(),
            "nothing removed unasked"
        );
    }

    #[test]
    fn project_removal_receipt_preserves_a_peer_reopen_that_overtook_the_reply() {
        removal_callback_test(|| {
            use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
            use crate::workspace_model::{
                ModelEdit,
                delta::{EditEffects, EditReceipt, ViewChanges, ViewRevision},
                views::View,
            };
            let (mut app, repository, identity, scope) = removal_receipt_app();
            let request = uuid::Uuid::new_v4();
            app.project_ui
                .remove_requests
                .insert(repository.clone(), request);
            app.project_ui
                .removing
                .insert(repository.clone(), vec!["/repo".into()]);
            let reopened = app.workspace_model.project(&repository).unwrap().clone();
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: 13,
                edit: ModelEdit::ReopenProject {
                    repository: repository.clone(),
                    name: reopened.name.clone(),
                    kind: reopened.kind,
                },
                changes: EdgeChanges {
                    identity: Some(identity),
                    views: ViewChanges {
                        sequence: 13,
                        views: vec![View {
                            revision: 13,
                            ..View::empty(scope.clone())
                        }],
                        ..Default::default()
                    },
                    effects: EditEffects {
                        projects: vec![reopened.clone()],
                        ..Default::default()
                    },
                },
            }));
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: 14,
                edit: ModelEdit::AgentsChanged,
                changes: EdgeChanges::default(),
            }));
            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request,
                result: Ok(Box::new(EditReceipt {
                    identity,
                    sequence: 12,
                    effects: EditEffects {
                        removed_projects: vec![repository.clone()],
                        views: vec![ViewRevision {
                            scope: scope.clone(),
                            before: Some(10),
                            after: None,
                        }],
                        ..Default::default()
                    },
                })),
            }));
            assert!(app.workspace_model.project(&repository).is_some());
            assert!(!app.workspace_model.closed_projects.contains(&repository));
            assert!(!app.project_ui.closed.contains(&repository));
            assert!(!app.project_ui.removing.contains_key(&repository));
            assert_eq!(
                app.workspace_model
                    .views
                    .iter()
                    .find(|view| view.scope == scope)
                    .unwrap()
                    .revision,
                13
            );
            let mut renamed = reopened;
            renamed.name = "Name after reopen".into();
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: 13,
                edit: ModelEdit::AgentsChanged,
                changes: EdgeChanges {
                    identity: Some(identity),
                    effects: EditEffects {
                        projects: vec![renamed.clone()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }));
            assert_eq!(
                app.workspace_model.project(&repository),
                Some(&renamed),
                "the close receipt must not be relabeled with an unrelated later snapshot sequence"
            );
        });
    }

    #[test]
    fn peer_project_close_preserves_work_whose_publication_is_held() {
        removal_callback_test(|| {
            use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
            use crate::workspace_model::{ModelChannel, ModelEdit, delta::EditEffects};

            let (mut app, repository, identity, _) = removal_receipt_app();
            let project = app.sidebar_model.projects.last().unwrap().id;
            let reopened = app.workspace_model.project(&repository).unwrap().clone();
            let checkout = repository.parent().unwrap();
            let registered = ChannelId::new();
            // The creator has not seen this channel's successful creation yet.
            app.workspace_model.channels.push(ModelChannel {
                id: registered,
                repository: repository.clone(),
                title: "Registered in the daemon".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            });

            let (queued, publisher) = crate::app::workspace_model_sync::model_channel();
            app.workspace_model_tx = queued;
            let unpublished = app
                .create_channel(project, "Unpublished work".into(), Default::default(), None)
                .unwrap();
            let publication = std::iter::from_fn(|| publisher.try_recv().ok())
                .find(|request| matches!(request.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished))
                .expect("the creator queued publication, which the test holds");
            drop(app.select_channel(unpublished));
            drop(app.add_terminal(checkout.to_path_buf()));
            let card = app.durable.cards.last().unwrap().id;
            let state = app.card_state(card).unwrap().clone();
            let CardKind::Terminal(session) = &state.kind else {
                panic!("terminal");
            };
            let session = session.id;
            let editor = CardId::new();
            let mut file = state.clone();
            file.id = editor;
            file.kind = CardKind::Repository(RepositoryView {
                project,
                repository: checkout.to_path_buf(),
                worktree: checkout.to_path_buf(),
                selected_file: None,
            });
            let _ = app
                .workspace
                .add_card(
                    WorkspaceCard::new(
                        editor,
                        file.title.clone(),
                        CardWidth::Fraction(file.width_fraction),
                    )
                    .unwrap(),
                    app.workspace.cards().len(),
                    false,
                )
                .unwrap();
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.push(file);
            durable
                .channels
                .iter_mut()
                .find(|row| row.id == unpublished)
                .unwrap()
                .cards
                .push(editor);
            Arc::make_mut(&mut app.durable)
                .channels
                .push(crate::model::ProjectChannel {
                    id: registered,
                    project_id: project,
                    title: String::new(),
                    title_source: Default::default(),
                    ordinal: 1,
                    shared: false,
                    checkout: None,
                    cards: Vec::new(),
                    focused: None,
                });

            // Hold the view publication behind the original create as the
            // publisher would. Subsequent requests came from the close.
            std::iter::from_fn(|| publisher.try_recv().ok()).for_each(drop);

            // The peer confirms precisely what the daemon has while the
            // creator's CreateChannel is still held.
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: 11,
                edit: ModelEdit::CloseProject {
                    repository: repository.clone(),
                },
                changes: EdgeChanges {
                    identity: Some(identity),
                    effects: EditEffects {
                        removed_projects: vec![repository.clone()],
                        removed_channels: vec![registered],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }));
            assert!(app.workspace_model.project(&repository).is_none());
            assert!(app.workspace_model.channel(registered).is_none());
            assert!(app.durable.channels.iter().all(|row| row.id != registered));
            assert!(app.project_ui.close_in_flight.contains(&project));

            let scope = ProjectSessionScope::new(vec![checkout.to_path_buf()], Vec::new());
            let ownership = app.project_session_ownership(project);
            assert!(!ownership.contains(session, checkout, &scope));
            let generation = app.project_ui.close_generation[&project];
            drop(app.handle_project_action(Action::ProjectSessionsClosed(
                project,
                generation,
                Ok(ProjectSessionClosure { scope, ownership }),
            )));
            assert!(app.sidebar_model.project(project).is_none());
            assert_ne!(app.durable.active_channel, Some(unpublished));
            assert_eq!(app.card_state(card), Some(&state));

            // Release the queued create against the closed project. A final
            // refusal has no metadata effect. Closed snapshots also cannot
            // republish the creation.
            assert!(
                matches!(publication.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished)
            );
            let closed = app.workspace_model.clone();
            drop(app.apply_workspace_model_update(ModelUpdate::Read(closed)));
            assert!(std::iter::from_fn(|| publisher.try_recv().ok()).all(|request| {
                !matches!(request.edit,
                    ModelEdit::CreateChannel { id, .. }
                    | ModelEdit::SeedView { scope: crate::workspace_model::views::Scope::Channel(id), .. }
                        if id == unpublished)
            }));
            assert!(app.workspace_model.closed_projects.contains(&repository));
            assert_eq!(app.card_state(card), Some(&state));
            let channel_scope = crate::workspace_model::views::Scope::Channel(unpublished);
            assert!(!app.local_view_scopes().contains(&channel_scope));

            // Startup reconstructs the parked ownership from the closed
            // catalog row and the channel still in the workspace snapshot.
            let closed_project = ProjectState {
                id: project,
                repository: repository.clone(),
                name: reopened.name.clone(),
                kind: reopened.kind,
                generation: 1,
                existence: removed_existence("project removed by user"),
            };
            app.project_ui = State::for_workspace(&app.durable, &[closed_project]);
            assert!(!app.local_view_scopes().contains(&channel_scope));

            // A reopened repository gets a fresh local project ID. Recover
            // against its authoritative row, with exactly the saved card.
            let fresh = ProjectId::new();
            app.sidebar_model.projects.push(SidebarProject::new(
                fresh,
                RepositoryId::new(),
                reopened.name.clone(),
                repository.clone(),
                Vec::new(),
                Vec::new(),
            ));
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: 12,
                edit: ModelEdit::ReopenProject {
                    repository: repository.clone(),
                    name: reopened.name.clone(),
                    kind: reopened.kind,
                },
                changes: EdgeChanges {
                    identity: Some(identity),
                    effects: EditEffects {
                        projects: vec![reopened],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }));
            let recovered = app
                .durable
                .channels
                .iter()
                .find(|row| row.id == unpublished)
                .unwrap();
            assert_eq!(recovered.project_id, fresh);
            assert!(recovered.cards.contains(&card));
            assert!(recovered.cards.contains(&editor));
            assert!(matches!(
                &app.card_state(editor).unwrap().kind,
                CardKind::Repository(view) if view.project == fresh
            ));
            assert!(matches!(
                app.cards.get(&editor),
                Some(CardRuntime::Repository(runtime)) if runtime.descriptor.project == fresh
            ));
            assert!(
                std::iter::from_fn(|| publisher.try_recv().ok()).any(|request| {
                    matches!(request.edit, ModelEdit::CreateChannel { id, .. } if id == unpublished)
                })
            );
            assert!(app.durable.channels.iter().all(|row| row.id != registered));
        });
    }

    #[test]
    fn project_removal_receipt_is_bound_to_its_registry() {
        removal_callback_test(|| {
            use crate::workspace_model::delta::{EditEffects, EditReceipt, ViewRevision};
            let (mut app, repository, _, scope) = removal_receipt_app();
            let before = app.workspace_model.clone();
            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request: uuid::Uuid::new_v4(),
                result: Ok(Box::new(EditReceipt {
                    identity: uuid::Uuid::new_v4(),
                    sequence: 900,
                    effects: EditEffects {
                        removed_projects: vec![repository.clone()],
                        closed: vec![CardId::new()],
                        views: vec![ViewRevision {
                            scope,
                            before: Some(10),
                            after: None,
                        }],
                        ..Default::default()
                    },
                })),
            }));
            assert_eq!(app.workspace_model, before);
            assert!(!app.project_ui.closed.contains(&repository));
            assert!(app.shared_views.closed.is_empty());
        });
    }

    #[test]
    fn project_removal_conflict_requires_a_fresh_confirmation_of_the_channel_ids() {
        removal_callback_test(|| {
            use crate::workspace_model::ModelChannel;

            let (mut app, repository, identity, _) = removal_receipt_app();
            let project = app.sidebar_model.projects.last().unwrap().id;
            let confirmed = ChannelId::new();
            let replacement = ChannelId::new();
            let row = |id| ModelChannel {
                id,
                repository: repository.clone(),
                title: "Review".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            };
            app.workspace_model.channels.push(row(confirmed));
            drop(app.handle_project_action(Action::Command {
                project_id: project,
                worktree_id: None,
                command: ProjectCommand::Remove,
            }));
            assert_eq!(
                app.project_ui.remove_dialog.as_ref().unwrap().channels,
                [confirmed].into()
            );

            // The count is unchanged, but the confirmation refers to the
            // original channel. Do not update it from observation on confirm.
            app.workspace_model.channels = vec![row(replacement)];
            app.workspace_model.sequence += 1;
            assert_eq!(
                app.project_ui.remove_dialog.as_ref().unwrap().channels,
                [confirmed].into()
            );
            drop(app.handle_project_action(Action::ConfirmRemove));
            let request = app.project_ui.remove_requests[&repository];
            assert!(app.project_ui.remove_dialog.is_none());

            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request,
                result: Err(ProjectRemovalError::ChannelsChanged {
                    registry: identity,
                    channels: Some([replacement].into()),
                }),
            }));
            assert_eq!(
                app.project_ui.remove_dialog.as_ref().unwrap().channels,
                [replacement].into()
            );
            assert!(app.workspace_model.project(&repository).is_some());
            assert!(app.project_ui.closing.is_empty());
            assert!(app.project_ui.removing.is_empty());
            assert!(app.project_ui.remove_requests.is_empty());
            drop(app.handle_project_action(Action::Dismiss));
            assert!(app.project_ui.remove_dialog.is_none());
        });
    }

    #[test]
    fn old_project_removal_callbacks_cannot_clear_a_newer_request() {
        removal_callback_test(|| {
            use crate::workspace_model::delta::{EditEffects, EditReceipt};
            let (mut app, repository, identity, _) = removal_receipt_app();
            let current = uuid::Uuid::new_v4();
            let old = uuid::Uuid::new_v4();
            app.project_ui
                .remove_requests
                .insert(repository.clone(), current);
            app.project_ui
                .removing
                .insert(repository.clone(), vec!["/repo".into()]);
            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request: old,
                result: Ok(Box::new(EditReceipt {
                    identity,
                    sequence: 8,
                    effects: EditEffects {
                        removed_projects: vec![repository.clone()],
                        ..Default::default()
                    },
                })),
            }));
            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request: old,
                result: Err(ProjectRemovalError::Failed("old refusal".into())),
            }));
            assert_eq!(
                app.project_ui.remove_requests.get(&repository),
                Some(&current)
            );
            assert!(app.project_ui.removing.contains_key(&repository));
            assert!(app.workspace_model.project(&repository).is_some());
            let reason = "the daemon closed the connection before responding";
            drop(app.handle_project_action(Action::RemovedProject {
                repository: repository.clone(),
                request: current,
                result: Err(ProjectRemovalError::Failed(reason.into())),
            }));
            assert!(!app.project_ui.remove_requests.contains_key(&repository));
            assert!(!app.project_ui.removing.contains_key(&repository));
            let notice = app.status.take().expect("the current request answers");
            app.report_notice_under(
                notice,
                &crate::daemon_health::State::Unreachable {
                    since: std::time::SystemTime::UNIX_EPOCH,
                },
            );
            let notice = &app.notices.recent().next().unwrap().notice;
            assert_eq!(notice.message, "Could not remove project");
            assert_eq!(
                notice.details.as_deref(),
                Some(
                    "Try again once cagents reconnects.\nthe daemon closed the connection before responding"
                )
            );
        });
    }

    #[test]
    fn project_cleanup_transport_failure_answers_only_a_local_removal() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        removal_callback_test(|| {
            for confirmed in [false, true] {
                let (mut app, repository, _, _) = removal_receipt_app();
                let project = app.sidebar_model.projects[0].id;
                if confirmed {
                    app.project_ui
                        .confirmed_local_channels
                        .insert(repository.clone(), BTreeSet::new());
                }
                drop(app.close_shared_project(&repository, &[]));
                let generation = app.project_ui.close_generation[&project];
                drop(app.handle_project_action(Action::ProjectSessionsClosed(
                    project,
                    generation,
                    Err(DAEMON_OUTAGE_ERROR.into()),
                )));
                assert!(app.project_ui.close_failed.contains(&project));
                let notice = app.status.take().unwrap();
                assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !confirmed);

                // A peer's failed cleanup can be retried in this window.
                if !confirmed {
                    drop(app.ask_project_removal(project, BTreeSet::new()));
                    drop(app.handle_project_action(Action::ConfirmRemove));
                    drop(app.handle_project_action(Action::ProjectSessionsClosed(
                        project,
                        generation,
                        Err(DAEMON_OUTAGE_ERROR.into()),
                    )));
                    assert!(!app.status.take().unwrap().replaced_by(&DAEMON_OUTAGE));
                }
            }
        });
    }

    #[test]
    fn channel_cleanup_transport_failure_answers_the_confirmed_project_removal() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        removal_callback_test(|| {
            let (mut app, channel, _, _) =
                super::super::channel_ui::tests::channel_with_a_conversation();
            let project = app.sidebar_model.projects[0].id;
            let repository = app.sidebar_model.projects[0].repository.clone();
            app.project_ui
                .confirmed_local_channels
                .insert(repository.clone(), BTreeSet::from([channel]));
            drop(app.close_shared_project(&repository, &[channel]));
            assert!(app.project_cleanup_requested_here(project));
            drop(
                app.handle_channel_ui(super::super::channel_ui::Action::SessionsClosed(
                    channel,
                    app.channel_ui.close_operation(channel),
                    Err(DAEMON_OUTAGE_ERROR.into()),
                )),
            );
            let notice = app.status.take().expect("failed channel cleanup");
            assert_eq!(notice.key, Some(NoticeKey::ChannelDelete(channel)));
            assert!(!notice.replaced_by(&DAEMON_OUTAGE));
        });
    }

    fn removal_lsp_app() -> (Cagents, tempfile::TempDir, Target) {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        let worktree = root.path().join("linked");
        std::fs::create_dir_all(&repository).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            worktree.clone(),
            Some("feature".into()),
        );
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.clone(),
            vec![primary, linked.clone()],
            vec![],
        ));
        let servers = vec![crate::settings::LanguageServerSettings {
            id: "removal-callback".into(),
            languages: vec![crate::settings::LanguageServerLanguage {
                language_id: "rust".into(),
                extensions: vec!["rs".into(), "txt".into()],
            }],
            // Discovery is deliberately not delivered in these synchronous
            // callback cases. The real pending registration is enough; this
            // command is never started. Framed session retirement is tested by LSP.
            command: vec!["unused-before-discovery-delivery".into()],
            root_markers: vec![],
            initialization_options: None,
        }];
        app.settings.language_servers = servers.clone();
        app.lsp = LspManager::new(servers);
        (
            app,
            root,
            Target {
                project,
                worktree: Some(linked.id),
                repository,
                path: worktree,
                label: "feature".into(),
            },
        )
    }

    fn removal_editor(app: &mut Cagents, target: &Target, dirty: bool) -> (CardId, LspDocumentId) {
        removal_editor_at(app, target, dirty, "main.rs")
    }

    fn removal_editor_at(
        app: &mut Cagents,
        target: &Target,
        dirty: bool,
        file: &str,
    ) -> (CardId, LspDocumentId) {
        let card = removal_pane(app, target, dirty, file);
        let doc = app.lsp_document(card).unwrap();
        assert_eq!(app.lsp.status(doc), LspStatus::Starting);
        (card, doc)
    }

    fn removal_pane(app: &mut Cagents, target: &Target, dirty: bool, file: &str) -> CardId {
        let card = CardId::new();
        let mut runtime = if dirty {
            repository_widget::RepositoryRuntime::dirty_fixture(card)
        } else {
            repository_widget::RepositoryRuntime::open_fixture(card, file, "replacement buffer\n").0
        };
        let selected = runtime.selected_path().unwrap().to_owned();
        let view = RepositoryView {
            project: target.project,
            repository: target.repository.clone(),
            worktree: target.path.clone(),
            selected_file: Some(selected.clone()),
        };
        runtime.descriptor = view.clone();
        app.cards
            .insert(card, CardRuntime::Repository(Box::new(runtime)));
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: card,
            generation: durable.generation,
            title: "Editor".into(),
            width_fraction: 0.7,
            existence: Existence::Open,
            kind: CardKind::Repository(view),
        });
        durable.card_scopes.insert(card, target.path.clone());
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.open_lsp_document(
            card,
            &target.path.join(selected),
            &target.path,
            1,
            &"buffer\n".into(),
        ));
        card
    }

    /// A window on no worktree, as when the candidates list is open before
    /// any project is chosen, stays there when a worktree it isn't showing
    /// is deleted: the deletion has nothing of the window's to retire.
    #[test]
    fn deleting_a_worktree_leaves_a_window_on_no_worktree_where_it_is() {
        let (mut app, _root, target) = removal_lsp_app();
        assert_eq!(app.active_workspace, None);
        drop(app.open_candidates(None));
        let list = app.workspace.focused();
        let capture = app.capture_worktree_removal(&target);
        std::fs::remove_dir(&target.path).unwrap();
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        }));
        assert_eq!(
            app.active_workspace, None,
            "the window stays on no worktree"
        );
        assert!(list.is_some() && app.workspace.focused() == list);
        assert!(app.work_ui.shows_candidates());
    }

    #[test]
    fn deleting_a_worktree_recovers_its_unsent_chat_in_the_surviving_checkout() {
        let (mut app, _root, target) = removal_lsp_app();
        drop(app.new_native_chat(crate::agent::Provider::Claude, Some(target.path.clone())));
        let chat = app.workspace.focused().unwrap();
        super::super::chat_ui::tests::write(&mut app, chat, "Worktree draft");
        let CardKind::Chat(source) = &mut app.card_state_mut(chat).unwrap().kind else {
            unreachable!();
        };
        source
            .launch
            .recipe
            .arguments
            .extend(["--mcp-config".into(), "removed-worktree-tools.json".into()]);
        let capture = app.capture_worktree_removal(&target);
        std::fs::remove_dir(&target.path).unwrap();
        let repository = target.repository.clone();
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Ok(()),
        }));
        assert!(!app.card_state(chat).unwrap().existence.is_open());
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&chat].text,
            "Worktree draft"
        );

        drop(app.select_worktree(repository.clone(), false));
        drop(app.run_workspace_command(
            crate::workspace_widget::GlobalShortcut::ReopenPane,
            keyboard::Modifiers::empty(),
        ));
        let reopened = app.workspace.focused().unwrap();
        assert_ne!(reopened, chat);
        assert!(!app.chat_start_pending(reopened));
        let CardKind::Chat(session) = &app.card_state(reopened).unwrap().kind else {
            panic!("expected a new chat draft");
        };
        assert_eq!(session.launch.recipe.working_directory, repository);
        assert!(
            !session
                .launch
                .recipe
                .arguments
                .iter()
                .any(|arg| arg == "removed-worktree-tools.json")
        );
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts[&reopened], "Worktree draft");
        assert!(!saved.kept_chat_drafts.contains_key(&chat));
    }

    #[test]
    fn removing_a_project_keeps_an_unstarted_chat_in_the_window_store() {
        let (mut app, _root, target) = removal_lsp_app();
        drop(app.new_native_chat(
            crate::agent::Provider::Claude,
            Some(target.repository.clone()),
        ));
        let chat = app.workspace.focused().unwrap();
        super::super::chat_ui::tests::write(&mut app, chat, "Project draft");

        let closure = ProjectSessionClosure {
            scope: app.project_session_scope(target.project),
            ownership: app.project_session_ownership(target.project),
        };
        app.project_ui
            .closing
            .insert(target.project, target.repository);
        drop(app.finish_closed_project(target.project, closure));
        assert!(!app.card_state(chat).unwrap().existence.is_open());
        assert!(app.recently_closed.is_empty());
        assert_eq!(
            app.persistent_workspace().kept_chat_drafts[&chat].text,
            "Project draft"
        );
        assert!(app.kept_chat_entry(chat).is_some());
    }

    /// A pane refused language tools for another pane's file can still take
    /// them once that owner's worktree is gone.
    #[test]
    fn a_pane_refused_language_tools_recovers_after_the_owner_is_removed() {
        removal_callback_test(|| {
            let (mut app, _root, target) = removal_lsp_app();
            let (owner, _) = removal_editor(&mut app, &target, false);
            let capture = app.capture_worktree_removal(&target);
            let refused = removal_pane(&mut app, &target, false, "main.rs");
            assert_eq!(app.lsp_document(refused), None);
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result: Ok(()),
            })));
            assert_eq!(app.lsp_document(owner), None);
            drop(app.update(Message::ContextInspector(
                InspectorAction::RestartLanguageServer(refused),
            )));
            assert!(app.lsp_document(refused).is_some());
        });
    }

    #[test]
    fn worktree_removal_callback_retires_only_original_documents_and_preserves_same_worktree_successor()
     {
        removal_callback_test(|| {
            let (mut app, _root, target) = removal_lsp_app();
            let (original, old_doc) = removal_editor(&mut app, &target, false);
            let empty = CardId::new();
            let view = RepositoryView {
                project: target.project,
                repository: target.repository.clone(),
                worktree: target.path.clone(),
                selected_file: None,
            };
            let mut empty_state = app.card_state(original).unwrap().clone();
            empty_state.id = empty;
            empty_state.kind = CardKind::Repository(view.clone());
            Arc::make_mut(&mut app.durable).cards.push(empty_state);
            app.cards.insert(
                empty,
                CardRuntime::Repository(Box::new(
                    repository_widget::RepositoryRuntime::file_list_fixture(view, &[]),
                )),
            );
            let capture = app.capture_worktree_removal(&target);
            // Another file: one file's language tools have one owning pane.
            let (successor, new_doc) = removal_editor_at(&mut app, &target, false, "lib.rs");
            let before = app.card_state(successor).unwrap().clone();
            let scope = app.durable.card_scopes[&successor].clone();
            let action = Action::Deleted {
                target,
                capture: Box::new(capture),
                result: Ok(()),
            };
            drop(app.update(Message::ProjectUi(action)));
            assert_eq!(app.lsp.status(old_doc), LspStatus::Disabled);
            assert!(
                !app.card_state(empty).unwrap().existence.is_open(),
                "unchanged captured empty card is retired"
            );
            assert!(!app.cards.contains_key(&empty));
            assert_eq!(app.lsp_document(original), None);
            assert!(
                app.card_state(original).unwrap().existence.is_open(),
                "the original loaded buffer remains recoverable"
            );
            assert_eq!(app.lsp.status(new_doc), LspStatus::Starting);
            assert_eq!(app.lsp_document(successor), Some(new_doc));
            let current = app.card_state(successor).unwrap();
            assert_eq!(current.kind, before.kind);
            assert_eq!(current.generation, before.generation);
            assert!(current.existence.is_open());
            assert_eq!(app.durable.card_scopes.get(&successor), Some(&scope));
            let runtime = crate::app::tests::repository_runtime(&app, successor);
            assert_eq!(runtime.lsp_document(), Some(new_doc));
            assert_eq!(
                runtime.editor_text().as_deref(),
                Some("replacement buffer\n")
            );
        });
    }

    #[test]
    fn merged_worktree_notice_fingerprint_tracks_reported_checkout_changes() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        std::fs::write(repository.join(".gitignore"), ".env*\ntarget/\n.next/\n").unwrap();
        std::fs::write(repository.join("README.md"), "fixture\n").unwrap();
        git(&repository, &["add", "."]);
        git(&repository, &["commit", "-q", "-m", "init"]);
        let service = crate::repository::RepositoryService::system("git");
        let head = || {
            service
                .resolve_head(&repository, &crate::process::CancellationToken::new())
                .unwrap()
                .unwrap()
                .to_string()
        };
        let source =
            crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
        let mut request = crate::worktree_cleanup::RemovalRequest {
            repository: repository.clone(),
            path: repository.clone(),
            branch: "main".into(),
            head_oid: head(),
            source_repository: source.clone(),
            pull_request: crate::github::PullRequestKey {
                repository: source,
                number: 1,
            },
        };
        let checked = |request: &crate::worktree_cleanup::RemovalRequest, created| {
            let MergedWorktreeInspection::Checked {
                contents,
                fingerprint,
            } = inspect_merged_worktree_notice(request, Some(created))
            else {
                panic!("the checkout must be inspected");
            };
            (contents, fingerprint)
        };
        let (contents, clean) = checked(&request, 1);
        assert!(!contents.uncommitted);
        assert!(contents.ignored.is_empty());
        for cache in ["target/debug", ".next"] {
            std::fs::create_dir_all(repository.join(cache)).unwrap();
            std::fs::write(repository.join(cache).join("artifact"), "x").unwrap();
        }
        assert_eq!(checked(&request, 1).1, clean);
        assert_ne!(checked(&request, 2).1, clean);

        std::fs::write(repository.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(repository.join("README.md"), "edited\n").unwrap();
        let (contents, edited) = checked(&request, 1);
        assert_ne!(edited, clean);
        assert!(contents.uncommitted);
        assert_eq!(contents.ignored, vec![".env".to_owned()]);
        std::fs::write(repository.join(".env.other"), "SECRET=2\n").unwrap();
        assert_ne!(checked(&request, 1).1, edited);

        git(&repository, &["commit", "-q", "-am", "second"]);
        assert!(matches!(
            inspect_merged_worktree_notice(&request, Some(1)),
            MergedWorktreeInspection::Changed
        ));
        request.head_oid = head();
        assert_ne!(checked(&request, 1).1, clean);
        request.path = repository.join("missing");
        assert!(matches!(
            inspect_merged_worktree_notice(&request, Some(1)),
            MergedWorktreeInspection::Unavailable
        ));
    }

    #[test]
    fn merged_worktree_notice_names_what_deletion_would_discard() {
        let contents = |uncommitted, ignored: Vec<String>| MergedWorktreeContents {
            uncommitted,
            ignored,
        };
        let clean = merged_worktree_notice("feature", Some(&contents(false, Vec::new())));
        assert!(
            clean
                .message
                .contains("delete its worktree from its menu in Projects")
        );
        assert!(!clean.message.contains("kept"));
        assert_eq!(clean.details, None);

        let dirty = merged_worktree_notice("feature", Some(&contents(true, Vec::new())));
        assert!(
            dirty
                .message
                .contains("still has uncommitted changes, which deleting it")
        );

        let unknown = merged_worktree_notice("feature", None);
        assert!(unknown.message.contains("could not be checked"));
        assert!(!unknown.message.contains("delete its worktree from"));

        let files: Vec<String> = (0..60).map(|index| format!("file-{index}.db")).collect();
        let many = merged_worktree_notice("feature", Some(&contents(true, files)));
        assert!(many.message.contains(
            "uncommitted changes and ignored files (file-0.db, file-1.db, file-2.db and 57 more)"
        ));
        let details = many.details.unwrap();
        assert_eq!(details.lines().count(), 51);
        assert!(details.starts_with("file-0.db\n"));
        assert!(details.ends_with("file-49.db\n… and 10 more"));
    }

    #[test]
    fn merged_worktree_notice_keeps_editor_documents_and_cards() {
        removal_callback_test(|| {
            let (mut app, _root, target) = removal_lsp_app();
            let (original, original_doc) = removal_editor(&mut app, &target, false);
            let (successor, successor_doc) = removal_editor(&mut app, &target, true);
            let states = [original, successor].map(|id| app.card_state(id).unwrap().clone());
            let source =
                crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
            app.sidebar_model.projects[0]
                .worktrees
                .iter_mut()
                .find(|row| Some(row.id) == target.worktree)
                .unwrap()
                .head_repository = Some(source.clone());
            let request = crate::worktree_cleanup::RemovalRequest {
                repository: target.repository.clone(),
                path: target.path.clone(),
                branch: "feature".into(),
                head_oid: "a".repeat(40),
                source_repository: source.clone(),
                pull_request: crate::github::PullRequestKey {
                    repository: source,
                    number: 1,
                },
            };
            app.project_ui.automatic_attempts.insert(
                target.worktree.unwrap(),
                AutomaticAttempt {
                    project: target.project,
                    generation: 1,
                    at: Instant::now(),
                    request: request.clone(),
                    created_at_unix_ms: None,
                    retained: false,
                },
            );
            drop(app.update(Message::ProjectUi(Action::MergedWorktreeKept {
                target: target.clone(),
                generation: 1,
                request: Box::new(request),
                inspection: Box::new(checked_notice(vec![".env".into()])),
            })));
            assert!(app.project_ui.automatic_attempts[&target.worktree.unwrap()].retained);
            assert!(app.project_ui.deletions.is_empty());
            assert!(row(&app, target.worktree.unwrap()).is_some());
            for state in states {
                assert_eq!(app.card_state(state.id).unwrap(), &state);
                assert!(app.cards.contains_key(&state.id));
            }
            assert_eq!(app.lsp_document(original), Some(original_doc));
            assert_eq!(app.lsp_document(successor), Some(successor_doc));
            assert_eq!(app.lsp.status(original_doc), LspStatus::Starting);
            assert_eq!(app.lsp.status(successor_doc), LspStatus::Starting);
        });
    }

    #[test]
    fn worktree_removal_callback_retains_dirty_buffer_but_clears_original_language_state() {
        removal_callback_test(|| {
            let (mut app, _root, target) = removal_lsp_app();
            let (card, doc) = removal_editor(&mut app, &target, true);
            let capture = app.capture_worktree_removal(&target);
            app.lsp_contexts.get_mut(&card).unwrap().failure =
                Some("old attachment failure".into());
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result: Ok(()),
            })));
            assert_eq!(app.lsp.status(doc), LspStatus::Disabled);
            assert!(!app.lsp_documents.contains_key(&doc));
            assert!(app.lsp_contexts[&card].failure.is_none());
            assert!(app.card_state(card).unwrap().existence.is_open());
            let runtime = crate::app::tests::repository_runtime(&app, card);
            assert!(runtime.is_dirty());
            assert_eq!(runtime.editor_text().as_deref(), Some("unsaved\n"));
            assert_eq!(runtime.lsp_document(), None);
        });
    }

    #[test]
    fn worktree_removal_callback_failure_retains_owner_and_old_success_cannot_clear_reopened_card()
    {
        removal_callback_test(|| {
            let (mut app, _root, target) = removal_lsp_app();
            let (card, original_doc) = removal_editor(&mut app, &target, false);
            let capture = app.capture_worktree_removal(&target);
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target: target.clone(),
                capture: Box::new(capture.clone()),
                result: Err("removal refused".into()),
            })));
            assert_eq!(app.lsp.status(original_doc), LspStatus::Starting);
            assert_eq!(app.lsp_document(card), Some(original_doc));
            assert!(app.card_state(card).unwrap().existence.is_open());
            drop(app.open_lsp_document(
                card,
                &target.path.join("main.rs"),
                &target.path,
                2,
                &"new incarnation\n".into(),
            ));
            let reopened = app.lsp_document(card).unwrap();
            assert_ne!(original_doc, reopened);
            assert_eq!(app.lsp.status(original_doc), LspStatus::Disabled);
            drop(app.update(Message::ProjectUi(Action::Deleted {
                target,
                capture: Box::new(capture),
                result: Ok(()),
            })));
            assert_eq!(app.lsp.status(reopened), LspStatus::Starting);
            assert_eq!(app.lsp_document(card), Some(reopened));
            assert_eq!(app.lsp_documents.get(&reopened), Some(&card));
            assert!(app.card_state(card).unwrap().existence.is_open());
            let runtime = crate::app::tests::repository_runtime(&app, card);
            assert_eq!(runtime.lsp_document(), Some(reopened));
        });
    }

    #[test]
    fn worktree_removal_callback_retires_original_terminal_after_normal_exit() {
        removal_callback_test(|| {
            for (changed_source, changed_generation) in
                [(false, false), (true, false), (false, true)]
            {
                let (mut app, _root, target) = removal_lsp_app();
                let mut card = super::super::tests::terminal_card_state();
                let id = card.id;
                let CardKind::Terminal(session) = &mut card.kind else {
                    panic!("terminal fixture")
                };
                session.launch.working_directory = target.path.clone();
                session.continuity = TerminalContinuity::Live {
                    host_session_id: "removal-fixture".into(),
                    boot_id: "removal-boot".into(),
                    host_incarnation: "removal-host".into(),
                };
                let original = card.kind.clone();
                let durable = Arc::make_mut(&mut app.durable);
                durable.cards.push(card);
                durable.card_scopes.insert(id, target.path.clone());
                app.set_residency(id, Residency::Hot);
                app.cards.insert(id, CardRuntime::Loading);
                app.workspace = Cagents::rebuild_workspace(&app.durable);
                let capture = app.capture_worktree_removal(&target);
                assert_eq!(capture.cards.len(), 1);

                if changed_source {
                    let CardKind::Terminal(session) = &mut app.card_state_mut(id).unwrap().kind
                    else {
                        unreachable!()
                    };
                    session.id = TerminalId::new();
                }
                if changed_generation {
                    app.card_state_mut(id).unwrap().generation += 1;
                }
                // This is the production transition used by Completed and
                // nonclean Exited events, before the queued Deleted callback.
                app.retire_ended_terminal(id, 0, None, true);
                assert_ne!(app.card_state(id).unwrap().kind, original);
                assert!(matches!(app.cards.get(&id), Some(CardRuntime::Loading)));
                assert!(matches!(
                    app.card_state(id).unwrap().kind,
                    CardKind::Terminal(TerminalSession {
                        continuity: TerminalContinuity::RelaunchAvailable { .. },
                        ..
                    })
                ));
                drop(app.update(Message::ProjectUi(Action::Deleted {
                    target: target.clone(),
                    capture: Box::new(capture),
                    result: Ok(()),
                })));
                let replacement = changed_source || changed_generation;
                assert_eq!(app.card_state(id).unwrap().existence.is_open(), replacement);
                assert_eq!(app.cards.contains_key(&id), replacement);
                assert_eq!(app.durable.card_scopes.contains_key(&id), replacement);
                if replacement {
                    assert_eq!(app.durable.card_scopes.get(&id), Some(&target.path));
                }
            }
        });
    }

    /// A window with session storage and one project at `repository` whose
    /// linked worktree is `linked`, both of them saved.
    pub(in crate::app) fn deletable_app(
        repository: &Path,
        linked: &SidebarWorktree,
        primary: &SidebarWorktree,
    ) -> (Cagents, tempfile::TempDir, ProjectId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let directory = tempfile::tempdir().unwrap();
        let (session, _) = SessionRuntime::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("test"),
        )
        .unwrap();
        let project = ProjectId::new();
        session.save_project(ProjectState {
            kind: Default::default(),
            id: project,
            generation: 0,
            name: "repo".into(),
            repository: repository.to_path_buf(),
            existence: Existence::Open,
        });
        app.session = Some(session);
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.to_path_buf(),
            vec![primary.clone(), linked.clone()],
            Vec::new(),
        ));
        (app, directory, project)
    }

    #[test]
    fn shared_project_removal_wait_leaves_the_confirmation_intact() {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.ask_project_removal(project, BTreeSet::new()));
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

        assert_eq!(app.handle_project_action(Action::ConfirmRemove).units(), 0);
        assert!(app.project_ui.remove_dialog.is_some());
        assert!(app.project_ui.removing.is_empty());
        assert!(app.sidebar_model.project(project).is_some());
    }

    #[test]
    fn worktree_deletion_transport_failure_stays_visible_and_retryable() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) =
            deletable_app(Path::new("/repo/.git"), &linked, &primary);
        let target = app.project_target(project, Some(linked.id)).unwrap();
        let capture = app.capture_worktree_removal(&target);
        app.project_ui.deletions.insert(
            linked.id,
            Deletion {
                target: target.clone(),
                started_at: Instant::now(),
                failure: None,
            },
        );
        drop(app.handle_project_action(Action::Deleted {
            target,
            capture: Box::new(capture),
            result: Err(DAEMON_OUTAGE_ERROR.into()),
        }));

        let notice = app.status.take().unwrap();
        assert!(notice.message.starts_with("Could not delete "));
        assert!(!notice.replaced_by(&DAEMON_OUTAGE));
        assert_eq!(
            app.project_ui.deletions[&linked.id].failure,
            Some(DeletionFailure::retry(DAEMON_OUTAGE_ERROR))
        );
    }

    #[test]
    fn a_worktree_delete_waiting_on_sessions_releases_only_its_original_attempt() {
        for replaced in [false, true] {
            let repository = PathBuf::from("/repo/.git");
            let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
            let linked =
                SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
            let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
            let target = app.project_target(project, Some(linked.id)).unwrap();
            let capture = app.capture_worktree_removal(&target);
            let started_at = Instant::now();
            app.project_ui.deletions.insert(
                linked.id,
                Deletion {
                    started_at,
                    target: target.clone(),
                    failure: None,
                },
            );
            app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

            assert_eq!(
                app.handle_project_action(Action::AwaitSessions(target, Box::new(capture)))
                    .units(),
                0
            );
            assert!(
                app.project_ui
                    .held_worktree_deletions
                    .contains_key(&linked.id)
            );
            if replaced {
                app.project_ui
                    .deletions
                    .get_mut(&linked.id)
                    .unwrap()
                    .started_at = started_at + Duration::from_secs(1);
            }

            app.set_workspace_reopening(None);
            assert_eq!(
                app.resume_workspace_worktree_deletions().units() > 0,
                !replaced
            );
            assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
        }
    }

    /// A deletion held while the workspace reopened, then refused because
    /// the workspace changed, was never confirmed for what is there now: its
    /// row asks again rather than running it.
    #[test]
    fn a_held_worktree_delete_refused_for_a_changed_workspace_asks_again() {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let target = app.project_target(project, Some(linked.id)).unwrap();
        let capture = app.capture_worktree_removal(&target);
        app.project_ui.deletions.insert(
            linked.id,
            Deletion {
                started_at: Instant::now(),
                target: target.clone(),
                failure: None,
            },
        );
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        drop(app.handle_project_action(Action::AwaitSessions(target, Box::new(capture))));
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.set_workspace_reopening(None);

        assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
        let failure = app.project_ui.deletions[&linked.id]
            .failure
            .clone()
            .unwrap();
        assert!(failure.reconfirm, "{failure:?}");
        assert!(
            failure
                .described()
                .ends_with("Retry delete asks you to confirm again.")
        );

        drop(app.handle_project_action(Action::RetryDelete(linked.id)));
        assert!(!app.project_ui.is_deleting(linked.id));
        assert_eq!(
            app.project_ui.dialog.as_ref().unwrap().failure.as_deref(),
            Some(failure.confirming().as_str())
        );
    }

    #[test]
    fn a_new_pane_requires_confirmation_even_if_a_held_deletion_was_also_blocked() {
        let repository = PathBuf::from("/repo/.git");
        let primary = SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None);
        let linked = SidebarWorktree::from_durable(WorktreeId::new(), "/repo/linked".into(), None);
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        let target = app.project_target(project, Some(linked.id)).unwrap();
        drop(app.start_worktree_deletion(target));

        let pane = CardId::new();
        let url = "https://example.test".parse::<url::Url>().unwrap();
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(CardState {
            id: pane,
            generation: durable.generation,
            title: "Browser".into(),
            width_fraction: 1.0,
            existence: Existence::Open,
            kind: CardKind::Browser(crate::model::BrowserSession {
                id: crate::model::BrowserId::new(),
                current_url: url.clone(),
                history: vec![url],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        });
        durable.card_scopes.insert(pane, linked.path.clone());
        app.sidebar_model.projects[0].worktrees[1].locked = true;
        app.set_workspace_reopening(None);

        assert_eq!(app.resume_workspace_worktree_deletions().units(), 0);
        assert!(
            app.project_ui.deletions[&linked.id]
                .failure
                .as_ref()
                .unwrap()
                .reconfirm
        );
        app.sidebar_model.projects[0].worktrees[1].locked = false;
        drop(app.handle_project_action(Action::RetryDelete(linked.id)));
        assert!(app.project_ui.dialog.is_some());
        assert!(!app.project_ui.is_deleting(linked.id));
    }

    fn checked_notice(ignored: Vec<String>) -> MergedWorktreeInspection {
        MergedWorktreeInspection::Checked {
            contents: MergedWorktreeContents {
                uncommitted: false,
                ignored,
            },
            fingerprint: "a".repeat(64),
        }
    }

    pub(in crate::app) fn pending_merged_notice(app: &Cagents, id: WorktreeId) -> Option<Action> {
        let attempt = app.project_ui.automatic_attempts.get(&id)?;
        (!attempt.retained).then_some(Action::MergedWorktreeKept {
            target: app.project_target(attempt.project, Some(id))?,
            generation: attempt.generation,
            request: Box::new(attempt.request.clone()),
            inspection: Box::new(checked_notice(Vec::new())),
        })
    }

    fn row(app: &Cagents, id: WorktreeId) -> Option<&SidebarWorktree> {
        app.sidebar_model
            .projects
            .iter()
            .flat_map(|project| &project.worktrees)
            .find(|worktree| worktree.id == id)
    }

    #[test]
    fn automatic_retention_keeps_the_row_catalog_and_confirmation_boundary() {
        let repository = PathBuf::from("/repo");
        let mut linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let source =
            crate::github::GitHubRepoKey::new("github.com", None, "fixture", "repo").unwrap();
        linked.head_repository = Some(source.clone());
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        app.settings.auto_delete_merged_worktrees = true;
        app.review_repositories.insert(project, source);
        let mut record = WorktreeRecord {
            id: linked.id,
            path: linked.path.clone(),
            created_at_unix_ms: None,
            head_oid: Some("a".repeat(40)),
            branch: Some("refs/heads/feature".into()),
            detached: false,
            bare: false,
            lock: Default::default(),
            prunable_reason: None,
        };
        let mut pr: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
            "number": 1, "title": "Fixture", "state": "MERGED",
            "headRepository": {"name": "repo"}, "headRepositoryOwner": {"login": "fixture"},
            "headRefName": "feature", "headRefOid": "a".repeat(40), "baseRefName": "main",
            "updatedAt": "2026-10-28T00:00:00Z", "url": "https://github.com/fixture/repo/pull/1"
        }))
        .unwrap();
        app.session
            .as_ref()
            .unwrap()
            .save_worktrees([WorktreeState {
                id: linked.id,
                project_id: project,
                generation: 0,
                path: linked.path.clone(),
                branch: Some("feature".into()),
                existence: Existence::Open,
            }]);
        // Exercise the real eligibility path and its synchronous pending
        // state, without polling the future or contacting gh/the daemon. The
        // worktree being the active workspace must not suppress a notice that
        // removes nothing.
        app.active_workspace = Some(linked.path.clone());
        drop(app.cleanup_merged_worktree_task(
            project,
            Some(&[(record.clone(), None)]),
            [&pr],
            &[],
        ));
        assert!(app.project_ui.automatic_attempts.contains_key(&linked.id));
        assert!(app.project_ui.deletions.is_empty());
        assert_eq!(row(&app, linked.id).unwrap().deletion, None);
        assert!(!app.project_ui.is_deleting(linked.id));
        assert!(!app.project_ui.deletion_running());
        assert!(!app.project_ui.deleting_directory(&linked.path));
        let target = app.project_target(project, Some(linked.id)).unwrap();
        let request = app.project_ui.automatic_attempts[&linked.id]
            .request
            .clone();
        let generation = app.project_ui.automatic_attempts[&linked.id].generation;
        // A row replacement invalidates the queued notice even before a new
        // eligibility pass has had a chance to replace its attempt identity.
        let notice_before = app.status.as_ref().map(|notice| notice.message.clone());
        app.sidebar_model.projects[0]
            .worktrees
            .iter_mut()
            .find(|row| row.id == linked.id)
            .unwrap()
            .branch = Some("replacement".into());
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: target.clone(),
            generation,
            request: Box::new(request.clone()),
            inspection: Box::new(checked_notice(Vec::new())),
        }));
        assert!(!app.project_ui.automatic_attempts[&linked.id].retained);
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.clone()),
            notice_before
        );
        app.sidebar_model.projects[0]
            .worktrees
            .iter_mut()
            .find(|row| row.id == linked.id)
            .unwrap()
            .branch = Some("feature".into());
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: target.clone(),
            generation,
            request: Box::new(request.clone()),
            inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
        }));
        assert_eq!(row(&app, linked.id).unwrap().path, linked.path);
        assert_eq!(row(&app, linked.id).unwrap().deletion, None);
        assert!(app.project_ui.deletions.is_empty());
        let notice = app.status.as_ref().unwrap();
        assert!(notice.message.contains("is merged"));
        assert!(notice.message.contains("ignored files (.env, data.db)"));
        assert_eq!(notice.details, None);
        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        let retained = session
            .operation_store()
            .load_worktree(linked.id)
            .unwrap()
            .unwrap();
        assert!(retained.existence.is_open());
        assert_eq!(retained.path, linked.path);
        assert_eq!(retained.branch.as_deref(), Some("feature"));

        // Retention is tied to the exact binding, not a thirty-second backoff.
        // Repeated eligible refreshes must not start work or churn the notice.
        app.project_ui
            .automatic_attempts
            .get_mut(&linked.id)
            .unwrap()
            .at = Instant::now() - Duration::from_secs(60);
        let attempted_at = app.project_ui.automatic_attempts[&linked.id].at;
        let notice = app.status.as_ref().unwrap().message.clone();
        for _ in 0..2 {
            drop(app.cleanup_merged_worktree_task(
                project,
                Some(&[(record.clone(), None)]),
                [&pr],
                &[],
            ));
            assert!(app.project_ui.deletions.is_empty());
            assert_eq!(
                app.project_ui.automatic_attempts[&linked.id].at,
                attempted_at
            );
            assert_eq!(app.status.as_ref().unwrap().message, notice);
        }

        // A fresh window can inspect the same checkout. The saved exact
        // acknowledgment suppresses the newly completed inspection there.
        let fingerprint = app
            .status
            .take()
            .unwrap()
            .merged_worktree_fingerprint
            .unwrap();
        assert!(
            app.project_ui
                .acknowledged_merged_worktree_notices
                .is_empty()
        );
        app.project_ui
            .acknowledged_merged_worktree_notices
            .insert(linked.id, fingerprint);
        app.project_ui
            .automatic_attempts
            .get_mut(&linked.id)
            .unwrap()
            .retained = false;
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: target.clone(),
            generation,
            request: Box::new(request.clone()),
            inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
        }));
        assert!(app.status.is_none());
        assert!(app.project_ui.automatic_attempts[&linked.id].retained);

        // A retained candidate must not prevent a different unseen worktree
        // from reaching the same real scheduling path.
        let mut other = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/other"),
            Some("other".into()),
        );
        other.head_repository = linked.head_repository.clone();
        app.sidebar_model.projects[0].worktrees.push(other.clone());
        let mut other_record = record.clone();
        other_record.id = other.id;
        other_record.path = other.path.clone();
        other_record.branch = Some("refs/heads/other".into());
        let mut other_pr = pr.clone();
        other_pr.number = 2;
        other_pr.head_ref_name = "other".into();
        drop(app.cleanup_merged_worktree_task(
            project,
            Some(&[(record.clone(), None), (other_record, None)]),
            [&pr, &other_pr],
            &[],
        ));
        assert!(!app.project_ui.deletions.contains_key(&linked.id));
        assert!(app.project_ui.deletions.is_empty());
        assert_eq!(row(&app, other.id).unwrap().deletion, None);
        let other_target = app.project_target(project, Some(other.id)).unwrap();
        let other_request = app.project_ui.automatic_attempts[&other.id].request.clone();
        let other_generation = app.project_ui.automatic_attempts[&other.id].generation;
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: other_target,
            generation: other_generation,
            request: Box::new(other_request),
            inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
        }));
        assert!(app.project_ui.deletions.is_empty());

        // A stale RetryDelete message must not turn an automatic refusal into
        // an unconfirmed force removal. The ordinary row action still opens
        // its existing confirmation with no already-confirmed failure state.
        drop(app.handle_project_action(Action::RetryDelete(linked.id)));
        assert!(app.project_ui.deletions.is_empty());
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert!(dialog.blocker.is_none());
        assert!(dialog.failure.is_none());
        assert!(app.project_ui.deletions.is_empty());
        drop(app.handle_project_action(Action::Dismiss));

        // A new exact merged head is a different binding and can be checked
        // immediately, without waiting on the old candidate's backoff.
        app.project_ui
            .automatic_attempts
            .get_mut(&linked.id)
            .unwrap()
            .at = Instant::now();
        record.head_oid = Some("b".repeat(40));
        pr.head_ref_oid = "b".repeat(40);
        drop(app.cleanup_merged_worktree_task(
            project,
            Some(&[(record.clone(), None)]),
            [&pr],
            &[],
        ));
        assert!(app.project_ui.deletions.is_empty());
        assert_eq!(row(&app, linked.id).unwrap().deletion, None);
        let fresh = &app.project_ui.automatic_attempts[&linked.id];
        assert!(!fresh.retained);
        assert_eq!(fresh.request.head_oid, "b".repeat(40));
        let fresh_generation = fresh.generation;
        let fresh_request = fresh.request.clone();
        let pending_at = fresh.at;
        let notice = app.status.as_ref().unwrap().message.clone();
        // A late notice from the previous binding must leave the newer
        // operation and row untouched.
        {
            drop(app.handle_project_action(Action::MergedWorktreeKept {
                target: target.clone(),
                generation,
                request: Box::new(request.clone()),
                inspection: Box::new(checked_notice(Vec::new())),
            }));
            assert!(app.project_ui.deletions.is_empty());
            assert_eq!(app.project_ui.automatic_attempts[&linked.id].at, pending_at);
            assert_eq!(
                app.project_ui.automatic_attempts[&linked.id].generation,
                fresh_generation
            );
            assert_eq!(app.status.as_ref().unwrap().message, notice);
            assert!(row(&app, linked.id).is_some());
        }
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target: target.clone(),
            generation: fresh_generation,
            request: Box::new(fresh_request),
            inspection: Box::new(checked_notice(vec![".env".into(), "data.db".into()])),
        }));
        assert!(app.project_ui.deletions.is_empty());

        // Open the manual confirmation first, then let a new automatic
        // notification queue before the user confirms. Explicit confirmation
        // invalidates that queued operation before starting manual deletion.
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        record.head_oid = Some("c".repeat(40));
        pr.head_ref_oid = "c".repeat(40);
        drop(app.cleanup_merged_worktree_task(project, Some(&[(record, None)]), [&pr], &[]));
        let queued = app.project_ui.automatic_attempts[&linked.id].clone();
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(!app.project_ui.automatic_attempts.contains_key(&linked.id));
        assert!(app.project_ui.dialog.is_none());
        let manual_at = app.project_ui.deletions[&linked.id].started_at;
        let notice = app.status.as_ref().unwrap().message.clone();
        drop(app.handle_project_action(Action::MergedWorktreeKept {
            target,
            generation: queued.generation,
            request: Box::new(queued.request),
            inspection: Box::new(checked_notice(Vec::new())),
        }));
        assert_eq!(app.project_ui.deletions[&linked.id].started_at, manual_at);
        assert!(app.project_ui.deletions[&linked.id].failure.is_none());
        assert!(app.project_ui.is_deleting(linked.id));
        assert_eq!(app.status.as_ref().unwrap().message, notice);
        assert!(row(&app, linked.id).is_some());
    }

    /// The warning, what else closes and why the last delete failed can run
    /// long; they scroll, and Cancel and Retry stay in reach at the scaled
    /// minimum window.
    #[test]
    fn worktree_deletion_answers_stay_in_reach_beside_a_long_failure() {
        use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/topic"),
            Some("topic".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        app.project_ui.dialog.as_mut().unwrap().failure = Some(long_message());
        assert_actions_stay_in_reach(
            || super::super::dialog_ui::overlay(app.project_dialog_view().unwrap(), None, 1.0),
            &["dialog.project.close", "dialog.project.confirm"].map(widget::Id::new),
        );
    }

    #[test]
    fn project_and_worktree_deletion_start_on_cancel_and_enter_keeps_them() {
        for remove in [false, true] {
            let repository = PathBuf::from("/repo");
            let primary = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.clone(),
                Some("main".into()),
            );
            let linked = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.join("worktrees/topic"),
                Some("topic".into()),
            );
            let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
            let opening = app.handle_project_action(Action::Command {
                project_id: project,
                worktree_id: (!remove).then_some(linked.id),
                command: if remove {
                    ProjectCommand::Remove
                } else {
                    ProjectCommand::Delete
                },
            });
            let cancel = widget::Id::new(if remove {
                "dialog.project.remove.cancel"
            } else {
                "dialog.project.close"
            });
            assert_eq!(
                super::super::tests::focused_element(app.project_dialog_view().unwrap(), opening),
                Some(cancel.clone())
            );
            let message = super::super::dialog_ui::tests::enter_control(
                app.project_dialog_view().unwrap(),
                cancel,
            );
            assert!(matches!(message, Message::ProjectUi(Action::Dismiss)));
            drop(app.update(message));
            assert!(!app.project_ui.modal_open());
            assert!(app.sidebar_model.project(project).is_some());
            assert!(row(&app, linked.id).is_some());
            assert!(app.project_ui.removing.is_empty());
            assert!(app.project_ui.deletions.is_empty());
        }
    }

    #[test]
    fn worktree_row_thread_opens_in_the_worktrees_channel_and_refuses_before_draft() {
        for blocked in [true, false] {
            let repository = tempfile::tempdir().unwrap();
            let linked_directory = tempfile::tempdir().unwrap();
            let runtime = tempfile::tempdir().unwrap();
            let primary = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.path().into(),
                Some("main".into()),
            );
            let linked = SidebarWorktree::from_durable(
                WorktreeId::new(),
                linked_directory.path().into(),
                Some("feature/login".into()),
            );
            let (mut app, _state, project) = deletable_app(repository.path(), &linked, &primary);
            app.worktree_protections
                .use_fixture_runtime(runtime.path().into());
            drop(app.select_worktree(repository.path().into(), false));
            let old_scope = app.active_workspace.clone();
            let old_order = app.workspace.order().collect::<Vec<_>>();
            let old_cards = app.durable.cards.clone();
            let old_scopes = app.durable.card_scopes.clone();
            let _exclusive = blocked.then(|| {
                crate::worktree_cleanup::fixture_protection(
                    runtime.path(),
                    linked_directory.path(),
                    true,
                )
                .unwrap()
            });
            let action = || Action::Command {
                project_id: project,
                worktree_id: Some(linked.id),
                command: ProjectCommand::NewChannel,
            };
            drop(app.handle_project_action(action()));
            if blocked {
                assert_eq!(app.active_workspace, old_scope);
                assert_eq!(app.workspace.order().collect::<Vec<_>>(), old_order);
                assert_eq!(
                    app.durable.cards, old_cards,
                    "refused physical protection cannot expose a draft"
                );
                assert_eq!(app.durable.card_scopes, old_scopes);
                assert!(app.durable.channels.is_empty());
                assert!(
                    app.status
                        .as_ref()
                        .unwrap()
                        .message
                        .contains("Cannot open this worktree")
                );
            } else {
                assert_eq!(
                    app.active_workspace.as_deref(),
                    Some(linked_directory.path())
                );
                let [channel] = &app.durable.channels[..] else {
                    panic!("the worktree's own channel holds the thread");
                };
                assert_eq!(app.durable.active_channel, Some(channel.id));
                assert_eq!(channel.checkout.as_deref(), Some(linked_directory.path()));
                assert_eq!(channel.title, "feature/login");
                let added = app
                    .durable
                    .cards
                    .iter()
                    .filter(|card| !old_cards.iter().any(|old| old.id == card.id))
                    .collect::<Vec<_>>();
                assert_eq!(added.len(), 1);
                assert!(
                    matches!(&added[0].kind, CardKind::Chat(session) if session.launch.recipe.working_directory == linked_directory.path())
                );
                assert_eq!(
                    crate::worktree_cleanup::fixture_protection(
                        runtime.path(),
                        linked_directory.path(),
                        true
                    )
                    .unwrap_err()
                    .kind(),
                    std::io::ErrorKind::WouldBlock
                );
                // A successful same-scope no-op still authorizes another thread.
                let count = app.durable.cards.len();
                drop(app.handle_project_action(action()));
                assert_eq!(app.durable.cards.len(), count + 1);
                let CardKind::Chat(session) = &app.durable.cards.last().unwrap().kind else {
                    panic!("native thread")
                };
                assert_eq!(
                    session.launch.recipe.working_directory,
                    linked_directory.path()
                );
            }
        }
    }

    #[test]
    fn project_row_channel_uses_primary_scope_and_branch_label_without_saving_a_fake_name() {
        let repository = tempfile::tempdir().unwrap();
        let linked_directory = tempfile::tempdir().unwrap();
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.path().into(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            linked_directory.path().into(),
            Some("feature/login".into()),
        );
        let (mut app, _state, project) = deletable_app(repository.path(), &linked, &primary);
        app.settings.default_channel_pane = settings::DefaultPane::NativeChat;
        drop(app.select_worktree(linked_directory.path().into(), false));
        let task = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: None,
            command: ProjectCommand::NewChannel,
        });
        let message = super::super::tests::task_app_message(task);
        assert!(
            matches!(&message, Message::Sidebar(SidebarAction::NewChannel {project_id}) if *project_id == project)
        );
        drop(app.update(message));
        assert_eq!(app.active_workspace.as_deref(), Some(repository.path()));
        let channel = app.durable.channels.last().unwrap();
        assert!(
            channel.title.is_empty(),
            "the first actual conversation remains free to name it"
        );
        assert_eq!(
            channel_ui::channel_display_title(channel, app.sidebar_model.project(project)),
            "New channel · main"
        );
        assert_eq!(
            app.sidebar_model.project(project).unwrap().channels[0].title,
            "New channel · main"
        );
        assert!(channel.cards.iter().any(|id| matches!(&app.card_state(*id).unwrap().kind, CardKind::Chat(session) if session.launch.recipe.working_directory == repository.path())));
    }

    #[test]
    fn shared_project_close_removes_local_row_and_records_tombstones() {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.close_shared_project(&repository, &[]));
        let generation = app.project_ui.close_generation[&project];
        drop(app.handle_project_action(Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
        )));
        assert!(app.sidebar_model.project(project).is_none());
        assert!(app.project_ui.closed.contains(&repository));

        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        let store = session.operation_store();
        assert!(
            !store
                .load_project(project)
                .unwrap()
                .unwrap()
                .existence
                .is_open()
        );
        for worktree in [primary, linked] {
            assert!(
                !store
                    .load_worktree(worktree.id)
                    .unwrap()
                    .unwrap()
                    .existence
                    .is_open()
            );
        }
    }

    /// A project closed in another window keeps its row for an unsaved
    /// editor. Discarding those edits and closing the editor finishes the
    /// close; nothing else is left to wake it.
    #[test]
    fn discarding_the_last_unsaved_editor_resumes_a_peer_close() {
        let repository = PathBuf::from("/repo");
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let project = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "repo".into(),
            repository.clone(),
            vec![SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.clone(),
                Some("main".into()),
            )],
            Vec::new(),
        ));
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(card, repository.clone());
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(card))),
        );
        drop(app.close_shared_project(&repository, &[]));
        assert!(app.project_ui.closing.contains_key(&project));
        assert!(
            !app.project_ui.close_in_flight.contains(&project),
            "the unsaved editor holds the close"
        );

        drop(app.update(Message::CloseCard(card)));
        drop(app.update(Message::DiscardAndCloseRepository(card)));
        drop(app.update(Message::CommitClose(card)));

        assert!(!app.cards.contains_key(&card));
        assert!(
            app.project_ui.close_in_flight.contains(&project),
            "closing the discarded editor resumes the project's close"
        );
    }

    #[test]
    fn pending_pr_checkout_survives_local_and_inflight_shared_project_removal() {
        for scoped in [false, true] {
            let repository = PathBuf::from("/repo");
            let primary = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.clone(),
                Some("main".into()),
            );
            let linked = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.join("linked"),
                Some("feature".into()),
            );
            let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
            app.active_workspace = Some(if scoped {
                linked.path.clone()
            } else {
                repository.clone()
            });
            let (card, task) = app.add_pull_requests_card(if scoped {
                linked.path.clone()
            } else {
                repository.clone()
            });
            drop(task);
            // Session closure may already have started before checkout acceptance.
            drop(app.close_shared_project(&repository, &[]));
            let generation = app.project_ui.close_generation[&project];
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
                panic!("review");
            };
            let ticket = pane.review.fixture_existing_checkout_pending();
            let review_generation = pane.review.selection_generation();
            app.project_ui.remove_dialog = Some(ProjectRemoval {
                project: Some(project),
                repository: repository.clone(),
                kind: Default::default(),
                name: "repo".into(),
                channels: BTreeSet::new(),
                local_channels: BTreeSet::new(),
                registry: app.workspace_model.identity,
            });
            drop(app.handle_project_action(Action::ConfirmRemove));
            assert!(!app.project_ui.removing.contains_key(&repository));
            assert!(app.cards.contains_key(&card));
            drop(app.handle_project_action(Action::ProjectSessionsClosed(
                project,
                generation,
                Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
            )));
            assert!(app.sidebar_model.project(project).is_some());
            assert!(app.project_ui.closing.contains_key(&project));
            assert!(app.cards.contains_key(&card));
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert!(app.window_update_blocker().is_some());
            drop(app.update(Message::PullRequestReview {
                card,
                action: pull_request_review::Action::ExistingCheckout(
                    pull_request_review::checkout_ui::Action::Finished {
                        generation: review_generation,
                        ticket,
                        result: Err("refused; no effect".into()),
                    },
                ),
            }));
            assert!(
                app.project_ui.close_in_flight.contains(&project),
                "settlement resumes the committed project close"
            );
            drop(app.handle_project_action(Action::ProjectSessionsClosed(
                project,
                generation,
                Ok(ProjectSessionClosure::for_roots(vec![repository.clone()])),
            )));
            assert!(app.sidebar_model.project(project).is_none());
            assert!(!app.cards.contains_key(&card));
        }
    }

    /// A device window asks the device whether it would remove a worktree
    /// when its deletion dialog opens. Confirming waits for the answer, and
    /// a refusal becomes the dialog's blocker, before any session closes.
    #[test]
    fn a_device_refusal_blocks_the_deletion_dialog() {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join(".worktrees/feature"),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let target = Target {
            project,
            worktree: Some(linked.id),
            repository,
            path: linked.path.clone(),
            label: "feature".into(),
        };
        let open = |app: &mut Cagents, check: u64| {
            app.project_ui.dialog = Some(Dialog {
                target: target.clone(),
                blocker: None,
                failure: None,
                checking: Some(check),
                device_refusal: false,
                unchecked: None,
            });
        };
        let refused = || DeviceRemoval::Refused("it has uncommitted or untracked changes.".into());
        open(&mut app, 2);
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(
            app.project_ui.dialog.is_some(),
            "confirming waits for the device"
        );
        assert!(!app.project_ui.is_deleting(linked.id));

        // The answer to an earlier dialog's check, even about this same
        // worktree, is not this one's.
        drop(app.handle_project_action(Action::DeviceRemovalChecked {
            check: 1,
            answer: refused(),
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert_eq!(dialog.checking, Some(2));
        assert!(dialog.blocker.is_none());

        drop(app.handle_project_action(Action::DeviceRemovalChecked {
            check: 2,
            answer: refused(),
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert!(dialog.checking.is_none());
        assert_eq!(
            dialog.blocker.as_deref(),
            Some("the device won't delete this worktree. It has uncommitted or untracked changes.")
        );
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(!app.project_ui.is_deleting(linked.id));
        assert!(app.project_ui.dialog.is_some());

        // A device that could not be asked is not a refusal: the deletion
        // asks again before anything closes, so confirming stays open.
        open(&mut app, 3);
        drop(app.handle_project_action(Action::DeviceRemovalChecked {
            check: 3,
            answer: DeviceRemoval::Unasked("the connection closed".into()),
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert!(dialog.checking.is_none() && dialog.blocker.is_none());
        assert!(!dialog.device_refusal);
        assert!(
            dialog.unchecked.as_deref().is_some_and(|text| text
                .starts_with("Couldn't check the worktree on the device: the connection closed.")),
            "{:?}",
            dialog.unchecked
        );

        // A clear answer leaves confirming to the user.
        open(&mut app, 4);
        drop(app.handle_project_action(Action::DeviceRemovalChecked {
            check: 4,
            answer: DeviceRemoval::Removable,
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert!(dialog.checking.is_none() && dialog.blocker.is_none());
        assert!(dialog.unchecked.is_none());
        assert!(runs_in_device_window(&Action::DeviceRemovalChecked {
            check: 0,
            answer: DeviceRemoval::Removable,
        }));
    }

    #[test]
    fn stalled_worktree_deletion_becomes_retryable() {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let target = Target {
            project,
            worktree: Some(linked.id),
            repository,
            path: linked.path,
            label: "feature".into(),
        };
        app.project_ui.deletions.insert(
            linked.id,
            Deletion {
                target: target.clone(),
                started_at: Instant::now() - Duration::from_secs(46),
                failure: None,
            },
        );
        drop(app.handle_project_action(Action::AwaitSessions(
            target.clone(),
            Box::new(app.capture_worktree_removal(&target)),
        )));
        assert!(app.project_ui.deletions[&linked.id].failure.is_some());
        assert!(!app.project_ui.is_deleting(linked.id));
    }

    /// A worktree deleted before the catalog ever stored it is still recorded
    /// as deleted, and the tombstone lands after a save of it as open that was
    /// still queued (#245).
    #[test]
    fn deletion_records_its_tombstone_without_waiting_for_the_catalog() {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let id = linked.id;
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);

        let _ = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        });
        let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
        let _ = app.handle_project_action(Action::ConfirmDelete);
        assert!(app.project_ui.dialog.is_none());
        // A repository refresh that listed the worktree before Git removed it.
        app.session
            .as_ref()
            .unwrap()
            .save_worktrees([WorktreeState {
                id,
                project_id: project,
                generation: 0,
                path: linked.path.clone(),
                branch: Some("feature".into()),
                existence: Existence::Open,
            }]);
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Ok(()),
        });
        assert!(app.project_ui.deletions.is_empty());
        assert!(
            !app.sidebar_model.projects[0]
                .worktrees
                .iter()
                .any(|worktree| worktree.id == id)
        );

        let session = app.session.as_ref().unwrap();
        let store = session.operation_store();
        session.flush(Duration::from_secs(5)).unwrap();
        let deleted = store.load_worktree(id).unwrap().unwrap();
        assert!(!deleted.existence.is_open());
        assert_eq!(deleted.project_id, project);
        assert_eq!(deleted.path, linked.path);
        assert_eq!(deleted.branch.as_deref(), Some("feature"));
    }

    /// A card filed under the worktree without running in it, such as a
    /// provider sign-in started from its strip, outlives the deletion and
    /// moves to the repository instead of under a row that is gone.
    #[test]
    fn a_card_filed_under_a_deleted_worktree_moves_to_its_repository() {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let id = linked.id;
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let open = |app: &mut Cagents, directory: &str| {
            let _ = app.add_terminal(PathBuf::from(directory));
            let card = app.durable.cards.last().unwrap().id;
            Arc::make_mut(&mut app.durable)
                .card_scopes
                .insert(card, linked.path.clone());
            card
        };
        let sign_in = open(&mut app, "/home/reader");
        let inside = open(&mut app, "/repo/worktrees/feature/src");

        let _ = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        });
        let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
        let _ = app.handle_project_action(Action::ConfirmDelete);
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Ok(()),
        });

        assert!(app.card_state(sign_in).unwrap().existence.is_open());
        assert_eq!(app.durable.card_scopes.get(&sign_in), Some(&repository));
        assert!(!app.card_state(inside).unwrap().existence.is_open());
        assert!(!app.durable.card_scopes.contains_key(&inside));
    }

    /// The confirmation goes the moment it is answered, and the worktree's
    /// row carries the deletion from there (#264): nothing starts in the
    /// worktree meanwhile, a failure stays on the row through a re-read of
    /// the checkout, the row runs it again, and declining it clears the row.
    #[test]
    fn a_deletion_runs_behind_its_row_and_a_failure_is_retried_from_there() {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let id = linked.id;
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let delete = Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        };

        let _ = app.handle_project_action(delete.clone());
        let _ = app.handle_project_action(Action::ConfirmDelete);
        assert!(!app.modal_is_open());
        assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));

        let cards = app.durable.cards.len();
        let _ = app.add_terminal(linked.path.join("src"));
        assert_eq!(app.durable.cards.len(), cards, "a terminal started in it");
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some("That worktree is being deleted.")
        );
        assert!(!app.project_ui.deleting_directory(&repository));

        let target = app.project_ui.deletions[&id].target.clone();
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target: target.clone(),
            result: Err("fatal: cannot remove".into()),
        });
        let failed = Some(RowDeletion::Failed {
            reason: "fatal: cannot remove".into(),
            can_keep: true,
        });
        assert_eq!(row(&app, id).unwrap().deletion, failed);
        assert!(!app.project_ui.deleting_directory(&linked.path));
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message.ends_with("fatal: cannot remove"))
        );

        // A read of the checkout replaces the rows; the failure is the
        // application's, so it is put back on the new one.
        app.sidebar_model.projects[0].worktrees = vec![
            primary.clone(),
            SidebarWorktree::from_durable(id, linked.path.clone(), Some("feature".into())),
        ];
        app.sync_worktree_operation_rows();
        assert_eq!(row(&app, id).unwrap().deletion, failed);

        let _ = app.handle_project_action(Action::RetryDelete(id));
        assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err("fatal: cannot remove".into()),
        });

        // Reopened from the row, the dialog says why; cancelling declines it.
        let _ = app.handle_project_action(delete);
        assert_eq!(
            app.project_ui.dialog.as_ref().unwrap().failure.as_deref(),
            Some("fatal: cannot remove")
        );
        let _ = app.handle_project_action(Action::Dismiss);
        assert_eq!(row(&app, id).unwrap().deletion, None);
        assert!(app.project_ui.deletions.is_empty());
    }

    /// A refusal saying the worktree is no longer what was confirmed, in
    /// either wording a device daemon sends, says so and that its row's
    /// Retry delete asks again, which it then does.
    #[test]
    fn retry_after_a_worktree_identity_refusal_requires_confirmation() {
        for refusal in [
            WORKTREE_CHANGED,
            "The worktree changed before it could be removed. Refresh and retry.",
        ] {
            let repository = PathBuf::from("/repo");
            let linked = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.join("worktrees/feature"),
                Some("feature".into()),
            );
            let primary = SidebarWorktree::from_durable(
                WorktreeId::new(),
                repository.clone(),
                Some("main".into()),
            );
            let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
            drop(app.handle_project_action(Action::Command {
                project_id: project,
                worktree_id: Some(linked.id),
                command: ProjectCommand::Delete,
            }));
            drop(app.handle_project_action(Action::ConfirmDelete));
            let target = app.project_ui.deletions[&linked.id].target.clone();
            drop(app.handle_project_action(Action::Deleted {
                capture: Box::new(app.capture_worktree_removal(&target)),
                target,
                result: Err(refusal.into()),
            }));

            let described = format!("{WORKTREE_CHANGED} Retry delete asks you to confirm again.");
            assert_eq!(
                row(&app, linked.id).unwrap().deletion,
                Some(RowDeletion::Failed {
                    reason: described.as_str().into(),
                    can_keep: true,
                }),
                "{refusal}"
            );
            let notice = &app.status.as_ref().unwrap().message;
            assert!(
                notice.starts_with("Could not delete ") && notice.ends_with(&described),
                "{notice}"
            );

            drop(app.handle_project_action(Action::RetryDelete(linked.id)));

            let dialog = app.project_ui.dialog.as_ref().unwrap();
            assert_eq!(dialog.target.path, linked.path);
            assert_eq!(
                dialog.failure.as_deref(),
                Some(
                    format!("{WORKTREE_CHANGED} Confirm again to delete what is there now.")
                        .as_str()
                )
            );
            assert!(!app.project_ui.is_deleting(linked.id));
            drop(app.handle_project_action(Action::ConfirmDelete));
            assert!(app.project_ui.is_deleting(linked.id));
        }
    }

    #[test]
    fn a_device_worktree_identity_refusal_is_not_reconciled_as_deleted() {
        use crate::device_service::{GitOperation, Operation};

        let main = Path::new("/repo");
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(WorktreeId::new()),
            repository: main.join(".git"),
            path: main.join(".worktrees/feature"),
            label: "feature".into(),
        };
        let refusal = delete_device_worktree_with(&target, main, |operation| match operation {
            Operation::Git {
                operation: GitOperation::CloseAndRemoveWorktree { .. },
                ..
            } => Err(WORKTREE_CHANGED.into()),
            operation => panic!("an explicit refusal needs no navigation request: {operation:?}"),
        });
        assert_eq!(refusal, Err(WORKTREE_CHANGED.into()));
    }

    /// A failed deletion the user decides to live with is put away from its
    /// row: the worktree stays, and its row stops asking. One still under
    /// way is not the row's to dismiss.
    #[test]
    fn a_failed_worktree_deletion_is_dismissed_from_its_row() {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let id = linked.id;
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let _ = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        });
        let _ = app.handle_project_action(Action::ConfirmDelete);
        let _ = app.handle_project_action(Action::DismissFailedDelete(id));
        assert_eq!(row(&app, id).unwrap().deletion, Some(RowDeletion::Deleting));

        let target = app.project_ui.deletions[&id].target.clone();
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Err("fatal: cannot remove".into()),
        });
        assert!(matches!(
            row(&app, id).unwrap().deletion,
            Some(RowDeletion::Failed { .. })
        ));

        let _ = app.handle_project_action(Action::DismissFailedDelete(id));
        assert_eq!(row(&app, id).unwrap().deletion, None);
        assert!(app.project_ui.deletions.is_empty());
        assert!(!app.modal_is_open());
    }

    /// The window moves off a worktree whose deletion it confirms and cannot
    /// be brought back while Git works, by the row or by cycling workspaces,
    /// nor restarted underneath it. Wherever the user goes meanwhile, a
    /// channel included, is where the window stays when the deletion lands.
    #[test]
    fn the_window_leaves_a_worktree_being_deleted_and_stays_where_the_user_went() {
        let repository = PathBuf::from("/repo");
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let id = linked.id;
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let _ = app.select_worktree(linked.path.clone(), false);
        assert_eq!(app.active_workspace.as_ref(), Some(&linked.path));

        let _ = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        });
        let _ = app.handle_project_action(Action::ConfirmDelete);
        assert_eq!(app.active_workspace.as_ref(), Some(&repository));
        assert!(
            app.window_update_blocker().is_some(),
            "an update would restart the window halfway through the deletion"
        );

        let open = SidebarAction::OpenWorktree {
            project_id: project,
            worktree_id: id,
            path: linked.path.clone(),
        };
        assert!(
            !crate::sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state)
                .contains(&open),
            "cycling workspaces lands on the worktree being deleted"
        );
        let sidebar_view = serde_json::to_value(app.sidebar_state.saved_view()).unwrap();
        let panel_worktree = app.sidebar_state.active_worktree().cloned();
        let warning = TransientNotice::warning("That worktree is being deleted.");
        assert!(!app.notices.recent().any(|entry| entry.notice == warning));
        let _ = app.update(Message::Sidebar(open));
        assert_eq!(app.active_workspace.as_ref(), Some(&repository));
        assert_eq!(
            app.sidebar_state.selected_checkout(),
            Some((project, primary.id)),
            "the refused open still selected the row"
        );
        assert_eq!(app.sidebar_state.active_worktree(), panel_worktree.as_ref());
        // Processing the refusal can populate derived sidebar caches. The
        // saved view also checks the underlying selection behind focus.
        assert_eq!(
            serde_json::to_value(app.sidebar_state.saved_view()).unwrap(),
            sidebar_view,
        );
        assert!(!app.sidebar_state.has_row_selection());
        assert!(app.notices.recent().any(|entry| entry.notice == warning));

        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: project,
                title: "Investigation".into(),
                ordinal: 0,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        let _ = app.select_channel(channel);
        let target = app.project_ui.deletions[&id].target.clone();
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Ok(()),
        });
        assert_eq!(app.durable.active_channel, Some(channel));
        assert!(app.window_update_blocker().is_none());
    }

    /// A load that reached this repository under another project entry, with
    /// a listing taken before the deletion, lands after it. A load of the
    /// project begun since speaks for the repository instead.
    #[test]
    fn removing_a_parent_folder_preserves_child_project_cards_channels_and_selection() {
        let directory = tempfile::tempdir().unwrap();
        let parent_path = directory.path().canonicalize().unwrap();
        let child_path = parent_path.join("child");
        std::fs::create_dir(&child_path).unwrap();
        let parent = ProjectId::new();
        let child = ProjectId::new();
        let mut app = super::super::tests::context_inspector_test_app(false);
        for (id, path) in [(parent, parent_path.clone()), (child, child_path.clone())] {
            app.sidebar_model.projects.push(
                SidebarProject::new(
                    id,
                    RepositoryId::new(),
                    "Folder".into(),
                    path,
                    Vec::new(),
                    Vec::new(),
                )
                .with_kind(ProjectKind::Folder),
            );
        }
        drop(app.add_terminal(parent_path.clone()));
        let parent_card = app.durable.cards.last().unwrap().id;
        drop(app.add_terminal(child_path.clone()));
        let child_card = app.durable.cards.last().unwrap().id;
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: child,
                title: "Child".into(),
                ordinal: 0,
                shared: false,
                cards: vec![child_card],
                focused: Some(child_card),
                checkout: None,
            });
        Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        let CardKind::Terminal(session) = &mut app.card_state_mut(child_card).unwrap().kind else {
            unreachable!()
        };
        session.launch.working_directory = parent_path.clone();
        let child_session = session.id;
        assert!(
            app.project_session_ownership(parent)
                .protected
                .contains(&child_session),
            "explicit channel ownership outranks a launch directory"
        );
        let outside = directory.path().parent().unwrap().to_path_buf();
        let CardKind::Terminal(session) = &mut app.card_state_mut(parent_card).unwrap().kind else {
            unreachable!()
        };
        session.launch.working_directory = outside.clone();
        let parent_session = session.id;
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(parent_card, parent_path.clone());
        let scope = app.project_session_scope(parent);
        let ownership = app.project_session_ownership(parent);
        assert!(
            ownership.contains(parent_session, &outside, &scope),
            "an explicitly owned session outside the roots must close before its card retires"
        );
        assert!(!ownership.contains(child_session, &parent_path, &scope));
        app.active_workspace = Some(child_path.clone());
        app.project_ui.closing.insert(parent, parent_path.clone());
        assert!(!app.refuse_in_deleting_worktree(&child_path));
        assert!(!app.refuse_for_deleting_card(child_card));
        assert!(app.refuse_in_deleting_worktree(&parent_path));
        drop(app.finish_closed_project(parent, ProjectSessionClosure { scope, ownership }));
        assert!(!app.card_state(parent_card).unwrap().existence.is_open());
        assert!(app.card_state(child_card).unwrap().existence.is_open());
        assert!(app.sidebar_model.project(child).is_some());
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.active_workspace, Some(child_path));
        assert!(app.durable.channels.iter().any(|entry| entry.id == channel));
    }

    #[test]
    fn project_retirement_uses_shared_closure_scope_when_child_row_is_not_loaded() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let parent = ProjectId::new();
        let root = PathBuf::from("/parent");
        let child = root.join("child");
        app.sidebar_model.projects.push(
            SidebarProject::new(
                parent,
                RepositoryId::new(),
                "Parent".into(),
                root.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        drop(app.add_terminal(child.clone()));
        let card = app.durable.cards.last().unwrap().id;
        app.project_ui.closing.insert(parent, root.clone());
        let closure = ProjectSessionClosure {
            scope: ProjectSessionScope::new(vec![root], vec![child.clone()]),
            ownership: app.project_session_ownership(parent),
        };
        // The shared child was known to the close worker but its asynchronous
        // load has not supplied a local sidebar row, even at completion.
        drop(app.finish_closed_project(parent, closure));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.sidebar_model.project(parent).is_none());
    }

    #[test]
    fn session_ownership_defers_directories_to_shared_roots_and_preserves_foreign_views() {
        use crate::persistence::SavedSessionOwner;
        let parent = PathBuf::from("/projects");
        let child = parent.join("child");
        let scope = ProjectSessionScope::new(vec![parent.clone()], vec![child.clone()]);
        let outside = Path::new("/elsewhere");
        let id = TerminalId::new();
        let mut ownership = ProjectSessionOwnership::default();
        assert!(
            !ownership.contains(id, &child, &scope),
            "cwd must use shared exclusions even before the local sidebar adopts the child"
        );
        ownership.extend_saved(
            vec![(id, SavedSessionOwner::Directory(child.clone()))],
            &parent,
        );
        assert!(
            !ownership.contains(id, &parent, &scope),
            "saved directory scope must also use shared exclusions"
        );
        let owned = TerminalId::new();
        ownership.extend_saved(
            vec![(owned, SavedSessionOwner::Project(parent.clone()))],
            &parent,
        );
        assert!(
            ownership.contains(owned, outside, &scope),
            "explicit project ownership covers sessions launched outside roots"
        );
        ownership.extend_saved(vec![(owned, SavedSessionOwner::Project(child))], &parent);
        assert!(
            !ownership.contains(owned, outside, &scope),
            "a retained window's explicit ownership wins over another view"
        );
    }

    #[test]
    fn shared_removal_scope_preserves_nested_folders_and_linked_git_worktrees() {
        use crate::workspace_model::{ModelProject, WorkspaceModel};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let folder = root.join("folder");
        let child = folder.join("child");
        std::fs::create_dir_all(&child).unwrap();
        git(&root, &["init", "-b", "main", "outside"]);
        let git_root = root.join("outside");
        git(&git_root, &["commit", "--allow-empty", "-m", "initial"]);
        let linked = folder.join("linked");
        git(
            &git_root,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let model = WorkspaceModel {
            projects: vec![
                ModelProject {
                    repository: child.clone(),
                    name: "Child folder".into(),
                    kind: ProjectKind::Folder,
                    ordinal: 1,
                },
                ModelProject {
                    repository: git_root.join(".git"),
                    name: "Other Git".into(),
                    kind: ProjectKind::Git,
                    ordinal: 2,
                },
            ],
            ..WorkspaceModel::default()
        };
        let scope = shared_project_session_scope(
            std::slice::from_ref(&folder),
            &folder,
            &model.projects,
            list_worktree_paths,
        )
        .unwrap();
        assert!(scope.contains(&folder.join("owned")));
        assert!(!scope.contains(&child.join("work")));
        assert!(!scope.contains(&linked));
        let child_scope = ProjectSessionScope::new(vec![child.clone()], vec![folder.clone()]);
        assert!(
            child_scope.contains(&child.join("work")),
            "removing a child still owns its scope beneath another project's root"
        );
        let mut missing = model;
        missing.projects[1].repository = root.join("missing.git");
        assert!(
            shared_project_session_scope(
                std::slice::from_ref(&folder),
                &folder,
                &missing.projects,
                list_worktree_paths
            )
            .is_err()
        );
    }

    #[test]
    fn closing_a_folder_does_not_discover_git_worktrees_created_after_it_opened() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main", "folder"]);
        let folder = root.join("folder");
        git(&folder, &["commit", "--allow-empty", "-m", "initial"]);
        let linked = root.join("linked");
        git(
            &folder,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let saved = vec![folder.clone()];
        assert_eq!(
            project_session_roots(&folder, ProjectKind::Folder, saved.clone()),
            saved
        );
        assert!(project_session_roots(&folder, ProjectKind::Git, saved).contains(&linked));
    }

    #[test]
    fn a_picker_reopens_the_common_project_from_its_checkout_or_linked_subdirectory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main", "checkout"]);
        let checkout = root.join("checkout");
        git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
        let linked = root.join("linked");
        git(
            &checkout,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let linked_subdir = linked.join("subdir");
        std::fs::create_dir(&linked_subdir).unwrap();
        let repository = checkout.join(".git");

        for (selection, selected_worktree) in [(&checkout, &checkout), (&linked_subdir, &linked)] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publish;
            app.project_ui.closed.insert(repository.clone());
            app.workspace_model.identity = uuid::Uuid::new_v4();
            app.workspace_model.closed_projects.push(repository.clone());

            let location = super::super::tests::task_app_message(
                app.update(Message::RepositorySelected(Ok(selection.clone()))),
            );
            let Message::RepositoryLocationResolved { project_id, result } = location else {
                panic!("the picker must resolve its project before loading");
            };
            assert_eq!(result.as_ref().unwrap().repository, repository);
            let load = app.picked_repository_resolved(project_id, result);
            assert_eq!(
                app.project_ui
                    .reopening
                    .get(&project_id)
                    .map(|target| &target.repository),
                Some(&repository)
            );
            assert!(app.project_ui.closed.contains(&repository));

            // A stale refresh that finishes while the picker is loading must
            // still observe the tombstone and cannot publish a reopen.
            let stale =
                super::super::load_repository(&checkout, None, CancellationToken::default())
                    .unwrap();
            let stale_id = stale.project.id;
            app.repository_generations.insert(stale_id, 0);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: stale_id,
                generation: 0,
                result: Ok(Box::new(stale)),
            }));
            assert!(app.sidebar_model.projects.is_empty());
            assert!(queued.try_recv().is_err());

            drop(app.update(super::super::tests::task_app_message(load)));
            assert!(!app.project_ui.closed.contains(&repository));
            assert_eq!(
                app.sidebar_model.project(project_id).unwrap().repository,
                repository
            );
            assert_eq!(app.active_workspace.as_ref(), Some(selected_worktree));
            assert!(std::iter::from_fn(|| queued.try_recv().ok()).any(|edit| {
                matches!(edit, crate::workspace_model::ModelEdit::ReopenProject { repository: key, .. }
                    if key == repository)
            }));
        }
    }

    #[test]
    fn a_picker_cannot_lift_another_projects_tombstone_or_interrupt_a_close() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for name in ["first", "second"] {
            git(&root, &["init", "-b", "main", name]);
            git(
                &root.join(name),
                &["commit", "--allow-empty", "-m", "initial"],
            );
        }
        let checkout = root.join("first");
        let first = checkout.join(".git");
        let second = root.join("second/.git");
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.project_ui
            .closed
            .extend([first.clone(), second.clone()]);
        let closing_project = ProjectId::new();
        app.project_ui
            .closing
            .insert(closing_project, first.clone());

        let resolve = |app: &mut Cagents| {
            super::super::tests::task_app_message(
                app.update(Message::RepositorySelected(Ok(checkout.clone()))),
            )
        };
        let resolved = resolve(&mut app);
        drop(app.update(resolved));
        assert!(app.repository_generations.is_empty());
        assert!(app.project_ui.reopening.is_empty());
        assert!(app.project_ui.closed.contains(&first));
        app.project_ui.closing.remove(&closing_project);

        let resolved = resolve(&mut app);
        let Message::RepositoryLocationResolved { project_id, result } = resolved else {
            panic!("the picker must resolve its project before loading");
        };
        drop(app.picked_repository_resolved(project_id, result));
        let wrong = super::super::load_repository(
            &root.join("second"),
            Some(project_id),
            CancellationToken::default(),
        )
        .unwrap();
        let generation = app.repository_generations[&project_id];
        drop(app.update(Message::RepositoryLoaded {
            open_cards: true,
            project_id,
            generation,
            result: Ok(Box::new(wrong)),
        }));
        assert!(app.sidebar_model.projects.is_empty());
        assert!(app.project_ui.reopening.is_empty());
        assert!(app.project_ui.closed.contains(&first));
        assert!(app.project_ui.closed.contains(&second));
    }

    #[test]
    fn a_later_close_wins_over_an_ordinary_picker_read() {
        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap();
        git(&checkout, &["init", "-b", "main"]);
        git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
        let repository = checkout.join(".git");
        let poll = super::super::tests::task_app_message;

        for close_during_discovery in [true, false] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let loaded =
                super::super::load_repository(&checkout, None, CancellationToken::default())
                    .unwrap();
            let project = loaded.project.id;
            app.repository_generations.insert(project, 0);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: project,
                generation: 0,
                result: Ok(Box::new(loaded)),
            }));
            let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publish;
            let resolved = poll(app.update(Message::RepositorySelected(Ok(checkout.clone()))));

            if close_during_discovery {
                drop(app.close_shared_project(&repository, &[]));
                drop(app.update(resolved));
            } else {
                let loaded = poll(app.update(resolved));
                assert!(!app.project_ui.is_reopening(&repository));
                drop(app.close_shared_project(&repository, &[]));
                drop(app.update(loaded));
            }
            assert!(app.project_ui.closed.contains(&repository));
            assert!(app.project_ui.resolved_picks.is_empty());
            assert!(!app.project_ui.is_reopening(&repository));
            assert!(queued.try_recv().is_err());
        }
    }

    #[test]
    fn a_picker_cannot_reopen_a_later_close_after_observing_a_peer_reopen() {
        use super::super::workspace_model_sync::test_server::{connected, observed};
        use crate::workspace_model::delta::EditEffects;
        use crate::workspace_model::{ModelEdit, ModelProject, WorkspaceModel};

        let directory = tempfile::tempdir().unwrap();
        let checkout = directory.path().canonicalize().unwrap();
        git(&checkout, &["init", "-b", "main"]);
        git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
        let repository = checkout.join(".git");
        let poll = super::super::tests::task_app_message;

        for (during_discovery, snapshot, closes_again) in [
            (true, false, true),
            (true, true, true),
            (false, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let (publish, queued) = super::super::workspace_model_sync::test_model_channel();
            app.workspace_model_tx = publish;
            let closed = WorkspaceModel {
                identity: uuid::Uuid::new_v4(),
                sequence: 1,
                closed_projects: vec![repository.clone()],
                ..WorkspaceModel::default()
            };
            drop(app.apply_workspace_model_update(connected(closed.clone())));
            assert!(app.project_ui.closed.contains(&repository));
            let resolved = poll(app.update(Message::RepositorySelected(Ok(checkout.clone()))));
            let pending = if during_discovery {
                resolved
            } else {
                let loaded = poll(app.update(resolved));
                assert!(app.project_ui.is_reopening(&repository));
                loaded
            };

            let project = ModelProject {
                repository: repository.clone(),
                name: "checkout".into(),
                kind: ProjectKind::Git,
                ordinal: 1,
            };
            let reopened = if snapshot {
                connected(WorkspaceModel {
                    identity: closed.identity,
                    sequence: 2,
                    projects: vec![project],
                    ..WorkspaceModel::default()
                })
            } else {
                observed(
                    &closed,
                    2,
                    ModelEdit::ReopenProject {
                        repository: repository.clone(),
                        name: project.name.clone(),
                        kind: project.kind,
                    },
                    EditEffects {
                        projects: vec![project],
                        ..EditEffects::default()
                    },
                )
            };
            drop(app.apply_workspace_model_update(reopened));
            if closes_again {
                drop(app.apply_workspace_model_update(observed(
                    &closed,
                    3,
                    ModelEdit::CloseProject {
                        repository: repository.clone(),
                    },
                    EditEffects {
                        removed_projects: vec![repository.clone()],
                        ..EditEffects::default()
                    },
                )));
            }
            drop(app.update(pending));
            assert_eq!(app.project_ui.closed.contains(&repository), closes_again);
            assert_eq!(
                app.workspace_model.project(&repository).is_none(),
                closes_again
            );
            assert!(!app.project_ui.is_reopening(&repository));
            assert!(app.project_ui.resolved_picks.is_empty());
            assert!(app.project_ui.resolving_picks.is_empty());
            assert_eq!(
                app.active_workspace.as_deref() == Some(&checkout),
                !closes_again
            );
            assert!(!std::iter::from_fn(|| queued.try_recv().ok()).any(|edit| {
                matches!(edit, ModelEdit::ReopenProject { repository: key, .. } if key == repository)
            }));
        }
    }

    #[test]
    fn focus_regain_does_not_hide_a_new_worktree_opened_through_the_picker() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-b", "main", "checkout"]);
        let checkout = root.join("checkout");
        git(&checkout, &["commit", "--allow-empty", "-m", "initial"]);
        let mut app = super::super::tests::context_inspector_test_app(false);
        let first =
            super::super::load_repository(&checkout, None, CancellationToken::default()).unwrap();
        let project = first.project.id;
        app.repository_generations.insert(project, 0);
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation: 0,
            result: Ok(Box::new(first)),
        }));
        drop(app.select_worktree(checkout.clone(), false));
        let linked = root.join("linked");
        git(
            &checkout,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let picked = ProjectId::new();
        let picker = app.repository_load_task(linked.clone(), Some(picked), true);
        drop(app.update(super::super::tests::task_app_message(picker)));
        let generation = app.repository_generations[&picked];
        let listing =
            super::super::load_repository(&linked, Some(picked), CancellationToken::default())
                .unwrap();
        app.core.set_main_window_id(Some(window::Id::RESERVED));
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            window::Id::RESERVED,
            true,
        ))));
        assert_eq!(
            app.repository_generations[&project], 0,
            "focus must not start a newer canonical read"
        );
        drop(app.update(Message::RepositoryLoaded {
            open_cards: true,
            project_id: picked,
            generation,
            result: Ok(Box::new(listing)),
        }));
        assert_eq!(app.sidebar_model.projects.len(), 1);
        assert!(
            app.sidebar_model.projects[0]
                .worktrees
                .iter()
                .any(|worktree| worktree.path == linked)
        );
        assert_eq!(app.active_workspace.as_ref(), Some(&linked));
        assert!(!app.refresh_ui.projects.contains_key(&picked));
    }

    #[test]
    fn a_listing_older_than_a_deletion_cannot_bring_the_worktree_back() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let linked_path = root.join("linked");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "linked",
                linked_path.to_str().unwrap(),
            ],
        );
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (session, _) = SessionRuntime::open(
            directory.path().join("state.sqlite3"),
            crate::model::BootId::new("test"),
        )
        .unwrap();
        app.session = Some(session);
        let load_as = |project| {
            super::super::load_repository(&repository, project, CancellationToken::default())
                .unwrap()
        };
        let load = || load_as(None);
        let loaded = |app: &mut Cagents, project_id, repository, open_cards| {
            let generation = app.repository_generations[&project_id];
            drop(app.update(Message::RepositoryLoaded {
                open_cards,
                project_id,
                generation,
                result: Ok(Box::new(repository)),
            }));
        };

        let first = load();
        let project = first.project.id;
        let _ = app.repository_load_task(repository.clone(), Some(project), false);
        loaded(&mut app, project, first, false);
        let id = app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .find(|worktree| worktree.path == linked_path)
            .unwrap()
            .id;

        // The worktree's own folder is picked to be opened, and that open
        // lands while the worktree is being deleted.
        let picked = ProjectId::new();
        let picker = app.repository_load_task(linked_path.clone(), Some(picked), true);
        drop(app.update(super::super::tests::task_app_message(picker)));
        let picked_listing =
            super::super::load_repository(&linked_path, None, CancellationToken::default())
                .unwrap();

        // Re-adding the repository starts a load under a new entry, and its
        // listing is taken while the worktree still exists, alongside one
        // created outside the app that the project has not listed yet.
        let second_path = root.join("second");
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "second",
                second_path.to_str().unwrap(),
            ],
        );
        let alias = ProjectId::new();
        let _ = app.repository_load_task(repository.clone(), Some(alias), false);
        let stale = load();

        let _ = app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(id),
            command: ProjectCommand::Delete,
        });
        let _ = app.handle_project_action(Action::ConfirmDelete);
        loaded(&mut app, picked, picked_listing, true);
        assert_ne!(app.active_workspace.as_ref(), Some(&linked_path));
        // The update that refused it reported why.
        assert_eq!(
            app.notices
                .recent()
                .next()
                .map(|entry| entry.notice.message.as_str()),
            Some("That worktree is being deleted.")
        );
        git(
            &repository,
            &["worktree", "remove", linked_path.to_str().unwrap()],
        );
        let target = app.project_ui.deletions[&id].target.clone();
        let _ = app.handle_project_action(Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&target)),
            target,
            result: Ok(()),
        });
        // The deletion's follow-up load of the project has begun, so the
        // older listing lands superseded: it neither brings the worktree
        // back nor settles the row that follow-up is reloading.
        assert!(app.sidebar_model.projects[0].reloading);
        loaded(&mut app, alias, stale, false);
        assert!(
            row(&app, id).is_none(),
            "the stale listing re-added the row"
        );
        assert!(
            app.sidebar_model.projects[0].reloading,
            "the stale listing settled the follow-up load"
        );
        let session = app.session.as_ref().unwrap();
        session.flush(Duration::from_secs(5)).unwrap();
        assert!(
            !session
                .operation_store()
                .load_worktree(id)
                .unwrap()
                .unwrap()
                .existence
                .is_open(),
            "the stale listing reopened the catalog row"
        );
        // What that listing had that was new, the follow-up lists too.
        loaded(&mut app, project, load_as(Some(project)), false);
        assert!(row(&app, id).is_none());
        assert!(
            app.sidebar_model.projects[0]
                .worktrees
                .iter()
                .any(|worktree| worktree.path == second_path)
        );

        // A worktree removed outside the app is caught the same way, and a
        // newer load's failure is not erased by the older success.
        let external = root.join("external");
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "external",
                external.to_str().unwrap(),
            ],
        );
        let alias = ProjectId::new();
        let _ = app.repository_load_task(repository.clone(), Some(alias), false);
        let older = load();
        git(
            &repository,
            &["worktree", "remove", external.to_str().unwrap()],
        );
        let _ = app.repository_load_task(repository.clone(), Some(project), false);
        let generation = app.repository_generations[&project];
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation,
            result: Err("fixture: unreadable".into()),
        }));
        loaded(&mut app, alias, older, false);
        let row_state = &app.sidebar_model.projects[0];
        assert!(
            !row_state
                .worktrees
                .iter()
                .any(|worktree| worktree.path == external),
            "an older listing brought back a worktree removed outside the app"
        );
        assert!(
            row_state.unreachable.is_some(),
            "an older success erased a newer failure"
        );

        // A listing no load of the project has overtaken still adds what the
        // project has not listed yet.
        let later = root.join("later");
        git(
            &repository,
            &["worktree", "add", "-b", "later", later.to_str().unwrap()],
        );
        let alias = ProjectId::new();
        let _ = app.repository_load_task(repository.clone(), Some(alias), false);
        loaded(&mut app, alias, load(), false);
        let row_state = &app.sidebar_model.projects[0];
        assert!(
            row_state
                .worktrees
                .iter()
                .any(|worktree| worktree.path == later)
        );
        assert!(row_state.unreachable.is_none());
    }

    fn git(directory: &Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// With the catalog no longer consulted, Git's listing is the only guard
    /// before the directory is removed. Each refusal leaves it in place. The
    /// removal itself is not exercised: it first closes sessions through the
    /// daemon, which a test must not reach.
    #[test]
    fn deletion_refuses_whatever_git_does_not_confirm_as_removable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let linked = root.join("linked");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            &repository,
            &["worktree", "add", "-b", "linked", linked.to_str().unwrap()],
        );
        let records = RepositoryService::system("git")
            .list_worktrees(&repository, &CancellationToken::default())
            .unwrap();
        let id_of = |path: &Path| {
            records
                .iter()
                .find(|record| record.path == path)
                .unwrap()
                .id
        };
        let target = |worktree: Option<WorktreeId>, path: &Path| Target {
            project: ProjectId::new(),
            worktree,
            repository: repository.clone(),
            path: path.to_path_buf(),
            label: "linked".into(),
        };
        let linked_id = id_of(&linked);
        let refusal = |target: Target| delete_worktree(&target).unwrap_err();

        assert_eq!(
            refusal(target(None, &repository)),
            "The primary repository cannot be deleted."
        );
        assert_eq!(
            refusal(target(Some(id_of(&repository)), &repository)),
            "The primary worktree cannot be deleted."
        );
        assert_eq!(
            refusal(target(Some(WorktreeId::new()), &linked)),
            WORKTREE_CHANGED
        );
        assert_eq!(
            refusal(target(Some(linked_id), &root.join("elsewhere"))),
            WORKTREE_CHANGED
        );

        git(&repository, &["worktree", "lock", linked.to_str().unwrap()]);
        assert_eq!(
            refusal(target(Some(linked_id), &linked)),
            "The worktree is locked; unlock it explicitly in Git first."
        );
        assert!(linked.is_dir());

        // A bare repository lists itself first, as the primary it is.
        let bare = root.join("bare.git");
        git(&root, &["init", "--bare", "bare.git"]);
        let bare_id = RepositoryService::system("git")
            .list_worktrees(&bare, &CancellationToken::default())
            .unwrap()
            .into_iter()
            .find(|record| record.bare)
            .unwrap()
            .id;
        assert_eq!(
            delete_worktree(&Target {
                repository: bare.clone(),
                ..target(Some(bare_id), &bare)
            })
            .unwrap_err(),
            "The primary worktree cannot be deleted."
        );
        assert!(bare.is_dir());
    }

    #[test]
    fn local_removal_preserves_a_nested_worktree_before_closing_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let parent = root.join("parent");
        let nested = parent.join(".worktrees/nested");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            &repository,
            &["worktree", "add", "-b", "parent", parent.to_str().unwrap()],
        );
        git(
            &repository,
            &["worktree", "add", "-b", "nested", nested.to_str().unwrap()],
        );
        let draft = nested.join("draft.txt");
        std::fs::write(&draft, "uncommitted work\n").unwrap();
        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        let record = service
            .list_worktrees(&repository, &cancellation)
            .unwrap()
            .into_iter()
            .find(|record| record.path == parent)
            .unwrap();
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(record.id),
            repository,
            path: parent.clone(),
            label: "parent".into(),
        };

        let assert_preserved = |draft: &Path| {
            let failure = delete_worktree_with(&target, &service, |_| {
                panic!("a nested worktree must be detected before closing sessions")
            })
            .unwrap_err();
            assert!(failure.contains("another registered worktree"), "{failure}");
            assert_eq!(
                std::fs::read_to_string(draft).unwrap(),
                "uncommitted work\n"
            );
        };
        assert_preserved(&draft);

        std::fs::remove_dir_all(&nested).unwrap();
        let records = service
            .list_worktrees(&target.repository, &cancellation)
            .unwrap();
        assert!(
            records
                .iter()
                .any(|record| { record.path == nested && record.prunable_reason.is_some() })
        );

        let alias = root.join("outside");
        let moved = parent.join("moved");
        git(
            &target.repository,
            &["worktree", "add", "-b", "moved", alias.to_str().unwrap()],
        );
        std::fs::rename(&alias, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &alias).unwrap();
        let draft = moved.join("draft.txt");
        std::fs::write(&draft, "uncommitted work\n").unwrap();
        assert!(
            service
                .list_worktrees(&target.repository, &cancellation)
                .unwrap()
                .iter()
                .any(|record| record.path == alias && record.prunable_reason.is_none())
        );
        assert_preserved(&draft);
        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();

        delete_worktree_with(&target, &service, |_| Ok(())).unwrap();
        assert!(!parent.exists());
    }

    #[test]
    fn dirty_worktree_confirmation_warns_without_blocking() {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let mut linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        linked.dirty = Some(crate::repository::DirtyState {
            unstaged: 1,
            untracked: 1,
            ..Default::default()
        });
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        let editor = CardId::new();
        let mut runtime = RepositoryRuntime::dirty_fixture(editor);
        runtime.descriptor.worktree = linked.path.clone();
        app.cards
            .insert(editor, CardRuntime::Repository(Box::new(runtime)));
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        let dialog = app.project_ui.dialog.as_ref().unwrap();
        assert!(dialog.blocker.is_none());
        assert_eq!(
            app.worktree_deletion_warning(&dialog.target).as_deref(),
            Some(
                "Uncommitted changes and unsaved editor changes in this worktree will be discarded."
            )
        );
        drop(app.handle_project_action(Action::ConfirmDelete));
        assert!(app.project_ui.dialog.is_none());
        assert!(app.project_ui.is_deleting(linked.id));
    }

    #[test]
    fn confirmed_removal_discards_worktree_changes_and_retains_the_branch() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let linked = root.join("linked");
        git(&root, &["init", "-b", "main", "checkout"]);
        std::fs::write(repository.join("tracked.txt"), "initial\n").unwrap();
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-m", "initial"]);
        git(
            &repository,
            &["worktree", "add", "-b", "feature", linked.to_str().unwrap()],
        );
        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::default();
        let record = service
            .list_worktrees(&repository, &cancellation)
            .unwrap()
            .into_iter()
            .find(|record| record.path == linked)
            .unwrap();
        let original_head = record.head_oid.clone();
        std::fs::write(linked.join("tracked.txt"), "staged\n").unwrap();
        git(&linked, &["add", "tracked.txt"]);
        std::fs::write(linked.join("tracked.txt"), "unstaged\n").unwrap();
        std::fs::write(linked.join("untracked.txt"), "untracked\n").unwrap();
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(record.id),
            repository: repository.clone(),
            path: linked.clone(),
            label: "feature".into(),
        };
        // Exercise the actual Git removal command without reaching a user's daemon.
        let command = worktree_removal_command(&target);
        SystemProcessExecutor
            .execute(&command, &cancellation)
            .unwrap()
            .require_success(&command.program)
            .unwrap();
        assert!(!linked.exists());
        assert!(
            !service
                .list_worktrees(&repository, &cancellation)
                .unwrap()
                .iter()
                .any(|record| record.id == target.worktree.unwrap())
        );
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["rev-parse", "feature"])
            .output()
            .unwrap();
        assert!(head.status.success());
        assert_eq!(
            String::from_utf8(head.stdout).unwrap().trim(),
            original_head.unwrap()
        );
        assert!(repository.join("tracked.txt").exists());
    }

    #[test]
    fn local_removal_rechecks_directories_before_running_git() {
        use crate::process::{ProcessFailure, ProcessOutput};
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Change {
            BranchReplaced,
            DetachedReplaced,
            CheckoutDisappeared,
            MissingCheckoutRecreated,
            AdminReplaced,
        }

        struct ChangeDirectories {
            checkout: PathBuf,
            admin: PathBuf,
            change: Change,
            git_pointer: Vec<u8>,
            sessions_closed: AtomicBool,
        }

        impl ProcessExecutor for ChangeDirectories {
            fn execute(
                &self,
                command: &CommandSpec,
                token: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                assert!(
                    !command
                        .arguments
                        .windows(2)
                        .any(|pair| pair[0] == "worktree" && pair[1] == "remove"),
                    "Git must not run after {:?}",
                    self.change
                );
                let output = SystemProcessExecutor.execute(command, token)?;
                // With a checkout, the last Git read resolves its admin path.
                // For an absent checkout, Git can still retain its detached tip.
                let trigger = if self.change == Change::MissingCheckoutRecreated {
                    "update-ref"
                } else {
                    "--git-dir"
                };
                if self.sessions_closed.load(Ordering::Relaxed)
                    && command.arguments.iter().any(|argument| argument == trigger)
                {
                    assert!(output.success);
                    if self.change == Change::AdminReplaced {
                        let moved = self.admin.with_file_name("moved-admin");
                        std::fs::rename(&self.admin, &moved).unwrap();
                        std::fs::create_dir(&self.admin).unwrap();
                        for name in ["HEAD", "commondir", "gitdir"] {
                            std::fs::copy(moved.join(name), self.admin.join(name)).unwrap();
                        }
                    } else {
                        if self.checkout.is_dir() {
                            std::fs::rename(&self.checkout, self.checkout.with_file_name("moved"))
                                .unwrap();
                        }
                        if self.change != Change::CheckoutDisappeared {
                            std::fs::create_dir(&self.checkout).unwrap();
                            std::fs::write(self.checkout.join(".git"), &self.git_pointer).unwrap();
                            std::fs::write(self.checkout.join("notes.txt"), "replacement work")
                                .unwrap();
                        }
                    }
                }
                Ok(output)
            }
        }

        let Some(_git_fixture) = cagents::repository::isolated_git_test(
            "app::project_ui::tests::local_removal_rechecks_directories_before_running_git",
        ) else {
            return;
        };
        for change in [
            Change::BranchReplaced,
            Change::DetachedReplaced,
            Change::CheckoutDisappeared,
            Change::MissingCheckoutRecreated,
            Change::AdminReplaced,
        ] {
            let directory = cagents::repository::retained_managed_fixture_directory();
            let root = directory.path().canonicalize().unwrap();
            let repository = root.join("checkout");
            let checkout = root.join("linked");
            git(&root, &["init", "-b", "main", "checkout"]);
            git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
            if change == Change::BranchReplaced {
                git(
                    &repository,
                    &[
                        "worktree",
                        "add",
                        "-b",
                        "feature",
                        checkout.to_str().unwrap(),
                    ],
                );
            } else {
                git(
                    &repository,
                    &["worktree", "add", "--detach", checkout.to_str().unwrap()],
                );
            }
            let system = RepositoryService::system("git");
            let cancellation = CancellationToken::new();
            let record = system
                .list_worktrees(&repository, &cancellation)
                .unwrap()
                .into_iter()
                .find(|record| record.path == checkout)
                .unwrap();
            let admin = system.git_dir(&checkout, &cancellation).unwrap();
            let git_pointer = std::fs::read(checkout.join(".git")).unwrap();
            if change == Change::MissingCheckoutRecreated {
                std::fs::remove_dir_all(&checkout).unwrap();
            }
            let executor = Arc::new(ChangeDirectories {
                checkout: checkout.clone(),
                admin: admin.clone(),
                change,
                git_pointer,
                sessions_closed: AtomicBool::new(false),
            });
            let service = RepositoryService::new("git", Arc::clone(&executor));
            let target = Target {
                project: ProjectId::new(),
                worktree: Some(record.id),
                repository,
                path: checkout.clone(),
                label: "linked".into(),
            };

            let failure = delete_worktree_with(&target, &service, |_| {
                executor.sessions_closed.store(true, Ordering::Relaxed);
                Ok(())
            })
            .unwrap_err();

            assert_eq!(failure, WORKTREE_CHANGED, "{change:?}");
            match change {
                Change::AdminReplaced => {
                    assert!(admin.with_file_name("moved-admin").join("gitdir").is_file());
                    assert!(checkout.join(".git").is_file());
                }
                Change::CheckoutDisappeared => {
                    assert!(!checkout.exists());
                    assert!(checkout.with_file_name("moved").join(".git").is_file());
                }
                _ => {
                    assert_eq!(
                        std::fs::read_to_string(checkout.join("notes.txt")).unwrap(),
                        "replacement work"
                    );
                }
            }
            assert!(admin.join("gitdir").is_file());
        }
    }

    #[test]
    fn local_removal_preserves_a_detached_tip_when_its_last_branch_disappears() {
        use crate::process::{ProcessFailure, ProcessOutput};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DeleteRetainingBranch {
            repository: PathBuf,
            checkout: PathBuf,
            reachability_checks: AtomicUsize,
        }

        impl ProcessExecutor for DeleteRetainingBranch {
            fn execute(
                &self,
                command: &CommandSpec,
                token: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let output = SystemProcessExecutor.execute(command, token)?;
                if command
                    .arguments
                    .iter()
                    .any(|argument| argument == "rev-list")
                    && self.reachability_checks.fetch_add(1, Ordering::Relaxed) == 1
                {
                    assert_eq!(output.stdout, b"0\n");
                    git(&self.repository, &["branch", "-D", "retaining-branch"]);
                    let attempted = std::process::Command::new("git")
                        .arg("-C")
                        .arg(&self.checkout)
                        .args([
                            "-c",
                            "user.name=Fixture",
                            "-c",
                            "user.email=fixture@example.invalid",
                            "commit",
                            "--allow-empty",
                            "-m",
                            "concurrent work",
                        ])
                        .output()
                        .unwrap();
                    assert!(!attempted.status.success());
                    let error = String::from_utf8_lossy(&attempted.stderr);
                    assert!(
                        error.contains("HEAD.lock") || error.contains("tables.list.lock"),
                        "{error}"
                    );
                }
                Ok(output)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        let detached = root.join("detached");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        git(
            &repository,
            &["worktree", "add", "--detach", detached.to_str().unwrap()],
        );
        git(&detached, &["commit", "--allow-empty", "-m", "detached"]);
        let cancellation = CancellationToken::default();
        let executor = Arc::new(DeleteRetainingBranch {
            repository: repository.clone(),
            checkout: detached.clone(),
            reachability_checks: AtomicUsize::new(0),
        });
        let service = RepositoryService::new("git", Arc::clone(&executor));
        let record = service
            .list_worktrees(&repository, &cancellation)
            .unwrap()
            .into_iter()
            .find(|record| record.path == detached)
            .unwrap();
        let head = record.head_oid.as_deref().unwrap();
        git(&repository, &["branch", "retaining-branch", head]);
        let target = Target {
            project: ProjectId::new(),
            worktree: Some(record.id),
            repository: repository.clone(),
            path: detached.clone(),
            label: "detached".into(),
        };

        delete_worktree_with(&target, &service, |_| Ok(())).unwrap();

        assert!(!detached.exists());
        assert_eq!(executor.reachability_checks.load(Ordering::Relaxed), 2);
        let reference = format!("refs/cagents/removed-worktree-heads/{head}");
        let retained = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["rev-parse", "--verify", &reference])
            .output()
            .unwrap();
        assert!(retained.status.success());
        assert_eq!(String::from_utf8(retained.stdout).unwrap().trim(), head);
    }

    /// Removing a detached worktree drops its HEAD. When nothing else holds
    /// the commits there, deletion is refused before any session closes;
    /// once a branch or tag holds them, or the worktree is on a branch,
    /// nothing is refused and Git removes it.
    #[test]
    fn deletion_keeps_commits_only_a_detached_head_holds() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let repository = root.join("checkout");
        git(&root, &["init", "-b", "main", "checkout"]);
        git(&repository, &["commit", "--allow-empty", "-m", "initial"]);
        let detached = root.join("detached");
        let branched = root.join("branched");
        let reachable = root.join("reachable");
        git(
            &repository,
            &["worktree", "add", "--detach", detached.to_str().unwrap()],
        );
        git(&detached, &["commit", "--allow-empty", "-m", "first"]);
        git(&detached, &["commit", "--allow-empty", "-m", "second"]);
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                branched.to_str().unwrap(),
            ],
        );
        git(&branched, &["commit", "--allow-empty", "-m", "unpushed"]);
        git(
            &repository,
            &[
                "worktree",
                "add",
                "--detach",
                reachable.to_str().unwrap(),
                "main",
            ],
        );
        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::default();
        let records = service.list_worktrees(&repository, &cancellation).unwrap();
        let record = |path: &Path| records.iter().find(|record| record.path == path).unwrap();
        let target = |path: &Path| Target {
            project: ProjectId::new(),
            worktree: Some(record(path).id),
            repository: repository.clone(),
            path: path.to_path_buf(),
            label: "linked".into(),
        };
        let head = record(&detached).head_oid.clone().unwrap();
        let short = &head[..12];

        // A commit Git cannot read is not counted as kept.
        let unreadable = WorktreeRecord {
            head_oid: Some("0123456789abcdef0123456789abcdef01234567".into()),
            ..record(&detached).clone()
        };
        let failure = service
            .refuse_losing_detached_commits(&repository, &unreadable, &cancellation)
            .unwrap_err();
        assert!(
            failure.starts_with(
                "Could not check whether detached HEAD 0123456789ab has commits on no branch, \
                 tag or remote, so the worktree was kept:"
            ),
            "{failure}"
        );

        let refusal = delete_worktree(&target(&detached)).unwrap_err();
        assert_eq!(
            refusal,
            format!(
                "Detached HEAD {short} has 2 commits on no branch, tag or remote, which deleting \
                 the worktree would lose. Keep them on a branch first, for example with \
                 `git branch NAME {short}`."
            )
        );
        assert!(detached.is_dir());

        // A tag holds them as well as a branch would.
        git(&repository, &["tag", "kept", &head]);
        let refreshed = service.list_worktrees(&repository, &cancellation).unwrap();
        for path in [&detached, &branched, &reachable] {
            let record = refreshed
                .iter()
                .find(|record| &record.path == path)
                .unwrap();
            assert_eq!(
                service.refuse_losing_detached_commits(&repository, record, &cancellation),
                Ok(()),
                "{}",
                path.display()
            );
        }
        for path in [&detached, &branched, &reachable] {
            let command = worktree_removal_command(&target(path));
            SystemProcessExecutor
                .execute(&command, &cancellation)
                .unwrap()
                .require_success(&command.program)
                .unwrap();
            assert!(!path.exists(), "{}", path.display());
        }
    }

    #[test]
    fn deletion_dialog_names_the_kept_branch_and_none_for_a_detached_head() {
        let repository = PathBuf::from("/repo");
        let primary = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.clone(),
            Some("main".into()),
        );
        let linked = SidebarWorktree::from_durable(
            WorktreeId::new(),
            repository.join("worktrees/feature"),
            Some("feature".into()),
        );
        let (mut app, _directory, project) = deletable_app(&repository, &linked, &primary);
        drop(app.handle_project_action(Action::Command {
            project_id: project,
            worktree_id: Some(linked.id),
            command: ProjectCommand::Delete,
        }));
        let target = app.project_ui.dialog.as_ref().unwrap().target.clone();
        assert_eq!(
            app.worktree_retained_branch(&target).as_deref(),
            Some("The branch feature is kept.")
        );
        let row = app
            .sidebar_model
            .projects
            .iter_mut()
            .find(|row| row.id == project)
            .unwrap()
            .worktrees
            .iter_mut()
            .find(|row| row.id == linked.id)
            .unwrap();
        row.detached = true;
        assert_eq!(app.worktree_retained_branch(&target), None);
    }
}
