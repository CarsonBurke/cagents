use std::path::{Path, PathBuf};

use crate::{
    commands::{RunError, RunRequest, Subject, UntrustedContext},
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
        |project| {
            git.remotes(project, &cancellation)
                .map_err(|error| RunError::ContextUnavailable(error.to_string()))
        },
    )
}

fn resolve_with(
    projects: &[ModelProject],
    request: &RunRequest,
    existing_project: Option<&Path>,
    uses_repository: bool,
    remembered: impl FnOnce(&GitHubRepoKey) -> Result<Option<PathBuf>, RunError>,
    remotes: impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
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

    Ok(Target {
        project: project.clone(),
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

fn find_matching_project<'a>(
    projects: &'a [ModelProject],
    repository: &GitHubRepoKey,
    remembered: Option<&Path>,
    mismatched: Option<&Path>,
    remotes: &impl Fn(&Path) -> Result<Vec<RemoteRecord>, RunError>,
) -> Result<&'a ModelProject, RunError> {
    let remembered = remembered.filter(|path| Some(*path) != mismatched);
    let remembered_project =
        remembered.and_then(|path| projects.iter().find(|project| project.repository == path));
    if let Some(project) = remembered_project
        && matches_repository(project, repository, remotes).unwrap_or(false)
    {
        return Ok(project);
    }
    let matching: Vec<_> = projects
        .iter()
        .filter(|project| {
            // A broken checkout must not prevent commands in the other projects.
            Some(project.repository.as_path()) != mismatched
                && !remembered.is_some_and(|path| path == project.repository)
                && matches_repository(project, repository, remotes).unwrap_or(false)
        })
        .collect();
    match matching.as_slice() {
        [] => Err(RunError::UnknownRepository {
            repository: repository.clone(),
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
    // Respect the choice GitHub CLI already stores for a fork checkout.
    let mut defaults =
        github_remotes().filter(|(remote, _)| remote.gh_resolved.as_deref() == Some("base"));
    if let Some((_, default)) = defaults.next()
        && defaults.all(|(_, other)| other.same_repository(&default))
    {
        return Ok(canonical(default));
    }
    let mut repositories = github_remotes().map(|(_, key)| key);
    let repository = repositories.next().ok_or_else(|| {
        RunError::InvalidRequest("This project has no github.com fetch remote".into())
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

pub(super) fn fetch(subject: &Subject) -> Result<UntrustedContext, RunError> {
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
                    fetch_remote("upstream", "https://github.com/another/repo"),
                ])
            },
        );
        assert!(matches!(error, Err(RunError::InvalidRequest(_))));
        let mut upstream = fetch_remote("upstream", "https://github.com/another/repo");
        upstream.gh_resolved = Some("base".into());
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
}
