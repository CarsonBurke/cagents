//! Git remote records and branch-name validation shared with GitHub.

use crate::github::address_without_credentials;
use crate::process::shell_quote;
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

/// What the lock of a worktree being created says, before the creation's ID.
pub const CREATION_LOCK: &str = "cagents:";
/// What the lock of a worktree on its way out says, before the removal's ID.
pub const REMOVAL_LOCK: &str = "cagents is deleting this worktree";
/// The same for one being made again.
pub const RESTORE_LOCK: &str = "cagents is restoring this worktree";

/// Whether `reason` is the lock of a removal or restore, which cagents takes
/// back itself. The ID in brackets tells it from a reason somebody gave.
pub fn locked_for_removal(reason: &str) -> bool {
    [REMOVAL_LOCK, RESTORE_LOCK].iter().any(|lock| {
        reason
            .strip_prefix(*lock)
            .is_some_and(|id| id.starts_with(" ("))
    })
}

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
        Some(reason) if reason.starts_with(REMOVAL_LOCK) && locked_for_removal(&reason) => {
            "Locked by cagents while deleting it".into()
        }
        Some(reason) if reason.starts_with(RESTORE_LOCK) && locked_for_removal(&reason) => {
            "Locked by cagents while restoring it".into()
        }
        Some(reason) => format!("Locked: {reason}"),
    }
}

/// Said with every command for a project: the window may show one of another
/// computer, and a worktree here can be at the same path.
pub const ON_ANOTHER_DEVICE: &str = "If the project is on another device, run the commands there.";

/// What a person runs to unlock the worktree at `path`, in backquotes.
pub fn unlock_command(repository: &Path, path: &Path) -> String {
    format!(
        "`git -C {} worktree unlock -- {}`",
        shell_quote(&repository.to_string_lossy()),
        shell_quote(&path.to_string_lossy())
    )
}

/// Why Git's lock keeps a worktree, and how whoever set it lifts it. Not for
/// the lock of a removal or restore that is still to be finished.
pub fn worktree_locked(repository: &Path, path: &Path, reason: Option<&str>) -> String {
    let unlock = unlock_command(repository, path);
    match lock_reason(reason) {
        Some(reason) if reason.starts_with(CREATION_LOCK) => format!(
            "cagents locked this worktree while creating it. If it is still being created, try \
             again in a moment. If that was cut short, run {unlock}, then try again. \
             {ON_ANOTHER_DEVICE}"
        ),
        Some(reason) => format!(
            "This worktree is locked: {reason}. If it no longer has to be, run {unlock}, then \
             try again. {ON_ANOTHER_DEVICE}"
        ),
        None => format!(
            "This worktree is locked, and no reason was given. If it no longer has to be, run \
             {unlock}, then try again. {ON_ANOTHER_DEVICE}"
        ),
    }
}

/// What is known of a worktree that Git still counts and whose folder can't be
/// found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeadRecord {
    /// The folder may be on a disk that isn't connected.
    #[default]
    Unsure,
    /// It was deleted or moved.
    Gone,
    /// Git's lock, with its reason, keeps the record.
    Locked(Option<String>),
}

