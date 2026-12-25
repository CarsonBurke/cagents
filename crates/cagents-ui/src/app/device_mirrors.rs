//! Each other device's shared workspace, as that device's own daemon
//! publishes it, in a window that shows several devices (#5592).
//!
//! The window's model is its primary's registry. A channel on another
//! device, B, lives in B's registry, so the window keeps a copy of each:
//! one observer per device, watching B's daemon if it is running and never
//! starting it, and one [`RegistryCopy`] per device, which the window's own
//! model and fences never touch. The sidebar lists what the copies hold
//! after the window's own projects ([`super::elsewhere_ui`]).
//!
//! Copies are keyed by endpoint rather than device ID: a saved profile has
//! no ID until its daemon first answers, and this computer's only once its
//! daemon has said. Once IDs are known, an endpoint that reaches the
//! primary's device, or one another endpoint already reaches, is not
//! observed.

use std::collections::HashMap;
use std::pin::Pin;

use cosmic::iced::futures::{Stream, StreamExt};

use crate::device::DeviceEndpoint;
use crate::workspace_model::{WorkspaceModel, registry_copy::RegistryCopy};

use super::workspace_model_sync::{ModelUpdate, observe_device_model};
use super::*;

/// The window's copies of other devices' registries.
#[derive(Debug, Default)]
pub(super) struct State {
    /// Whether this window may observe other devices at all: never the
    /// disposable first-frame window, nor a test's.
    observes: bool,
    /// The main window has opened: nothing is observed before the first
    /// frame, so starting a device's SSH never competes with it.
    opened: bool,
    /// Counts requests to read the saved devices again.
    listing: u64,
    /// The endpoints to observe, as the saved devices last read, or `None`
    /// until they have been. A failed read keeps the last.
    endpoints: Option<Vec<DeviceEndpoint>>,
    copies: HashMap<DeviceEndpoint, RegistryCopy>,
    /// What the agents on each are doing.
    activity: HashMap<DeviceEndpoint, device_activity::Activity>,
}

impl State {
    /// The state of a window that observes other devices unless it is the
    /// first-frame probe.
    pub(super) fn for_window(first_frame_probe: bool) -> Self {
        Self {
            observes: !first_frame_probe,
            ..Self::default()
        }
    }

    /// Forgets what the agents on other devices did. A window that stopped
    /// showing them hears nothing until it shows them again.
    pub(super) fn forget_activity(&mut self) {
        self.activity.clear();
    }

    /// The main window opened; observing may begin.
    pub(super) fn window_opened(&mut self) {
        self.opened = true;
    }

    /// Asks for the saved devices to be read again, as after one is saved.
    pub(super) fn relist(&mut self) {
        self.listing = self.listing.wrapping_add(1);
    }

    /// The endpoints observed now: each listed one, unless it reaches the
    /// primary's device or one listed before it does.
    pub(super) fn observed(&self) -> Vec<DeviceEndpoint> {
        distinct(
            self.endpoints.as_deref().unwrap_or_default(),
            crate::device::registry().primary(),
            DeviceEndpoint::device_id,
        )
    }
}

/// `endpoints` without the primary and without an endpoint whose device ID
/// another before it, or the primary, already has. Unknown IDs are kept:
/// each is checked again once its daemon answers.
///
/// IDs are compared directly rather than through the registry's
/// `canonical`: that resolves an ID to whichever connected profile binds it
/// first, so with two profiles for one computer it need not name the
/// primary.
///
/// Of two profiles for one computer, the one listed first is observed even
/// while only the other reaches it, as two ways to one computer, over the
/// local network and over a VPN, would. Observing both until one answers
/// would hold a connection to each; choosing by reachability is left to
/// the device list's own design.
fn distinct(
    endpoints: &[DeviceEndpoint],
    primary: DeviceEndpoint,
    id_of: impl Fn(DeviceEndpoint) -> Option<crate::device::DeviceId>,
) -> Vec<DeviceEndpoint> {
    let mut seen: Vec<_> = id_of(primary).into_iter().collect();
    let mut kept = Vec::new();
    for &endpoint in endpoints {
        if endpoint == primary || kept.contains(&endpoint) {
            continue;
        }
        if let Some(id) = id_of(endpoint) {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
        }
        kept.push(endpoint);
    }
    kept
}

