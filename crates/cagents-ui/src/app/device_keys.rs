//! Which device each of the window's projects, channels and panes lives on.
//!
//! Every project is on one device, whose daemon holds its channels, terminals
//! and chats. A channel is on its project's device and a pane on its channel's.
//! A pane's device is never inferred from its directory: two devices can hold
//! the same path. Actions resolve the device to its endpoint just before they
//! run, and a device that isn't connected stops the action instead of sending
//! it to another device.

use std::{collections::HashMap, sync::Arc};

use crate::{
    device::{DeviceEndpoint, DeviceKey, DeviceUnavailable},
    model::{CardId, ChannelId, DeviceLayout, ProjectId},
};

use super::Cagents;

/// The endpoint of the daemon a pane's action goes to, resolved where the
/// pane is known and handed to the work that runs elsewhere.
pub(super) type PaneEndpoint = Result<DeviceEndpoint, DeviceUnavailable>;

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
    /// it was added from; it is forgotten, not moved, when it leaves. The
    /// primary under its own ID is recorded as the primary.
    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn assign(&mut self, project: ProjectId, device: DeviceKey) {
        match crate::device::registry().canonical(device) {
            DeviceKey::Primary => self.0.remove(&project),
            device => self.0.insert(project, device),
        };
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[allow(dead_code, reason = "used when a window shows several devices (#5592)")]
    pub(super) fn forget(&mut self, project: ProjectId) {
        self.0.remove(&project);
    }
}

impl Cagents {
    /// Whether everything this window shows is on its primary device: no
    /// project of another device's, and no other device's layout.
    pub(super) fn shows_one_device(&self) -> bool {
        self.project_devices.is_empty()
            && self
                .durable
                .device_layouts
                .values()
                .all(DeviceLayout::is_empty)
    }

    /// The device whose layout holds what `holds` finds, if one does.
    ///
    /// A scan of every layout, which is cheap while layouts hold a few panes.
    /// Once the fleet window fills them (#5592, step 3) and asks per pane per
    /// frame, this becomes an index from pane and channel to device, rebuilt
    /// when the durable state changes.
    fn layout_device(&self, holds: impl Fn(&DeviceLayout) -> bool) -> Option<DeviceKey> {
        self.durable
            .device_layouts
            .iter()
            .find(|(_, layout)| holds(layout))
            .map(|(&device, _)| DeviceKey::Device(device))
    }