impl DeadRecord {
    /// Whether cagents can be asked to clear it. One that cagents locked is
    /// asked for to finish what locked it; it isn't removed while it is locked.
    pub fn clearable(&self) -> bool {
        match self {
            Self::Gone => true,
            Self::Unsure => false,
            Self::Locked(reason) => reason.as_deref().is_some_and(locked_for_removal),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum ValidationError {
    #[error("branch name is invalid: {0}")]
    InvalidBranch(String),
    #[error("{}", Self::branch_checked_out_whole(.branch, .path, *.missing, .record))]
    BranchCheckedOut {
        branch: String,
        path: PathBuf,
        /// Git still counts the worktree, whose folder is gone.
        missing: bool,
        /// What is known of it then. A device from before this doesn't say.
        #[serde(default)]
        record: DeadRecord,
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
    /// What [`Self::BranchCheckedOut`] says in one sentence, with the worktree at
    /// `path` written as `shown`, and what to do about it if that takes a
    /// command, which names the worktree in full. Neither ends in a period.
    pub fn branch_checked_out(
        branch: &str,
        shown: &str,
        path: &Path,
        missing: bool,
        record: &DeadRecord,
    ) -> (String, Option<String>) {
        let place = format!("{branch} is already checked out at {shown}");
        if !missing {
            return (place, None);
        }
        let path = shell_quote(&path.to_string_lossy());
        // Names the one worktree: `git worktree prune` would also forget others
        // whose folders are missing, such as those on a drive that isn't
        // mounted.
        let remove = format!(
            "`git worktree remove {path}` in the project frees the branch, and drops what only \
             Git's record of it holds, such as staged changes or commits in its submodules"
        );
        let on_another_device = ON_ANOTHER_DEVICE.trim_end_matches('.');
        match record {
            DeadRecord::Gone => (
                format!("{place}, but that folder is gone"),
                Some(format!("{remove}. {on_another_device}")),
            ),
            DeadRecord::Unsure => (
                format!("{place}, but that folder can't be found"),
                Some(format!(
                    "If it is on a disk that isn't connected, connect it. If it is gone for \
                     good, {remove}. {on_another_device}"
                )),
            ),
            DeadRecord::Locked(_) if record.clearable() => (
                format!(
                    "{place}, but that folder can't be found, and cagents hasn't finished \
                     deleting or restoring that worktree"
                ),
                None,
            ),
            DeadRecord::Locked(reason) => {
                let why: String = match lock_reason(reason.as_deref()) {
                    None => "that worktree is locked".into(),
                    Some(reason) if reason.starts_with(CREATION_LOCK) => {
                        "cagents locked that worktree while creating it".into()
                    }
                    Some(reason) => format!("that worktree is locked: {reason}"),
                };
                (
                    format!("{place}, but that folder can't be found, and {why}"),
                    Some(format!(
                        "If it no longer has to be locked, run `git worktree unlock {path}` in \
                         the project, then try again. {on_another_device}"
                    )),
                )
            }
        }
    }

    fn branch_checked_out_whole(
        branch: &str,
        path: &Path,
        missing: bool,
        record: &DeadRecord,
    ) -> String {
        let shown = path.to_string_lossy();
        match Self::branch_checked_out(branch, &shown, path, missing, record) {
            (said, Some(way_out)) => format!("{said}. {way_out}"),
            (said, None) => said,
        }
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
                 {unlock}, then try again. If the project is on another device, run the \
                 commands there."
            )
        );
        for none in [None, Some(" \n")] {
            let told = told(none);
            assert!(told.contains("no reason was given"), "{told}");
            assert!(told.contains(unlock), "{told}");
            assert!(told.ends_with(ON_ANOTHER_DEVICE), "{told}");
        }
        let creating = told(Some("cagents:6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a47"));
        assert!(creating.contains("while creating it"), "{creating}");
        assert!(!creating.contains("6f1c1f0e"), "{creating}");
        assert!(creating.ends_with(ON_ANOTHER_DEVICE), "{creating}");
    }

    #[test]
    fn a_branch_held_by_a_dead_record_is_told_with_what_is_known_of_it() {
        let told = |record: DeadRecord| {
            let clearable = record.clearable();
            let error = ValidationError::BranchCheckedOut {
                branch: "topic".into(),
                path: "/my work".into(),
                missing: true,
                record,
            };
            (error.to_string(), clearable)
        };
        let remove = "`git worktree remove '/my work'`";
        let (gone, clearable) = told(DeadRecord::Gone);
        assert!(clearable);
        assert!(
            gone.contains("folder is gone") && gone.contains(remove),
            "{gone}"
        );

        let (unsure, clearable) = told(DeadRecord::Unsure);
        assert!(!clearable);
        assert!(unsure.contains("a disk that isn't connected"), "{unsure}");
        for lost in [&gone, &unsure] {
            assert!(lost.contains("commits in its submodules"), "{lost}");
        }

        let (locked, clearable) = told(DeadRecord::Locked(Some("on the blue disk".into())));
        assert!(!clearable);
        assert!(locked.contains("locked: on the blue disk."), "{locked}");
        assert!(
            locked.contains("`git worktree unlock '/my work'`"),
            "{locked}"
        );
        assert!(!locked.contains(remove), "{locked}");
        for commands in [&gone, &unsure, &locked] {
            assert!(commands.contains("on another device"), "{commands}");
        }

        // Nothing takes back one that only reads like cagents' own.
        let (alike, clearable) = told(DeadRecord::Locked(Some(format!(
            "{REMOVAL_LOCK} too often"
        ))));
        assert!(
            !clearable && alike.contains("git worktree unlock"),
            "{alike}"
        );

        let (own, clearable) = told(DeadRecord::Locked(Some(format!("{RESTORE_LOCK} (6f1c)"))));
        assert!(clearable);
        assert!(!own.contains("unlock") && !own.contains("6f1c"), "{own}");

        // As a device from before the record was told says it.
        let older = r#"{"BranchCheckedOut":{"branch":"topic","path":"/x","missing":true}}"#;
        assert!(matches!(
            serde_json::from_str::<ValidationError>(older).unwrap(),
            ValidationError::BranchCheckedOut {
                record: DeadRecord::Unsure,
                ..
            }
        ));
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
            // Somebody's own reason, which cagents never takes back.
            (
                "cagents is deleting this worktree too often",
                "Locked: cagents is deleting this worktree too often",
            ),
            (
                "cagents is restoring this worktree by hand",
                "Locked: cagents is restoring this worktree by hand",
            ),
        ] {
            assert_eq!(lock_label(Some(reason)), label);
        }
    }
}
