//! A person deleting one worktree from the app. The daemon reviews what the
//! deletion would lose, the person confirms that review, and the deletion
//! runs only while the worktree still matches it.
//!
//! Content a snapshot can keep is always saved before Git removes anything,
//! so nothing here asks whether to save it. Files whose saved form differs and
//! nested repositories need [`Confirmed::discard`]. Ignored files are deleted
//! unsaved without it: the review names them, except unchanged copies of the
//! main checkout's own, and its token binds them.
use std::path::{Path, PathBuf};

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
    /// Not in this revision's frames: `terminal_ipc::named::JudgedWorktree`
    /// carries it beside them. `None` from a daemon that predates that, and
    /// for a folder that is gone.
    #[serde(skip)]
    pub judgement: Option<Judgement>,
}

/// What an [`Inspection`] leaves open about a removal: by one set of rules for
/// the app's dialog, `cagents work rm` and the automatic deletion. It travels
/// as JSON, so it can gain fields that an older peer passes over.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Judgement {
    /// Changes wait in the stash for this worktree, or that can't be told.
    pub stash: Option<String>,
    /// Files discarded there can't be put back once it is gone, or whether there
    /// are any can't be told. Only of a plan: a review says so in
    /// [`Content::WithDiscards`].
    pub discarded: Option<String>,
    /// Where the copies of those files are, for a person to copy what they need.
    pub copies: Option<String>,
    /// Why landed work isn't known to be in the project's default branch.
    pub elsewhere: Option<String>,
    /// An open pull request that merges into the worktree's branch.
    pub base_of: Option<u64>,
    /// Why there may be such a pull request that nobody knows of.
    pub unread: Option<String>,
    /// The ignored folders tools fill again, as this project lists them.
    /// `None` when its list can't be read, so none may be passed over.
    pub disposable: Option<Vec<String>>,
}

impl Judgement {
    /// Why the branch shouldn't go unless somebody says so, as sentences. The
    /// stash comes first, since nothing else shows it.
    pub fn reasons(&self) -> Vec<String> {
        let base_of = self
            .base_of
            .map(|number| format!("open pull request #{number} merges into its branch"));
        [
            self.stash.as_deref(),
            self.elsewhere.as_deref(),
            base_of.as_deref(),
            self.unread.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(sentence)
        .collect()
    }

    /// [`Self::stash`] as a sentence.
    pub fn stashed(&self) -> Option<String> {
        self.stash.as_deref().map(sentence)
    }

    /// [`Self::discarded`] as a sentence. It says nothing about the branch.
    pub fn undo_lost(&self) -> Option<String> {
        self.discarded.as_deref().map(sentence)
    }
}

/// What Git said of an error follows a colon and is cut to one short line; the
/// field has it all. The words before it are cagents' own and stay whole, since
/// "…, not in the default branch" means the opposite without its end.
fn sentence(reason: &str) -> String {
    const LIMIT: usize = 120;
    let reason = match reason.split_once(": ") {
        Some((own, error)) => {
            let error = crate::chat::unfinished::one_line(error, LIMIT);
            format!("{own}: {error}")
        }
        None => reason.to_owned(),
    };
    let mut characters = reason.trim_end_matches(['.', '…']).chars();
    let end = if reason.ends_with('…') { '…' } else { '.' };
    characters.next().map_or_else(String::new, |first| {
        first
            .to_uppercase()
            .chain(characters)
            .chain([end])
            .collect()
    })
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
    /// can't be put back afterwards. No snapshot holds them. Also only for a client
    /// that offered [`Capability::WorktreeDisconnected`].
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
        if capabilities.contains(Capability::WorktreeDisconnected) {
            return self;
        }
        self.content = match self.content {
            Content::Disconnected { branch, token } => Content::Missing { branch, token },
            Content::WithDiscards { mut inspection, .. } => {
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
        let inspection = self.inspection()?;
        match &inspection.verdict {
            Verdict::Blocked(blocker) => Some(refusal(blocker, &inspection.path)),
            _ => None,
        }
    }
}

/// What keeps the worktree at `path`, as the person deleting reads it.
fn refusal(blocker: &Blocker, path: &Path) -> String {
    match blocker {
        Blocker::GitTooOld { version } => {
            format!("{version} is too old to check what would be lost. Update Git, then try again.")
        }
        Blocker::RefStorage => {
            "This repository stores its branches in a format cagents can't protect while \
             deleting. Use git worktree remove in a terminal."
                .into()
        }
        Blocker::NotRegistered => "Git no longer lists this worktree.".into(),
        Blocker::Primary | Blocker::Bare => "The primary worktree can't be deleted.".into(),
        // The daemon answers with the reason, except for a creation's lock,
        // which the window may clear; one from before it did never says.
        Blocker::Locked => format!(
            "This worktree is locked. If cagents is still creating it, try again in a moment. If \
             nothing needs the lock any more, run {}, then try again. {}",
            cagents_repository::git::unlock_command(path, path),
            cagents_repository::git::ON_ANOTHER_DEVICE
        ),
        Blocker::Prunable => {
            "Git's record of this worktree is broken. Run git worktree repair, then try again."
                .into()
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
             with git update-index --no-skip-worktree, then try again."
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
