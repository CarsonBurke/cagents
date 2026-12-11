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

/// The endpoint of the daemon a pane's action goes to, resolved where the
/// pane is known and handed to the work that runs elsewhere.
pub(super) type PaneEndpoint = Result<DeviceEndpoint, DeviceUnavailable>;

/// The device of each project that is not on the window's primary device.
/// Only a project added from another device's daemon has an entry, so a
/// window that shows one device holds none.
#[derive(Debug, Default)]
pub(super) struct ProjectDevices {
    projects: HashMap<ProjectId, DeviceKey>,
    /// The device of each pane that closed while the window showed other
    /// devices, recorded as it closed and as it left its channel. What its
    /// conversation left behind, an abandoned start or a kept queue, is
    /// still given up there.
    closed_cards: HashMap<CardId, DeviceKey>,
}

impl ProjectDevices {
    pub(super) fn device(&self, project: ProjectId) -> DeviceKey {
        self.projects.get(&project).copied().unwrap_or_default()
    }

    /// Record that `project` lives on `device`. A project keeps the device
    /// it was added from; it is forgotten, not moved, when it leaves. The
    /// primary under its own ID is recorded as the primary.
    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn assign(&mut self, project: ProjectId, device: DeviceKey) {
        match crate::device::registry().canonical(device) {
            DeviceKey::Primary => self.projects.remove(&project),
            device => self.projects.insert(project, device),
        };
    }

    pub(super) fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn forget(&mut self, project: ProjectId) {
        self.projects.remove(&project);
    }

    /// Record that `card`, closing, was on `device`, forgetting panes the
    /// window no longer holds at all (`held`). Only a window that shows
    /// other devices needs it.
    pub(super) fn record_closed_card(
        &mut self,
        card: CardId,
        device: DeviceKey,
        held: impl Fn(CardId) -> bool,
    ) {
        self.closed_cards.retain(|card, _| held(*card));
        self.closed_cards.insert(card, device);
    }
}

impl Cagents {
    /// The device `channel` lives on: its project's.
    pub(super) fn channel_device(&self, channel: ChannelId) -> DeviceKey {
        // A window that shows one device needs no search.
        if self.project_devices.is_empty() {
            return DeviceKey::Primary;
        }
        self.durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
            .map_or(UNFILED_DEVICE, |channel| {
                self.project_devices.device(channel.project_id)
            })
    }

    /// The device `card` lives on: its channel's, or [`UNFILED_DEVICE`] for
    /// a pane in no channel.
    ///
    /// Once another device's channels live outside `durable.channels`
    /// (#5592, step 2), this and [`Self::channel_device`] must look there
    /// too: every refusal in `device_refusals` relies on them, and a
    /// channel they can't find is the primary's.
    pub(super) fn card_device(&self, card: CardId) -> DeviceKey {
        if self.project_devices.is_empty() {
            return DeviceKey::Primary;
        }
        self.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map_or(UNFILED_DEVICE, |channel| {
                self.project_devices.device(channel.project_id)
            })
    }

    /// The device a pane opened now lives on: the channel it is filed in,
    /// as `register_channel_card` files it. In the workspace of slots that
    /// is the channel of the pane it opens beside, and otherwise the channel
    /// the window shows. A pane filed in no channel is [`UNFILED_DEVICE`]'s.
    pub(super) fn new_pane_device(&self) -> DeviceKey {
        if self.project_devices.is_empty() {
            return DeviceKey::Primary;
        }
        if self.slots_shown() {
            return self
                .placement_anchor()
                .map_or(UNFILED_DEVICE, |opener| self.card_device(opener));
        }
        self.durable
            .active_channel
            .map_or(UNFILED_DEVICE, |channel| self.channel_device(channel))
    }

    /// The endpoint of the daemon that holds `card`, or why it can't be
    /// reached. Resolve it on the UI thread, where the card is known, and
    /// hand it to the work that runs elsewhere.
    pub(super) fn card_endpoint(&self, card: CardId) -> PaneEndpoint {
        crate::device::registry().resolve(self.card_device(card))
    }

    /// The device `card` was on, even once it has closed and left its
    /// channel: `None` when the window shows other devices and nothing
    /// records the card's any more.
    fn recorded_card_device(&self, card: CardId) -> Option<DeviceKey> {
        if self.project_devices.is_empty() {
            return Some(DeviceKey::Primary);
        }
        if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
        {
            return Some(self.project_devices.device(channel.project_id));
        }
        if let Some(device) = self.project_devices.closed_cards.get(&card) {
            return Some(*device);
        }
        // An open pane in no channel is the primary's. A closed one has left
        // its channel, which named its device.
        self.durable
            .cards
            .iter()
            .any(|state| state.id == card && state.existence.is_open())
            .then_some(UNFILED_DEVICE)
    }

