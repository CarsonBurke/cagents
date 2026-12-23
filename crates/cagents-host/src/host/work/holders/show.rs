//! One pull request or card at a time: what it is, who holds it, and who else
//! worked on it.

use super::{
    super::{Handle, acts::home, conversations::Described, now_unix_ms},
    lookup::{Known, Names, Sessions},
};
use crate::{
    github::GitHubService,
    github_identity::GitHubRepoKey,
    host::state::SharedHost,
    pull_request_signals::PullRequestKeyOrd,
    repository::{ProcessExecutor, RepositoryService, ValidatedBranchName},
    work::{
        Board, Forge, Item, ItemKey, PullRequestState, Scope,
        show::{Asked, Occupant, Place, PullRequest, Shown, Subject, Unopened},
    },
    workspace_model::primary_checkout,
};
use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

/// How long after GitHub listed a pull request as open it is still said to
/// be, without asking about it alone. One that merged or closed stays so.
const LISTED_FOR_MS: u64 = 60 * 1000;

/// What to show of a project.
#[derive(Clone, Copy)]
enum Wanted<'a> {
    PullRequest(u64),
    Card(&'a Item),
    /// A branch without a card.
    Branch(&'a str),
}

impl Handle {
    /// What `asked` names and who worked on it. It may wait for a project's
    /// first scan and for GitHub, and it takes the host's lock.
    pub(in crate::host) fn show(&self, host: &SharedHost, asked: &Asked) -> Result<Shown, String> {
        self.show_from(host, asked, &GitHubService::system("gh"))
    }

    pub(super) fn show_from<E: ProcessExecutor>(
        &self,
        host: &SharedHost,
        Asked { scope, subject }: &Asked,
        gh: &GitHubService<E>,
    ) -> Result<Shown, String> {
        match subject {
            Subject::PullRequest {
                repository: Some(repository),
                number,
            } => match self.project_of(host, scope, repository, *number)? {
                Some(project) => self.show_numbered(host, &project, *number, gh),
                None => self.show_elsewhere(host, repository, *number, gh),
            },
            Subject::PullRequest {
                repository: None,
                number,
            } => {
                let project = self.only_project(host, scope)?;
                self.show_numbered(host, &project, *number, gh)
            }
            Subject::Card(name) => self.show_card(host, scope, name, gh),
        }
    }

    /// The project of `scope` whose pull requests are `repository`'s. Of
    /// several clones, the one with a card for `number`.
    fn project_of(
        &self,
        host: &SharedHost,
        scope: &Scope,
        repository: &GitHubRepoKey,
        number: u64,
    ) -> Result<Option<PathBuf>, String> {
        let (mut projects, known) = self.known(host, scope)?;
        projects.retain(|project| {
            known
                .get(&project.repository)
                .and_then(|known| known.snapshot.as_ref())
                .is_some_and(|snapshot| snapshot.repository.same_repository(repository))
        });
        if projects.len() > 1 {
            let board = self.assemble(host, &projects);
            if let Some(item) = card_of(&board, number) {
                return Ok(Some(item.project.clone()));
            }
        }
        Ok(projects
            .into_iter()
            .next()
            .map(|project| project.repository))
    }

    /// The project a pull request is in that only its number was given of.
    fn only_project(&self, host: &SharedHost, scope: &Scope) -> Result<PathBuf, String> {
        let mut projects = self.resolve(host, scope)?;
        match projects.len() {
            1 => Ok(projects.remove(0).repository),
            0 => Err("No Git project is open".to_owned()),
            _ => Err(
                "A number alone doesn't say which project's pull request it is; run this in the project, name the project with --project, or give the pull request's URL"
                    .to_owned(),
            ),
        }
    }

    fn show_numbered<E: ProcessExecutor>(
        &self,
        host: &SharedHost,
        project: &Path,
        number: u64,
        gh: &GitHubService<E>,
    ) -> Result<Shown, String> {
        let scope = Scope::Project(project.to_owned());
        let (_, known) = self.known(host, &scope)?;
        // Until GitHub was asked once, nothing says whose pull request it is.
        let unread = known
            .get(project)
            .is_none_or(|known| known.snapshot.is_none() && known.forge == Forge::Pending);
        let board = if unread {
            self.board(host, &scope, true)?
        } else {
            self.glance(host, &scope)?
        };
        self.show_in(host, &board, project, Wanted::PullRequest(number), gh)
    }

    fn show_card<E: ProcessExecutor>(
        &self,
        host: &SharedHost,
        scope: &Scope,
        name: &str,
        gh: &GitHubService<E>,
    ) -> Result<Shown, String> {
        let board = self.glance(host, scope)?;
        let missing = match Self::card(&board, name) {
            Ok(item) => {
                return self.show_in(host, &board, &item.project, Wanted::Card(&item), gh);
            }
            Err(missing) => missing,
        };
        // The branch may be gone since its pull request merged, or have
        // neither a pull request nor a worktree.
        let [project] = board.projects.as_slice() else {
            return Err(format!(
                "{missing}; if its branch is gone, name its project with --project"
            ));
        };
        let shown = self.show_in(host, &board, &project.repository, Wanted::Branch(name), gh)?;
        if shown.pull_request.is_none() && shown.holder.is_none() && shown.others.is_empty() {
            return Err(missing);
        }
        Ok(shown)
    }

    fn show_in<E: ProcessExecutor>(
        &self,
        host: &SharedHost,
        board: &Board,
        project: &Path,
        wanted: Wanted<'_>,
        gh: &GitHubService<E>,
    ) -> Result<Shown, String> {
        let closed = || format!("No open project is at {}", project.display());
        let place = board
            .projects
            .iter()
            .find(|known| known.repository == project)
            .ok_or_else(closed)?;
        let (_, mut known) = self.known(host, &Scope::Project(project.to_owned()))?;
        let known = known.remove(project).ok_or_else(closed)?;
        let (item, number) = match wanted {
            Wanted::PullRequest(number) => (card_of(board, number), Some(number)),
            Wanted::Card(item) => (Some(item), number_of(item)),
            Wanted::Branch(name) => {
                let listed = known
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.for_branch(name, None));
                (None, listed.map(|listed| listed.number))
            }
        };
        let described = match number {
            Some(number) => self.described(&known, number, gh),
            None => Described {
                error: known.unread(),
                ..Described::default()
            },
        };
        let branch = match wanted {
            Wanted::Branch(name) => Some(name.to_owned()),
            _ => item
                .and_then(|item| item.branch.clone())
                .or_else(|| described.branch.clone()),
        };
        let names = project
            .to_str()
            .map(|project| {
                Names::of(
                    project,
                    &known,
                    number,
                    branch.as_deref(),
                    described.head.as_ref(),
                )
            })
            .unwrap_or_default();
        // A card is also what its branch has become since.
        let names = match wanted {
            Wanted::PullRequest(_) => names.until(described.finished_at_unix_ms),
            Wanted::Card(_) | Wanted::Branch(_) => names,
        };
        let mut shown = self.with_contributors(
            host,
            &names,
            Shown {
                project: Some(Place {
                    repository: place.repository.clone(),
                    name: place.name.clone(),
                    root: place.root.clone(),
                }),
                branch,
                worktree: item
                    .and_then(|item| item.worktree.as_ref())
                    .map(|worktree| worktree.path.clone()),
                column: item.map(|item| item.column),
                ..of_pull_request(number, described)
            },
        )?;
        if let Some(item) = item {
            shown.present = present(host, item, &shown)?;
            shown.unopened = (known.forge != Forge::NotGitHub)
                .then(|| unopened(item, shown.pull_request.as_ref()))
                .flatten()
                .map(|unopened| Unopened {
                    repository: (known.snapshot.as_ref()).map(|it| it.repository.clone()),
                    pushed_to: self.pushed_to(item),
                    ..unopened
                });
        }
        match (wanted, &known.snapshot) {
            (Wanted::PullRequest(number), _) if known.forge == Forge::NotGitHub => Err(format!(
                "{} has no GitHub remote, so it has no pull request #{number}",
                place.name
            )),
            (Wanted::PullRequest(number), Some(snapshot)) => {
                existing(shown, &snapshot.repository, number)
            }
            _ => Ok(shown),
        }
    }

    /// A pull request of a repository that no project in scope is of.
    fn show_elsewhere<E: ProcessExecutor>(
        &self,
        host: &SharedHost,
        repository: &GitHubRepoKey,
        number: u64,
        gh: &GitHubService<E>,
    ) -> Result<Shown, String> {
        let described = self.describe(gh, &key(repository, number));
        let head = described.head.as_ref().zip(described.branch.as_deref());
        let names = Names::elsewhere(repository, number, head).until(described.finished_at_unix_ms);
        let shown = self.with_contributors(
            host,
            &names,
            Shown {
                branch: described.branch.clone(),
                ..of_pull_request(Some(number), described)
            },
        )?;
        existing(shown, repository, number)
    }

    /// Pull request `number` of a project as the project's listing has it,
    /// or as GitHub says when the listing lacks it or may be behind.
    fn described<E: ProcessExecutor>(
        &self,
        known: &Known,
        number: u64,
        gh: &GitHubService<E>,
    ) -> Described {
        let Some(snapshot) = &known.snapshot else {
            return Described {
                error: known.unread(),
                ..Described::default()
            };
        };
        let listed = known.listed().find(|listed| listed.number == number);
        // One found by its branch is read on its own, less often than the
        // listing.
        let read_at_unix_ms = match listed.filter(|listed| snapshot.is_other(listed)) {
            Some(other) => snapshot.read_of(other).map(|read| read.at_unix_ms),
            None => match known.forge {
                Forge::Synced { at_unix_ms, .. } => Some(at_unix_ms),
                _ => None,
            },
        };
        let current =
            read_at_unix_ms.is_some_and(|at| now_unix_ms().saturating_sub(at) < LISTED_FOR_MS);
        if let Some(listed) = listed
            && (current || listed.state.0 != "OPEN")
        {
            return listed.into();
        }
        let asked = self.describe(gh, &key(&snapshot.repository, number));
        match listed {
            Some(listed) if asked.pull_request.is_none() => Described {
                error: asked.error,
                ..listed.into()
            },
            _ => asked,
        }
    }

    /// The repository on GitHub that the branch of `item` is pushed to. It
    /// runs Git.
    fn pushed_to(&self, item: &Item) -> Option<GitHubRepoKey> {
        let directory = match &item.worktree {
            Some(worktree) => worktree.path.as_path(),
            None => primary_checkout(&item.project),
        };
        let branch = ValidatedBranchName::parse(item.branch.as_deref()?).ok()?;
        let git = RepositoryService::system("git");
        let (_, home) = home(directory, &branch, &git, &self.0.cancellation).ok()?;
        Some(home)
    }

    fn with_contributors(
        &self,
        host: &SharedHost,
        names: &Names,
        shown: Shown,
    ) -> Result<Shown, String> {
        let mut contributors = self
            .worked_on(host, std::iter::once(names))?
            .pop()
            .unwrap_or_default();
        let held = contributors
            .first()
            .is_some_and(|contributor| contributor.relation.holds());
        Ok(Shown {
            holder: held.then(|| contributors.remove(0)),
            others: contributors,
            reading: self.0.holders.reading.load(Ordering::Acquire),
            ..shown
        })
    }
}

