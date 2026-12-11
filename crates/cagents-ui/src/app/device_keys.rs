//! Which device each of the window's projects, channels and panes lives on.
//!
//! Every project is on one device, whose daemon holds its channels, terminals
//! and chats. A channel is on its project's device and a pane on its channel's.
//! A pane's device is never inferred from its directory: two devices can hold
//! the same path. Actions resolve the device to its endpoint just before they
//! run, and a device that isn't connected stops the action instead of sending
//! it to another device.

use std::collections::HashMap;

use crate::{
    device::{DeviceEndpoint, DeviceKey, DeviceUnavailable},
    model::{CardId, ChannelId, ProjectId},
};

use super::Cagents;

/// The device of each project that is not on the window's primary device.
/// Only a project added from another device's daemon has an entry, so a
/// window that shows one device holds none.
#[derive(Debug, Default)]
pub(super) struct ProjectDevices(HashMap<ProjectId, DeviceKey>);

impl ProjectDevices {
    pub(super) fn device(&self, project: ProjectId) -> DeviceKey {
        self.0.get(&project).copied().unwrap_or_default()
    }

    /// Record that `project` lives on `device`. A project keeps the device
    /// it was added from; it is forgotten, not moved, when it leaves.
    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn assign(&mut self, project: ProjectId, device: DeviceKey) {
        match device {
            DeviceKey::Primary => self.0.remove(&project),
            device => self.0.insert(project, device),
        };
    }

    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn forget(&mut self, project: ProjectId) {
        self.0.remove(&project);
    }
}

impl Cagents {
    /// The device `channel` lives on: its project's.
    #[allow(dead_code, reason = "used by channel actions on other devices (#5592)")]
    pub(super) fn channel_device(&self, channel: ChannelId) -> DeviceKey {
        self.durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
            .map_or(DeviceKey::Primary, |channel| {
                self.project_devices.device(channel.project_id)
            })
    }

    /// The device `card` lives on: its channel's. Panes outside every
    /// channel are the primary device's, since only its daemon files panes
    /// outside channels.
    pub(super) fn card_device(&self, card: CardId) -> DeviceKey {
        self.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map_or(DeviceKey::Primary, |channel| {
                self.project_devices.device(channel.project_id)
            })
    }

    /// The endpoint of the daemon that holds `card`, or why it can't be
    /// reached. Resolve it on the UI thread, where the card is known, and
    /// hand it to the work that runs elsewhere.
    pub(super) fn card_endpoint(&self, card: CardId) -> Result<DeviceEndpoint, DeviceUnavailable> {
        crate::device::registry().resolve(self.card_device(card))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_is_on_the_primary_until_another_device_is_recorded() {
        let mut devices = ProjectDevices::default();
        let project = ProjectId::new();
        let fw16 = DeviceKey::Device("6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap());
        assert_eq!(devices.device(project), DeviceKey::Primary);
        devices.assign(project, fw16);
        assert_eq!(devices.device(project), fw16);
        assert_eq!(devices.device(ProjectId::new()), DeviceKey::Primary);
        devices.assign(project, DeviceKey::Primary);
        assert!(devices.0.is_empty(), "the primary needs no entry");
        devices.assign(project, fw16);
        devices.forget(project);
        assert_eq!(devices.device(project), DeviceKey::Primary);
    }

    #[test]
    fn a_pane_on_a_device_that_is_not_connected_reaches_no_daemon() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let card = CardId::new();
        let channel = ChannelId::new();
        std::sync::Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: channel,
                project_id: project,
                title: String::new(),
                title_source: Default::default(),
                ordinal: 0,
                checkout: None,
                shared: false,
                cards: vec![card],
                focused: None,
            });
        let primary = crate::device::registry().primary();
        assert_eq!(app.card_endpoint(card), Ok(primary));

        // The same path can be on both devices, so the pane follows its
        // channel's project, never a directory.
        let fw16 = DeviceKey::Device("6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap());
        app.project_devices.assign(project, fw16);
        assert_eq!(app.channel_device(channel), fw16);
        assert_eq!(app.card_device(card), fw16);
        assert_eq!(app.card_endpoint(card), Err(DeviceUnavailable(fw16)));
        // A pane outside every channel stays on the primary.
        assert_eq!(app.card_endpoint(CardId::new()), Ok(primary));
    }
}
