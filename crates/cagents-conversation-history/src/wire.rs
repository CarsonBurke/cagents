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
}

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
}

fn yes() -> bool {
    true
}

/// What the daemon says of a listing it no longer has: one it dropped as
/// idle, or one a daemon before a restart opened.
pub const EXPIRED: &str = "The list of conversations went out of date before it was read. Open Resume again to list them.";
