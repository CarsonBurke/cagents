//! Whether Close may retire the pane of a terminal that is gone.
//!
//! The proof reads what only the computer running the terminal can show: the
//! daemon's recovery lease, hosted providers, holder registry and process
//! table. Every window sends [`crate::device_service::Operation::CloseTerminalProof`]
//! to the daemon that would host the terminal.

use serde::{Deserialize, Serialize};

use crate::{
    model::TerminalSession,
    upgrade::UnreadableProcess,
    workspace_model::{removal::TerminalCleanupAuthority, views::TerminalRemovalBasis},
};

#[cfg(any(feature = "host", feature = "ui"))]
mod prove;
#[cfg(any(feature = "host", feature = "ui"))]
pub use prove::*;

/// "ssh-agent (PID 4242)", or "A process (PID 4242)" once it has gone.
pub fn named_process(name: Option<&str>, pid: u32) -> String {
    match name {
        Some(name) => format!("{name} (PID {pid})"),
        None => format!("A process (PID {pid})"),
    }
}

/// Why Close kept a pane, for the person who asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptPane {
    pub reason: String,
    /// When these are all that's in the way, the person may close the pane and
    /// leave them running. Empty otherwise.
    pub unreadable: Vec<UnreadableProcess>,
}

impl KeptPane {
    /// The reason with the pane's button by the name it has here. Some
    /// sentences, and every daemon that wasn't updated yet, call it Retry.
    pub fn shown(&self) -> String {
        self.reason
            .replace("Use Retry", "Press Try again")
            .replace("Try Retry", "Press Try again")
    }
}

impl From<String> for KeptPane {
    fn from(reason: String) -> Self {
        Self {
            reason,
            unreadable: Vec::new(),
        }
    }
}

impl From<&str> for KeptPane {
    fn from(reason: &str) -> Self {
        reason.to_owned().into()
    }
}

/// What a device window asks of the device's daemon: prove `session`'s terminal
/// is gone there, under the authority its Close holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloseProofRequest {
    pub session: TerminalSession,
    /// The unreadable processes the person chose to close the pane beside.
    pub leave: Vec<UnreadableProcess>,
    pub authority: TerminalCleanupAuthority,
}

/// Submit the retained conversation Close only after its terminal proof
/// reached the window. The device checks this basis under its recovery lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetainedCloseRequest {
    pub source: TerminalSession,
    pub authority: TerminalCleanupAuthority,
    pub basis: TerminalRemovalBasis,
    pub conversation: Box<crate::chat::Session>,
}

/// The device's answer. A refusal is an answer, not an error: it is what the
/// pane's Close shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CloseProofReply {
    /// Nothing there runs the terminal, and this is the removal basis read
    /// before that was checked, which the removal must still follow.
    Proven(TerminalRemovalBasis),
    Kept(KeptPane),
    /// This is the pane of a retained agent conversation. The proof changes
    /// nothing; the window can confirm a separate, checked conversation Close.
    Retained {
        basis: TerminalRemovalBasis,
        conversation: Box<crate::chat::Session>,
    },
}