/// The endpoints of every saved device, and this computer's when the
/// primary is another. Connecting a profile only registers it: no bridge
/// opens until its observer asks for its daemon.
fn saved_endpoints() -> Result<Vec<DeviceEndpoint>, String> {
    // This computer's ID tells it apart from a profile that reaches it,
    // whichever is the primary. A window that turned the experiment on
    // after it started has not asked for it yet. This connects only to a
    // daemon already running.
    if let Err(error) = crate::device::resolve_local_device_id() {
        tracing::debug!(%error, "this computer's device ID is unknown for now");
    }
    let registry = crate::device::registry();
    let devices = crate::device::list().map_err(|error| error.to_string())?;
    let mut endpoints = Vec::with_capacity(devices.len() + 1);
    if registry.primary().is_remote() {
        endpoints.push(DeviceEndpoint::LOCAL);
    }
    for device in devices {
        match registry.connect_saved(&device.name) {
            // A connection lasts as long as this process, so its name may be
            // another computer's by now, whose rows these wouldn't be.
            Ok(endpoint) => match crate::device::still_named(
                &device.name,
                endpoint.device_id(),
                endpoint.profile(),
            ) {
                Ok(_) => endpoints.push(endpoint),
                Err(error) => {
                    tracing::info!(%error, "a saved device is no longer the one observed");
                }
            },
            Err(error) => {
                tracing::debug!(%error, device = device.name, "a saved device can't be observed");
            }
        }
    }
    Ok(endpoints)
}

/// Reads the saved devices once per listing request, off the event loop.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Listing(u64);

fn listing_stream(
    _: &Listing,
) -> Pin<Box<dyn Stream<Item = Result<Vec<DeviceEndpoint>, String>> + Send>> {
    let read = async {
        tokio::task::spawn_blocking(saved_endpoints)
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
    };
    // One answer per request; the next comes from a new request.
    Box::pin(
        cosmic::iced::futures::stream::once(read).chain(cosmic::iced::futures::stream::pending()),
    )
}

/// One device's observer, which lives as long as its subscription.
struct Source(DeviceEndpoint);

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Source {}

impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        "cagents-device-model".hash(state);
        self.0.hash(state);
    }
}

/// A run of one device's model updates. See [`ingress`].
#[derive(Clone, Debug)]
pub struct Arrived {
    endpoint: DeviceEndpoint,
    first: ingress::Arrival<ModelUpdate>,
    source: async_channel::Receiver<ModelUpdate>,
}

impl Arrived {
    fn drain(self) -> (DeviceEndpoint, Vec<ModelUpdate>) {
        (self.endpoint, self.first.drain(&self.source))
    }
}

/// Starts the device's observer, which ends once this stream and every
/// receiver it handed out are gone.
fn device_stream(source: &Source) -> Pin<Box<dyn Stream<Item = Arrived> + Send>> {
    let endpoint = source.0;
    let (sender, receiver) = async_channel::unbounded();
    observe_device_model(endpoint, sender);
    let source = receiver.clone();
    Box::pin(ingress::gated(receiver).map(move |first| Arrived {
        endpoint,
        first,
        source: source.clone(),
    }))
}

impl Cagents {
    /// What the window observes of other devices: their saved list, then
    /// each one's registry. Nothing while the window shows only its
    /// primary, nor before its main window opened.
    pub(super) fn device_mirror_subscription(&self) -> Option<Subscription<Message>> {
        let state = &self.device_mirrors;
        if !(state.observes && state.opened && self.watches_devices()) {
            return None;
        }
        let listing = Subscription::run_with(Listing(state.listing), listing_stream)
            .map(Message::DeviceMirrorsListed);
        let mirrors = state.observed().into_iter().flat_map(|endpoint| {
            [
                Subscription::run_with(Source(endpoint), device_stream)
                    .map(Message::DeviceModelArrived),
                device_activity::subscription(endpoint),
            ]
        });
        Some(Subscription::batch(std::iter::once(listing).chain(mirrors)))
    }

    /// The saved devices were read. A failed read changes nothing: it
    /// neither stops observing a device nor forgets its copy.
    pub(super) fn device_mirrors_listed(&mut self, listed: Result<Vec<DeviceEndpoint>, String>) {
        match listed {
            Ok(endpoints) => {
                self.device_mirrors.endpoints = Some(endpoints);
                self.forget_unobserved_copies();
                self.sync_elsewhere();
            }
            Err(error) => {
                tracing::debug!(%error, "the saved devices could not be read to observe them");
                // The copies kept may have left the list with the setting.
                self.sync_elsewhere();
            }
        }
    }

    /// Drops the copies of endpoints no longer observed.
    fn forget_unobserved_copies(&mut self) {
        let observed = self.device_mirrors.observed();
        self.device_mirrors
            .copies
            .retain(|endpoint, _| observed.contains(endpoint));
        self.device_mirrors
            .activity
            .retain(|endpoint, _| observed.contains(endpoint));
    }

    /// A device said what its agents are doing, or stopped answering.
    pub(super) fn device_activity_arrived(&mut self, arrived: device_activity::Arrived) {
        let device_activity::Arrived { endpoint, told } = arrived;
        if !self.watches_devices() || !self.device_mirrors.observed().contains(&endpoint) {
            return;
        }
        self.device_mirrors
            .activity
            .entry(endpoint)
            .or_default()
            .hear(told);
        self.sync_elsewhere_state(Some(endpoint));
    }

