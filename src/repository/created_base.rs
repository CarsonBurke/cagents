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
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Notes what the new branch of `request` was started from, unless
    /// comparing with the default branch says as much: it was started there,
    /// at a commit rather than a branch, or at its own remote branch.
    #[cfg(feature = "ui")]
    pub(super) fn record_base(
        &self,
        request: &CreateWorktreeRequest,
        lease: &fs::File,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let base = match &request.base {
            BaseRevision::LocalBranch(branch) => branch.full_ref(),
            BaseRevision::RemoteRef(reference) => reference.clone(),
            BaseRevision::ObjectId(_) => return Ok(()),
        };
        if is_ref_of_branch(&base, request.branch.as_str()) {
            return Ok(());
        }
        let default = self.default_branch_ref(&request.repository, cancellation)?;
        if default.is_some_and(|default| {
            default == base
                || matches!(&request.base, BaseRevision::LocalBranch(branch)
                    if is_ref_of_branch(&default, branch.as_str()))
        }) {
            return Ok(());
        }
        let mut note = self.git_mutation(
            &request.repository,
            [
                "config",
                "--local",
                &format!("branch.{}.{VARIABLE}", request.branch.as_str()),
                &base,
            ],
        );
        note.inherited_lease = Some(inherited_worktree_lease(lease)?);
        self.run_checked(&note, cancellation)?;
        Ok(())
    }

    /// What the checked-out branch is best compared with when `recorded` is
    /// what it was started from, or `None` for the default branch.
    ///
    /// The branch that shares the latest commit with it counts, so that only
    /// its own changes show. That is the recorded one until its work arrives
    /// by another way: `release` was pulled into the worktree and the local
    /// `release` is older, or a stacked branch moved on to `main` once the one
    /// beneath it was merged there.
    pub(super) fn created_base(
        &self,
        worktree: &Path,
        snapshot: &RepositorySnapshot,
        recorded: ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Option<ValidatedRefName>, RepositoryError> {
        let HeadState::Branch { oid: head, .. } = &snapshot.status.head else {
            return Ok(None);
        };
        let Ok(head) = Oid::parse_object(head.clone()) else {
            return Ok(None);
        };
        let shared = |reference: &ValidatedRefName| match snapshot.tip(reference) {
            Some(tip) => self.merge_base(worktree, tip, &head, cancellation),
            None => Ok(None),
        };
        let Some(mut latest) = shared(&recorded)? else {
            return Ok(None);
        };
        let upstream = snapshot
            .local_refs
            .iter()
            .find(|record| record.name == recorded)
            .and_then(|record| record.upstream.as_ref());
        let default = snapshot.default_branch_base();
        let mut best = &recorded;
        for other in [upstream, default].into_iter().flatten() {
            let Some(commit) = shared(other)? else {
                continue;
            };
            if commit != latest
                && self
                    .merge_base(worktree, &latest, &commit, cancellation)?
                    .as_ref()
                    == Some(&latest)
            {
                latest = commit;
                best = other;
            }
        }
        Ok((Some(best) != default).then(|| best.clone()))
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
