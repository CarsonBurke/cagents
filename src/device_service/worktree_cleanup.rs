//! Automatic deletion of finished worktrees on another computer. The policy
//! lives in the settings of the computer whose background service deletes
//! worktrees, so a window asks that background service to read and change it.

use serde::{Deserialize, Serialize};

/// What automatic finished-worktree deletion is set to on a computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Whether this computer's operating system supports automatic deletion
    /// (Linux only, where open files and processes using a folder can be checked).
    pub supported: bool,
    /// Whether automatic deletion is turned on.
    pub enabled: bool,
    /// Hours a finished worktree must stay untouched before deletion.
    pub after_hours: u16,
}

/// What a window asks of a computer about its automatic finished-worktree
/// deletion setting. Single-field writes prevent a stale page from flipping an
/// unrelated field; `Apply` is for an explicit apply-to-all action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    SetEnabled(bool),
    SetAfterHours(u16),
    Apply { enabled: bool, after_hours: u16 },
}

/// The computer's policy as it stands now, whatever was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Policy(Policy),
    /// What `settings.toml` says of finished-worktree deletion can't be used,
    /// so nothing is deleted automatically and nothing was changed.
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
        "can’t show or change its finished-worktree deletion settings here",
    )
}

/// Asks a specific saved device without starting its background service if it
/// isn't already running.
#[cfg(feature = "ui")]
pub fn ask_endpoint(
    endpoint: crate::device::DeviceEndpoint,
    device_name: &str,
    request: Request,
    cancel: &crate::process::CancellationToken,
) -> Result<Reply, super::Unanswered> {
    super::request_named_endpoint(
        endpoint,
        device_name,
        request,
        std::time::Duration::from_secs(15),
        cancel,
        "can’t show or change its finished-worktree deletion settings here",
    )
}
