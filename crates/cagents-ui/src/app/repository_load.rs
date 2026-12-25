//! Project discovery, Git checkout inspection, GitHub repository binding,
//! and restored-project reconciliation helpers decoupled from `Cagents`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::github::{GitHubAvailability, GitHubService};
use crate::model::{Existence, ProjectId, ProjectKind, ProjectState, WorktreeState};
use crate::project_location::ProjectLocation;
use crate::repository::{
    CancellationToken, RepositoryInfo, RepositoryService, StatusSnapshot, WorktreeRecord,
};
use crate::sidebar::{SidebarDataState, SidebarModel, SidebarProject};

use super::worktree_pr_refresh::LoadedRepository;
use super::{display_path, review_request_ui, worktree_ui};

pub(super) fn repository_refresh_targets(projects: &[SidebarProject]) -> Vec<(PathBuf, ProjectId)> {
    projects
        .iter()
        .map(|project| (project.repository.clone(), project.id))
        .collect()
}

/// Older releases could persist several project IDs for one common Git
/// directory and move stable worktree IDs between them. Reconcile the startup
/// snapshot before building rows or scheduling refreshes; never delete the
/// underlying records or reset their optimistic writer generations.
pub(super) fn reconcile_restored_projects(
    projects: &mut Vec<ProjectState>,
    worktrees: &mut [WorktreeState],
    order: &[ProjectId],
) {
    projects.sort_by_key(|project| {
        order
            .iter()
            .position(|id| *id == project.id)
            .unwrap_or(usize::MAX)
    });
    let mut repositories = HashMap::new();
    let mut aliases = HashMap::new();
    projects.retain_mut(|project| {
        if !project.existence.is_open() {
            return true;
        }
        if !crate::device::is_remote()
            && let Ok(canonical) = project.repository.canonicalize()
        {
            project.repository = canonical;
        }
        match repositories.entry(project.repository.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(project.id);
                true
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                aliases.insert(project.id, *entry.get());
                false
            }
        }
    });
    for worktree in worktrees {
        if let Some(project_id) = aliases.get(&worktree.project_id) {
            worktree.project_id = *project_id;
        }
    }
}

/// The main checkout of a restored project whose key doesn't name it, among
/// its saved rows, so that it is never taken for a linked worktree before the
/// project is read again, or when it can't be.
pub(super) fn saved_primary<'a>(
    project: &ProjectState,
    mut rows: impl Iterator<Item = &'a Path>,
) -> Option<PathBuf> {
    let repository = &project.repository;
    if crate::device::is_remote()
        || project.kind != ProjectKind::Git
        || crate::workspace_model::primary_checkout(repository) != repository
    {
        return None;
    }
    rows.find(|path| crate::project_location::is_primary_checkout(path, repository))
        .map(Path::to_path_buf)
}

/// Record a failed repository read on the project it belongs to.
///
/// One checkout that cannot be read is one unreadable project. Replacing the
/// whole list with a pane-wide error took every healthy project down with the
/// broken one, so the reason is written onto that project's own row and the
/// pane-wide error is kept for the single case it describes truthfully: no
/// project row is left to carry it.
pub(super) fn finish_repository_load_failure(
    model: &mut SidebarModel,
    project_id: ProjectId,
    error: String,
) {
    if let Some(project) = model
        .projects
        .iter_mut()
        .find(|project| project.id == project_id)
    {
        project.unreachable = Some(error);
        project.reloading = false;
        model.data_state = SidebarDataState::Ready;
        return;
    }
    // A failure with no row of its own is the first read of a freshly picked
    // path, which has no durable project yet, or a project closed while its
    // read was in flight. Either way there is nothing to mark, and the status
    // notice already carries the reason.
    model.data_state = if !model.has_project_rows() {
        SidebarDataState::Error(error)
    } else {
        SidebarDataState::Ready
    };
}

/// The kind of the project known under `path`: Git once anything says so, as
/// the shared registry never forgets it. What is on disk decides the rest.
pub(super) fn known_kind(known: &[(PathBuf, ProjectKind)], path: &Path) -> Option<ProjectKind> {
    known
        .iter()
        .filter(|(repository, _)| repository == path)
        .map(|(_, kind)| *kind)
        .min_by_key(|kind| *kind != ProjectKind::Git)
}

