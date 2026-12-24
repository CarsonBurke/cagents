//! What a branch made with a worktree was started from.
//!
//! Git doesn't keep it, so creation notes it in the branch's own section of
//! the repository's configuration. Git renames and deletes that section with
//! the branch.
use super::*;

/// The variable in `branch.<name>` that holds the full ref name.
const VARIABLE: &str = "cagents-base";

/// The base noted for `branch` in what [`RepositoryService::remotes_command`]
/// printed. A value that is no branch's ref name is passed over.
pub(super) fn recorded_base(config: &[u8], branch: &str) -> Option<ValidatedRefName> {
    let key = format!("branch.{branch}.{VARIABLE}\n");
    config
        .split(|byte| *byte == 0)
        // As Git does with a variable set twice, the last one counts.
        .rfind(|record| record.starts_with(key.as_bytes()))
        .and_then(|record| std::str::from_utf8(&record[key.len()..]).ok())
        .filter(|name| name.starts_with("refs/heads/") || name.starts_with("refs/remotes/"))
        .and_then(|name| ValidatedRefName::parse(name.to_owned()).ok())
}

impl RepositorySnapshot {
    fn tip(&self, reference: &ValidatedRefName) -> Option<&Oid> {
        self.local_refs
            .iter()
            .map(|record| (&record.name, &record.oid))
            .chain(
                self.remote_refs
                    .iter()
                    .map(|record| (&record.name, &record.oid)),
            )
            .find_map(|(name, oid)| (name == reference).then_some(oid))
    }

