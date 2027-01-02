//! A person deleting one worktree from the app. The daemon reviews what the
//! deletion would lose, the person confirms that review, and the deletion
//! runs only while the worktree still matches it.
//!
//! Content a snapshot can keep is always saved before Git removes anything,
//! so nothing here asks whether to save it. Files whose saved form differs and
//! nested repositories need [`Confirmed::discard`]. Ignored files are deleted
//! unsaved without it: the review names them, and its token binds them.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
    model::TerminalId,
    terminal_ipc::capabilities::{Capabilities, Capability},
    worktree_cleanup::RemovedWorktree,
    worktree_content::{Blocker, IgnoredEntry, Inspection, Snapshot, Verdict},
};

/// How long the client waits for either request. Reading a large tree of
/// build output can take minutes, and the daemon bounds each step.
pub(crate) const DEADLINE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// What deleting the worktree at `path` of `repository` would lose.
    /// Changes nothing.
    Review {
        repository: PathBuf,
        path: PathBuf,
    },
    Delete(Box<Confirmed>),
}

/// The review a person accepted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmed {
    pub repository: PathBuf,
    pub path: PathBuf,
    /// The accepted review's [`Review::token`].
    pub token: String,
    /// The accepted review's [`Review::sessions`], which the deletion closes.
    pub sessions: Vec<Session>,
    /// Delete what a snapshot cannot keep.
    pub discard: bool,
    /// Also delete the branch; allowed only when its work landed.
    pub delete_branch: bool,
}

/// A session the deletion closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: TerminalId,
    pub kind: SessionKind,
    /// Closing it ends something: its agent is in the middle of a turn, waits
    /// for the person in one, or left a background task running.
    pub working: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    Chat,
    Terminal,
}

/// What a deletion would keep, save and lose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub content: Content,
    /// The merged pull request whose head is the worktree's commit.
    pub merged_pull_request: Option<u64>,
    /// Commits on no remote, when the repository has one.
    pub unpushed: Option<u32>,
    pub sessions: Vec<Session>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Content {
    Inspected(Inspection),
    /// The folder is already gone, so only Git's record of it is left to
    /// remove, which `token` binds.
    Missing {
        branch: Option<String>,
        token: String,
    },
    /// The same, but the folder may be on a disk that isn't connected. Only for
    /// a client that offered [`Capability::WorktreeDisconnected`]; see
    /// [`Review::readable_by`].
    Disconnected {
        branch: Option<String>,
        token: String,
    },
    /// Inspected, and files somebody discarded there, of which copies are kept,
    /// can't be put back afterwards. No snapshot holds them. Only for a client that
    /// offered [`Capability::WorktreeDiscards`]; see [`Review::readable_by`].
    WithDiscards {
        inspection: Inspection,
        /// Says so in a sentence.
        discarded: String,
    },
}

impl Review {
    /// As a client that offered `capabilities` can read it. What an older one
    /// says of [`Content::Missing`] also asks about the disk, and it names
    /// ignored files among what is lost.
    pub fn readable_by(mut self, capabilities: Capabilities) -> Self {
        self.content = match self.content {
            Content::Disconnected { branch, token }
                if !capabilities.contains(Capability::WorktreeDisconnected) =>
            {
                Content::Missing { branch, token }
            }
            Content::WithDiscards { mut inspection, .. }
                if !capabilities.contains(Capability::WorktreeDiscards) =>
            {
                let discarded = IgnoredEntry {
                    path: "discarded files that Undo could still put back".into(),
                    directory: false,
                };
                inspection.ignored.insert(0, discarded);
                inspection.ignored_total += 1;
                Content::Inspected(inspection)
            }
            content => content,
        };
        self
    }

    /// Binds a confirmation to this review; `None` while nothing may be
    /// deleted.
    pub fn token(&self) -> Option<&str> {
        match &self.content {
            Content::Inspected(inspection) | Content::WithDiscards { inspection, .. } => {
                inspection.token.as_deref()
            }
            Content::Missing { token, .. } | Content::Disconnected { token, .. } => Some(token),
        }
    }

    pub fn inspection(&self) -> Option<&Inspection> {
        match &self.content {
            Content::Inspected(inspection) | Content::WithDiscards { inspection, .. } => {
                Some(inspection)
            }
            Content::Missing { .. } | Content::Disconnected { .. } => None,
        }
    }

    pub fn working(&self) -> usize {
        self.sessions
            .iter()
            .filter(|session| session.working)
            .count()
    }

