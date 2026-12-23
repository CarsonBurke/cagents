//! What ended in a chat's own background, for a provider that does not wake
//! its agent then.
//!
//! The chat's helper decides which ends its agent has not heard of. One from
//! before it reported them reports none.

use super::Outcome;
use crate::chat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Command,
    Subagent,
}

#[derive(Debug, Clone)]
pub(super) struct Ended {
    /// Names this end within the conversation, and no other.
    pub(super) id: String,
    pub(super) kind: Kind,
    /// The command line or the subagent's name, as the provider gave it.
    pub(super) label: String,
    pub(super) outcome: Outcome,
    pub(super) ended_unix_ms: u64,
}

pub(super) struct Own {
    pub(super) ended: Vec<Ended>,
    /// The commands and subagents still at work. Codex does not tell a
    /// server that stays up from a build, so this counts both.
    pub(super) running: usize,
}

/// What `chat` reports of its own background, read from what is already held.
pub(super) fn of(chat: &chat::runtime::Handle) -> Own {
    Own {
        ended: chat
            .background_ends()
            .into_iter()
            .map(|end| Ended {
                id: end.id,
                kind: if end.subagent {
                    Kind::Subagent
                } else {
                    Kind::Command
                },
                label: end.label,
                outcome: if end.failed {
                    Outcome::Failed
                } else {
                    Outcome::Finished
                },
                ended_unix_ms: end.at,
            })
            .collect(),
        running: chat.background_commands().len() + chat.background_subagents().len(),
    }
}
