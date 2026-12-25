//! Saving in a snapshot what would go with a worktree. The removals of the
//! daemon's work board and the device service's own share this.
use crate::{
    process::{
        CancellationToken, CommandSpec, DEFAULT_STDERR_LIMIT, ProcessExecutor, ProcessFailure,
        ProcessFailureKind, ProcessOutput, SystemProcessExecutor,
    },
    repository::{MAX_FILE_INVENTORY_OUTPUT_BYTES, WorktreeRecord, git_read},
    worktree_cleanup::WORKTREE_CHANGED,
    worktree_content::{Blocker, FINISHED_REFS, SNAPSHOT_REFS, Snapshot},
};
use cagents_os::credentials::without_credentials;
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

mod abandoned;
mod hidden;

pub use abandoned::{abandoned, been_at, forget};
pub use hidden::hidden_edit;

#[derive(Debug, thiserror::Error)]
pub enum ContentError {
    #[error("{0} is not a canonical absolute path")]
    Path(PathBuf),
    #[error("{0} is not the top level of a worktree")]
    NotTopLevel(PathBuf),
    #[error("{0}")]
    Git(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("removal is refused: {0}")]
    Blocked(Blocker),
    #[error(
        "a merge set uncommitted changes aside in this worktree and never put them back. To move \
         them to the stash, run `git merge --quit` in the worktree, then try again"
    )]
    SetAside,
    #[error("the worktree changed since it was inspected")]
    Changed,
    #[error("the inspection was cancelled")]
    Cancelled,
    #[error("the worktree holds too much to check what removing it would lose")]
    TooMuchToRead,
    #[error("the commits the worktree moved away from can't be kept: {0}")]
    Abandoned(String),
}

impl From<ProcessFailure> for ContentError {
    fn from(failure: ProcessFailure) -> Self {
        match failure.kind {
            ProcessFailureKind::OutputLimit => Self::TooMuchToRead,
            _ => Self::Git(failure.to_string()),
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(120);
/// Who makes a snapshot's commits.
pub const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "cagents"),
    ("GIT_AUTHOR_EMAIL", "cagents@localhost"),
    ("GIT_COMMITTER_NAME", "cagents"),
    ("GIT_COMMITTER_EMAIL", "cagents@localhost"),
];

/// Git in `directory`, for judging and saving what a worktree holds.
pub fn git_command(directory: &Path) -> CommandSpec {
    let mut command = crate::repository::RepositoryService::system("git")
        .git_base(directory, false)
        .timeout(TIMEOUT)
        .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT)
        .args([
            "-c",
            git_read::bare_repositories(directory),
            "-c",
            "core.splitIndex=false",
            "-c",
            "index.sparse=false",
            "-c",
            "core.untrackedCache=false",
            // A case-folding repository copied onto a case-sensitive
            // filesystem would hide files that differ only in case.
            "-c",
            "core.ignoreCase=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Replace refs could fake both ancestry and HEAD's tree.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        // A partial clone must not fetch while it is judged.
        .env("GIT_NO_LAZY_FETCH", "1");
    for name in git_read::INHERITED_OVERRIDES {
        command = command.env_remove(name);
    }
    command
}

/// What `command` prints, provided it succeeds.
pub fn checked(
    command: &CommandSpec,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, ContentError> {
    succeeded(command, cancellation).map(|output| output.stdout)
}

fn succeeded(
    command: &CommandSpec,
    cancellation: &CancellationToken,
) -> Result<ProcessOutput, ContentError> {
    accepted(SystemProcessExecutor.execute(command, cancellation)?)
}

/// The answer of a `command` that says no with exit status 1.
pub fn answer(
    command: &CommandSpec,
    cancellation: &CancellationToken,
) -> Result<Option<Vec<u8>>, ContentError> {
    let output = SystemProcessExecutor.execute(command, cancellation)?;
    if output.exit_code == Some(1) {
        return Ok(None);
    }
    accepted(output).map(|output| Some(output.stdout))
}

fn accepted(output: ProcessOutput) -> Result<ProcessOutput, ContentError> {
    if output.success {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = without_credentials(stderr.lines().find(|line| !line.is_empty()).unwrap_or(""));
    Err(ContentError::Git(format!(
        "git exited with {:?}: {}",
        output.exit_code,
        detail.chars().take(240).collect::<String>()
    )))
}

/// The object `command` names on its one line.
fn object(command: &CommandSpec, cancellation: &CancellationToken) -> Result<String, ContentError> {
    checked(command, cancellation)
        .map(|output| String::from_utf8_lossy(output.trim_ascii_end()).into_owned())
}

/// What a [`Snapshot`] is made of.
pub struct Contents<'a> {
    /// Where Git runs.
    pub repository: &'a Path,
    pub worktree: &'a Path,
    pub branch: Option<&'a str>,
    pub head: &'a str,
    /// Trees that are already in the repository.
    pub index: &'a str,
    pub work: &'a str,
    pub untracked: Option<&'a str>,
    /// Commits that nothing else keeps.
    pub abandoned: &'a [String],
    /// Whether the worktree goes because it is finished, which decides where
    /// the ref lives. Such a record also says which worktree it is of, to tell
    /// a deletion that was cut short from one that was undone.
    pub finished: bool,
}

impl Contents<'_> {
    /// Writes the stash-shaped commits and a ref that keeps them.
    ///
    /// The `abandoned` commits become further parents of the index's commit,
    /// where Git looks for nothing. A third parent of the snapshot itself
    /// would be taken for its untracked files.
    pub fn store(&self, cancellation: &CancellationToken) -> Result<Snapshot, ContentError> {
        let short = &self.head[..12.min(self.head.len())];
        let subject = format!("{}: {short}", self.branch.unwrap_or("(no branch)"));
        let commit = |tree: &str, parents: &[&str], message: &str| {
            let mut command = git_command(self.repository).args(["commit-tree", tree]);
            for parent in parents {
                command = command.args(["-p", parent]);
            }
            for (name, value) in IDENTITY {
                command = command.env(name, value);
            }
            object(&command.args(["-m", message]), cancellation)
        };
        let parents = std::iter::once(self.head)
            .chain(self.abandoned.iter().map(String::as_str))
            .collect::<Vec<_>>();
        let index = commit(self.index, &parents, &format!("index on {subject}"))?;
        let untracked = self
            .untracked
            .map(|tree| commit(tree, &[], &format!("untracked files on {subject}")))
            .transpose()?;
        let mut parents = vec![self.head, index.as_str()];
        parents.extend(untracked.as_deref());
        let mut message = format!(
            "WIP on {subject}\n\nCagents-Worktree: {}\n",
            self.worktree.display()
        );
        let mut refs = SNAPSHOT_REFS;
        if self.finished {
            refs = FINISHED_REFS;
            if let Some(identity) = crate::project_location::worktree_identity(self.worktree) {
                message.push_str(&format!("Cagents-Worktree-Id: {identity}\n"));
            }
        }
        let oid = commit(self.work, &parents, &message)?;
        let millis = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let refname = format!("{refs}{millis}-{short}");
        // An empty old value creates the ref only if it does not exist.
        let create = git_command(self.repository).args([
            "update-ref",
            "-m",
            "cagents: snapshot before worktree removal",
            &refname,
            &oid,
            "",
        ]);
        checked(&create, cancellation)?;
        Ok(Snapshot { refname, oid })
    }
}

/// Saves the `abandoned` commits, if there are any, of a worktree that holds
/// nothing else to save: the snapshot's content is HEAD's.
pub fn save_abandoned(
    repository: &Path,
    worktree: &WorktreeRecord,
    abandoned: &[String],
    cancellation: &CancellationToken,
) -> Result<Option<Snapshot>, ContentError> {
    if abandoned.is_empty() {
        return Ok(None);
    }
    let head = worktree
        .head_oid
        .as_deref()
        .ok_or_else(|| ContentError::Abandoned("its branch has no commits".into()))?;
    let tree = object(
        &git_command(repository).args(["rev-parse", "--verify", &format!("{head}^{{tree}}")]),
        cancellation,
    )?;
    let contents = Contents {
        repository,
        worktree: &worktree.path,
        branch: worktree
            .branch
            .as_deref()
            .map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch)),
        head,
        index: &tree,
        work: &tree,
        untracked: None,
        abandoned,
        finished: false,
    };
    contents.store(cancellation).map(Some)
}