/// Reads a project among those `known`, so that one opened as a folder becomes
/// a Git project under the key it has once Git is set up in it. Git is asked
/// at `checkout`, which is `path` unless a project kept under its Git directory
/// has its main checkout elsewhere.
pub(super) fn load_known_project(
    path: &Path,
    checkout: &Path,
    project_id: ProjectId,
    cancellation: CancellationToken,
    read_github: bool,
    kind: Option<ProjectKind>,
    known: &[(PathBuf, ProjectKind)],
) -> Result<LoadedRepository, String> {
    let open = |path: &Path| known_kind(known, path);
    let load = |kind| {
        load_project(
            if kind == Some(ProjectKind::Folder) {
                path
            } else {
                checkout
            },
            Some(project_id),
            cancellation.clone(),
            read_github,
            kind,
        )
    };
    if let Ok(folder) = path.canonicalize()
        && let Some(known) = open(&folder).or(kind.filter(|kind| *kind == ProjectKind::Folder))
    {
        let location = ProjectLocation::recorded(folder, known, &open);
        if location.kind == ProjectKind::Folder {
            return load(Some(ProjectKind::Folder));
        }
        return match load_recorded_repository(&location.key, || load(Some(ProjectKind::Git))) {
            // The folder is still readable as what it was.
            Err(error) if kind == Some(ProjectKind::Folder) => {
                tracing::debug!(%error, "a folder's new repository could not be read");
                load(Some(ProjectKind::Folder))
            }
            read => read,
        };
    }
    let mut loaded = load(kind)?;
    let location = ProjectLocation {
        key: loaded.project.repository,
        kind: loaded.project.kind,
    };
    loaded.project.repository = location.among(&open).key;
    Ok(loaded)
}

/// The read of the Git project kept under `key`, which fails rather than
/// answer with a repository around it.
fn load_recorded_repository(
    key: &Path,
    load: impl FnOnce() -> Result<LoadedRepository, String>,
) -> Result<LoadedRepository, String> {
    let unreadable = |cause: &dyn std::fmt::Display| {
        tracing::debug!(path = %key.display(), %cause, "a project's own repository could not be read");
        unread_repository(&display_path(crate::workspace_model::primary_checkout(key)))
    };
    let repository = crate::project_location::recorded_repository(key)
        .map_err(|error| unreadable(&error))?
        .ok_or_else(|| unreadable(&"it has no .git of its own"))?;
    let mut loaded = load()?;
    match &loaded.repository {
        Some(read) if read.common_dir == repository => {}
        read => {
            return Err(unreadable(&format!(
                "Git answered with {:?}",
                read.as_ref().map(|read| &read.common_dir)
            )));
        }
    }
    loaded.project.repository = key.to_path_buf();
    Ok(loaded)
}

pub(super) fn load_project(
    path: &Path,
    project_id: Option<ProjectId>,
    cancellation: CancellationToken,
    read_github: bool,
    known_kind: Option<ProjectKind>,
) -> Result<LoadedRepository, String> {
    if crate::device::is_remote() {
        return Err("Use Device files for remote browsing and Git operations".into());
    }
    let directory = path
        .canonicalize()
        .map_err(|error| project_path_error(path, known_kind, error))?;
    let folder = match known_kind {
        Some(ProjectKind::Folder) => true,
        Some(ProjectKind::Git) => false,
        None => {
            let location =
                crate::project_location::discover_checkout(&directory).map_err(|error| {
                    tracing::debug!(path = %directory.display(), %error, "Project discovery failed");
                    discover_checkout_error(&directory, error).summary
                })?;
            location.kind == ProjectKind::Folder
        }
    };
    if !folder {
        return if read_github {
            load_repository(&directory, project_id, cancellation)
        } else {
            load_repository_checkout(&directory, project_id, &cancellation)
        };
    }
    std::fs::read_dir(&directory)
        .map_err(|error| project_path_error(&directory, Some(ProjectKind::Folder), error))?;
    let canonical_paths = HashMap::from([(directory.clone(), Some(directory.clone()))]);
    Ok(LoadedRepository {
        project: ProjectState {
            id: project_id.unwrap_or_default(),
            generation: 0,
            name: crate::workspace_model::repository_display_name(&directory, Some(&directory)),
            repository: directory,
            kind: ProjectKind::Folder,
            existence: Existence::Open,
        },
        name_from_checkout: true,
        repository: None,
        primary: None,
        worktrees: Vec::new(),
        canonical_paths,
        github: GitHubAvailability::NotAssociated,
        review_binding: None,
        head_repositories: HashMap::new(),
        default_remote: None,
    })
}

