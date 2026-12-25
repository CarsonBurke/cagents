//! Searching the conversations this computer's providers keep, for a client
//! with no window: what it asks the daemon, and what the daemon answers.
//!
//! Both travel as JSON text in
//! [`Operation::ConversationHistory`](crate::device_service::Operation::ConversationHistory),
//! so a field can be added without moving the IPC protocol. The daemon reads
//! the histories and ranks them as the app's Resume conversation does.
use crate::{account::AccountId, agent::Provider};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Hits one answer holds at most.
pub const MAX_HITS: usize = 100;

/// The one request and reply of the daemon's history service that a client
/// without its catalog uses, spelled as that service's own enums spell them.
#[derive(Serialize)]
enum Request<'a> {
    Search(&'a Search),
}

#[derive(Deserialize)]
enum Reply {
    Search(Found),
}

impl Search {
    /// The text of [`Operation::ConversationHistory`] that asks for this.
    ///
    /// [`Operation::ConversationHistory`]: crate::device_service::Operation::ConversationHistory
    pub fn request(&self) -> serde_json::Result<String> {
        serde_json::to_string(&Request::Search(self))
    }
}

impl Found {
    /// What the daemon answered a [`Search::request`] with.
    pub fn of_reply(text: &str) -> serde_json::Result<Self> {
        let Reply::Search(found) = serde_json::from_str(text)?;
        Ok(found)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Search {
    /// Every word must match: loosely in the title and place, or whole
    /// anywhere in what was said. Empty lists the newest conversations.
    pub query: String,
    /// The projects and worktrees the client knows, which name where a
    /// conversation ran. One that ran in none of them has no place.
    pub places: Vec<Place>,
    /// Directories of projects that aren't among `places`. A conversation
    /// that ran in one of them has no place, even where a place surrounds it.
    #[serde(default)]
    pub elsewhere: Vec<PathBuf>,
    /// Only conversations that ran in one of `places`.
    pub placed_only: bool,
    /// Only this conversation, by its account and the provider's ID.
    pub exact: Option<(AccountId, String)>,
    /// Hits to skip and to answer with at most, up to [`MAX_HITS`].
    pub from: usize,
    pub limit: usize,
}

/// A directory conversations run in, and what the person calls it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub root: PathBuf,
    /// Matched like a title: the project's name, and the worktree's.
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// Best match first, and otherwise the newest first.
    pub hits: Vec<Hit>,
    /// How many conversations matched among those read so far.
    pub matched: usize,
    /// Whether transcripts remain to be read: asking again reads on, and
    /// may find more.
    pub reading: bool,
    /// Why what was said in the conversations wasn't all looked through, as
    /// far as it is known: a daemon from before this field doesn't tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsearched: Option<Unsearched>,
}

/// Why a search didn't look through everything that was said. Each passes, so
/// the same search can find more later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unsearched {
    /// Much of it is still to be read for the first time.
    Reading,
    /// Only the latest is still to be read, which takes a moment.
    Latest,
    /// Some of it couldn't be read, or not in the time a search has.
    Partly,
    /// None of it could be searched.
    Failed,
    /// A reason from a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    pub provider: Provider,
    pub account: AccountId,
    /// The provider's own ID for the conversation.
    pub conversation: String,
    pub transcript: PathBuf,
    pub directory: PathBuf,
    /// The directory no longer exists, so the conversation can't go on in it.
    pub directory_gone: bool,
    /// Where it ran, as an index into [`Search::places`].
    pub place: Option<usize>,
    pub title: String,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub updated_at_unix_ms: i64,
    /// Messages the person wrote and replies the provider gave.
    pub messages: u32,
    pub last_prompt: Option<String>,
    pub last_reply: Option<String>,
    /// What was said around the first word of the query that the title and
    /// place don't hold.
    pub passage: Option<String>,
}