/// A snapshot of the commits that only a worktree's own log still reaches,
/// taken before the worktree goes, if there are any.
#[derive(Debug)]
pub struct KeptCommits {
    repository: PathBuf,
    /// The worktree's Git directory, which holds that log.
    admin: PathBuf,
    snapshot: Option<Snapshot>,
}

impl KeptCommits {
    pub fn save(
        repository: &Path,
        admin: &Path,
        worktree: &WorktreeRecord,
        abandoned: &[String],
    ) -> Result<Self, String> {
        let snapshot = save_abandoned(repository, worktree, abandoned, &CancellationToken::new())
            .map_err(|error| {
            format!("Commits the worktree moved away from couldn't be saved first: {error}")
        })?;
        Ok(Self {
            repository: repository.to_owned(),
            admin: admin.to_owned(),
            snapshot,
        })
    }

    /// What to say when the worktree stayed because of `error`. Its log then
    /// still keeps the commits, and the snapshot goes. One that has to stay is
    /// named.
    pub fn after_failure(&self, error: String) -> String {
        let Some(snapshot) = &self.snapshot else {
            return error;
        };
        if forget(
            &self.repository,
            &self.admin,
            snapshot,
            &CancellationToken::new(),
        ) {
            return error;
        }
        // Windows tell this refusal by its exact text.
        if error == WORKTREE_CHANGED {
            tracing::warn!(snapshot = %snapshot.refname, "kept the snapshot of a worktree that was not removed");
            return error;
        }
        format!(
            "{}. Commits it had moved away from are also saved in {}",
            error.trim_end_matches('.'),
            snapshot.refname
        )
    }

    /// What to say once the worktree at `path` has gone, if anything was
    /// saved.
    pub fn after_removal(&self, path: &Path) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        tracing::info!(path = %path.display(), snapshot = %snapshot.refname, "saved the commits a removed worktree had moved away from");
        Some(format!(
            "Commits the worktree had moved away from are saved in {}",
            snapshot.refname
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_git_error_shows_no_credentials() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let git = |arguments: &[&str]| {
            let command = git_command(directory.path()).args(arguments);
            checked(&command, &CancellationToken::new())
        };
        git(&["init", "-q"]).unwrap();
        let address = "https://someone:hunter2@example.com/app.git";
        let error = git(&["remote", "get-url", address])
            .unwrap_err()
            .to_string();
        assert!(error.contains("example.com/app.git"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
}