    /// Remember the device of `card`, closing now, for what its
    /// conversation still gives up once it has left its channel.
    pub(super) fn remember_closing_card_device(&mut self, card: CardId) {
        if self.project_devices.is_empty() {
            return;
        }
        if let Some(device) = self.recorded_card_device(card) {
            let held = self
                .durable
                .cards
                .iter()
                .map(|state| state.id)
                .collect::<std::collections::HashSet<_>>();
            self.project_devices
                .record_closed_card(card, device, |card| held.contains(&card));
        }
    }

    /// The endpoint of the daemon that runs `card`'s conversation, for
    /// closing it or releasing what it kept, which can outlive the card. A
    /// card whose device nothing records any more, or whose device isn't
    /// connected, is refused rather than closed on another device.
    pub(super) fn card_close_endpoint(&self, card: CardId) -> CloseEndpoint {
        let device = self
            .recorded_card_device(card)
            .ok_or_else(|| CLOSE_ELSEWHERE.to_owned())?;
        crate::device::registry()
            .resolve(device)
            .map_err(|away| away.to_string())
    }

    /// The socket of `card`'s daemon when that daemon runs on this
    /// computer, the only one whose terminals this window can inspect
    /// directly.
    pub(super) fn card_local_socket(&self, card: CardId) -> Option<std::path::PathBuf> {
        self.card_endpoint(card)
            .ok()
            .filter(|endpoint| !endpoint.is_remote())
            .and_then(|endpoint| endpoint.socket_path().ok())
    }
}

/// The endpoint a close goes to, or why it can't be sent.
pub(super) type CloseEndpoint = Result<DeviceEndpoint, String>;

/// Why a conversation whose pane is gone isn't closed: nothing records which
/// device runs it, and the window never guesses one.
pub(super) const CLOSE_ELSEWHERE: &str = "This conversation runs on another computer, so it can't be closed from here until that computer is connected.";

/// The device of a pane in no channel. Such a pane is filed in a view by its
/// directory alone, which can't tell two devices' checkouts of one path
/// apart, so only the primary device may hold one: a window that shows other
/// devices files their panes in channels.
const UNFILED_DEVICE: DeviceKey = DeviceKey::Primary;

/// A device that isn't connected in tests.
#[cfg(test)]
pub(super) fn away() -> DeviceKey {
    DeviceKey::Device("6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap())
}

/// Put `card` on `device`: in its channel, or a new one, whose project lives
/// there.
#[cfg(test)]
pub(super) fn place_card_on(app: &mut Cagents, card: CardId, device: DeviceKey) {
    let project = match app
        .durable
        .channels
        .iter()
        .find(|channel| channel.cards.contains(&card))
    {
        Some(channel) => channel.project_id,
        None => {
            let project = ProjectId::new();
            std::sync::Arc::make_mut(&mut app.durable).channels.push(
                crate::model::ProjectChannel {
                    id: ChannelId::new(),
                    project_id: project,
                    title: String::new(),
                    title_source: Default::default(),
                    ordinal: 0,
                    checkout: None,
                    shared: false,
                    cards: vec![card],
                    focused: None,
                },
            );
            project
        }
    };
    app.project_devices.assign(project, device);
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
        assert!(devices.is_empty(), "the primary needs no entry");
        devices.assign(project, fw16);
        devices.forget(project);
        assert_eq!(devices.device(project), DeviceKey::Primary);
    }

    #[test]
    fn a_pane_follows_its_channel_and_has_no_endpoint_while_its_device_is_away() {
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
        // A pane outside every channel, and a channel the window doesn't
        // hold, are the primary's, which alone may file panes by directory.
        assert_eq!(app.card_device(CardId::new()), UNFILED_DEVICE);
        assert_eq!(app.card_endpoint(CardId::new()), Ok(primary));
        assert_eq!(app.channel_device(ChannelId::new()), UNFILED_DEVICE);
    }

    /// Only a pane on a device whose daemon runs on this computer has a
    /// socket here to inspect.
    #[test]
    fn a_pane_has_a_local_socket_only_on_this_computer() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = CardId::new();
        let primary = crate::device::registry().primary();
        assert_eq!(
            app.card_local_socket(card),
            (!primary.is_remote())
                .then(|| primary.socket_path().ok())
                .flatten()
        );
        place_card_on(&mut app, card, away());
        assert_eq!(app.card_local_socket(card), None);
    }
}
