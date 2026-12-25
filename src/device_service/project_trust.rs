//! Which projects chats trust, for a window on another computer. The answers
//! are in the settings of the computer whose daemon starts the chats, so the
//! window asks that daemon for them, and to change them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    /// Whether a project without an answer is trusted.
    pub automatic: bool,
    /// The device's projects and every other folder answered for, by the path
    /// cagents records each under.
    pub projects: BTreeMap<String, InForce>,
}

/// What new chats in a project go by. The device works it out: the answers
/// alone don't say it, and the folders are the device's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InForce {
    pub trusted: bool,
    /// The other folder this one is off with, by its path.
    pub off_with: Option<String>,
}

/// What a window asks of a device about its answers. Each names the value it
/// leaves behind, so one sent from an outdated page can't turn another over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    SetAutomatic(bool),
    SetProject { project: String, trusted: bool },
}

/// All answers as they are now, whatever was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Answers(Answers),
    /// What the settings file says of them can't be used, so chats trust no
    /// project and nothing was changed.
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
        "can’t show or change its trusted projects here",
    )
}