    /// The remote branch the local branch `reference` is a copy of: the one
    /// it tracks or, as when it was deleted here, the one with its name.
    fn remote_copy(&self, reference: &ValidatedRefName) -> Option<&ValidatedRefName> {
        let name = reference.as_str().strip_prefix("refs/heads/")?;
        self.local_refs
            .iter()
            .find(|record| record.name == *reference)
            .and_then(|record| record.upstream.as_ref())
            .or_else(|| {
                let mut named = self
                    .remote_refs
                    .iter()
                    .filter(|record| record.branch == name)
                    .collect::<Vec<_>>();
                // `origin` first, as everywhere else.
                named.sort_by_key(|record| record.remote != "origin");
                named.first().map(|record| &record.name)
            })
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Notes what the new branch of `request` was started from, unless the
    /// branch view compares with that anyway: it was started from the default
    /// branch, from a commit rather than a branch, or from its own remote
    /// branch.
    #[cfg(feature = "ui")]
    pub(super) fn record_base(
        &self,
        request: &CreateWorktreeRequest,
        lease: &fs::File,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let key = format!("branch.{}.{VARIABLE}", request.branch.as_str());
        let base = self.base_to_record(request, cancellation)?;
        let mut note = self.git_mutation(
            &request.repository,
            match &base {
                Some(base) => vec!["config", "--local", "--replace-all", &key, base],
                // A branch of this name may have left one, when something
                // other than `git branch` deleted it.
                None => vec!["config", "--local", "--unset-all", &key],
            },
        );
        note.inherited_lease = Some(inherited_worktree_lease(lease)?);
        let output = self.run(&note, cancellation)?;
        // Git's exit status for a variable that isn't set.
        if output.success || (base.is_none() && output.exit_code == Some(5)) {
            Ok(())
        } else {
            Err(git_failure(&note, output).into())
        }
    }

    #[cfg(feature = "ui")]
    fn base_to_record(
        &self,
        request: &CreateWorktreeRequest,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let base = match &request.base {
            BaseRevision::LocalBranch(branch) => branch.full_ref(),
            BaseRevision::RemoteRef(reference) => reference.clone(),
            BaseRevision::ObjectId(_) => return Ok(None),
        };
        if is_ref_of_branch(&base, request.branch.as_str()) {
            return Ok(None);
        }
        let refs = self.ref_listing(&request.repository, cancellation)?;
        let upstream = request
            .track
            .then(|| ValidatedRefName::parse(base.clone()).ok())
            .flatten();
        let default = default_base(upstream.as_ref(), &refs.remote, &refs.remote_heads);
        let compared_anyway = default.is_some_and(|default| {
            default.as_str() == base
                || matches!(&request.base, BaseRevision::LocalBranch(branch)
                    if is_ref_of_branch(default.as_str(), branch.as_str()))
        });
        Ok((!compared_anyway).then_some(base))
    }

    /// What the checked-out branch is best compared with when `recorded` is
    /// what it was started from, or `None` for the default branch.
    ///
    /// The branch that shares the latest commit with it counts, so that only
    /// its own changes show. That is the recorded one until later work arrives
    /// by another way: `release` was pulled into the worktree and the local
    /// `release` is older, or a stacked branch moved on to `main` once the one
    /// beneath it was merged there, squashed or not.
    pub(super) fn created_base(
        &self,
        worktree: &Path,
        snapshot: &RepositorySnapshot,
        recorded: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Option<ValidatedRefName>, RepositoryError> {
        let HeadState::Branch { oid: head, .. } = &snapshot.status.head else {
            return Ok(None);
        };
        let Ok(head) = Oid::parse_object(head.clone()) else {
            return Ok(None);
        };
        let default = snapshot.default_branch_base();
        let mut best: Option<(&ValidatedRefName, Oid)> = None;
        let mut tips = Vec::new();
        for reference in [Some(recorded), snapshot.remote_copy(recorded), default]
            .into_iter()
            .flatten()
        {
            let Some(tip) = snapshot.tip(reference) else {
                continue;
            };
            // One at a commit already looked at shares no more than that did.
            if tips.contains(&tip) {
                continue;
            }
            tips.push(tip);
            let Some(shared) = self.merge_base(worktree, tip, &head, cancellation)? else {
                continue;
            };
            let later = match &best {
                None => true,
                Some((_, latest)) => self.is_later(worktree, &shared, latest, cancellation)?,
            };
            if later {
                best = Some((reference, shared));
            }
        }
        Ok(best
            .map(|(reference, _)| reference)
            .filter(|reference| Some(*reference) != default)
            .cloned())
    }

    /// Whether `commit` came after `other`: it builds on it or, where neither
    /// builds on the other, was committed later.
    fn is_later(
        &self,
        worktree: &Path,
        commit: &Oid,
        other: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        if commit == other {
            return Ok(false);
        }
        let both = self.merge_base(worktree, other, commit, cancellation)?;
        if both.as_ref() == Some(other) {
            return Ok(true);
        }
        if both.as_ref() == Some(commit) {
            return Ok(false);
        }
        let output = self.run_checked(
            &self
                .git_read(
                    worktree,
                    [
                        "log",
                        "--no-walk=unsorted",
                        "--no-show-signature",
                        "--format=%ct",
                        commit.as_str(),
                        other.as_str(),
                    ],
                )
                .env("GIT_NO_LAZY_FETCH", "1"),
            cancellation,
        )?;
        let times = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|time| time.parse::<i64>().unwrap_or_default())
            .collect::<Vec<_>>();
        Ok(matches!(times[..], [commit, other] if commit > other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_branchs_own_last_note_counts() {
        let config = b"remote.origin.url\nhttps://example.invalid/r.git\0\
            branch.a.b.cagents-base\nrefs/heads/other\0\
            branch.b.cagents-base\nrefs/heads/old\0\
            branch.b.cagents-base\nrefs/remotes/origin/release/1.2\0\
            branch.c.cagents-base\n--upload-pack=x\0\
            branch.d.cagents-base\0";
        let base = |branch| recorded_base(config, branch).map(|name| name.as_str().to_owned());
        assert_eq!(base("a.b").as_deref(), Some("refs/heads/other"));
        assert_eq!(
            base("b").as_deref(),
            Some("refs/remotes/origin/release/1.2")
        );
        for none in ["a", "c", "d", "origin"] {
            assert_eq!(base(none), None, "{none}");
        }
    }
}
