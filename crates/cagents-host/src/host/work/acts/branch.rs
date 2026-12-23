//! A branch that is to have a pull request: where it is pushed to, what its
//! pull request says, and the push.

use std::path::{Path, PathBuf};

use crate::{
    github::{GitHubError, GitHubService, PullRequest, remote_repository_key},
    github_identity::GitHubRepoKey,
    process::{CancellationToken, ProcessExecutor},
    repository::{
        MutationFailure, Oid, PushOutcome, RepositoryError, RepositoryService, ValidatedBranchName,
    },
    workspace_model::primary_checkout,
};

/// The newest commits a pull request's text is made from.
const MAX_COMMITS: usize = 100;
/// GitHub takes 256 characters.
const MAX_TITLE_CHARS: usize = 250;
/// GitHub takes 65536 characters.
const MAX_BODY_BYTES: usize = 60_000;

/// Where a branch goes, and through which remote.
#[derive(Debug)]
pub(super) struct Branch {
    name: ValidatedBranchName,
    /// The repository its pull request is in.
    pub(super) base: GitHubRepoKey,
    /// The branch it goes into.
    into: String,
    /// The repository it is pushed to, which may be a fork.
    home: GitHubRepoKey,
    /// Where Git runs, so that the repository's hooks find its files.
    directory: PathBuf,
    remote: String,
    /// What this computer last knew of the branch it goes into, if anything.
    known_base: Option<String>,
}

/// What came of a push that wasn't refused.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Pushed {
    Done,
    /// It may have been, and why that isn't known.
    Unsure(String),
}

/// What a pull request says.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Text {
    pub(super) title: String,
    pub(super) body: String,
}

impl Branch {
    pub(super) fn of<E: ProcessExecutor, G: ProcessExecutor>(
        project: &Path,
        name: &str,
        into: &str,
        gh: &GitHubService<E>,
        git: &RepositoryService<G>,
        cancellation: &CancellationToken,
    ) -> Result<Self, String> {
        let parse =
            |name: &str| ValidatedBranchName::parse(name).map_err(|error| error.to_string());
        let name = parse(name)?;
        parse(into)?;
        let directory = directory(project, &name, git, cancellation)?;
        let (remote, home) = home(&directory, &name, git, cancellation)?;
        let remotes = git.remotes(&directory, cancellation).map_err(why)?;
        let base = gh
            .resolve_repository(&directory, &remotes, cancellation)
            .map_err(|error| error.reported_detail())?;
        if home.same_repository(&base) && name.as_str() == into {
            return Err(format!("it is {into} itself"));
        }
        let known_base = remotes
            .iter()
            .find(|remote| {
                (remote.fetch_url.as_deref())
                    .and_then(remote_repository_key)
                    .is_some_and(|key| key.same_repository(&base))
            })
            .map(|remote| format!("refs/remotes/{}/{into}", remote.name));
        Ok(Self {
            name,
            base,
            into: into.to_owned(),
            home,
            directory,
            remote,
            known_base,
        })
    }

    /// Refuses unless it goes where the person was shown: into a branch of
    /// `repository`, by a push to `pushed_to`.
    pub(super) fn goes(
        &self,
        repository: &GitHubRepoKey,
        pushed_to: &GitHubRepoKey,
    ) -> Result<(), String> {
        let named = |key: &GitHubRepoKey| format!("{}/{}", key.owner, key.name);
        if !self.base.same_repository(repository) {
            return Err(format!(
                "it would be in {} by now, not {}",
                named(&self.base),
                named(repository)
            ));
        }
        if !self.home.same_repository(pushed_to) {
            return Err(format!(
                "it would be pushed to {} by now, not {}",
                named(&self.home),
                named(pushed_to)
            ));
        }
        Ok(())
    }

    /// Its name as the repository it goes into knows it.
    pub(super) fn selector(&self) -> String {
        if self.home.same_repository(&self.base) {
            self.name.as_str().to_owned()
        } else {
            format!("{}:{}", self.home.owner, self.name.as_str())
        }
    }

    /// The open pull requests it has, whichever branch each goes into.
    pub(super) fn open_pull_requests<E: ProcessExecutor>(
        &self,
        gh: &GitHubService<E>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        gh.open_from_branch(&self.base, &self.home, self.name.as_str(), cancellation)
    }

    /// What its pull request says, from the commits it brings, once it is
    /// sure that `head` is still its last.
    pub(super) fn text<G: ProcessExecutor>(
        &self,
        head: &str,
        git: &RepositoryService<G>,
        cancellation: &CancellationToken,
    ) -> Result<Text, String> {
        match self.tip(&self.name.full_ref(), git, cancellation)? {
            None => return Err("the branch is gone".into()),
            Some(tip) if tip != head => {
                return Err("it has other commits by now, which you haven't seen yet".into());
            }
            Some(_) => {}
        }
        let base = match &self.known_base {
            Some(base) => self.tip(base, git, cancellation)?,
            None => None,
        };
        // Without its base, nothing says which commits are its own.
        let (range, count) = match base {
            Some(base) => (format!("{base}..{head}"), MAX_COMMITS),
            None => (head.to_owned(), 1),
        };
        let log = git
            .query(
                &self.directory,
                [
                    "log",
                    "-z",
                    "--reverse",
                    "--no-merges",
                    "--no-show-signature",
                    "--format=%B",
                    &format!("--max-count={count}"),
                    "--end-of-options",
                    &range,
                ],
            )
            .run(cancellation)
            .map_err(|failure| failure.reported_detail())?;
        let log = String::from_utf8_lossy(&log.stdout);
        let messages: Vec<&str> = log.split('\0').filter(|it| !it.trim().is_empty()).collect();
        if messages.is_empty() && !self.has_commits(&range, git, cancellation)? {
            return Err(format!("{} already has all of it", self.into));
        }
        Ok(text(self.name.as_str(), &messages))
    }

