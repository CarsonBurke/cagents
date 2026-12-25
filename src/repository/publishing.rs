//! Where a branch is pushed, and what its commits say of it, for whoever
//! offers to publish it.

use super::*;

/// The branch of a remote that a branch is pushed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPlace {
    pub target: PushTarget,
    pub remote: String,
    pub branch: String,
}

/// Why a branch is pushed nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoPushPlace {
    NoRemote,
    /// It is set to be pushed to something that is none of the remotes. That
    /// may be an address, which isn't said, as it may hold a password.
    NotARemote,
    UnusableName,
    SeveralRemotes,
}

/// Where the branch goes: to the remote the configuration has it pushed to
/// (`configured`), as in a fork, else to its upstream, else to its own name on
/// the remote there is or `origin`. A branch started from `origin/develop`, or
/// from someone else's, follows that without being meant for it, so an
/// upstream of another name isn't pushed to, as Git's own default has it.
pub fn push_place(
    snapshot: &RepositorySnapshot,
    branch: &ValidatedBranchName,
    configured: Option<&str>,
) -> Result<PushPlace, NoPushPlace> {
    let own = branch.as_str();
    let reference = branch.full_ref();
    let upstream = snapshot
        .local_refs
        .iter()
        .find(|local| local.name.as_str() == reference)
        .and_then(|local| local.upstream.clone())
        .and_then(|upstream| {
            let (remote, branch) = remote_branch(&snapshot.remotes, &upstream)?;
            Some((upstream, remote, branch))
        })
        .filter(|(_, _, branch)| branch == own)
        .filter(|(_, remote, _)| configured.is_none_or(|configured| configured == remote));
    if let Some((upstream, remote, branch)) = upstream {
        return Ok(PushPlace {
            target: PushTarget::Upstream {
                remote: remote.clone(),
                remote_ref: upstream,
            },
            remote,
            branch,
        });
    }
    if let Some(configured) = configured {
        let remote = snapshot
            .remotes
            .iter()
            .find(|remote| remote.name == configured)
            .ok_or(NoPushPlace::NotARemote)?;
        // The branch goes on following what it does, as with Git's own push.
        let remote_ref = ValidatedRefName::parse(format!("refs/remotes/{configured}/{own}"))
            .map_err(|_| NoPushPlace::UnusableName)?;
        return Ok(PushPlace {
            target: PushTarget::Upstream {
                remote: remote.name.clone(),
                remote_ref,
            },
            remote: remote.name.clone(),
            branch: own.to_owned(),
        });
    }
    let remote = match snapshot.remotes.as_slice() {
        [] => return Err(NoPushPlace::NoRemote),
        [only] => only,
        several => several
            .iter()
            .find(|remote| remote.name == "origin")
            .ok_or(NoPushPlace::SeveralRemotes)?,
    };
    Ok(PushPlace {
        target: PushTarget::SetUpstream {
            remote: remote.name.clone(),
            remote_branch: branch.clone(),
        },
        remote: remote.name.clone(),
        branch: own.to_owned(),
    })
}

/// The remote and its branch that a remote-tracking `reference` stands for. A
/// remote's name may hold a slash, so the longest that fits is meant.
pub fn remote_branch(
    remotes: &[RemoteRecord],
    reference: &ValidatedRefName,
) -> Option<(String, String)> {
    split_remote(remotes, reference.as_str().strip_prefix("refs/remotes/")?)
}

/// As [`remote_branch`] for a `name` without `refs/remotes/`.
pub fn split_remote(remotes: &[RemoteRecord], name: &str) -> Option<(String, String)> {
    remotes
        .iter()
        .filter_map(|remote| {
            let branch = name.strip_prefix(&remote.name)?.strip_prefix('/')?;
            Some((remote.name.clone(), branch.to_owned()))
        })
        .max_by_key(|(remote, _)| remote.len())
}

impl WorkRange {
    /// A title and description to begin with, from what the commits say.
    pub fn described(&self) -> (String, String) {
        match self.commits.as_slice() {
            [] => Default::default(),
            [only] if !self.more_commits => (only.subject.clone(), only.body.trim().to_owned()),
            // The first commit is what the branch was made for.
            [.., first] => {
                let subjects = self.commits.iter().rev();
                let list: Vec<_> = subjects
                    .map(|commit| format!("- {}", commit.subject))
                    .collect();
                let title = if self.more_commits {
                    String::new()
                } else {
                    first.subject.clone()
                };
                (title, list.join("\n"))
            }
        }
    }
}
