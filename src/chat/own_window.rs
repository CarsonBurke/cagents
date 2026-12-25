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
    /// The earliest row it holds. Rows that arrive later do not push it out:
    /// a reply that can't hold them too leaves out the newest.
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
    /// The rows it holds of a window that ends before the newest ones, from
    /// a reply to the same `rows`, `from` and `before`. While they are as
    /// they were, the reply is [`Scope::Kept`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Held>,
}
impl Ask {
    /// Whether the window that readers share answers this while it follows
    /// the newest messages.
    pub fn opening(&self) -> bool {
        self.rows <= OPENING_ROWS && self.from.is_none() && self.before.is_none() && !self.more
    }
}

/// Rows a reader holds of a window of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// The latest of them.
    pub last: String,
    /// The [`Scope::Own`] `rows` they came with.
    pub rows: u64,
}

/// Which window a reply shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// The one readers share, which follows the newest messages now.
    Shared,
    /// The one readers share, wherever it is: the process that keeps this
    /// conversation predates any other.
    SharedOnly,
    /// The reader's own, always whole.
    Own {
        /// It can hold no more, so going further back leaves out the newest.
        full: bool,
        /// What the provider has before it, when it holds everything the
        /// daemon has a copy of and that was less than was asked for.
        earlier: Earlier,
        /// Which state of the conversation's rows it was read from.
        rows: u64,
    },
    /// The rows the reader holds stand. The reply has the conversation's
    /// state without any.
    Kept,
    /// What the conversation left when the process that kept it ended,
    /// whole unless `after` is what it left: its newest messages, or where
    /// that process predates keeping those, the window its readers shared,
    /// wherever that was.
    Ended,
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
