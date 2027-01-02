//! The settings a computer's background service goes by, for a window on
//! another computer. They're in the settings of the computer the service runs
//! on, so the window asks the service for them, and to change them.
//!
//! [Trusted projects](super::project_trust) and [deleting finished
//! worktrees](super::worktree_cleanup) have requests of their own.

use serde::{Deserialize, Serialize};

/// What a computer's background service goes by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub notify_merged_worktrees: bool,
    pub managed_worktree_directory: String,
    pub work_stale_after_days: u16,
    pub credit_cagents_in_commits: bool,
    pub send_problems_back: bool,
    pub resume_sessions_after_reboot: bool,
    /// The version of that computer's Git, where it's known to be too old to
    /// credit cagents. `None` also where that computer couldn't tell.
    pub outdated_git: Option<String>,
}

/// One setting and the value it gets, so a change sent from an outdated page
/// can't turn another over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    NotifyMergedWorktrees(bool),
    ManagedWorktreeDirectory(String),
    WorkStaleAfterDays(u16),
    CreditCagentsInCommits(bool),
    SendProblemsBack(bool),
    ResumeSessionsAfterReboot(bool),
}

/// What a window asks of a computer about these settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    Change(Change),
}

/// The computer's settings as they stand now, whatever was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Settings(Settings),
    /// What `settings.toml` says of one of them can't be used, and nothing was
    /// changed.
    Unusable,
}

/// Asks the device this window was opened for, on a connection of its own that
/// `cancel` closes.
#[cfg(feature = "ui")]
pub fn ask_device(
    request: Request,
    cancel: &crate::process::CancellationToken,
) -> Result<Reply, super::Unanswered> {
    super::request_named(
        request,
        std::time::Duration::from_secs(15),
        cancel,
        "can’t show or change this setting here",
    )
}