    fn has_commits<G: ProcessExecutor>(
        &self,
        range: &str,
        git: &RepositoryService<G>,
        cancellation: &CancellationToken,
    ) -> Result<bool, String> {
        let commits = git
            .query(
                &self.directory,
                ["rev-list", "--max-count=1", "--end-of-options", range],
            )
            .run(cancellation)
            .map_err(|failure| failure.reported_detail())?;
        Ok(!commits.stdout.trim_ascii().is_empty())
    }

    /// The full ID of the commit that `reference` names.
    fn tip<G: ProcessExecutor>(
        &self,
        reference: &str,
        git: &RepositoryService<G>,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, String> {
        let commit = format!("{reference}^{{commit}}");
        let output = git
            .query(
                &self.directory,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &commit,
                ],
            )
            .matching(cancellation)
            .map_err(|failure| failure.reported_detail())?;
        Ok(output.map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    }

    /// Pushes `head` and nothing later. An error says why nothing was.
    pub(super) fn push<G: ProcessExecutor>(
        &self,
        head: &str,
        git: &RepositoryService<G>,
        cancellation: &CancellationToken,
    ) -> Result<Pushed, String> {
        let head = Oid::parse_object(head).map_err(|error| error.to_string())?;
        let pushed = git
            .publish_commit(
                &self.directory,
                &self.remote,
                &self.name,
                &head,
                cancellation,
            )
            .map_err(why)?;
        match pushed {
            PushOutcome::Pushed { .. } => Ok(Pushed::Done),
            // Git says so of a branch that has commits this one lacks.
            PushOutcome::NotPushed {
                failure: MutationFailure::Process(process),
            } if is_behind(&process.stdout) => Err(format!(
                "{} has commits on this branch that you haven't seen yet",
                self.remote
            )),
            PushOutcome::NotPushed { failure } => Err(described(&failure)),
            PushOutcome::OutcomeUnknown { failure } => Ok(Pushed::Unsure(described(&failure))),
        }
    }
}

/// The remote that `branch` is pushed to, and the repository that is.
pub(in crate::host::work) fn home<G: ProcessExecutor>(
    directory: &Path,
    branch: &ValidatedBranchName,
    git: &RepositoryService<G>,
    cancellation: &CancellationToken,
) -> Result<(String, GitHubRepoKey), String> {
    let remote = git
        .branch_remote(directory, branch, cancellation)
        .map_err(why)?
        .ok_or("its project has no remote to push it to")?;
    let home = (remote.push_url.as_deref().or(remote.fetch_url.as_deref()))
        .and_then(remote_repository_key)
        .ok_or_else(|| format!("{} is not on GitHub", remote.name))?;
    Ok((remote.name, home))
}

/// The worktree that has `branch` checked out, or else the project's checkout.
fn directory<G: ProcessExecutor>(
    project: &Path,
    branch: &ValidatedBranchName,
    git: &RepositoryService<G>,
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    let checkout = primary_checkout(project);
    if !checkout.is_dir() {
        return Err("its project is gone".into());
    }
    let worktrees = git.list_worktrees(checkout, cancellation).map_err(why)?;
    let branch = branch.full_ref();
    let its_own = worktrees
        .into_iter()
        .find(|it| it.branch.as_deref() == Some(branch.as_str()) && it.path.is_dir());
    Ok(its_own.map_or_else(|| checkout.to_owned(), |worktree| worktree.path))
}

/// Whether a push was refused as it would have dropped commits.
fn is_behind(output: &[u8]) -> bool {
    String::from_utf8_lossy(output)
        .lines()
        .any(|line| line.starts_with('!') && line.contains("\t[rejected]"))
}

fn why(error: RepositoryError) -> String {
    match error {
        RepositoryError::Process(failure) => failure.reported_detail(),
        other => other.to_string(),
    }
}

fn described(failure: &MutationFailure) -> String {
    match failure {
        MutationFailure::Process(failure) => failure.reported_detail(),
        other => other.to_string(),
    }
}

/// The first commit names what a branch is for, and the others are listed.
fn text(branch: &str, messages: &[&str]) -> Text {
    let split = |message: &str| {
        let (subject, body) = message.trim().split_once('\n').unwrap_or((message, ""));
        (subject.trim().to_owned(), body.trim().to_owned())
    };
    let (subject, mut body) = match messages {
        [] => (branch.to_owned(), String::new()),
        [one] => split(one),
        [first, ..] => {
            let subjects: Vec<_> = messages
                .iter()
                .map(|message| format!("- {}", split(message).0))
                .collect();
            (split(first).0, subjects.join("\n"))
        }
    };
    let mut title: String = subject
        .chars()
        .map(|it| if it.is_control() { ' ' } else { it })
        .collect();
    if let Some((end, _)) = title.char_indices().nth(MAX_TITLE_CHARS) {
        title.truncate(end);
        title.push('…');
    }
    body.truncate(body.floor_char_boundary(MAX_BODY_BYTES));
    Text { title, body }
}

#[cfg(test)]
mod tests;
