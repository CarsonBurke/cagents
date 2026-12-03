//! Provider conversation listings available to both ends of the device wire.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// One conversation as the agent lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub id: String,
    /// The directory the conversation works in.
    pub directory: PathBuf,
    pub title: Option<String>,
    pub updated_at_unix_ms: Option<i64>,
}

/// Why an agent's conversations could not be listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unlisted {
    /// It needs its sign-in first.
    SignedOut,
    /// It failed, stopped or did not answer in time. What went wrong is
    /// logged, so a provider's raw error does not enter the picker.
    Failed,
}

/// One remote entry and the observations about it made on its own device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceConversation {
    pub conversation: Listed,
    /// The provider's lock was held when the device checked.
    pub held: bool,
    /// The working directory was absent when the device checked.
    pub directory_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceListing {
    /// Where the provider keeps the conversations it listed, resolved by the
    /// device for identity comparison against its saved chats.
    pub history_home: Option<PathBuf>,
    pub conversations: Result<Option<Vec<DeviceConversation>>, Unlisted>,
    /// The response size budget left some of the provider's entries out.
    pub truncated: bool,
}