impl Known {
    /// Why what GitHub lists for the project may be missing or old.
    fn unread(&self) -> Option<String> {
        match &self.forge {
            Forge::Pending => Some("it has not answered yet".to_owned()),
            Forge::NotGitHub => None,
            Forge::Unavailable { reason } => Some(reason.clone()),
            Forge::Synced { error, .. } => error.clone(),
        }
    }
}

fn key(repository: &GitHubRepoKey, number: u64) -> PullRequestKeyOrd {
    PullRequestKeyOrd {
        repository: repository.into(),
        number,
    }
}

fn number_of(item: &Item) -> Option<u64> {
    item.pull_request
        .as_ref()
        .map(|pull_request| pull_request.number)
}

/// The card of pull request `number`: its branch's, rather than that of a
/// second checkout.
fn card_of(board: &Board, number: u64) -> Option<&Item> {
    board
        .items
        .iter()
        .filter(|item| number_of(item) == Some(number))
        .min_by_key(|item| matches!(item.key, ItemKey::Worktree(_)))
}

fn of_pull_request(number: Option<u64>, described: Described) -> Shown {
    Shown {
        pull_request: number.map(|number| match &described.pull_request {
            Some(known) => PullRequest {
                into: described.into.clone(),
                ..known.into()
            },
            None => PullRequest::numbered(number),
        }),
        forge_error: described.error,
        ..Shown::default()
    }
}

