//! Which of a project's worktrees had their pull request merge, as the
//! automations a merge starts are told; see
//! [`crate::automations::merges`].

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{automations::merges::Merge, github::GitHubRepoKey, work::branch_name};

use super::{forge::Snapshot, scan::Local};

/// A non-primary, unlocked worktree at its merged pull request's exact commit,
/// ready for deterministic inspection by `merged_notices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub project: PathBuf,
    pub repository: String,
    pub number: u64,
    pub worktree: PathBuf,
    pub branch: String,
    pub head_oid: String,
    pub created_at_unix_ms: Option<u64>,
    pub status_read_at: Option<Instant>,
    pub has_error: bool,
}

/// Candidates for merged-worktree alerts in `project`: non-primary, unlocked
/// worktrees still at the exact commit of their merged pull request.
pub(super) fn candidates(project: &Path, local: &Local, snapshot: &Snapshot) -> Vec<Candidate> {
    local
        .worktrees
        .iter()
        .filter(|worktree| !worktree.primary && !worktree.locked)
        .filter_map(|worktree| {
            let branch = branch_name(worktree.branch.as_deref()?);
            let branch = branch.to_str()?;
            let head = &worktree.head.as_ref()?.oid;
            let pull_request = snapshot.for_branch(branch, Some(head))?;
            if pull_request.state.0 != "MERGED" || pull_request.head_ref_oid != *head {
                return None;
            }
            Some(Candidate {
                project: project.to_path_buf(),
                repository: name(&snapshot.repository),
                number: pull_request.number,
                worktree: worktree.path.clone(),
                branch: branch.to_owned(),
                head_oid: head.clone(),
                created_at_unix_ms: worktree.created_at_unix_ms,
                status_read_at: worktree.status_read_at,
                has_error: worktree.error.is_some(),
            })
        })
        .collect()
}

/// The merges of branches checked out in `project`'s worktrees, other than
/// its main checkout, each at the very commit that merged.
pub(super) fn of(project: &Path, local: &Local, snapshot: &Snapshot) -> Vec<Merge> {
    local
        .worktrees
        .iter()
        .filter(|worktree| !worktree.primary)
        .filter_map(|worktree| {
            let branch = branch_name(worktree.branch.as_deref()?);
            let branch = branch.to_str()?;
            let head = &worktree.head.as_ref()?.oid;
            let pull_request = snapshot.for_branch(branch, Some(head))?;
            if pull_request.state.0 != "MERGED" || pull_request.head_ref_oid != *head {
                return None;
            }
            let merged_at = pull_request.merged_at.clone()?;
            let merged_ms = merged_at
                .parse::<jiff::Timestamp>()
                .ok()
                .and_then(|at| u64::try_from(at.as_millisecond()).ok())?;
            Some(Merge {
                project: project.to_path_buf(),
                repository: name(&snapshot.repository),
                number: pull_request.number,
                title: pull_request.title.clone(),
                url: pull_request.url.to_string(),
                merged_at,
                merged_ms,
                worktree: worktree.path.clone(),
                branch: branch.to_owned(),
                uncommitted: worktree.dirty.as_ref().map(|dirty| dirty.paths > 0),
            })
        })
        .collect()
}

/// `owner/name` on github.com, else with its host first.
fn name(repository: &GitHubRepoKey) -> String {
    if repository.host == "github.com" && repository.port.is_none() {
        format!("{}/{}", repository.owner, repository.name)
    } else {
        repository.gh_selector()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::work::Head;

    fn worktree(
        path: &str,
        branch: &str,
        oid: &str,
        primary: bool,
    ) -> super::super::scan::Worktree {
        super::super::scan::Worktree {
            id: crate::repository::stable_worktree_id(Path::new(path)),
            path: path.into(),
            primary,
            locked: false,
            created_at_unix_ms: None,
            branch: Some(branch.into()),
            head: Some(Head {
                oid: oid.into(),
                committed_at_unix_ms: None,
            }),
            comparison: None,
            dirty: Some(crate::work::Dirty {
                paths: 2,
                ..Default::default()
            }),
            link: None,
            error: None,
            status_read_at: None,
            status_asked_at: std::time::Duration::ZERO,
        }
    }

    fn pull_request(branch: &str, oid: &str, merged: bool) -> crate::github::PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": 7,
            "title": "Seven",
            "state": if merged { "MERGED" } else { "OPEN" },
            "isDraft": false,
            "headRefName": branch,
            "headRefOid": oid,
            "headRepository": {"name": "repo"},
            "headRepositoryOwner": {"login": "me"},
            "baseRefName": "main",
            "updatedAt": "2026-10-01T00:00:00Z",
            "mergedAt": merged.then_some("2026-10-01T00:00:00Z"),
            "url": "https://github.com/me/repo/pull/7",
        }))
        .unwrap()
    }

    fn snapshot(pull_requests: Vec<crate::github::PullRequest>) -> Snapshot {
        let key = GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        Snapshot {
            repository: key.clone(),
            remotes: vec![key],
            pull_requests,
            others: BTreeMap::new(),
            read: None,
            others_read: BTreeMap::new(),
            validator: None,
        }
    }

    fn local(worktrees: Vec<super::super::scan::Worktree>) -> Local {
        let mut local = Local::default();
        local.worktrees = worktrees;
        local
    }

    #[test]
    fn a_worktree_at_its_merged_pull_requests_head_is_a_merge() {
        let local = local(vec![
            worktree("/repo", "main", "main-oid", true),
            worktree("/repo/.worktrees/fix", "fix", "fix-oid", false),
        ]);
        let merges = of(
            Path::new("/repo/.git"),
            &local,
            &snapshot(vec![pull_request("fix", "fix-oid", true)]),
        );
        assert_eq!(merges.len(), 1);
        let merge = &merges[0];
        assert_eq!(merge.repository, "me/repo");
        assert_eq!(merge.number, 7);
        assert_eq!(merge.branch, "fix");
        assert_eq!(merge.worktree, Path::new("/repo/.worktrees/fix"));
        assert_eq!(merge.merged_ms, 1_790_812_800_000);
        assert_eq!(merge.uncommitted, Some(true));
    }

    #[test]
    fn an_open_moved_or_main_checkout_pull_request_is_no_merge() {
        let open = snapshot(vec![pull_request("fix", "fix-oid", false)]);
        let worktrees = local(vec![worktree(
            "/repo/.worktrees/fix",
            "fix",
            "fix-oid",
            false,
        )]);
        assert!(of(Path::new("/repo/.git"), &worktrees, &open).is_empty());
        // Committed to since: the merge lacks the newer commit.
        let moved = local(vec![worktree(
            "/repo/.worktrees/fix",
            "fix",
            "newer",
            false,
        )]);
        let merged = snapshot(vec![pull_request("fix", "fix-oid", true)]);
        assert!(of(Path::new("/repo/.git"), &moved, &merged).is_empty());
        // The main checkout is never one to tidy up.
        let main = local(vec![worktree("/repo", "fix", "fix-oid", true)]);
        assert!(of(Path::new("/repo/.git"), &main, &merged).is_empty());
    }

    #[test]
    fn a_repository_off_github_com_is_named_with_its_host() {
        let key = GitHubRepoKey::new("ghe.example.com", None, "me", "repo").unwrap();
        assert_eq!(name(&key), "ghe.example.com/me/repo");
    }
}