    /// The device `channel` lives on: its project's, or, for a channel kept
    /// in another device's layout, that device.
    pub(super) fn channel_device(&self, channel: ChannelId) -> DeviceKey {
        // A window that shows one device needs no search.
        if self.shows_one_device() {
            return DeviceKey::Primary;
        }
        if let Some(found) = self
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == channel)
        {
            return self.project_devices.device(found.project_id);
        }
        self.layout_device(|layout| layout.holds_channel(channel))
            .unwrap_or(UNFILED_DEVICE)
    }

    /// The device `card` lives on: its channel's, the device whose layout
    /// holds it, or [`UNFILED_DEVICE`] for a pane in no channel. Every
    /// refusal in `device_refusals` relies on this and
    /// [`Self::channel_device`].
    pub(super) fn card_device(&self, card: CardId) -> DeviceKey {
        if self.shows_one_device() {
            return DeviceKey::Primary;
        }
        if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
        {
            return self.project_devices.device(channel.project_id);
        }
        self.layout_device(|layout| layout.holds_card(card))
            .unwrap_or(UNFILED_DEVICE)
    }

    /// The device a pane opened now lives on: the channel it is filed in,
    /// as `register_channel_card` files it. In the workspace of slots that
    /// is the channel of the pane it opens beside, and otherwise the channel
    /// the window shows. A pane filed in no channel is [`UNFILED_DEVICE`]'s.
    pub(super) fn new_pane_device(&self) -> DeviceKey {
        if self.shows_one_device() {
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
    /// channel: `None` when the window shows other devices and doesn't hold
    /// the card any more.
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
        let state = self.durable.cards.iter().find(|state| state.id == card)?;
        // An open pane in no channel is the primary's. A closed one has left
        // its channel, and was the primary's unless it recorded another
        // device as it closed.
        if state.existence.is_open() {
            return Some(UNFILED_DEVICE);
        }
        Some(
            self.durable
                .closed_card_devices
                .get(&card)
                .map_or(DeviceKey::Primary, |id| DeviceKey::Device(*id)),
        )
    }

    /// Record the device of `card`, closing now while it is still in its
    /// channel, for what its conversation gives up once it has left it.
    pub(super) fn remember_closing_card_device(&mut self, card: CardId) {
        if self.project_devices.is_empty() {
            return;
        }
        if let Some(device) = self.recorded_card_device(card) {
            record_closed_card_device(Arc::make_mut(&mut self.durable), card, device);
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

/// Why a conversation whose pane the window no longer holds isn't closed:
/// nothing records which device runs it, and the window never guesses one.
pub(super) const CLOSE_ELSEWHERE: &str =
    "This window no longer knows which computer runs this conversation, so it can't close it.";

/// Record in `durable` that the closing `card` was on `device`, forgetting
/// the devices of cards it no longer holds. Only another device than the
/// primary has an entry, so a window that shows one device holds none.
pub(super) fn record_closed_card_device(
    durable: &mut crate::model::WorkspaceState,
    card: CardId,
    device: DeviceKey,
) {
    let held = durable
        .cards
        .iter()
        .map(|state| state.id)
        .collect::<std::collections::HashSet<_>>();
    let devices = &mut durable.closed_card_devices;
    devices.retain(|card, _| held.contains(card));
    match crate::device::registry().canonical(device) {
        DeviceKey::Primary => devices.remove(&card),
        DeviceKey::Device(id) => devices.insert(card, id),
    };
}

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

/// A device other than the primary, saved under the name "studio", which
/// isn't connected.
#[cfg(test)]
pub(super) fn studio() -> DeviceKey {
    let id = "5d2f0f3e-8c3b-4f27-9a51-3f0c1b7d6e42".parse().unwrap();
    crate::device::test_support::remember_saved_name(id, "studio");
    DeviceKey::Device(id)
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

/// Hold `card` only in `device`'s layout, as a device window that shows
/// that device's panes does, leaving every project on the primary.
#[cfg(test)]
pub(super) fn hold_card_in_layout(
    app: &mut Cagents,
    card: CardId,
    device: crate::device::DeviceId,
) {
    let durable = std::sync::Arc::make_mut(&mut app.durable);
    for channel in &mut durable.channels {
        channel.cards.retain(|held| *held != card);
    }
    durable
        .device_layouts
        .entry(device)
        .or_default()
        .channels
        .push(crate::model::ProjectChannel {
            id: ChannelId::new(),
            project_id: ProjectId::new(),
            title: String::new(),
            title_source: Default::default(),
            ordinal: 0,
            checkout: None,
            shared: true,
            cards: vec![card],
            focused: Some(card),
        });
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

    /// A pane or channel kept in another device's layout is that device's,
    /// though no project of the window's is recorded there; the window then
    /// no longer takes the one-device shortcut, and refuses for it.
    #[test]
    fn a_pane_in_another_devices_layout_is_on_that_device() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (here, task) =
            app.add_repository_card(ProjectId::new(), "/repo/.git".into(), "/repo".into(), None);
        drop(task);
        assert!(app.shows_one_device());
        let device: crate::device::DeviceId = uuid::Uuid::new_v4().to_string().parse().unwrap();
        let (channel, filed) = (ChannelId::new(), CardId::new());
        let mut card = app.card_state(here).unwrap().clone();
        card.id = filed;
        std::sync::Arc::make_mut(&mut app.durable)
            .device_layouts
            .insert(
                device,
                DeviceLayout {
                    channels: vec![crate::model::ProjectChannel {
                        id: channel,
                        project_id: ProjectId::new(),
                        title: String::new(),
                        title_source: Default::default(),
                        ordinal: 0,
                        checkout: None,
                        shared: true,
                        cards: vec![filed],
                        focused: None,
                    }],
                    cards: vec![card],
                },
            );
        // What another device's layout holds counts once it holds anything.
        let durable = std::sync::Arc::make_mut(&mut app.durable);
        let held = durable
            .device_layouts
            .insert(device, DeviceLayout::default());
        assert!(app.shows_one_device(), "an emptied layout shows nothing");
        std::sync::Arc::make_mut(&mut app.durable)
            .device_layouts
            .insert(device, held.unwrap());
        assert!(!app.shows_one_device());
        assert!(app.project_devices.is_empty());
        let there = DeviceKey::Device(device);
        assert_eq!(app.channel_device(channel), there);
        assert_eq!(app.card_device(filed), there);
        assert_eq!(app.card_device(here), DeviceKey::Primary);
        assert_eq!(app.channel_device(ChannelId::new()), UNFILED_DEVICE);
        assert!(
            app.card_endpoint(filed).is_err(),
            "that device isn't connected"
        );
        assert!(app.card_elsewhere(filed));
        assert!(app.channel_elsewhere(channel));
        assert!(!app.card_elsewhere(here));
    }
}