    /// What the agents on `endpoint`'s device were last heard doing.
    pub(super) fn device_activity(
        &self,
        endpoint: DeviceEndpoint,
    ) -> Option<&device_activity::Activity> {
        self.device_mirrors.activity.get(&endpoint)
    }

    /// The registry of `endpoint`'s device, as this window last observed it.
    pub(super) fn device_registry(&self, endpoint: DeviceEndpoint) -> Option<&WorkspaceModel> {
        if !self.watches_devices() || !self.device_mirrors.observed().contains(&endpoint) {
            return None;
        }
        self.device_mirrors.copies.get(&endpoint)?.model()
    }

    /// A run of one device's updates arrived. Only that device's copy
    /// changes; the window's own model, fences and panes never do.
    pub(super) fn device_model_arrived(&mut self, arrived: Arrived) -> Task<Message> {
        let (endpoint, updates) = arrived.drain();
        // A device found, now that it answered, to be another endpoint's or
        // the primary's, and one the window stopped showing, keeps nothing.
        if !self.watches_devices() || !self.device_mirrors.observed().contains(&endpoint) {
            self.device_mirrors.copies.remove(&endpoint);
            self.device_mirrors.activity.remove(&endpoint);
            self.relist_elsewhere(|_| false);
            for update in updates {
                answer_publisher(&update, None);
            }
            return Task::none();
        }
        let copy = self.device_mirrors.copies.entry(endpoint).or_default();
        let mut changed = false;
        for update in updates {
            changed |= apply_device_update(copy, update);
        }
        if changed {
            tracing::trace!(
                ?endpoint,
                sequence = copy.model().map(|model| model.sequence),
                "a device's registry changed"
            );
        }
        // Answering showed whose daemon this is: if it is one the window
        // already observes, stop observing it twice.
        self.forget_unobserved_copies();
        self.relist_elsewhere(|one| changed && one == endpoint);
        Task::none()
    }
}

/// Refuses a publisher's handshake when nobody holds its registry.
fn answer_publisher(update: &ModelUpdate, identity: Option<uuid::Uuid>) {
    if let ModelUpdate::PublisherConnected {
        identity: registry,
        ready,
    } = update
    {
        let _ = ready.send(identity == Some(*registry));
    }
}

/// Applies one update to a device's copy. Returns whether the copy changed.
///
/// Every update is named, so a new one does not compile until it is
/// decided here. Updates that only the primary's own flows produce change
/// nothing; refusals and conflicts change only what they carry, since the
/// window has no pending edit on another device yet.
fn apply_device_update(copy: &mut RegistryCopy, update: ModelUpdate) -> bool {
    match update {
        ModelUpdate::ConnectedClosed { model, .. }
        | ModelUpdate::ConnectedReopening { model, .. }
        | ModelUpdate::Read(model) => copy.install_read(model),
        ModelUpdate::Unavailable(reason) => {
            tracing::debug!(%reason, "a device has no shared workspace");
            copy.forget()
        }
        ModelUpdate::Changed {
            sequence, changes, ..
        } => copy.install_edge(sequence, changes.identity, changes.views, changes.effects),
        ModelUpdate::PublisherConnected { .. } => {
            answer_publisher(&update, copy.identity());
            false
        }
        ModelUpdate::Committed { receipt, views, .. }
        | ModelUpdate::MovedPresentationNoop { receipt, views, .. }
        | ModelUpdate::SeedCommitted { receipt, views, .. }
        | ModelUpdate::ReopenCommitted { receipt, views, .. } => copy.install_edge(
            receipt.sequence,
            Some(receipt.identity),
            views,
            receipt.effects,
        ),
        ModelUpdate::ScopeConflicted {
            identity, views, ..
        } => copy.install_views(identity, views),
        ModelUpdate::ViewRefused { .. }
        | ModelUpdate::RetitleRefused { .. }
        | ModelUpdate::DeletionRefused { .. }
        | ModelUpdate::ChannelCreationRefused { .. }
        | ModelUpdate::StripChannelAnswered { .. }
        | ModelUpdate::RestoreCanonicalTitle
        | ModelUpdate::AgentLabels(_)
        | ModelUpdate::ReopenFailed { .. }
        | ModelUpdate::DeviceProjectPicked { .. }
        | ModelUpdate::SavedCheckoutRefused { .. }
        | ModelUpdate::ProjectMoveAnswered { .. }
        | ModelUpdate::RetirementFailed { .. }
        | ModelUpdate::TitleDeferred(_)
        | ModelUpdate::NavigationFailed(_)
        | ModelUpdate::DiskFull(_)
        | ModelUpdate::SeedRefused { .. } => false,
    }
}

#[cfg(test)]
mod tests;
