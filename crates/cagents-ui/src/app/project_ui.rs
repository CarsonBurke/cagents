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

/// Captured before the effect; an old path result cannot acquire new editor owners.
#[derive(Debug, Clone)]
pub struct WorktreeRemovalCapture {
    lsp: crate::lsp::LspWorktreeRemoval,
    cards: Vec<RemovalCard>,
    inventory: Option<u64>,
    device: Option<(String, String, String)>,
    device_checkout: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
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
    /// The inspected checkout and Git registration bound to this confirmation
    /// in a device window. Kept across non-identity retries until cleared by a
    /// fresh confirmation.
    device_checkout: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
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
                device_checkout: None,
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
                device_checkout: None,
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

#[derive(Debug, Clone)]
struct Dialog {
    target: Target,
    /// A pre-flight refusal: deletion cannot proceed, so the confirm button
    /// stays disabled until the user resolves it outside the dialog.
    blocker: Option<String>,
    /// Why the last confirmed deletion of this worktree failed, when the
    /// dialog is opened again from its row. Confirming retries it.
    failure: Option<String>,
    /// That deletion stopped because the worktree changed, so this is a
    /// second look at it and opens on Cancel.
    changed: bool,
    /// The device check a device window awaits, asking the device whether
    /// it would remove the worktree; confirming waits for the answer, which
    /// can be a blocker.
    checking: Option<u64>,
    /// The checkout and Git registration inspected for this dialog when the
    /// device supports bound removal.
    device_checkout: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    /// The blocker is the device's refusal, which only reopening the dialog
    /// asks again.
    device_refusal: bool,
    /// Why the device could not be asked. Confirming stays open: the
    /// deletion asks again before anything closes.
    unchecked: Option<String>,
}

impl Dialog {
    /// Whether nothing the dialog knows of stands in the deletion's way.
    fn can_confirm(&self) -> bool {
        self.blocker.is_none() && self.checking.is_none()
    }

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
    /// Removable; carries the inspected checkout and Git registration identity
    /// when the device daemon supports bound confirmation, or `None` for an
    /// older device daemon.
    Removable(Option<Box<crate::device_service::worktree_removal::CheckoutIdentity>>),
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
            lsp: self.lsp_ui.manager.capture_worktree_removal(&target.path),
            cards,
            inventory: self
                .repository_load
                .generations
                .get(&target.project)
                .copied(),
            device: removal_device_key(),
            device_checkout: None,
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

