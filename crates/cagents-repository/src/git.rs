//! Git remote records and branch-name validation shared with GitHub.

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

/// `word` as a shell reads it back, quoted only if it has to be.
fn shell_word(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_./:=@+,%".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// What the lock of a worktree being created says, before the creation's ID.
pub const CREATION_LOCK: &str = "cagents:";
/// What the lock of a worktree on its way out says, before the removal's ID.
pub const REMOVAL_LOCK: &str = "cagents is deleting this worktree";
/// The same for one being made again.
pub const RESTORE_LOCK: &str = "cagents is restoring this worktree";

/// A lock's reason as one line; `None` if none was given.
fn lock_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?
        .split(|character: char| character.is_whitespace() || character.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let reason = reason.trim_end_matches('.');
    (!reason.is_empty()).then(|| reason.to_owned())
}

/// Names a worktree's lock where there is room for a few words. It says what
/// cagents locked it for, not that this still goes on.
pub fn lock_label(reason: Option<&str>) -> String {
    match lock_reason(reason) {
        None => "Locked worktree".into(),
        Some(reason) if reason.starts_with(CREATION_LOCK) => {
            "Locked by cagents while creating it".into()
        }
        Some(reason) if reason.starts_with(REMOVAL_LOCK) => {
            "Locked by cagents while deleting it".into()
        }
        Some(reason) if reason.starts_with(RESTORE_LOCK) => {
            "Locked by cagents while restoring it".into()
        }
        Some(reason) => format!("Locked: {reason}"),
    }
}

/// What a person runs to unlock the worktree at `path`, in backquotes.
pub fn unlock_command(repository: &Path, path: &Path) -> String {
    format!(
        "`git -C {} worktree unlock -- {}`",
        shell_word(&repository.to_string_lossy()),
        shell_word(&path.to_string_lossy())
    )
}

/// Why Git's lock keeps a worktree, and how whoever set it lifts it. Not for
/// the lock of a removal or restore that is still to be finished.
pub fn worktree_locked(repository: &Path, path: &Path, reason: Option<&str>) -> String {
    let unlock = unlock_command(repository, path);
    match lock_reason(reason) {
        Some(reason) if reason.starts_with(CREATION_LOCK) => format!(
            "cagents locked this worktree while creating it. If it is still being created, try \
             again in a moment. If that was cut short, run {unlock}, then try again."
        ),
        Some(reason) => format!(
            "This worktree is locked: {reason}. If it no longer has to be, run {unlock}, then \
             try again."
        ),
        None => format!(
            "This worktree is locked, and no reason was given. If it no longer has to be, run \
             {unlock}, then try again."
        ),
    }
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
            shell_word(&path.to_string_lossy())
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

    #[test]
    fn a_lock_is_told_with_its_reason_and_the_command_that_lifts_it() {
        let told = |reason| worktree_locked(Path::new("/repo"), Path::new("/my work"), reason);
        let unlock = "`git -C /repo worktree unlock -- '/my work'`";
        assert_eq!(
            told(Some("on the\nblue \u{1b}disk.\n")),
            format!(
                "This worktree is locked: on the blue disk. If it no longer has to be, run \
                 {unlock}, then try again."
            )
        );
        for none in [None, Some(" \n")] {
            let told = told(none);
            assert!(told.contains("no reason was given"), "{told}");
            assert!(told.contains(unlock), "{told}");
        }
        let creating = told(Some("cagents:6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a47"));
        assert!(creating.contains("while creating it"), "{creating}");
        assert!(!creating.contains("6f1c1f0e"), "{creating}");
    }

    #[test]
    fn a_lock_of_cagents_is_not_labelled_as_a_persons() {
        assert_eq!(lock_label(None), "Locked worktree");
        assert_eq!(lock_label(Some("on a USB disk\n")), "Locked: on a USB disk");
        for (reason, label) in [
            ("cagents:6f1c1f0e", "Locked by cagents while creating it"),
            (
                "cagents is deleting this worktree (6f1c1f0e)",
                "Locked by cagents while deleting it",
            ),
            (
                "cagents is restoring this worktree (6f1c1f0e)",
                "Locked by cagents while restoring it",
            ),
        ] {
            assert_eq!(lock_label(Some(reason)), label);
        }
    }
}
