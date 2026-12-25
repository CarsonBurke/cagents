use std::path::{Path, PathBuf};

use crate::{
    commands::{RunError, RunRequest, Subject, SubjectContext},
    github::{GitHubService, remote_repository_key},
    github_identity::GitHubRepoKey,
    model::ProjectKind,
    repository::{CancellationToken, RemoteRecord, RepositoryService},
    workspace_model::ModelProject,
};

pub(super) struct Target {
    pub(super) project: ModelProject,
    pub(super) repository: Option<GitHubRepoKey>,
    pub(super) subject: Option<Subject>,
    /// The linked worktree of `project` the caller is in, where a new agent
    /// starts. `None` for the project's main checkout.
    pub(super) worktree: Option<PathBuf>,
    pub(super) remember: bool,
}

/// Read project and remote identity without holding the registry or host locks.
pub(super) fn resolve(
    projects: &[ModelProject],
    request: &RunRequest,
    existing_project: Option<&Path>,
    uses_repository: bool,
    remembered: impl FnOnce(&GitHubRepoKey) -> Result<Option<PathBuf>, RunError>,
) -> Result<Target, RunError> {
    let git = RepositoryService::system("git");
    let cancellation = CancellationToken::new();
    resolve_with(
        projects,
        request,
        existing_project,
        uses_repository,
        remembered,
        |project| own_remotes(&git, project, &cancellation),
        Path::exists,
    )
}

/// The remotes of the project's own repository: none once that is gone, even
/// inside another one.
fn own_remotes(
    git: &RepositoryService,
    project: &Path,
    cancellation: &CancellationToken,
) -> Result<Vec<RemoteRecord>, RunError> {
    let Some(repository) = crate::project_location::recorded_repository(project)
        .map_err(|error| RunError::ContextUnavailable(error.to_string()))?
    else {
        return Ok(Vec::new());
    };
    git.remotes(&repository, cancellation)
        .map_err(|error| RunError::ContextUnavailable(error.to_string()))
}

fn resolve_with(
    projects: &[ModelProject],
    request: &RunRequest,
    existing_project: Option<&Path>,
    uses_repository: bool,
    remembered: impl FnOnce(&GitHubRepoKey) -> Result<Option<PathBuf>, RunError>,
    remotes: impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
    exists: impl Fn(&Path) -> bool,
) -> Result<Target, RunError> {
    let project = request
        .project
        .as_deref()
        .map(|path| open_project(projects, path))
        .transpose()?;
    let existing = existing_project
        .map(|path| open_project(projects, path))
        .transpose()?;
    if let (Some(project), Some(existing)) = (project, existing)
        && existing.repository != project.repository
    {
        return Err(RunError::InvalidRequest(
            "The existing agent is in a different project".into(),
        ));
    }
    let subject = request.subject.as_ref();

    let (project, repository, remember) =
        if let Some(repository) = subject.and_then(|subject| subject.repository.clone()) {
            let repository = canonical(repository);
            if let Some(existing) = existing {
                // An existing agent can discuss an item in any repository.
                (existing, Some(repository), false)
            } else if let Some(project) = project
                && matches_repository(project, &repository, &remotes)?
            {
                (project, Some(repository), true)
            } else {
                let saved_path = remembered(&repository)?;
                let project = find_matching_project(
                    projects,
                    &repository,
                    saved_path.as_deref(),
                    project.map(|project| project.repository.as_path()),
                    &remotes,
                    &exists,
                )?;
                (project, Some(repository), false)
            }
        } else {
            let project = existing.or(project).ok_or(RunError::NoFocusedProject)?;
            let repository = if subject.is_some() || uses_repository {
                Some(infer_repository(project, &remotes)?)
            } else {
                None
            };
            (project, repository, false)
        };
    let subject = subject.map(|subject| Subject {
        repository: repository.clone(),
        ..subject.clone()
    });

    // Only the project the caller named: one found for a link elsewhere, or
    // an existing agent's, says nothing about where in it to work.
    let worktree = request
        .project
        .as_deref()
        .filter(|_| existing.is_none())
        .and_then(|selector| linked_worktree(selector, project));

    Ok(Target {
        project: project.clone(),
        worktree,
        repository,
        subject,
        remember,
    })
}