    pub(super) fn acknowledge_merged_worktree_notices(
        &mut self,
        entry_id: Option<u64>,
    ) -> Task<Message> {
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

    pub(super) fn delete_selected_worktree(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
    ) -> Task<Message> {
        self.delete_selected_worktree_with_confirmation(project, worktree, None)
    }

    pub(super) fn delete_selected_worktree_with_confirmation(
        &mut self,
        project: ProjectId,
        worktree: WorktreeId,
        device_checkout: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    ) -> Task<Message> {
        if let Some(reason) = self.selected_worktree_deletion_blocker(project, worktree) {
            self.status = Some(TransientNotice::warning(Raised::Asked, reason));
            return Task::none();
        }
        let Some(target) = self.project_target(project, Some(worktree)) else {
            return Task::none();
        };
        self.start_worktree_deletion(target, device_checkout)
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
                        Raised::Asked,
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
            kept |= self.keep_unsent_on_close(card);
            self.chat_discard(card);
            self.teardown_removed_card(card);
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
                self.select_worktree(path, false)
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
        self.persist();
        Task::batch([
            select,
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
                Raised::Asked,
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
                        self.status = Some(TransientNotice::error(
                            Raised::Asked,
                            format!("Could not delete {}: {reason}", target.label),
                        ));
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
                        return self.remove_project(project_id, self.asks(REMOVAL));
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
            Action::DeviceRemovalChecked { check, answer } => {
                if let Some(dialog) = self.project_ui.dialog.as_mut()
                    && dialog.checking == Some(check)
                {
                    dialog.checking = None;
                    let device = device_label();
                    match answer {
                        DeviceRemoval::Removable(checkout) => {
                            dialog.device_checkout = checkout.map(|checkout| *checkout);
                        }
                        DeviceRemoval::Refused(refusal) => {
                            dialog.device_checkout = None;
                            dialog.blocker = Some(format!(
                                "{device} won't delete this worktree. {}",
                                sentence(&refusal)
                            ));
                            dialog.device_refusal = true;
                        }
                        DeviceRemoval::Unasked(error) => {
                            dialog.device_checkout = None;
                            dialog.unchecked = Some(format!(
                                "Couldn't check the worktree on {device}: {}. Deleting \
                                 asks {device} again before anything closes.",
                                error.trim_end_matches('.')
                            ));
                        }
                    }
                    // The question opened on Cancel while the device was
                    // asked, and stays there: an Enter meant for Cancel may
                    // already be on its way.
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
                let device_checkout = dialog.device_checkout.clone();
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
                // Confirmed is registered: the row reports the deletion from
                // here, so the dialog has nothing left to say.
                self.project_ui.dialog = None;
                let deletion = self.start_worktree_deletion(target, device_checkout);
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
                let device_checkout = deletion.device_checkout.clone();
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
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        format!("Could not delete {}: {blocker}", target.label),
                    ));
                    if let Some(deletion) = self.project_ui.deletions.get_mut(&id) {
                        deletion.failure = Some(DeletionFailure::retry(blocker));
                    }
                    self.sync_worktree_operation_rows();
                    return Task::none();
                }
                return self.start_worktree_deletion(target, device_checkout);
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
                        let reconfirm = failure.reconfirm;
                        self.status = Some(TransientNotice::error(
                            Raised::Asked,
                            format!("Could not delete {}: {}", target.label, failure.described()),
                        ));
                        if let Some(deletion) = target
                            .worktree
                            .and_then(|id| self.project_ui.deletions.get_mut(&id))
                        {
                            if reconfirm {
                                deletion.device_checkout = None;
                            }
                            deletion.failure = Some(failure);
                        }
                        self.sync_worktree_operation_rows();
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
                        let sweep = self.lifecycle_sweep();
                        return Task::batch([sweep, self.attach_next_restored_agent(), refresh]);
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
                            let closed = self.lsp_ui.manager.remove_captured_worktree(capture.lsp);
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
                            kept |= self.keep_unsent_on_close(id);
                            self.chat_discard(id);
                            self.teardown_removed_card(id);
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
                            Raised::Asked,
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
            self.sync_worktree_operation_rows();
        }
    }

    fn ask_worktree_deletion(&mut self, target: Target) -> Task<Message> {
        let blocker = self.worktree_deletion_blocker(&target);
        let failure = target
            .worktree
            .and_then(|id| self.project_ui.deletions.get(&id))
            .and_then(|deletion| deletion.failure.as_ref());
        let changed = failure.is_some_and(|failure| failure.reconfirm);
        let failure = failure.map(DeletionFailure::confirming);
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
            changed,
            checking,
            device_checkout: None,
            device_refusal: false,
            unchecked: None,
        });
        let focus =
            iced::widget::operation::focus(self.project_dialog_focus()).map(cosmic::Action::App);
        Task::batch([focus, check.unwrap_or_else(Task::none)])
    }

