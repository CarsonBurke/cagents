//! Project discovery, Git checkout inspection, GitHub repository binding,
//! and restored-project reconciliation helpers decoupled from `Cagents`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::github::{GitHubAvailability, GitHubService};
use crate::model::{Existence, ProjectId, ProjectKind, ProjectState, WorktreeState};
use crate::process::ProcessFailureKind;
use crate::project_location::ProjectLocation;
use crate::repository::{
    CancellationToken, RepositoryError, RepositoryInfo, RepositoryService, StatusSnapshot,
    WorktreeRecord,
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

/// Whether `project`'s key doesn't name its main checkout: that of a bare
/// repository, a submodule or one made with `--separate-git-dir`.
pub(super) fn keeps_git_directory_apart(project: &ProjectState) -> bool {
    !crate::device::is_remote()
        && project.kind == ProjectKind::Git
        && crate::workspace_model::primary_checkout(&project.repository) == project.repository
}

/// The main checkout of a restored project whose key doesn't name it, among
/// its saved rows, so that it is never taken for a linked worktree before the
/// project is read again, or when it can't be. One that is missing is known by
/// being the only row: beside linked worktrees there is always one for the
/// main checkout, or for the key where that was never found.
pub(super) fn saved_primary<'a>(
    project: &ProjectState,
    rows: impl Iterator<Item = &'a Path>,
) -> Option<PathBuf> {
    let repository = &project.repository;
    if !keeps_git_directory_apart(project) {
        return None;
    }
    let rows: Vec<_> = rows.collect();
    rows.iter()
        .find(|path| crate::project_location::is_primary_checkout(path, repository))
        .or_else(|| match rows.as_slice() {
            [only]
                if *only != repository.as_path()
                    && !worktree_ui::worktree_directory_available(only) =>
            {
                Some(only)
            }
            _ => None,
        })
        .map(|path| path.to_path_buf())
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
    error: impl Into<RepositoryLoadError>,
) {
    let error = error.into();
    if let Some(project) = model
        .projects
        .iter_mut()
        .find(|project| project.id == project_id)
    {
        project.unreachable = Some(error.summary);
        project.unreachable_detail = error.cause;
        project.reloading = false;
        model.data_state = SidebarDataState::Ready;
        return;
    }
    // A failure with no row of its own is the first read of a freshly picked
    // path, which has no durable project yet, or a project closed while its
    // read was in flight. Either way there is nothing to mark, and the status
    // notice already carries the reason.
    model.data_state = if !model.has_project_rows() {
        SidebarDataState::Error(error.summary)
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
) -> Result<LoadedRepository, RepositoryLoadError> {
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
                tracing::debug!(error = %error.summary, "a folder's new repository could not be read");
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
    load: impl FnOnce() -> Result<LoadedRepository, RepositoryLoadError>,
) -> Result<LoadedRepository, RepositoryLoadError> {
    let unreadable = |cause: &dyn std::fmt::Display| {
        tracing::debug!(path = %key.display(), %cause, "a project's own repository could not be read");
        RepositoryLoadError::with_cause(
            unread_repository(&display_path(crate::workspace_model::primary_checkout(key))),
            format!("{}: {cause}", key.display()),
        )
    };
    let repository = crate::project_location::recorded_repository(key)
        .map_err(|error| {
            crate::project_location::closed_to_account(key).map_or_else(
                || unreadable(&error),
                |closed| discover_checkout_error(key, closed),
            )
        })?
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
) -> Result<LoadedRepository, RepositoryLoadError> {
    if crate::device::is_remote() {
        return Err("Use Device files for remote browsing and Git operations".into());
    }
    let directory = path
        .canonicalize()
        .map_err(|error| project_path_load_error(path, known_kind, error))?;
    let folder = match known_kind {
        Some(ProjectKind::Folder) => true,
        Some(ProjectKind::Git) => false,
        None => {
            let location =
                crate::project_location::discover_checkout(&directory).map_err(|error| {
                    tracing::debug!(path = %directory.display(), %error, "Project discovery failed");
                    discover_checkout_error(&directory, error)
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
        .map_err(|error| project_path_load_error(&directory, Some(ProjectKind::Folder), error))?;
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
        // A folder is known by its path, so one that is called something
        // else was given that name.
        name_from_checkout: false,
        repository: None,
        primary: None,
        missing_checkout: None,
        worktrees: Vec::new(),
        canonical_paths,
        github: GitHubAvailability::NotAssociated,
        review_binding: None,
        head_repositories: HashMap::new(),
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

impl From<String> for RepositoryLoadError {
    fn from(summary: String) -> Self {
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
        DiscoverError::InvalidGitPath(_) | DiscoverError::GitDiscoveryFailed { .. } => {
            RepositoryLoadError::with_cause(unread_repository(&shown), cause)
        }
        DiscoverError::ReadFolder { path, error } => RepositoryLoadError::with_cause(
            project_path_error(&path, Some(ProjectKind::Folder), error),
            cause,
        ),
        DiscoverError::InspectPath { path, error } => {
            let folder = path.parent().unwrap_or(&path);
            RepositoryLoadError::with_cause(uninspected_folder(folder, &shown, &error), cause)
        }
        DiscoverError::ResolveGitDirectory { key, error } => RepositoryLoadError::with_cause(
            uninspected_folder(Path::new(&key), &shown, &error),
            cause,
        ),
    }
}

/// Why something that Git needs in `folder` couldn't be read, for the project
/// at `shown`. The path itself (`HEAD`, `objects`, `refs`) is for the cause.
fn uninspected_folder(folder: &Path, shown: &str, error: &std::io::Error) -> String {
    let closed = display_path(repository_folder(folder));
    match error.kind() {
        _ if kept_out_by_mac(error) => allow_on_mac(&closed),
        std::io::ErrorKind::PermissionDenied => format!(
            "Your account isn't allowed to read all of {closed}. Change its permissions, then try again."
        ),
        _ => unread_repository(shown),
    }
}

/// The folder a person knows the repository by that keeps metadata in
/// `folder`: the checkout around a `.git`, or else the Git directory, such as a
/// bare repository's, rather than what it keeps for one linked worktree.
fn repository_folder(folder: &Path) -> &Path {
    if let Some(metadata) = folder
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == ".git"))
    {
        return crate::workspace_model::primary_checkout(metadata);
    }
    folder
        .parent()
        .filter(|worktrees| {
            worktrees
                .file_name()
                .is_some_and(|name| name == "worktrees")
        })
        .and_then(Path::parent)
        // A project can be in a folder of that name too.
        .filter(|repository| repository.join("HEAD").symlink_metadata().is_ok())
        .unwrap_or(folder)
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

/// Which of `repository`, the path a project is registered by, and
/// `checkout`, its main checkout where that is kept apart, is not there.
/// `None` while both are, and when that cannot be told, as for a folder
/// nobody may look into or a disk that fails. Asks the filesystem, so never
/// on the interface's thread.
pub(super) fn missing_root<'a>(
    repository: &'a Path,
    checkout: Option<&'a Path>,
) -> Option<(&'a Path, std::io::Error)> {
    std::iter::once(repository)
        .chain(checkout)
        .find_map(|path| {
            let error = path.metadata().err()?;
            (error.kind() == std::io::ErrorKind::NotFound).then_some((path, error))
        })
}

/// A linked worktree of the Git directory `repository` that is still on disk.
fn live_linked_worktree(repository: &Path, cancellation: &CancellationToken) -> Option<PathBuf> {
    RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .ok()?
        .into_iter()
        .find(|record| {
            !record.bare
                && record.path != repository
                && worktree_ui::worktree_directory_available(&record.path)
        })
        .map(|record| record.path)
}

/// Whether the project at the Git directory `repository` goes on without the
/// main checkout known for it: it is bare now, a linked worktree is there, or
/// Git names a main checkout elsewhere.
pub(super) fn outlives_checkout(repository: &Path, cancellation: &CancellationToken) -> bool {
    let listed = RepositoryService::system("git").list_worktrees(repository, cancellation);
    listed.is_ok_and(|records| {
        records.iter().any(|record| {
            record.bare
                || (record.path != repository
                    && worktree_ui::worktree_directory_available(&record.path))
        })
    }) || crate::project_location::primary_git_checkout(repository, repository, cancellation)
        .is_some()
}

/// What macOS answers for a folder its privacy settings protect, where
/// changing the folder's permissions wouldn't help.
fn kept_out_by_mac(error: &std::io::Error) -> bool {
    cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EPERM)
}

fn allow_on_mac(shown: &str) -> String {
    format!(
        "Your Mac may be keeping cagents out of {shown}. Allow it in System Settings, under Privacy & Security, Files and Folders, then try again."
    )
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
        _ if kept_out_by_mac(&error) => allow_on_mac(&shown),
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

pub(super) fn project_path_load_error(
    path: &Path,
    kind: Option<ProjectKind>,
    error: std::io::Error,
) -> RepositoryLoadError {
    let cause = format!("{}: {error}", path.display());
    RepositoryLoadError::with_cause(project_path_error(path, kind, error), cause)
}

pub(super) fn load_repository(
    path: &Path,
    project_id: Option<ProjectId>,
    cancellation: CancellationToken,
) -> Result<LoadedRepository, RepositoryLoadError> {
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

/// What the account may not read, for a Git that ran into it at `directory`.
fn closed_to_git(
    directory: &Path,
    error: &RepositoryError,
) -> Option<crate::project_location::DiscoverError> {
    let RepositoryError::Process(failure) = error else {
        return None;
    };
    let stopped = match failure.kind {
        ProcessFailureKind::Spawn => true,
        // A folder of another user's needs their trust before permissions.
        ProcessFailureKind::Exit => {
            !String::from_utf8_lossy(&failure.stderr).contains("detected dubious ownership")
        }
        _ => false,
    };
    stopped
        .then(|| crate::project_location::closed_to_account(directory))
        .flatten()
}

pub(super) fn load_repository_checkout(
    path: &Path,
    project_id: Option<ProjectId>,
    cancellation: &CancellationToken,
) -> Result<LoadedRepository, RepositoryLoadError> {
    if crate::device::is_remote() {
        return Err("Use Device files for remote browsing and Git operations".into());
    }
    let service = RepositoryService::system("git");
    // Git discovery and stable worktree identities must see the real checkout,
    // not a spelling introduced by a picker symlink or a relative launch path.
    let directory = path
        .canonicalize()
        .map_err(|error| project_path_load_error(path, Some(ProjectKind::Git), error))?;
    let (location, _) = project_read_location(&directory, Some(ProjectKind::Git));
    let shown = display_path(location);
    let repository = match service.discover(&directory, cancellation) {
        Ok(repository) => repository,
        Err(ref error @ RepositoryError::NoWorkTree { ref git_dir }) => {
            if let Some(linked) = live_linked_worktree(git_dir, cancellation)
                && let Ok(repository) = service.discover(&linked, cancellation)
            {
                repository
            } else {
                tracing::debug!(path = %directory.display(), %error, "Git discovery failed");
                return Err(RepositoryLoadError::with_cause(
                    format!(
                        "cagents can't find this project's main folder, only {shown}, where Git keeps its data. Open the main folder as a project to bring it back."
                    ),
                    format!("{}: {error}", directory.display()),
                ));
            }
        }
        Err(error) => {
            tracing::debug!(path = %directory.display(), %error, "Git discovery failed");
            return Err(closed_to_git(&directory, &error).map_or_else(
                || {
                    RepositoryLoadError::with_cause(
                        unread_repository(&shown),
                        format!("{}: {error}", directory.display()),
                    )
                },
                |closed| discover_checkout_error(&directory, closed),
            ));
        }
    };
    let mut records = service
        .list_worktrees(&repository.common_dir, cancellation)
        .map_err(|error| {
            tracing::debug!(path = %directory.display(), %error, "Worktree listing failed");
            RepositoryLoadError::with_cause(
                format!("Could not list worktrees for the checkout at {shown}"),
                format!("{}: {error}", repository.common_dir.display()),
            )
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
        missing_checkout: None,
        worktrees,
        canonical_paths,
        github: GitHubAvailability::Loading { confirmed: None },
        review_binding: None,
        head_repositories,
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