fn open_project<'a>(
    projects: &'a [ModelProject],
    selector: &Path,
) -> Result<&'a ModelProject, RunError> {
    if !selector.is_absolute() {
        return Err(RunError::InvalidRequest(
            "Use an absolute project path".into(),
        ));
    }
    if let Some(project) = projects
        .iter()
        .find(|project| project.repository == selector)
    {
        return Ok(project);
    }
    if let Some(path) = crate::project_location::place_among(selector, projects).project
        && let Some(project) = projects.iter().find(|project| project.repository == path)
    {
        return Ok(project);
    }
    Err(RunError::ProjectClosed {
        project: selector.to_path_buf(),
    })
}

/// The linked worktree of `project` that holds `selector`, from inside a
/// submodule or clone nested in it too.
fn linked_worktree(selector: &Path, project: &ModelProject) -> Option<PathBuf> {
    if project.kind != ProjectKind::Git || selector == project.repository {
        return None;
    }
    let mut selector = selector.to_path_buf();
    loop {
        let placed = crate::project_location::place_among(&selector, std::slice::from_ref(project));
        if placed.project.as_deref() != Some(&project.repository) {
            return None;
        }
        let checkout = placed.worktree?;
        // Refuses the checkout of a clone or submodule nested in the project.
        if let Ok(Some(linked)) =
            crate::workspace_model::canonical_checkout(&project.repository, &checkout)
        {
            return Some(linked);
        }
        selector = checkout.parent()?.to_path_buf();
    }
}

impl Target {
    /// The checkout it works in, which tells apart runs of a command that
    /// takes no pull request or issue.
    pub(super) fn place(&self) -> &Path {
        self.worktree.as_deref().unwrap_or(&self.project.repository)
    }

    /// Works in the linked worktree that has the pull request's `branch`, if
    /// one does, whichever checkout the caller is in. The main checkout is
    /// left out, where runs go when nothing says otherwise.
    pub(super) fn follow_branch(&mut self, branch: &str) {
        let project = &self.project.repository;
        let found = crate::workspace_model::linked_worktrees(project)
            .into_iter()
            .find(|checkout| {
                crate::workspace_model::checkout_branch(project, checkout).as_deref()
                    == Some(branch)
            });
        if found.is_some() {
            self.worktree = found;
        }
    }
}

fn find_matching_project<'a>(
    projects: &'a [ModelProject],
    repository: &GitHubRepoKey,
    remembered: Option<&Path>,
    mismatched: Option<&Path>,
    remotes: &impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
    exists: &impl Fn(&Path) -> bool,
) -> Result<&'a ModelProject, RunError> {
    let remembered = remembered.filter(|path| Some(*path) != mismatched);
    let remembered_project =
        remembered.and_then(|path| projects.iter().find(|project| project.repository == path));
    if let Some(project) = remembered_project
        && matches_repository(project, repository, remotes).unwrap_or(false)
    {
        return Ok(project);
    }
    let mut matching = Vec::new();
    let mut unread = None;
    for project in projects {
        if Some(project.repository.as_path()) == mismatched {
            continue;
        }
        match matches_repository(project, repository, remotes) {
            Ok(true) => matching.push(project),
            Ok(false) => {}
            // One whose folder is gone can't be where to run it.
            Err(_) if !exists(&project.repository) => {}
            // A broken checkout must not prevent commands in the other projects.
            Err(error) => unread = unread.or(Some((project, error))),
        }
    }
    match matching.as_slice() {
        [] => Err(match unread {
            // The project that couldn't be read may be the one asked for.
            Some((project, error)) => RunError::Unavailable(format!(
                "No open project is {}, but the remotes of {} couldn't be read: {}",
                repository.gh_selector(),
                crate::workspace_model::primary_checkout(&project.repository).display(),
                match error {
                    RunError::ContextUnavailable(reason) => reason,
                    error => error.to_string(),
                },
            )),
            None => RunError::UnknownRepository {
                repository: repository.clone(),
            },
        }),
        [project] => Ok(project),
        _ => Err(RunError::AmbiguousRepository {
            repository: repository.clone(),
            projects: matching
                .into_iter()
                .map(|project| project.repository.clone())
                .collect(),
        }),
    }
}

fn matches_repository(
    project: &ModelProject,
    repository: &GitHubRepoKey,
    remotes: &impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
) -> Result<bool, RunError> {
    if project.kind == ProjectKind::Folder {
        return Ok(false);
    }
    Ok(crate::github::remote_for_repository(&remotes(&project.repository)?, repository).is_some())
}

