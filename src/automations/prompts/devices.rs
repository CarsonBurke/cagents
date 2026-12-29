//! Which linked devices' prompts an automation on this computer answers, as a
//! person chooses it here. [`super::remote`] is how the devices then give them.
//!
//! The choice is kept with this computer's links. The device keeps its own
//! record of whom it gives prompts to, and what that says is what holds.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::device_trust::RelayState;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// The devices linked here, and what each is to `automation`.
    Read { automation: Uuid },
    /// `automation` answers the prompts of exactly `devices`, and with `every`
    /// also of each device a person links later. A device stopped there is
    /// allowed again only by being named here.
    Choose {
        automation: Uuid,
        every: bool,
        devices: Vec<String>,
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
    /// Their names.
    pub automations: Vec<String>,
    /// Whether they answer the device's prompts now. Otherwise a person has yet
    /// to choose it, as after an agent linked it.
    pub confirmed: bool,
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
