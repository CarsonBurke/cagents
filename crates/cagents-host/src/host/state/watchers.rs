//! Leaf-locked notification watcher, activation, and mobile watch/bridge
//! registry shared between [`HostLock`](super::HostLock) and
//! [`HostState`](super::HostState).
//!
//! Window focus/presence updates, desktop notification activations, mobile
//! bridge queries/registrations, and automation/notification broadcasts run
//! concurrently on this leaf lock without serializing on
//! `HostMutex<HostState>`.
//!
//! # Lock order
//!
//! `HostMutex<HostState>` -> `SharedWatchers`. Never acquire
//! `HostMutex<HostState>` while holding this lock.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    sync::Arc,
};

use super::ClientId;
use crate::{
    host::{
        delivery::{DeliveryQueue, Outbound, publish},
        lock::{LeafMutex, LeafWatchSet, rank},
    },
    model::{HostSessionProof, TerminalId},
    terminal_ipc::{
        MobileBridgeEndpoints, MobileWatch, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        TerminalDescriptor,
    },
    workspace_model::{ModelEdit, delta::EditEffects},
};

struct MobileSubscription {
    topic: MobileWatch,
    /// At most one edge outstanding until this watcher begins another read.
    pending: bool,
}

#[derive(Default)]
struct WatchersInner {
    deliveries: BTreeMap<ClientId, Arc<DeliveryQueue>>,
    /// Connections that asked for terminal-inventory edges.
    terminal_watchers: BTreeSet<ClientId>,
    /// Connections that asked for shared-model edges.
    model_watchers: BTreeSet<ClientId>,
    notification_watchers: BTreeMap<ClientId, crate::notifications::Presence>,
    notification_activation:
        BTreeMap<crate::notifications::Destination, crate::notifications::Target>,
    mobile_watchers: BTreeMap<ClientId, MobileSubscription>,
    mobile_bridges: BTreeMap<ClientId, MobileBridgeEndpoints>,
}

/// Leaf-locked handle to notification watchers, pending notification
/// activations, and mobile watch/bridge registrations.
#[derive(Clone)]
pub(in crate::host) struct SharedWatchers {
    proof: Arc<HostSessionProof>,
    inner: Arc<LeafMutex<WatchersInner>>,
}

impl SharedWatchers {
    pub(in crate::host) fn new(
        proof: Arc<HostSessionProof>,
        leaf_watch: Arc<LeafWatchSet>,
    ) -> Self {
        Self {
            proof,
            inner: Arc::new(LeafMutex::watched(
                "watchers",
                rank::WATCHERS,
                leaf_watch,
                WatchersInner::default(),
            )),
        }
    }

    pub(in crate::host) fn register_client(
        &self,
        client_id: ClientId,
        delivery: Arc<DeliveryQueue>,
    ) {
        self.inner.lock().deliveries.insert(client_id, delivery);
    }

    pub(in crate::host) fn contains_client(&self, client_id: ClientId) -> bool {
        self.inner.lock().deliveries.contains_key(&client_id)
    }

    pub(in crate::host) fn delivery(&self, client_id: ClientId) -> Option<Arc<DeliveryQueue>> {
        self.inner.lock().deliveries.get(&client_id).cloned()
    }

    pub(in crate::host) fn deliveries_for(&self, clients: &[ClientId]) -> Vec<Arc<DeliveryQueue>> {
        let inner = self.inner.lock();
        clients
            .iter()
            .filter_map(|client| inner.deliveries.get(client).cloned())
            .collect()
    }

    pub(in crate::host) fn same_delivery(
        &self,
        client_id: ClientId,
        delivery: &Arc<DeliveryQueue>,
    ) -> bool {
        self.inner
            .lock()
            .deliveries
            .get(&client_id)
            .is_some_and(|current| Arc::ptr_eq(current, delivery))
    }

    /// Removes a disconnecting client's delivery, mobile registrations, and
    /// notification watcher. Broadcasts `BridgePresence` if the client owned a
    /// registered mobile bridge and returns any removed notification presence.
    pub(in crate::host) fn disconnect_client(
        &self,
        client_id: ClientId,
    ) -> Option<crate::notifications::Presence> {
        let mut inner = self.inner.lock();
        inner.deliveries.remove(&client_id);
        inner.terminal_watchers.remove(&client_id);
        inner.model_watchers.remove(&client_id);
        inner.mobile_watchers.remove(&client_id);
        if inner.mobile_bridges.remove(&client_id).is_some() {
            Self::broadcast_mobile_locked(&self.proof, &mut inner, MobileWatch::BridgePresence);
        }
        inner.notification_watchers.remove(&client_id)
    }