fn infer_repository(
    project: &ModelProject,
    remotes: &impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
) -> Result<GitHubRepoKey, RunError> {
    let remotes = if project.kind == ProjectKind::Git {
        remotes(&project.repository)?
    } else {
        Vec::new()
    };
    let github_remotes = || {
        remotes.iter().filter_map(|remote| {
            let key = remote
                .fetch_url
                .as_deref()
                .and_then(remote_repository_key)?;
            (key.host == "github.com" && key.port.is_none()).then_some((remote, key))
        })
    };
    // Respect the choice GitHub CLI already stores for a fork checkout: the
    // remote's own repository, or one it names that no remote has.
    let mut defaults =
        github_remotes().filter_map(|(remote, key)| match remote.gh_resolved.as_deref()? {
            "base" => Some(key),
            other => {
                let (owner, name) = other.split_once('/')?;
                GitHubRepoKey::new(key.host, key.port, owner, name).ok()
            }
        });
    if let Some(default) = defaults.next()
        && defaults.all(|other| other.same_repository(&default))
    {
        return Ok(canonical(default));
    }
    // Without one, a fork's pull requests and issues are its parent's, which
    // GitHub CLI names `upstream` and offers first.
    if let Some((_, upstream)) = github_remotes().find(|(remote, _)| remote.name == "upstream") {
        return Ok(canonical(upstream));
    }
    let mut repositories = github_remotes().map(|(_, key)| key);
    let repository = repositories.next().ok_or_else(|| {
        RunError::InvalidRequest(
            "This project has no GitHub remote. Use the complete pull request or issue URL".into(),
        )
    })?;
    if repositories.any(|other| !other.same_repository(&repository)) {
        return Err(RunError::InvalidRequest(
            "This project has several GitHub remotes. Use the complete pull request or issue URL"
                .into(),
        ));
    }
    Ok(canonical(repository))
}

fn canonical(mut repository: GitHubRepoKey) -> GitHubRepoKey {
    repository.owner.make_ascii_lowercase();
    repository.name.make_ascii_lowercase();
    repository
}

