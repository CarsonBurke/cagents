//! Git remote records and branch-name validation shared with GitHub.

use crate::github::address_without_credentials;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRecord {
    pub name: String,
    pub fetch_url: Option<String>,
    /// Set only when `remote.<name>.pushurl` overrides the fetch URL.
    pub push_url: Option<String>,
    /// `remote.<name>.gh-resolved`, which `gh repo set-default` writes and
    /// which decides the repository gh commands in this checkout name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_resolved: Option<String>,
}

impl RemoteRecord {
    /// The remote with each [`address_without_credentials`].
    pub fn without_credentials(self) -> Self {
        let Self {
            name,
            fetch_url,
            push_url,
            gh_resolved,
        } = self;
        Self {
            name,
            fetch_url: fetch_url.map(address_without_credentials),
            push_url: push_url.map(address_without_credentials),
            gh_resolved,
        }
    }
}

/// The remote to suggest when a repository has no commits yet: `origin` when
/// configured, otherwise the first configured remote.
pub fn preferred_remote(remotes: &[RemoteRecord]) -> Option<&str> {
    preferred_remote_name(remotes.iter().map(|remote| remote.name.as_str()))
}

/// [`preferred_remote`] over remote names in Git configuration order.
pub fn preferred_remote_name<'a>(remotes: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut first = None;
    for remote in remotes {
        if remote == "origin" {
            return Some(remote);
        }
        first.get_or_insert(remote);
    }
    first
}
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum ValidationError {
    #[error("branch name is invalid: {0}")]
    InvalidBranch(String),
    #[error("{}", Self::branch_checked_out(.branch, &.path.to_string_lossy(), .path, *.missing))]
    BranchCheckedOut {
        branch: String,
        path: PathBuf,
        /// Git still counts the worktree, whose folder is gone.
        missing: bool,
    },
    #[error("base revision is invalid: {0}")]
    InvalidBase(String),
    #[error(
        "This repository has no commits yet. Commit something first, then create the worktree."
    )]
    NoCommits,
    #[error(
        "This repository has no commits yet. Fetch from {0} if it already has some, or commit something first, then create the worktree."
    )]
    NothingFetched(String),
    #[error("tracking requires a local or remote branch base")]
    TrackingRequiresBranch,
    #[error("destination root is not a directory")]
    InvalidDestinationRoot,
    #[error("destination must have an existing parent beneath the managed root")]
    DestinationOutsideRoot,
    #[error("destination already exists")]
    DestinationOccupied,
    #[error("destination leaf may not be a symlink")]
    DestinationSymlink,
    #[error("path validation failed: {0}")]
    Io(String),
    #[error("no paths were selected")]
    EmptySelection,
    #[error("commit message is empty")]
    EmptyCommitMessage,
    #[error("remote name is invalid: {0}")]
    InvalidRemote(String),
    #[error("discarding changes requires explicit confirmation")]
    ConfirmationRequired,
    #[error("worktree path must be absolute: {0}")]
    InvalidWorktree(String),
    #[error("repository path is invalid: {0}")]
    InvalidPath(String),
    #[error("{reference} is not a ref remote {remote} knows")]
    ForeignTrackingRef { remote: String, reference: String },
    #[error("{0} names no ref on a remote")]
    NotARemoteSideRef(String),
}

impl ValidationError {
    /// What [`Self::BranchCheckedOut`] says, with the worktree at `path` written
    /// as `shown`. A command to run names it in full.
    pub fn branch_checked_out(branch: &str, shown: &str, path: &Path, missing: bool) -> String {
        let place = format!("{branch} is already checked out at {shown}");
        if !missing {
            return place;
        }
        // Names the one worktree: `git worktree prune` would also forget others
        // whose folders are missing, such as those on a drive that isn't
        // mounted.
        format!(
            "{place}, but that folder is gone. `git worktree remove {}` frees the branch",
            crate::process::shell_quote(&path.to_string_lossy())
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ValidatedBranchName(String);

impl ValidatedBranchName {
    pub fn parse(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        let invalid_component = value.split('/').any(|component| {
            component.is_empty()
                || component.starts_with('.')
                || component == ".."
                || component.ends_with(".lock")
                || component.ends_with('.')
        });
        let forbidden = value.bytes().any(|byte| {
            byte.is_ascii_control()
                || byte == b' '
                || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        });
        if value.is_empty()
            || value.starts_with('-')
            || value.ends_with('/')
            || value.contains("..")
            || value.contains("@{")
            || value == "@"
            || invalid_component
            || forbidden
        {
            Err(ValidationError::InvalidBranch(value))
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn full_ref(&self) -> String {
        format!("refs/heads/{}", self.0)
    }
}

impl TryFrom<String> for ValidatedBranchName {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ValidatedBranchName> for String {
    fn from(value: ValidatedBranchName) -> Self {
        value.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(name: &str) -> RemoteRecord {
        RemoteRecord {
            name: name.into(),
            fetch_url: None,
            push_url: None,
            gh_resolved: None,
        }
    }

    #[test]
    fn preferred_remote_chooses_origin_before_first_configured_remote() {
        assert_eq!(preferred_remote(&[]), None);
        assert_eq!(preferred_remote(&[remote("upstream")]), Some("upstream"));
        assert_eq!(
            preferred_remote(&[remote("upstream"), remote("origin")]),
            Some("origin")
        );
        assert_eq!(
            preferred_remote(&[remote("upstream"), remote("fork")]),
            Some("upstream")
        );
        assert_eq!(
            preferred_remote_name(["upstream", "origin"]),
            Some("origin")
        );
    }
}
