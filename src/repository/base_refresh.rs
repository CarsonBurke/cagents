//! Bringing the remote branch a new worktree starts from up to date.

use super::*;

#[cfg(test)]
mod tests;

/// How long a remote may take where the branch as last fetched will do.
const LIMIT: Duration = Duration::from_secs(10);

/// The remote-tracking ref a new worktree starts from.
pub(super) struct RemoteBase<'a> {
    pub(super) reference: &'a str,
    /// Its branch goes on from it, so it is what the person asked to have.
    /// Any other base has only to be recent.
    pub(super) track: bool,
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Fetches the one branch `base` is a copy of, so a new worktree starts
    /// from what the remote has now rather than from the last fetch.
    ///
    /// Without the remote a copy that is here already still serves: that is
    /// `Ok` with why it is no newer. Where a recent base is all that was
    /// wanted, nobody is asked to sign in for it and it takes no longer than
    /// [`LIMIT`].
    pub(super) fn refresh_base(
        &self,
        repository: &Path,
        common_dir: &Path,
        base: &RemoteBase<'_>,
        cancellation: &CancellationToken,
    ) -> Result<Option<ProcessFailure>, RepositoryError> {
        // A tag with a remote ref's spelling is not a cached branch.
        let check = self
            .git_read(
                repository,
                ["show-ref", "--verify", "--quiet", "--", base.reference],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&check, cancellation)?;
        let cached = match output.exit_code {
            _ if output.success => true,
            Some(1) => false,
            _ => return Err(git_failure(&check, output).into()),
        };
        let optional = cached && !base.track;
        // `origin/HEAD` stands for another branch, which is the one to fetch.
        let reference = if optional && base.reference.ends_with("/HEAD") {
            let command = self.git_read(
                repository,
                ["symbolic-ref", "--quiet", "--", base.reference],
            );
            let output = self.run(&command, cancellation)?;
            if !output.success {
                return Ok(None);
            }
            parse_utf8_line(&output.stdout, "remote_head")?
        } else {
            base.reference.to_owned()
        };
        let remotes = self.remotes(repository, cancellation)?;
        let owner = remotes
            .iter()
            .filter_map(|remote| {
                reference
                    .strip_prefix(&format!("refs/remotes/{}/", remote.name))
                    .map(|branch| (remote.name.as_str(), branch))
            })
            .max_by_key(|(remote, _)| remote.len());
        let Some((remote, branch)) = owner else {
            if optional {
                return Ok(None);
            }
            return Err(ValidationError::InvalidBase(format!(
                "No configured remote owns {reference}"
            ))
            .into());
        };
        let _remote = self.checked_remote(repository, remote, cancellation)?;
        ValidatedBranchName::parse(branch)?;
        // Not every tracking ref is a copy of the branch it is named like:
        // `refs/pull/*/head` is often kept as `origin/pr/*`.
        let mapped = source_of(
            &self.config_values(repository, &format!("remote.{remote}.fetch"), cancellation)?,
            &reference,
        );
        let source = match mapped {
            Some(source) => source,
            // `git fetch` wouldn't touch this one either.
            None if optional => return Ok(None),
            None => format!("refs/heads/{branch}"),
        };
        // `--refmap=`: the refspec names the one ref this creation reads, and
        // the remote's configured mapping must not also rewrite whatever
        // other refs it routes the fetched branch to.
        let mut fetch = self.git_mutation(
            repository,
            [
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--no-write-fetch-head",
                "--refmap=",
                "--end-of-options",
                remote,
                &format!("+{source}:{reference}"),
            ],
        );
        // The operation's lease isn't handed on: a credential helper that Git
        // starts here may stay for minutes, and would hold it all that time.
        // A fetch that outlives this process moves only a remote-tracking ref.
        let _turn = if optional {
            let started = Instant::now();
            // Without a turn Git may refuse to update the ref, for which the
            // copy here serves as well.
            let turn = REMOTE_FETCHES.lock_within(common_dir, LIMIT / 2, cancellation);
            fetch = push_preview::asking_nobody(fetch)
                .timeout(LIMIT.saturating_sub(started.elapsed()));
            turn
        } else {
            REMOTE_FETCHES.lock_unless_cancelled(common_dir, cancellation)
        };
        match self.run_checked(&fetch, cancellation) {
            Ok(_) => Ok(None),
            Err(failure) if cached && !cancellation.is_cancelled() => Ok(Some(failure)),
            Err(failure) => Err(failure.into()),
        }
    }
}

/// The remote's own name for what its `fetched` refspecs keep as `tracking`.
fn source_of(fetched: &[String], tracking: &str) -> Option<String> {
    fetched.iter().find_map(|refspec| {
        let (source, kept) = refspec
            .strip_prefix('+')
            .unwrap_or(refspec)
            .split_once(':')?;
        let source = match kept.split_once('*') {
            None => (kept == tracking).then(|| source.to_owned())?,
            Some((before, after)) => {
                let name = tracking.strip_prefix(before)?.strip_suffix(after)?;
                source.replacen('*', name, 1)
            }
        };
        source.starts_with("refs/").then_some(source)
    })
}