pub(super) fn fetch(subject: &Subject) -> Result<SubjectContext, RunError> {
    GitHubService::system("gh")
        .command_context(subject, &CancellationToken::new())
        .map_err(|error| RunError::ContextUnavailable(error.reported_detail()))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::commands::SubjectKind;
    use uuid::Uuid;

    /// [`super::resolve_with`] among projects whose folders all exist.
    fn resolve_with(
        projects: &[ModelProject],
        request: &RunRequest,
        existing_project: Option<&Path>,
        uses_repository: bool,
        remembered: impl FnOnce(&GitHubRepoKey) -> Result<Option<PathBuf>, RunError>,
        remotes: impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
    ) -> Result<Target, RunError> {
        super::resolve_with(
            projects,
            request,
            existing_project,
            uses_repository,
            remembered,
            remotes,
            |_| true,
        )
    }

    fn project(path: &str) -> ModelProject {
        ModelProject {
            repository: path.into(),
            name: path.into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        }
    }

    fn run(subject: Option<&str>, project: Option<&str>) -> RunRequest {
        RunRequest {
            command: Uuid::new_v4(),
            revision: 1,
            subject: subject
                .map(|subject| Subject::parse(SubjectKind::PullRequest, subject).unwrap()),
            input: None,
            project: project.map(PathBuf::from),
            agent: None,
            idempotency_key: Uuid::new_v4(),
            account: None,
        }
    }

    #[test]
    fn a_project_without_its_repository_has_no_remotes_of_the_one_around_it() {
        let directory = tempfile::tempdir().unwrap();
        let around = directory.path().canonicalize().unwrap();
        let folder = around.join("notes");
        std::fs::create_dir(&folder).unwrap();
        for (repository, name) in [(&around, "around"), (&folder, "notes")] {
            let url = format!("https://github.com/owner/{name}");
            for arguments in [
                &["init", "--quiet"][..],
                &["remote", "add", "origin", url.as_str()],
            ] {
                let status = std::process::Command::new("git")
                    .args(arguments)
                    .current_dir(repository)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        }
        let read = || {
            let git = RepositoryService::system("git");
            own_remotes(&git, &folder, &CancellationToken::new()).map(|remotes| {
                remotes
                    .into_iter()
                    .filter_map(|remote| remote.fetch_url)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(read().unwrap(), ["https://github.com/owner/notes"]);
        std::fs::remove_file(folder.join(".git/HEAD")).unwrap();
        assert!(matches!(read(), Err(RunError::ContextUnavailable(_))));
        std::fs::remove_dir_all(folder.join(".git")).unwrap();
        assert!(read().unwrap().is_empty());
    }

    fn fetch_remote(name: &str, url: &str) -> RemoteRecord {
        RemoteRecord {
            name: name.into(),
            fetch_url: Some(url.into()),
            push_url: None,
            gh_resolved: None,
        }
    }

    #[test]
    fn duplicate_remotes_offer_projects_and_a_valid_remembered_choice_skips_the_scan() {
        let projects = [project("/a"), project("/b"), project("/c"), project("/d")];
        let read = RefCell::new(Vec::new());
        let remotes = |project: &Path| {
            read.borrow_mut().push(project.to_path_buf());
            match project.to_str().unwrap() {
                "/a" => Ok(vec![fetch_remote(
                    "origin",
                    "git@github.com:OWNER/repo.git",
                )]),
                "/b" => Ok(vec![fetch_remote(
                    "upstream",
                    "https://github.com/owner/Repo",
                )]),
                "/c" => Err(RunError::ContextUnavailable("unreadable Git config".into())),
                _ => Ok(vec![fetch_remote("origin", "https://github.com/fork/repo")]),
            }
        };
        let mut request = run(Some("https://github.com/owner/repo/pull/7"), None);
        assert!(matches!(
            resolve_with(&projects, &request, None, false, |_| Ok(None), remotes),
            Err(RunError::AmbiguousRepository { projects, .. }) if projects == [PathBuf::from("/a"), PathBuf::from("/b")]
        ));
        request.project = Some("/b".into());
        let chosen = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            remotes,
        )
        .unwrap();
        assert!(chosen.remember);
        request.project = None;
        read.borrow_mut().clear();
        let chosen = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| Ok(Some("/b".into())),
            remotes,
        )
        .unwrap();
        assert_eq!(chosen.project.repository, Path::new("/b"));
        assert!(!chosen.remember);
        assert_eq!(*read.borrow(), [PathBuf::from("/b")]);
        assert!(matches!(
            resolve_with(
                &projects,
                &request,
                None,
                false,
                |_| Ok(Some("/d".into())),
                remotes
            ),
            Err(RunError::AmbiguousRepository { .. })
        ));
    }

    #[test]
    fn subject_url_chooses_a_matching_project_over_a_mismatched_selection() {
        let projects = [project("/selected"), project("/matched")];
        let request = run(
            Some("https://github.com/owner/repo/pull/7"),
            Some("/selected"),
        );
        let read = RefCell::new(Vec::new());
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |repository| {
                assert_eq!(
                    (repository.owner.as_str(), repository.name.as_str()),
                    ("owner", "repo")
                );
                Ok(Some("/selected".into()))
            },
            |project| {
                read.borrow_mut().push(project.to_path_buf());
                let url = if project == Path::new("/matched") {
                    "https://github.com/owner/repo"
                } else {
                    "https://github.com/unrelated/repo"
                };
                Ok(vec![fetch_remote("origin", url)])
            },
        )
        .unwrap();
        assert_eq!(target.project.repository, Path::new("/matched"));
        assert!(!target.remember);
        assert_eq!(
            *read.borrow(),
            [PathBuf::from("/selected"), PathBuf::from("/matched")]
        );
    }

    #[test]
    fn numbers_require_one_repository_and_a_selected_project() {
        let projects = [project("/focus")];
        let request = run(Some("7"), Some("/focus"));
        let remote = fetch_remote("origin", "git@github.com:OWNER/Repo.git");
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| Ok(vec![remote.clone()]),
        )
        .unwrap();
        assert_eq!(
            target.subject.unwrap().url().unwrap(),
            "https://github.com/owner/repo/pull/7"
        );
        assert!(!target.remember);
        let error = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| {
                Ok(vec![
                    remote.clone(),
                    fetch_remote("colleague", "https://github.com/another/repo"),
                ])
            },
        );
        assert!(matches!(error, Err(RunError::InvalidRequest(_))));
        let upstream = fetch_remote("upstream", "https://github.com/another/repo");
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| Ok(vec![remote.clone(), upstream.clone()]),
        )
        .unwrap();
        assert_eq!(
            target.subject.unwrap().url().unwrap(),
            "https://github.com/another/repo/pull/7"
        );
        // GitHub CLI's own choice comes before the remote's name.
        let mut remote = remote;
        remote.gh_resolved = Some("base".into());
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| Ok(vec![remote.clone(), upstream.clone()]),
        )
        .unwrap();
        assert_eq!(
            target.subject.unwrap().url().unwrap(),
            "https://github.com/owner/repo/pull/7"
        );
        // Which may be a repository that no remote has.
        remote.gh_resolved = Some("parent/repo".into());
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| Ok(vec![remote.clone(), upstream.clone()]),
        )
        .unwrap();
        assert_eq!(
            target.subject.unwrap().url().unwrap(),
            "https://github.com/parent/repo/pull/7"
        );
        let request = run(Some("7"), None);
        assert!(matches!(
            resolve_with(
                &projects,
                &request,
                None,
                false,
                |_| unreachable!(),
                |_| unreachable!()
            ),
            Err(RunError::NoFocusedProject)
        ));
    }

    #[test]
    fn unknown_repository_and_closed_project_are_different_errors() {
        let projects = [project("/open")];
        let request = run(Some("https://github.com/owner/repo/pull/7"), None);
        assert!(matches!(
            resolve_with(&projects, &request, None, false, |_| Ok(None), |_| Ok(vec![])),
            Err(RunError::UnknownRepository { repository }) if repository.owner == "owner" && repository.name == "repo"
        ));
        // The project that can't be read may be the one asked for.
        let error = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| Ok(None),
            |_| Err(RunError::ContextUnavailable("bad config line 3".into())),
        );
        assert!(matches!(&error, Err(RunError::Unavailable(reason))
                if reason.contains("/open") && reason.ends_with(": bad config line 3")),);
        // One whose folder is gone can't be: the way forward is to open one.
        assert!(matches!(
            super::resolve_with(
                &projects,
                &request,
                None,
                false,
                |_| Ok(None),
                |_| Err(RunError::ContextUnavailable("no such directory".into())),
                |_| false,
            ),
            Err(RunError::UnknownRepository { .. })
        ));
        let request = run(None, Some("/closed"));
        assert!(matches!(
            resolve_with(&projects, &request, None, false, |_| unreachable!(), |_| unreachable!()),
            Err(RunError::ProjectClosed { project }) if project == Path::new("/closed")
        ));
    }

    #[test]
    fn focus_and_existing_agent_do_not_scan_unrelated_projects() {
        let projects = [project("/focus"), project("/agent")];
        let request = run(None, Some("/focus"));
        let target = resolve_with(
            &projects,
            &request,
            None,
            false,
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(target.project.repository, Path::new("/focus"));
        let request = run(Some("https://github.com/owner/repo/pull/7"), None);
        let target = resolve_with(
            &projects,
            &request,
            Some(Path::new("/agent")),
            false,
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(target.project.repository, Path::new("/agent"));
        assert_eq!(target.subject.unwrap().number, 7);
        assert!(!target.remember);
    }

    #[test]
    fn a_new_agent_starts_in_the_worktree_it_is_about() {
        let checkouts = crate::workspace_model::CheckoutFixture::new();
        let main = ModelProject {
            repository: checkouts.repository.clone(),
            ..project("/ignored")
        };
        let projects = [main];
        let from = |directory: &Path, subject: Option<&str>| {
            let directory = directory.to_str().unwrap();
            resolve_with(
                &projects,
                &run(subject, Some(directory)),
                None,
                false,
                |_| Ok(None),
                |_| Ok(vec![fetch_remote("origin", "https://github.com/x/y.git")]),
            )
            .unwrap()
        };
        let inside = checkouts.linked.join("inside");
        std::fs::create_dir(&inside).unwrap();
        let nested = checkouts.linked.join("nested");
        let made = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&nested)
            .status()
            .unwrap();
        assert!(made.success());
        for directory in [&checkouts.linked, &inside, &nested] {
            let target = from(directory, None);
            assert_eq!(target.project.repository, checkouts.repository);
            assert_eq!(target.place(), checkouts.linked);
        }
        for directory in [&checkouts.repository, &checkouts.main] {
            assert_eq!(from(directory, None).place(), checkouts.repository);
        }

        // On a pull request, where its branch is rather than where it was
        // asked for, and there when its branch has no worktree.
        let mut target = from(&checkouts.main, Some("48"));
        target.follow_branch("feature");
        assert_eq!(target.place(), checkouts.linked);
        let mut target = from(&checkouts.linked, Some("48"));
        target.follow_branch("main");
        assert_eq!(target.place(), checkouts.linked);

        // An existing agent keeps the directory it has.
        let target = resolve_with(
            &projects,
            &run(None, checkouts.linked.to_str()),
            Some(&checkouts.repository),
            false,
            |_| Ok(None),
            |_| Ok(Vec::new()),
        )
        .unwrap();
        assert_eq!(target.worktree, None);
    }
}