pub(super) fn project_read_location(
    path: &Path,
    kind: Option<ProjectKind>,
) -> (&Path, &'static str) {
    match kind {
        Some(ProjectKind::Folder) => (path, "folder"),
        Some(ProjectKind::Git) => (crate::workspace_model::primary_checkout(path), "checkout"),
        None => (crate::workspace_model::primary_checkout(path), "project"),
    }
}

/// Plain-language repository discovery/load failure paired with an optional
/// technical cause for notice details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryLoadError {
    pub(super) summary: String,
    pub(super) cause: Option<String>,
}

impl RepositoryLoadError {
    pub(super) fn plain(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            cause: None,
        }
    }

    pub(super) fn with_cause(summary: impl Into<String>, cause: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            cause: Some(cause.into()),
        }
    }
}

impl From<&str> for RepositoryLoadError {
    fn from(summary: &str) -> Self {
        Self::plain(summary)
    }
}

pub(super) fn discover_checkout_error(
    path: &Path,
    error: crate::project_location::DiscoverError,
) -> RepositoryLoadError {
    use crate::project_location::DiscoverError;
    let cause = error.to_string();
    let shown = display_path(crate::workspace_model::primary_checkout(path));
    if let DiscoverError::GitDiscoveryFailed { diagnostic, .. } = &error
        && let Some(command) = trusting_command(path, diagnostic)
    {
        if command.contains('*') {
            // Not a command for exactly one folder. The cause repeats it.
            return RepositoryLoadError::plain(format!(
                "Another user owns {shown}, so Git won't read it. Open a copy that you own instead."
            ));
        }
        return RepositoryLoadError::with_cause(
            format!(
                "Another user owns {shown}, so Git won't read it. If you trust it, run {command} in a terminal, then try again."
            ),
            cause,
        );
    }
    match error {
        DiscoverError::ResolveFolder { path, error } => {
            RepositoryLoadError::with_cause(project_path_error(&path, None, error), cause)
        }
        DiscoverError::NotADirectory { path } => {
            RepositoryLoadError::plain(format!("{} is not a folder", display_path(&path)))
        }
        DiscoverError::GitMissing | DiscoverError::GitTooOld { .. } => {
            RepositoryLoadError::plain(cause)
        }
        DiscoverError::RunGit { .. } => {
            RepositoryLoadError::with_cause(format!("Could not run Git to inspect {shown}"), cause)
        }
        DiscoverError::InvalidGitPath(_)
        | DiscoverError::ResolveGitDirectory { .. }
        | DiscoverError::GitDiscoveryFailed { .. } => {
            RepositoryLoadError::with_cause(unread_repository(&shown), cause)
        }
        DiscoverError::ReadFolder { path, error } => RepositoryLoadError::with_cause(
            project_path_error(&path, Some(ProjectKind::Folder), error),
            cause,
        ),
        DiscoverError::InspectPath { error, .. } => {
            // Keep internal marker probe paths (`HEAD`, `objects`, `refs`, `.git`)
            // in `cause`, reporting the user's selected checkout in the summary.
            let summary = match error.kind() {
                std::io::ErrorKind::PermissionDenied => {
                    format!(
                        "Your account isn't allowed to read all of {shown}. Change its permissions, then try again."
                    )
                }
                _ => unread_repository(&shown),
            };
            RepositoryLoadError::with_cause(summary, cause)
        }
    }
}