/// What of the branch of `item` the pull request `shown` does not have, unless
/// that is still open.
fn unopened(item: &Item, shown: Option<&PullRequest>) -> Option<Unopened> {
    let ItemKey::Branch(_) = item.key else {
        return None;
    };
    let is_over = shown.is_none_or(|pull_request| {
        !matches!(pull_request.state, None | Some(PullRequestState::Open))
    });
    let is_merged = item.pull_request.as_ref().is_some_and(|pull_request| {
        pull_request.state == PullRequestState::Merged && pull_request.contains_local_head
    });
    let comparison = (item.comparison.as_ref()).filter(|it| it.ahead > 0)?;
    if !is_over || is_merged {
        return None;
    }
    // Compared with a remote's branch where there is one.
    let base = comparison.base.as_str();
    Some(Unopened {
        head: item.head.as_ref()?.oid.clone(),
        into: base.split_once('/').map_or(base, |(_, it)| it).to_owned(),
        repository: None,
        pushed_to: None,
        commits: comparison.ahead,
        uncommitted: item.dirty.as_ref().map_or(0, |dirty| dirty.paths),
    })
}

/// The agents in the worktree of `item` that aren't known to have worked on
/// it: one may have only begun, or changed files with a script.
fn present(host: &SharedHost, item: &Item, shown: &Shown) -> Result<Vec<Occupant>, String> {
    let agents = item
        .sessions
        .iter()
        .filter(|session| session.provider.is_some())
        .map(|session| session.id)
        .collect::<Vec<_>>();
    if agents.is_empty() {
        return Ok(Vec::new());
    }
    let sessions = Sessions::read(host)?;
    Ok(agents
        .into_iter()
        .filter_map(|agent| sessions.occupant(agent))
        .filter(|occupant| {
            !shown
                .holder
                .iter()
                .chain(&shown.others)
                .any(|contributor| contributor.lineage == occupant.lineage)
        })
        .collect())
}

/// `shown`, unless GitHub shows no such pull request and nobody is known to
/// have worked on it either.
fn existing(shown: Shown, repository: &GitHubRepoKey, number: u64) -> Result<Shown, String> {
    let described = shown
        .pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.state.is_some());
    if described
        || shown.forge_error.is_some()
        || shown.holder.is_some()
        || !shown.others.is_empty()
    {
        return Ok(shown);
    }
    Err(format!(
        "GitHub shows no pull request #{number} in {}/{}, which may be mistyped, renamed or private",
        repository.owner, repository.name
    ))
}

#[cfg(test)]
mod tests;
