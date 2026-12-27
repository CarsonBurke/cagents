//! What a device window asks the device's daemon about its histories, and
//! what it answers. Both travel as JSON text in
//! [`cagents::device_service::Operation::ConversationHistory`], so a field can
//! be added without moving the IPC protocol.
use crate::account::{
    Account,
    probe::conversations::{Listed, Unlisted},
};
use crate::chat;
use crate::conversation_search::Unsearched;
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
    DraftPermission {
        launch: chat::Launch,
        /// Older daemons report the mode of `launch` without this preference.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remembered: Option<String>,
    },
    /// The model a draft of `launch` that names none runs on, as the
    /// device's provider settings name it
    /// ([`crate::chat::draft_model::configured`]).
    DraftModel { launch: chat::Launch },
    /// The exact path listed by this device's history catalog.
    TranscriptMissing { path: PathBuf },
    /// Search the histories of this computer's own accounts, for a client
    /// that lists none itself, such as a paired phone's.
    Search(crate::conversation_search::Search),
    /// Look for `query` in everything said in the conversations kept here,
    /// for the person at a window that lists them itself. The first starts
    /// reading what was said, and one of no words does only that.
    Messages { query: String },
}

impl Request {
    /// Whether asking it again does no more than asking it once. Each is
    /// named, so that a new one has to be placed.
    #[cfg(feature = "ui")]
    pub(crate) fn only_reads(&self) -> bool {
        match self {
            Self::OpeningName { .. }
            | Self::Delivered { .. }
            | Self::Advanced { .. }
            | Self::DraftPermission { .. }
            | Self::DraftModel { .. }
            | Self::TranscriptMissing { .. }
            // What these have the device read is read once, however often
            // they are asked.
            | Self::Search(_)
            | Self::Messages { .. } => true,
            // A listing is one daemon's, for the connection that opened it.
            Self::Open { .. } | Self::Read { .. } | Self::Close { .. } => false,
            // Starts the provider's agent.
            Self::Agent { .. } => false,
        }
    }
}

/// The conversations in which somebody said some of a query's words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Messages {
    pub heard: Vec<Heard>,
    /// Transcripts looked through to their end, of how many there are.
    pub read: usize,
    pub total: usize,
    /// Whether more is being read, so asking again can find more.
    pub reading: bool,
    /// Whether reading stopped short, so what was said may be missing.
    pub failed: bool,
}

impl Messages {
    /// Why this isn't all that was said.
    pub fn unsearched(&self) -> Option<Unsearched> {
        if self.reading && much_left(self.read, self.total) {
            Some(Unsearched::Reading)
        } else if self.failed {
            Some(Unsearched::Partly)
        } else {
            self.reading.then_some(Unsearched::Latest)
        }
    }
}

/// Whether so many of `total` transcripts are still to be read that it is
/// worth telling of: the chats at work always have something new. Before they
/// are counted, all of them are.
pub fn much_left(read: usize, total: usize) -> bool {
    const FEW: usize = 10;
    total == 0 || total.saturating_sub(read) > FEW.max(total / 100)
}

/// What was said in a conversation of a query's words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heard {
    pub provider: crate::agent::Provider,
    /// The conversation's ID.
    pub conversation: String,
    /// Which of the query's words were said, the first in the lowest bit.
    pub words: u64,
    /// Whether one message has the query as typed.
    pub whole: bool,
    /// Whether one message has all of its words.
    pub together: bool,
    /// What was said around the query as typed, or else around its words, the
    /// first few that were said apart each on its own.
    pub passages: Vec<Passage>,
}

/// A line of a message around what was looked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passage {
    /// Whether the person wrote the message, rather than the agent.
    pub by_reader: bool,
    pub text: String,
}

/// A remembered mode can enter the launch only if the device checked it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftPermissionResolution {
    /// The mode the draft starts in: the remembered one, or the nearest
    /// stricter one where policy forbids it. `None` when there is none and
    /// the person has to choose.
    pub mode: Option<String>,
    /// Whether the launch has to name `mode`. An older device leaves it
    /// `false` for a `mode` that is the provider's own default instead.
    pub apply_remembered: bool,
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
    DraftPermissionResolved(DraftPermissionResolution),
    DraftModel(Option<String>),
    TranscriptMissing(bool),
    Search(crate::conversation_search::Found),
    Messages(Messages),
}

/// What a daemon says of a request it doesn't know, which one from before the
/// request existed says as well.
pub const UNKNOWN: &str = "This computer asked for conversations in a way the device doesn't understand. Update cagents on both, then open Resume again.";

fn yes() -> bool {
    true
}

/// What the daemon says of a listing it no longer has: one it dropped as
/// idle, or one a daemon before a restart opened.
pub const EXPIRED: &str = "The list of conversations went out of date before it was read. Open Resume again to list them.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_say_why_they_are_not_all_that_was_said() {
        let of = |read, total, reading, failed| {
            Messages {
                heard: Vec::new(),
                read,
                total,
                reading,
                failed,
            }
            .unsearched()
        };
        assert_eq!(of(900, 900, false, false), None);
        // Nothing has been counted yet.
        assert_eq!(of(0, 0, true, false), Some(Unsearched::Reading));
        assert_eq!(of(40, 900, true, true), Some(Unsearched::Reading));
        assert_eq!(of(890, 900, true, false), Some(Unsearched::Latest));
        assert_eq!(of(890, 900, true, true), Some(Unsearched::Partly));
        assert_eq!(of(900, 900, false, true), Some(Unsearched::Partly));
    }

    #[test]
    fn draft_permission_requests_keep_the_legacy_preview_wire_shape() {
        #[derive(Debug, Serialize, Deserialize)]
        enum LegacyRequest {
            DraftPermission { launch: chat::Launch },
        }

        let launch = chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        };
        let legacy = LegacyRequest::DraftPermission {
            launch: launch.clone(),
        };
        let old_json = serde_json::to_string(&legacy).unwrap();
        let current = Request::DraftPermission {
            launch: launch.clone(),
            remembered: None,
        };
        assert_eq!(serde_json::to_string(&current).unwrap(), old_json);
        assert!(matches!(
            serde_json::from_str::<Request>(&old_json).unwrap(),
            Request::DraftPermission { launch: received, remembered: None } if received == launch
        ));
        let current = Request::DraftPermission {
            launch: launch.clone(),
            remembered: Some("acceptEdits".into()),
        };
        let current_json = serde_json::to_string(&current).unwrap();
        assert!(matches!(
            serde_json::from_str::<LegacyRequest>(&current_json).unwrap(),
            LegacyRequest::DraftPermission { launch: received } if received == launch
        ));
    }
}
