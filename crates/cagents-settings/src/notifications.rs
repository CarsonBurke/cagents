//! Which notifications the person asked for.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub enabled: bool,
    pub success: bool,
    pub failure: bool,
    pub waiting: bool,
    pub while_focused: bool,
    pub review_requests: bool,
    /// Explicit opt-in; existing configurations retain metadata-only alerts.
    pub message_previews: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: true,
            success: true,
            failure: true,
            waiting: true,
            while_focused: false,
            review_requests: true,
            message_previews: false,
        }
    }
}

/// How long the daemon waits for a test notification's outcome. It covers
/// a portal connection and the notification itself, each bounded by the
/// daemon's own portal timeout, behind at most one bounded delivery batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Enabled,
    Success,
    Failure,
    Waiting,
    WhileFocused,
    ReviewRequests,
    MessagePreviews,
}

impl Preferences {
    pub fn get(self, field: Field) -> bool {
        match field {
            Field::Enabled => self.enabled,
            Field::Success => self.success,
            Field::Failure => self.failure,
            Field::Waiting => self.waiting,
            Field::WhileFocused => self.while_focused,
            Field::ReviewRequests => self.review_requests,
            Field::MessagePreviews => self.message_previews,
        }
    }
    pub fn set(&mut self, field: Field, value: bool) {
        *match field {
            Field::Enabled => &mut self.enabled,
            Field::Success => &mut self.success,
            Field::Failure => &mut self.failure,
            Field::Waiting => &mut self.waiting,
            Field::WhileFocused => &mut self.while_focused,
            Field::ReviewRequests => &mut self.review_requests,
            Field::MessagePreviews => &mut self.message_previews,
        } = value;
    }
}
