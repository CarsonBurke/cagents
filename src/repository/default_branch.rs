//! Resolve the local ref that represents a repository's main branch.
use super::*;
use crate::worktree_content::SNAPSHOT_REFS;

/// The refs that keep a commit once a worktree on it has gone, besides the
/// default branch. A remote-tracking branch is none: a pruning fetch drops it
/// once its branch is deleted on the remote.
pub const KEEPING_REFS: [&str; 3] = ["refs/heads/", "refs/tags/", SNAPSHOT_REFS];

/// Whether the full ref name `refname` is `branch`, here or on a remote.
pub fn is_ref_of_branch(refname: &str, branch: &str) -> bool {
    refname.strip_prefix("refs/heads/") == Some(branch)
        || refname
            .strip_prefix("refs/remotes/")
            .and_then(|name| name.split_once('/'))
            .is_some_and(|(_, name)| name == branch)
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// What names [`KEEPING_REFS`] and the default branch to `git rev-list`.
    pub fn keeping_revisions(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, RepositoryError> {
        let default = self.default_branch_ref(repository, cancellation)?;
        Ok(KEEPING_REFS
            .iter()
            .map(|prefix| format!("--glob={prefix}"))
            .chain(default)
            .collect())
    }

    /// The remote-tracking default branch, such as `refs/remotes/origin/main`:
    /// what `refs/remotes/<remote>/HEAD` points at, preferring `upstream`
    /// (a fork's parent, as `gh repo fork` names it) and then `origin`, then a
    /// remote `main` or `master`, then a local one. Reads refs only; it never
    /// contacts a remote.
    pub fn default_branch_ref(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let command = self.git_read(
            repository,
            [
                "for-each-ref",
                "--format=%(refname)%00%(symref)%00",
                "refs/remotes/*/HEAD",
                "refs/remotes/origin/main",
                "refs/remotes/origin/master",
                "refs/heads/main",
                "refs/heads/master",
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let refs = nul_terminated_lines(&output.stdout)
            .filter_map(|record| {
                let mut fields = record.split(|byte| *byte == 0);
                let refname = std::str::from_utf8(fields.next()?).ok()?;
                let target = std::str::from_utf8(fields.next().unwrap_or_default()).ok()?;
                Some((refname.to_owned(), target.to_owned()))
            })
            .collect::<Vec<_>>();
        let symbolic = |remote: Option<&str>| {
            refs.iter()
                .filter(|(refname, target)| {
                    refname.ends_with("/HEAD")
                        && target.starts_with("refs/")
                        && remote.is_none_or(|remote| {
                            refname.as_str() == format!("refs/remotes/{remote}/HEAD")
                        })
                })
                .map(|(_, target)| target.clone())
                .next()
        };
        let exists = |name: &str| refs.iter().any(|(refname, _)| refname == name);
        Ok(symbolic(Some("upstream"))
            .or_else(|| symbolic(Some("origin")))
            .or_else(|| symbolic(None))
            .or_else(|| {
                [
                    "refs/remotes/origin/main",
                    "refs/remotes/origin/master",
                    "refs/heads/main",
                    "refs/heads/master",
                ]
                .into_iter()
                .find(|name| exists(name))
                .map(str::to_owned)
            }))
    }
}
