//! Which linked devices' prompts an automation on this computer answers, as a
//! person chooses it here. [`super::remote`] is how the devices then give them.
//!
//! The choice is kept with this computer's links. The device keeps its own
//! record of whom it gives prompts to, and what that says is what holds.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::device_trust::RelayState;

/// Why a device can't be chosen that isn't linked, or no longer is.
pub fn not_linked(device: &str) -> String {
    format!("{device}{NOT_LINKED_HERE}")
}

const NOT_LINKED_HERE: &str = " is not linked to this computer.";

/// `refusal` as a window reads it that shows the computer called `host`, which
/// made it and says "this computer" of itself.
pub fn seen_from<'a>(host: Option<&str>, refusal: &'a str) -> Cow<'a, str> {
    match host.zip(refusal.strip_suffix(NOT_LINKED_HERE)) {
        Some((host, device)) => format!("{device} is not linked to {host}.").into(),
        None => refusal.into(),
    }
}

/// Why another bot has no devices to answer.
pub const ONLY_EVERY_PROJECT: &str = "Only a bot that answers the permission prompts of every project can answer those on other devices";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The devices linked here, and what each is to `automation`.
    Read { automation: Uuid },
    /// `automation` answers the prompts of exactly `devices` and `again`, and
    /// with `every` also of each device a person links later. Of those stopped
    /// there, only `again` are allowed again: those the person picked by hand.
    /// So one stopped since `devices` were read stays stopped.
    Choose {
        automation: Uuid,
        every: bool,
        devices: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        again: Vec<String>,
    },
    /// `device` was linked. If a person did that, it goes to each automation
    /// that answers every device.
    Linked { device: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Devices(Devices),
    Linked(Linked),
}

/// What a new link means for the automations that answer every device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Linked {
    /// Their names, first that of the one that decides.
    pub automations: Vec<String>,
    /// Whether they may answer the device's prompts. Otherwise a person has yet
    /// to choose it, as after an agent linked it.
    pub confirmed: bool,
    /// Whether all of them are paused, so that none decides until it is on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Devices {
    pub every: bool,
    pub devices: Vec<Device>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub device: String,
    pub standing: Standing,
    /// How the connection its prompts come over stands, while there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<RelayState>,
}

/// What one linked device is to an automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// Its prompts stay there.
    NotChosen,
    /// Every device is chosen, but no person confirmed this one, as when an
    /// agent linked it.
    Unconfirmed,
    /// Chosen; the device wasn't told yet.
    Telling,
    /// The device gives its prompts to the automation.
    Allowed,
    /// Someone stopped it on the device.
    Stopped,
    /// Standing this version doesn't know.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The messages were recorded without these.
    #[test]
    fn what_was_added_is_left_out_unless_it_says_something() {
        let choose = |again| Request::Choose {
            automation: Uuid::nil(),
            every: false,
            devices: Vec::new(),
            again,
        };
        let linked = |paused| Linked {
            automations: Vec::new(),
            confirmed: true,
            paused,
        };
        let text = serde_json::to_string(&(choose(Vec::new()), linked(false))).unwrap();
        assert!(
            !text.contains("again") && !text.contains("paused"),
            "{text}"
        );
        for sent in [
            (choose(Vec::new()), linked(false)),
            (choose(vec!["laptop".into()]), linked(true)),
        ] {
            let text = serde_json::to_string(&sent).unwrap();
            let read: (Request, Linked) = serde_json::from_str(&text).unwrap();
            assert_eq!(read, sent);
        }
    }
}