    /// Registers a confirmed deletion on its row and starts it.
    ///
    /// The workspace leaves the worktree now rather than once it is gone, so
    /// nothing the user does in the meantime lands in a directory whose
    /// sessions are being closed.
    fn start_worktree_deletion(
        &mut self,
        target: Target,
        device_checkout: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    ) -> Task<Message> {
        let Some(id) = target.worktree else {
            return Task::none();
        };
        // Git here would remove this computer's checkout at that path; every
        // route to a deletion, a selection's included, meets this.
        if self.refuse_project_elsewhere(target.project) {
            return Task::none();
        }
        let mut capture = self.capture_worktree_removal(&target);
        capture.device_checkout = device_checkout.clone();
        self.project_ui.deletions.insert(
            id,
            Deletion {
                target: target.clone(),
                started_at: Instant::now(),
                device_checkout,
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
        let device_checkout = capture.device_checkout.clone();
        cosmic::task::future(async move {
            let request = target.clone();
            let result = tokio::task::spawn_blocking(move || {
                let removed = match device_main {
                    Some(Some(main)) => {
                        delete_device_worktree(&request, &main, device_checkout).map(|()| None)?
                    }
                    Some(None) => {
                        return Err("The project is no longer open.".into());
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
                self.status = Some(TransientNotice::warning(Raised::Asked, failure.described()));
                if failure.reconfirm {
                    deletion.device_checkout = None;
                }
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
        self.status = Some(TransientNotice::warning(Raised::Asked, reason));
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
                    dialog.can_confirm()
                            && !dialog.changed
                            // Uncommitted work is news to whoever asked only
                            // for the worktree to go, and lost for good.
                            && self.worktree_deletion_warning(&dialog.target).is_none()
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
            return Some("The project is no longer open.".into());
        };
        let Some(worktree) = project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == id && worktree.path == target.path)
        else {
            return Some("The worktree changed. Try again once the project updates.".into());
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

    /// What deleting `worktree` loses that isn't committed or saved, as far
    /// as this window knows.
    pub(super) fn worktree_loss(&self, project: ProjectId, worktree: WorktreeId) -> Option<String> {
        self.project_target(project, Some(worktree))
            .and_then(|target| self.worktree_deletion_warning(&target))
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
            if self.asks(REMOVAL) {
                rows.push(self.dont_ask_again_control(REMOVAL, true));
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
        let confirm = (workspace_hold.is_none() && dialog.can_confirm())
            .then_some(Message::ProjectUi(Action::ConfirmDelete));
        let actions = super::dialog_ui::confirmation_actions(
            crate::ui_controls::button::secondary("Cancel")
                .id(delete_cancel_id())
                .on_press(Message::ProjectUi(Action::Dismiss)),
            crate::ui_controls::button::destructive("Delete worktree")
                .instead("Retry delete", dialog.failure.is_some())
                .id(delete_confirm_id())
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
        // Opening an editor or file manager uses this computer; commands arrive
        // through the sidebar.
        Action::Command { .. }
        | Action::EditorsLoaded(_)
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
fn delete_device_worktree(
    target: &Target,
    main: &Path,
    expected: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
) -> Result<(), String> {
    delete_device_worktree_with(
        target,
        main,
        expected,
        |root, name, expected| {
            crate::device_service::request_worktree_removal(root, name, expected, true)
        },
        crate::device_service::request_for_reader,
    )
}

fn delete_device_worktree_with(
    target: &Target,
    main: &Path,
    expected: Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    remove: impl FnOnce(
        PathBuf,
        String,
        Option<crate::device_service::worktree_removal::CheckoutIdentity>,
    ) -> Result<(), String>,
    reconcile: impl FnOnce(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, String>,
) -> Result<(), String> {
    use crate::device_service::{Operation, Reply};
    let name = device_worktree_name(main, &target.path).ok_or(DEVICE_WORKTREE_OUTSIDE)?;
    let error = match remove(main.to_path_buf(), name, expected) {
        Ok(()) => return Ok(()),
        Err(error) if is_worktree_changed(&error) => return Err(error),
        Err(error) => error,
    };
    // A lost reply may follow a removal. Reconcile before saying it
    // failed, as a local deletion does.
    if matches!(
        reconcile(Operation::ProjectNavigation {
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
    use crate::device_service::{request_worktree_removal_check, worktree_removal::CheckResult};
    match request_worktree_removal_check(main.to_path_buf(), name.to_owned()) {
        Ok(CheckResult::Removable(checkout)) => DeviceRemoval::Removable(checkout.map(Box::new)),
        Ok(CheckResult::Refused(refusal)) => DeviceRemoval::Refused(refusal),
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
pub(in crate::app) mod tests;