/// The command Git gives, quoted for a shell, to read a folder another user
/// owns. The folder's name is that user's choice and the message repeats it, so
/// one that could pass for a line of Git's gets no command.
fn trusting_command<'a>(path: &Path, diagnostic: &'a str) -> Option<&'a str> {
    let lines: Vec<_> = diagnostic.split('\n').collect();
    let [
        owned,
        "To add an exception for this directory, call:",
        "",
        command,
    ] = lines[..]
    else {
        return None;
    };
    let command = command.strip_prefix('\t')?;
    (owned.starts_with("fatal: detected dubious ownership in repository at '")
        && command.starts_with("git config --global --add safe.directory ")
        && !command.contains(char::is_control)
        && !path.to_string_lossy().contains(char::is_control))
    .then_some(command)
}

fn unread_repository(shown: &str) -> String {
    format!(
        "Git couldn't read the project at {shown}. Run git status there in a terminal to see why."
    )
}

/// Why `repository`, the path a project is registered by, is not there.
/// `None` while it is, and when that cannot be told, as for a folder nobody
/// may look into or a disk that fails. Asks the filesystem, so never on the
/// interface's thread.
pub(super) fn missing_root(repository: &Path) -> Option<std::io::Error> {
    repository
        .metadata()
        .err()
        .filter(|error| error.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn project_path_error(
    path: &Path,
    kind: Option<ProjectKind>,
    error: std::io::Error,
) -> String {
    let (location, _) = project_read_location(path, kind);
    let shown = display_path(location);
    tracing::debug!(path = %path.display(), %error, "Project path could not be read");
    match error.kind() {
        std::io::ErrorKind::NotFound if location != path && location.is_dir() => {
            unread_repository(&shown)
        }
        std::io::ErrorKind::NotFound => format!(
            "{shown} isn't there. If it's on another drive, connect the drive, then try again."
        ),
        // What macOS answers for a folder its privacy settings protect, where
        // changing the folder's permissions wouldn't help.
        _ if cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM) => format!(
            "Your Mac may be keeping cagents out of {shown}. Allow it in System Settings, under Privacy & Security, Files and Folders, then try again."
        ),
        std::io::ErrorKind::PermissionDenied => {
            format!(
                "Your account isn't allowed to read {shown}. Change its permissions, then try again."
            )
        }
        _ => format!(
            "Couldn't read {shown}. If it's on a network drive, check the connection, then try again."
        ),
    }
}

pub(super) fn load_repository(
    path: &Path,
    project_id: Option<ProjectId>,
    cancellation: CancellationToken,
) -> Result<LoadedRepository, String> {
    let mut loaded = load_repository_checkout(path, project_id, &cancellation)?;
    let repository = loaded.repository.as_ref().expect("a Git project");
    (loaded.github, loaded.review_binding) = load_repository_github(
        repository,
        &loaded.worktrees,
        &GitHubService::system("gh"),
        false,
        &cancellation,
    );
    Ok(loaded)
}

pub(super) fn load_repository_checkout(
    path: &Path,
    project_id: Option<ProjectId>,
    cancellation: &CancellationToken,
) -> Result<LoadedRepository, String> {
    if crate::device::is_remote() {
        return Err("Use Device files for remote browsing and Git operations".into());
    }
    let service = RepositoryService::system("git");
    // Git discovery and stable worktree identities must see the real checkout,
    // not a spelling introduced by a picker symlink or a relative launch path.
    let directory = path
        .canonicalize()
        .map_err(|error| project_path_error(path, Some(ProjectKind::Git), error))?;
    let (location, _) = project_read_location(&directory, Some(ProjectKind::Git));
    let shown = display_path(location);
    let repository = service
        .discover(&directory, cancellation)
        .map_err(|error| {
            tracing::debug!(path = %directory.display(), %error, "Git discovery failed");
            match error {
                crate::repository::RepositoryError::NoWorkTree { .. } => format!(
                    "cagents can't find this project's main folder, only {shown}, where Git keeps its data. Open the main folder as a project to bring it back."
                ),
                _ => unread_repository(&shown),
            }
        })?;
    let mut records = service
        .list_worktrees(&repository.common_dir, cancellation)
        .map_err(|error| {
            tracing::debug!(path = %directory.display(), %error, "Worktree listing failed");
            format!("Could not list worktrees for the checkout at {shown}")
        })?;
    let primary = crate::project_location::resolve_primary_row(
        &mut records,
        &directory,
        None,
        &repository.common_dir,
        cancellation,
    );
    let worktrees = records
        .into_iter()
        .filter(|worktree| worktree_ui::worktree_directory_available(&worktree.path))
        // The local Git worker reads status once the watcher is registered.
        .map(|worktree| (worktree, None))
        .collect::<Vec<_>>();
    let branches = worktrees
        .iter()
        .filter_map(|(record, _)| {
            let branch = record.branch.as_deref()?.strip_prefix("refs/heads/")?;
            Some((record, branch))
        })
        .collect::<Vec<_>>();
    let head_repositories = crate::github::worktree_head_repositories(
        &service,
        &GitHubService::system("gh"),
        branches
            .iter()
            .map(|(record, branch)| (record.path.as_path(), *branch)),
        cancellation,
    );
    let head_repositories = branches
        .iter()
        .zip(head_repositories)
        .filter_map(|((record, _), key)| Some((record.id, key?)))
        .collect();
    // A repository inside a checkout can still keep its files elsewhere.
    let named = match &primary {
        Some(primary) => Some(primary.clone()).filter(|root| *root != repository.common_dir),
        None => (!repository.is_bare)
            .then(|| {
                crate::project_location::primary_git_checkout(
                    &directory,
                    &repository.common_dir,
                    cancellation,
                )
            })
            .flatten()
            .filter(|root| {
                !crate::workspace_model::main_checkout_location(&repository.common_dir, root)
            }),
    };
    let name =
        crate::workspace_model::repository_display_name(&repository.common_dir, named.as_deref());
    let canonical_paths = worktrees
        .iter()
        .map(|(record, _)| (record.path.clone(), record.path.canonicalize().ok()))
        .collect();
    let default_remote = service
        .remotes(&repository.selected_path, cancellation)
        .ok()
        .and_then(|remotes| crate::repository::preferred_remote(&remotes).map(str::to_owned));
    Ok(LoadedRepository {
        project: ProjectState {
            kind: Default::default(),
            id: project_id.unwrap_or_default(),
            generation: 0,
            name,
            repository: repository.common_dir.clone(),
            existence: Existence::Open,
        },
        name_from_checkout: named.is_some(),
        repository: Some(repository),
        primary,
        worktrees,
        canonical_paths,
        github: GitHubAvailability::Loading { confirmed: None },
        review_binding: None,
        head_repositories,
        default_remote,
    })
}

/// Reads a repository's GitHub state. A `revalidate` read, which a refresh
/// tick makes, reuses what the last read resolved, and keeps its listing when
/// GitHub says, for free, that nothing changed; opening or retrying a project
/// reads both.
pub(super) fn load_repository_github(
    repository: &RepositoryInfo,
    worktrees: &[(WorktreeRecord, Option<StatusSnapshot>)],
    github: &GitHubService<impl crate::repository::ProcessExecutor>,
    revalidate: bool,
    cancellation: &CancellationToken,
) -> (
    GitHubAvailability,
    Option<review_request_ui::RepositoryBinding>,
) {
    let remotes =
        match RepositoryService::system("git").remotes(&repository.selected_path, cancellation) {
            Ok(remotes) => remotes,
            Err(error) => {
                let detail = error.to_string();
                return (GitHubAvailability::Failed { detail }, None);
            }
        };
    let mut binding =
        review_request_ui::RepositoryBinding::from_remotes(&repository.selected_path, &remotes);
    let checked_out = worktrees
        .iter()
        .filter_map(|(record, _)| record.branch.as_deref()?.strip_prefix("refs/heads/"))
        .collect::<Vec<_>>();
    let read = github.read_repository(
        &repository.selected_path,
        &remotes,
        &checked_out,
        revalidate,
        cancellation,
    );
    binding.resolved = read
        .resolved
        .map(|(key, authenticated)| review_request_ui::ResolvedRepository { key, authenticated });
    (read.availability, Some(binding))
}
