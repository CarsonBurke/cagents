//! Reading a conversation from a place of one reader's own. The windows of a
//! conversation share what the daemon presents of it, so paging back in one
//! moves them all. A phone keeps its own place instead: the newest messages
//! and those it loaded before them, wherever a window has gone.
use super::find::Earlier;
use crate::model::TerminalId;
use serde::{Deserialize, Serialize};

/// The rows a conversation opens with, which the shared window holds too.
pub const OPENING_ROWS: u32 = 128;

/// What one reader wants to be shown of a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub chat: TerminalId,
    /// The rows it wants at least, as far as one reply holds them.
    pub rows: u32,
    /// The earliest row it holds. Rows that arrive after it do not push it
    /// out before a reply is full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The row to end right before, for a reader who went back further than
    /// one reply holds. Without it, or once that row is gone, the reply ends
    /// with the newest one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The generation it holds, when that came as [`Scope::Shared`]. The reply
    /// can then be only what changed since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Asks the provider once more for earlier messages it failed to give.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}
impl Ask {
    /// Whether the window that readers share answers this while it follows
    /// the newest messages.
    pub fn opening(&self) -> bool {
        self.rows <= OPENING_ROWS && self.from.is_none() && self.before.is_none()
    }
}

/// Which window a reply shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// The one readers share, which follows the newest messages now.
    Shared,
    /// The one readers share, wherever it is: the process that keeps this
    /// conversation shows no other.
    SharedOnly,
    /// The reader's own, always whole.
    Own {
        /// It can hold no more, so going further back leaves out the newest.
        full: bool,
        /// What the provider has before it, when it holds everything the
        /// daemon has a copy of and that was less than was asked for.
        earlier: Earlier,
    },
}

/// Answers an [`Ask`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub scope: Scope,
    /// A [`crate::terminal_ipc::ServerResponse`] as postcard, as a read of the
    /// shared window answers with. It is passed on without being decoded.
    #[serde(with = "serde_bytes")]
    pub response: Vec<u8>,
}

impl Reply {
    /// The answer as a read of the shared window gives it, and which window
    /// it shows.
    pub fn decode(&self) -> Result<(Scope, crate::terminal_ipc::ServerResponse), postcard::Error> {
        Ok((self.scope, postcard::from_bytes(&self.response)?))
    }
}