    /// Subscribes `client_id` to terminal-inventory edges.
    pub(in crate::host) fn watch_terminals(&self, client_id: ClientId) {
        self.inner.lock().terminal_watchers.insert(client_id);
    }

    /// Whether any client other than `creator` is watching terminal-inventory
    /// edges.
    pub(in crate::host) fn has_other_terminal_watcher(&self, creator: ClientId) -> bool {
        self.inner
            .lock()
            .terminal_watchers
            .iter()
            .any(|&watcher| watcher != creator)
    }

    /// Fans out `ServerMessage::TerminalCreated` to every terminal watcher
    /// except `creator`.
    pub(in crate::host) fn announce_terminal_created(
        &self,
        creator: ClientId,
        terminal: &TerminalDescriptor,
    ) {
        let inner = self.inner.lock();
        for &client_id in &inner.terminal_watchers {
            if client_id == creator {
                continue;
            }
            if let Some(delivery) = inner.deliveries.get(&client_id) {
                let _ = delivery.push(Outbound::broadcast(
                    &self.proof,
                    ServerMessage::TerminalCreated {
                        terminal: terminal.clone(),
                    },
                ));
            }
        }
    }

    /// Subscribes `client_id` to workspace-model edit broadcasts.
    pub(in crate::host) fn subscribe_model(&self, client_id: ClientId) {
        self.inner.lock().model_watchers.insert(client_id);
    }

    /// Tests whether any current workspace-model watcher matches `predicate`.
    pub(in crate::host) fn any_model_watcher(
        &self,
        mut predicate: impl FnMut(ClientId) -> bool,
    ) -> bool {
        self.inner
            .lock()
            .model_watchers
            .iter()
            .copied()
            .any(&mut predicate)
    }

