//! What the person decides about a pull request, or about a branch without
//! one, as `cagents work` has the daemon do it.
//!
//! Each is done once, while it is asked for, at the commit the person was
//! shown. The daemon keeps nothing of it: nothing waits for checks, is tried
//! again, or goes on after a restart. When its answer is lost, GitHub is what
//! says whether it happened.
//!
//! Both sides travel as JSON in a named operation, so a field added here
//! needs a default.
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::github_identity::PullRequestKey;

/// Every commit is named by its full ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    /// Merges a pull request that GitHub finds ready. Refused once its last
    /// commit isn't `head` or it goes into another branch than `into`.
    Merge {
        pull_request: PullRequestKey,
        head: String,
        into: String,
    },
    /// Closes a pull request without merging it, and keeps its branch.
    Close {
        pull_request: PullRequestKey,
        head: String,
    },
    /// Pushes `head`, the last commit of `branch`, and opens a pull request
    /// into `into` for it. Refused when the branch has an open one already.
    Open {
        /// The open project it is in.
        project: PathBuf,
        branch: String,
        head: String,
        into: String,
    },
}

/// What came of an [`Act`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Merged,
    Closed,
    Opened {
        number: u64,
        url: String,
    },
    /// It wasn't done, and why.
    Refused {
        reason: String,
    },
    /// An answer was lost, so it may have been done. A reason says in full
    /// what isn't known.
    Unknown {
        #[serde(default)]
        reason: Option<String>,
    },
}