    /// Whether confirming the deletion needs [`Confirmed::discard`]. Ignored
    /// files, which are also lost, don't: see [`Inspection::ignored`].
    pub fn loses_content(&self) -> bool {
        self.inspection().is_some_and(|inspection| {
            matches!(
                inspection.verdict,
                Verdict::Unsaved {
                    beyond_snapshot: true,
                    ..
                }
            )
        })
    }

    /// Why this worktree can't be deleted, and what to do about it.
    pub fn refusal(&self) -> Option<String> {
        match &self.inspection()?.verdict {
            Verdict::Blocked(blocker) => Some(refusal(blocker)),
            _ => None,
        }
    }
}

/// A blocker as the person deleting reads it.
fn refusal(blocker: &Blocker) -> String {
    match blocker {
        Blocker::GitTooOld { version } => {
            format!("{version} is too old to check what would be lost. Update Git, then try again.")
        }
        Blocker::RefStorage => {
            format!(
                "This repository uses an unsupported Git reference storage format. cagents can't \
                 lock its refs while deleting, so nothing was deleted. To delete the worktree, \
                 run git worktree remove in {}.",
                crate::device::a_terminal()
            )
        }
        Blocker::NotRegistered => "Git no longer lists this worktree.".into(),
        Blocker::Primary | Blocker::Bare => "The primary worktree can't be deleted.".into(),
        Blocker::Locked => {
            format!(
                "This worktree is locked. Unlock it with git worktree unlock in {} first.",
                crate::device::a_terminal()
            )
        }
        Blocker::Prunable => {
            format!(
                "Git's record of this worktree is broken. Run git worktree repair in {}, then try \
                 again.",
                crate::device::a_terminal()
            )
        }
        Blocker::UnbornHead => {
            "This worktree's branch has no commits, so its files can't be saved first. Commit \
             them, then try again."
                .into()
        }
        Blocker::Operation(operation) => {
            format!("A {operation} is in progress here. Finish or abort it, then try again.")
        }
        Blocker::Unmerged => {
            "Some files have unresolved conflicts. Resolve them, then try again.".into()
        }
        Blocker::WorktreeRefs(name) => {
            format!("Only this worktree has the ref {name}. Delete the ref, then try again.")
        }
        Blocker::Submodule(path) => format!(
            "Git doesn't track the files in the submodule folder {path}. Move or delete them, \
             then try again."
        ),
        Blocker::NestedWorktree(path) => {
            format!("Another worktree is inside this one, at {path}. Delete that one first.")
        }
        Blocker::SkipWorktree(path) => format!(
            "{path} is marked skip-worktree, which hides its changes from Git. Clear the mark \
             with git update-index --no-skip-worktree in {}, then try again.",
            crate::device::a_terminal()
        ),
        Blocker::Unremovable(path) => {
            format!("cagents can't read and change {path}. Fix its permissions, then try again.")
        }
        Blocker::MountPoint(path) => {
            format!("Another file system is mounted at {path}. Unmount it, then try again.")
        }
        Blocker::TooLarge { .. } => {
            "The untracked files are too large to save first. Move or delete them, then try \
             again."
                .into()
        }
        Blocker::TooManyFiles { .. } => {
            "This worktree has too many files to check. Delete build output or dependencies, \
             then try again."
                .into()
        }
    }
}

impl crate::terminal_ipc::named::Operation for Request {
    const CAPABILITY: Capability = Capability::WorktreeDeletion;
    type Reply = Reply;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Reviewed(Box<Review>),
    /// What the deletion would lose or close is no longer what was
    /// confirmed. The worktree is untouched, though sessions the person
    /// agreed to close may have been closed.
    Changed {
        reason: String,
    },
    Deleted(Box<Deleted>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    /// `None` when the folder was already gone.
    pub worktree: Option<RemovedWorktree>,
    /// Where the unsaved work went.
    pub snapshot: Option<Snapshot>,
    pub deleted_branch: Option<String>,
    /// Why the branch was kept although its deletion was confirmed.
    pub branch_error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The person can't tell from the worktree why it is refused, and a
    /// detached worktree has no branch, so the words claim neither.
    #[test]
    fn a_ref_storage_refusal_says_why_and_that_nothing_was_deleted() {
        for refusal in [
            refusal(&Blocker::RefStorage),
            Blocker::RefStorage.to_string(),
        ] {
            for part in [
                "unsupported Git reference storage format",
                "nothing was deleted",
                "git worktree remove",
            ] {
                assert!(refusal.contains(part), "{refusal}");
            }
            assert!(!refusal.contains("and its branch"), "{refusal}");
        }
    }
}
