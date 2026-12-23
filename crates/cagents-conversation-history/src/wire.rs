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
    /// ([`crate::update::held_prompt_history::delivery`]).
    Delivered {
        session: Box<chat::Session>,
        anchors: Vec<crate::model::HeldPromptAnchor>,
        prompt: String,
        /// Whether files went with it. Set by a window that takes
        /// [`Reply::HeldDelivery`]; an older daemon ignores it and answers
        /// [`Reply::Delivered`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<bool>,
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
    /// The exact path listed by this device's history catalog.
    TranscriptMissing { path: PathBuf },
}

/// A remembered mode can enter the launch only if the device checked it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftPermissionResolution {
    pub mode: Option<String>,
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
    /// Whether the history shows the prompt sent. `false` is also what a
    /// history that can't say comes to.
    Delivered(bool),
    HeldDelivery(crate::update::held_prompt_history::Delivery),
    /// One answer per check, in request order.
    Advanced(Vec<bool>),
    DraftPermission(Option<String>),
    DraftPermissionResolved(DraftPermissionResolution),
    TranscriptMissing(bool),
}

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