    /// Broadcasts a committed workspace-model edit to every model watcher
    /// except `origin`.
    pub(in crate::host) fn publish_model_edit(
        &self,
        origin: ClientId,
        sequence: u64,
        edit: &ModelEdit,
        effects: &EditEffects,
    ) {
        let inner = self.inner.lock();
        let deliveries = inner
            .model_watchers
            .iter()
            .filter(|&&client| client != origin)
            .filter_map(|client| inner.deliveries.get(client).map(Arc::as_ref));
        publish(&self.proof, deliveries, || {
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit: edit.clone(),
                effects: effects.clone(),
            }
        });
    }

    pub(in crate::host) fn watch_notifications(
        &self,
        client: ClientId,
        presence: crate::notifications::Presence,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> (
        Option<crate::notifications::Presence>,
        Option<crate::notifications::Target>,
    ) {
        let mut inner = self.inner.lock();
        let activation = inner
            .notification_activation
            .remove(&presence.destination());
        if let Some(notifications) = notifications {
            notifications.presence(client, Some(presence.clone()));
        }
        let previous = inner.notification_watchers.insert(client, presence);
        (previous, activation)
    }

    /// Updates every notification watcher matching `presence.destination()` and
    /// returns any previously claimed session IDs dropped by the new presence.
    pub(in crate::host) fn update_notification_presence(
        &self,
        presence: crate::notifications::Presence,
        notifications: Option<&crate::host::notifications::Handle>,
    ) -> Vec<TerminalId> {
        let mut inner = self.inner.lock();
        let mut dropped = Vec::new();
        for (&client, current) in &mut inner.notification_watchers {
            if current.destination() == presence.destination() {
                for &id in &current.sessions {
                    if !presence.sessions.contains(&id) {
                        dropped.push(id);
                    }
                }
                *current = presence.clone();
                if let Some(notifications) = notifications {
                    notifications.presence(client, Some(presence.clone()));
                }
            }
        }
        dropped
    }

    pub(in crate::host) fn command_window_open(&self) -> bool {
        self.inner
            .lock()
            .notification_watchers
            .values()
            .any(|presence| presence.application == crate::notifications::Application::Cagents)
    }

    pub(in crate::host) fn window_claims_session(&self, session: TerminalId) -> bool {
        self.inner
            .lock()
            .notification_watchers
            .values()
            .any(|presence| presence.sessions.contains(&session))
    }

    /// Partition a window publication into new and existing live claims.
    pub(in crate::host) fn partition_notification_sessions(
        &self,
        presence: &crate::notifications::Presence,
    ) -> (Vec<TerminalId>, Vec<TerminalId>) {
        if presence.sessions.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let inner = self.inner.lock();
        let claimed: HashSet<_> = inner
            .notification_watchers
            .values()
            .filter(|current| {
                current.application == presence.application && current.window == presence.window
            })
            .flat_map(|current| current.sessions.iter().copied())
            .collect();
        drop(inner);
        let mut seen = HashSet::with_capacity(presence.sessions.len());
        presence
            .sessions
            .iter()
            .copied()
            .filter(|session| seen.insert(*session))
            .partition(|session| !claimed.contains(session))
    }

    /// Tells every window watching notifications that `repository`'s pending
    /// automation requests changed, so one offering them reads them again.
    pub(in crate::host) fn automation_proposals_changed(&self, repository: &Path) {
        self.notify_window_watchers(ServerMessage::AutomationProposalsChanged {
            repository: repository.to_path_buf(),
        });
    }

    pub(in crate::host) fn notify_window_watchers(&self, message: ServerMessage) {
        let inner = self.inner.lock();
        for client in inner.notification_watchers.keys() {
            if let Some(delivery) = inner.deliveries.get(client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: (*self.proof).clone(),
                    message: message.clone(),
                });
            }
        }
    }

    pub(in crate::host) fn insert_mobile_watcher(&self, client: ClientId, topic: MobileWatch) {
        self.inner.lock().mobile_watchers.insert(
            client,
            MobileSubscription {
                topic,
                pending: false,
            },
        );
    }

    /// Rearm before taking the snapshot. A change racing that read is either
    /// visible in its result or advances the next snapshot.
    pub(in crate::host) fn mobile_snapshot_started(&self, client: ClientId, topic: MobileWatch) {
        let mut inner = self.inner.lock();
        if let Some(watch) = inner.mobile_watchers.get_mut(&client)
            && watch.topic == topic
        {
            watch.pending = false;
        }
    }

    fn broadcast_mobile_locked(
        proof: &Arc<HostSessionProof>,
        inner: &mut WatchersInner,
        topic: MobileWatch,
    ) {
        let deliveries = &inner.deliveries;
        for (&client, watch) in &mut inner.mobile_watchers {
            if watch.topic == topic
                && !std::mem::replace(&mut watch.pending, true)
                && let Some(delivery) = deliveries.get(&client)
            {
                let _ = delivery.push(Outbound::broadcast(
                    proof,
                    ServerMessage::MobileChanged { topic },
                ));
            }
        }
    }

    pub(in crate::host) fn mobile_changed(&self, topic: MobileWatch) {
        let mut inner = self.inner.lock();
        Self::broadcast_mobile_locked(&self.proof, &mut inner, topic);
    }

    pub(in crate::host) fn register_mobile_bridge(
        &self,
        client: ClientId,
        endpoints: MobileBridgeEndpoints,
    ) {
        let mut inner = self.inner.lock();
        if inner.mobile_bridges.insert(client, endpoints).is_none() {
            Self::broadcast_mobile_locked(&self.proof, &mut inner, MobileWatch::BridgePresence);
        }
    }

    pub(in crate::host) fn mobile_bridges(
        &self,
        client: ClientId,
        include_endpoints: bool,
    ) -> (usize, Vec<MobileBridgeEndpoints>) {
        let mut inner = self.inner.lock();
        if let Some(watch) = inner.mobile_watchers.get_mut(&client)
            && watch.topic == MobileWatch::BridgePresence
        {
            watch.pending = false;
        }
        let endpoints = if include_endpoints {
            inner.mobile_bridges.values().copied().collect()
        } else {
            Vec::new()
        };
        (inner.mobile_bridges.len(), endpoints)
    }

    pub(in crate::host) fn mobile_sessions_changed(&self) {
        self.mobile_changed(MobileWatch::Sessions);
    }

    pub(in crate::host) fn mobile_chat_ended(&self, id: TerminalId) {
        let mut inner = self.inner.lock();
        Self::broadcast_mobile_locked(&self.proof, &mut inner, MobileWatch::Sessions);
        let topic = MobileWatch::Conversation(id);
        Self::broadcast_mobile_locked(&self.proof, &mut inner, topic);
        inner
            .mobile_watchers
            .retain(|_, watch| watch.topic != topic);
    }

    pub(in crate::host) fn notifications_changed(&self) {
        let mut inner = self.inner.lock();
        Self::broadcast_mobile_locked(&self.proof, &mut inner, MobileWatch::Notifications);
        for client in inner.notification_watchers.keys() {
            if let Some(delivery) = inner.deliveries.get(client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: (*self.proof).clone(),
                    message: ServerMessage::NotificationsChanged,
                });
            }
        }
    }

    /// Tells `client` alone that its notifications changed.
    pub(in crate::host) fn tell_notifications_changed(&self, client: ClientId) {
        if let Some(delivery) = self.delivery(client) {
            let _ = delivery.push(ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: (*self.proof).clone(),
                message: ServerMessage::NotificationsChanged,
            });
        }
    }

    /// The window on another computer that shows `session`: the one it has
    /// the focus in if several do. Only of `among`.
    pub(in crate::host) fn window_elsewhere(
        &self,
        session: TerminalId,
        among: &BTreeSet<ClientId>,
    ) -> Option<ClientId> {
        use crate::notifications::{Application, Side};
        self.inner
            .lock()
            .notification_watchers
            .iter()
            .filter(|(client, presence)| {
                among.contains(client)
                    && presence.application == Application::Cagents
                    && Side::of_window(&presence.window) == Side::Away
                    && presence.sessions.contains(&session)
            })
            .max_by_key(|(client, presence)| {
                (
                    presence.focused == Some(session),
                    presence.focused.is_some(),
                    **client,
                )
            })
            .map(|(client, _)| *client)
    }

    /// Whether one of this computer's own windows has the keyboard.
    pub(in crate::host) fn own_window_focused(&self) -> bool {
        use crate::notifications::{Application, Side};
        self.inner
            .lock()
            .notification_watchers
            .values()
            .any(|presence| {
                presence.application == Application::Cagents
                    && Side::of_window(&presence.window) == Side::Here
                    && (presence.focused.is_some() || presence.focused_target.is_some())
            })
    }

    pub(in crate::host) fn activate_notification_destination(
        &self,
        target: crate::notifications::Target,
        source_session: Option<TerminalId>,
        remembered_window: Option<&str>,
        preferred: Option<&crate::notifications::Destination>,
    ) -> crate::notifications::Destination {
        use crate::notifications::{Application, Destination};
        let mut inner = self.inner.lock();
        let owner = inner
            .notification_watchers
            .iter()
            .filter(|(_, presence)| {
                source_session.is_some_and(|session| presence.sessions.contains(&session))
                    || (matches!(
                        target,
                        crate::notifications::Target::AgentRun(_)
                            | crate::notifications::Target::Automation { .. }
                            | crate::notifications::Target::MergedWorktree(_)
                    ) && presence.application == Application::Cagents)
                    || preferred.is_some_and(|destination| *destination == presence.destination())
            })
            .max_by_key(|(_, presence)| {
                (
                    source_session.is_some_and(|session| presence.focused == Some(session)),
                    Some(presence.window.as_str()) == remembered_window,
                    source_session.is_some_and(|session| presence.sessions.contains(&session)),
                    presence.window == crate::instance::PRIMARY_WINDOW,
                )
            });
        if let Some((&client, presence)) = owner {
            let destination = presence.destination();
            if let Some(delivery) = inner.deliveries.get(&client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: (*self.proof).clone(),
                    message: ServerMessage::NotificationActivated { target },
                });
            }
            return destination;
        }
        let destination = preferred.cloned().unwrap_or_else(|| Destination {
            application: Application::Cagents,
            window: remembered_window
                .unwrap_or(crate::instance::PRIMARY_WINDOW)
                .to_owned(),
        });
        if inner.notification_activation.len() < 32
            || inner.notification_activation.contains_key(&destination)
        {
            inner
                .notification_activation
                .insert(destination.clone(), target);
        }
        destination
    }

    #[cfg(test)]
    pub(in crate::host) fn notification_watchers_empty(&self) -> bool {
        self.inner.lock().notification_watchers.is_empty()
    }

    #[cfg(test)]
    pub(in crate::host) fn mobile_pending(&self, client: ClientId) -> bool {
        self.inner.lock().mobile_watchers[&client].pending
    }

    #[cfg(test)]
    pub(in crate::host) fn has_mobile_watcher(&self, client: ClientId) -> bool {
        self.inner.lock().mobile_watchers.contains_key(&client)
    }
}
