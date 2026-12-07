//! What a device window asks the device's daemon about its histories, and
//! what it answers. Both travel as JSON text in
//! [`cagents::device_service::Operation::ConversationHistory`], so a field can
//! be added without moving the IPC protocol.
use crate::account::{
    Account,
    probe::conversations::{Listed, Unlisted},
};
use crate::chat;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Directories one request asks about at most.
pub const MAX_PATHS: usize = 16_384;
/// The bytes of conversations one page sends at most, well under the IPC
/// frame's limit.
pub const PAGE_BYTES: usize = 3 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Find every transcript the seeds' providers keep, without reading
    /// them; say which of `check` no longer exist, and what each of
    /// `resolve` resolves to.
    Open {
        seeds: Vec<chat::Launch>,
        #[serde(default)]
        check: Vec<PathBuf>,
        #[serde(default)]
        resolve: Vec<PathBuf>,
    },
    /// Read the listing's transcripts from `from`.
    Read {
        listing: String,
        from: usize,
        limit: usize,
    },
    /// The window no longer needs the listing.
    Close { listing: String },
    /// Ask `account`'s agent for the conversations it keeps, unless `list`
    /// is false, and which of them something holds by their locks under
    /// `home` and which directories they ran in are gone: those it lists,
    /// or else `known`, what it listed before.
    Agent {
        account: Account,
        home: Option<PathBuf>,
        #[serde(default = "yes")]
        list: bool,
        #[serde(default)]
        known: Vec<(String, PathBuf)>,
    },
    /// The channel name the conversation `launch` resumes opens with
    /// ([`crate::opening_name`]).
    OpeningName { launch: chat::Launch },
    /// Whether `session`'s saved history shows `prompt` already sent after
    /// each of `anchors`, the messages it was held behind
    /// ([`crate::update::held_prompt_history::delivered`]).
    Delivered {
        session: Box<chat::Session>,
        anchors: Vec<crate::model::HeldPromptAnchor>,
        prompt: String,
    },
    /// For each conversation and the turn an update interrupted, whether its
    /// saved history has moved on past that turn
    /// ([`crate::update::in_flight::ResumePoint::advanced_on_disk`]). At most
    /// [`MAX_CHECKS`].
    Advanced {
        checks: Vec<(chat::Launch, crate::update::in_flight::ResumePoint)>,
    },
    /// The permission mode a draft of `launch` starts in, as the device's
    /// provider configuration chooses it
    /// ([`crate::chat::draft_permission::draft`]).
    DraftPermission { launch: chat::Launch },
    /// The exact path listed by this device's history catalog.
    TranscriptMissing { path: PathBuf },
}

/// Conversations one [`Request::Advanced`] asks about at most.
pub const MAX_CHECKS: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Reply {
    Opened {
        listing: String,
        total: usize,
        missing: Vec<PathBuf>,
        /// Each of `resolve`, resolved, when it resolves elsewhere.
        resolved: Vec<(PathBuf, PathBuf)>,
    },
    Read(crate::Page),
    Closed,
    Agent {
        /// `None` when it was not asked to list them.
        listed: Option<Result<Option<Vec<Listed>>, Unlisted>>,
        held: Vec<String>,
        missing: Vec<PathBuf>,
    },
    OpeningName(Option<String>),
    Delivered(bool),
    /// One answer per check, in request order.
    Advanced(Vec<bool>),
    DraftPermission(Option<String>),
    TranscriptMissing(bool),
}

fn yes() -> bool {
    true
}

/// What the daemon says of a listing it no longer has: one it dropped as
/// idle, or one a daemon before a restart opened.
pub const EXPIRED: &str = "The list of conversations went out of date before it was read. Open Resume again to list them.";
