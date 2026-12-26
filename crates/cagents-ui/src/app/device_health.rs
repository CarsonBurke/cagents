//! The health of each device other than the primary, in a window that shows
//! several (#5592).
//!
//! The window's banner follows its primary daemon. Another device's health
//! comes from the requests that reach it, and when that device answers
//! again, or answers for the first time, its own lost terminals and
//! conversations are asked for at once, as the primary's are when its
//! banner clears, rather than at their next timed look.

use std::{collections::HashMap, sync::Arc};

use crate::{
    daemon_health::State,
    device::{DeviceEndpoint, DeviceKey},
};

use super::*;

/// Each device's health, as last reported.
pub(super) type DeviceStates = Arc<HashMap<DeviceKey, State>>;

impl Cagents {
    /// Whether the window watches devices other than its primary.
    pub(super) fn watches_devices(&self) -> bool {
        self.settings
            .experiment(settings::Experiment::MultiDeviceWindow)
    }

    /// Whether `endpoint`'s device, other than the primary, is known to be
    /// out of reach, as [`Self::daemon_out_of_reach`] says of the primary:
    /// its latest request found nothing to answer it, or no answer in time.
    /// A device nothing has asked yet isn't.
    pub(super) fn device_known_unavailable(&self, endpoint: DeviceEndpoint) -> bool {
        crate::device::registry()
            .key_of(endpoint)
            .and_then(|device| self.daemon_health_ui.devices.get(&device))
            .is_some_and(|state| {
                matches!(
                    state,
                    State::Unreachable { .. } | State::Unresponsive { .. }
                )
            })
    }

    /// The last reported health of the service that runs `card`'s agent, on
    /// whichever device that is. `Ok(None)` means another connected device
    /// nothing has asked yet; `Err(())` means `card`'s device isn't connected
    /// to this window.
    fn card_service_state(&self, card: CardId) -> Result<Option<&State>, ()> {
        let registry = crate::device::registry();
        match self.card_endpoint(card) {
            Ok(endpoint) if endpoint == registry.primary() => {
                Ok(Some(&self.daemon_health_ui.health))
            }
            Ok(endpoint) => Ok(registry
                .key_of(endpoint)
                .and_then(|device| self.daemon_health_ui.devices.get(&device))),
            Err(_) => Err(()),
        }
    }

    /// Whether the service that runs `card`'s agent, on whichever device
    /// that is, can't say for now what the agent does: it can't be reached,
    /// or it doesn't speak this window's protocol.
    pub(super) fn card_service_unavailable(&self, card: CardId) -> bool {
        match self.card_service_state(card) {
            Ok(Some(state)) => state.unavailable(),
            Ok(None) => false,
            Err(()) => true,
        }
    }

    /// Whether the service that runs `card`'s agent, on whichever device
    /// that is, speaks another protocol than this window.
    pub(super) fn card_service_incompatible(&self, card: CardId) -> bool {
        matches!(
            self.card_service_state(card),
            Ok(Some(State::Incompatible { .. }))
        )
    }

    /// Whether the service that runs `card`'s agent, on whichever device
    /// that is, cannot be reached or is not answering in time, as
    /// [`Self::daemon_out_of_reach`] says of the primary.
    pub(super) fn card_service_out_of_reach(&self, card: CardId) -> bool {
        match self.card_service_state(card) {
            Ok(Some(state)) => matches!(
                state,
                State::Unreachable { .. } | State::Unresponsive { .. } | State::Stopping { .. }
            ),
            Ok(None) => false,
            Err(()) => true,
        }
    }

    /// Each device's health changed. One that answers again, or for the
    /// first time, has its lost terminals, and the releases owed to it,
    /// asked for now, and the stops of conversations closed meanwhile sent
    /// or read. Its conversations
    /// are asked for only once it could not be reached, or spoke another
    /// protocol, before: one that only answered late kept its connections,
    /// and asking for them each time it catches up would ask as often as
    /// it stalls, as the primary's never are.
    pub(super) fn device_health_changed(&mut self, states: DeviceStates) -> Task<Message> {
        let previous = std::mem::replace(&mut self.daemon_health_ui.devices, states);
        let returned = self
            .daemon_health_ui
            .devices
            .iter()
            .filter(|&(_, state)| !state.unavailable())
            .filter_map(|(device, _)| match previous.get(device) {
                // One that was stopping comes back as another service.
                None
                | Some(
                    State::Away { .. }
                    | State::Unreachable { .. }
                    | State::Incompatible { .. }
                    | State::Stopping { .. },
                ) => Some((*device, true)),
                Some(State::Unresponsive { .. }) => Some((*device, false)),
                Some(State::Responsive) => None,
            })
            .collect::<Vec<_>>();
        let now = Instant::now();
        let mut tasks = Vec::new();
        for (device, reached_again) in returned {
            tracing::debug!(?device, reached_again, "a device answers again");
            tasks.push(self.rejoin_lost_terminals_on(device));
            // And the closed panes' terminals it still owes a release.
            tasks.push(self.release_owed_terminals_on(device));
            // Conversations closed while it was away stop now.
            tasks.push(self.resume_stopping_chats_on(device));
            if reached_again {
                tasks.push(self.chat_device_reachable_again(device, now));
            }
        }
        Task::batch(tasks)
    }

    /// Each device's health, while the window watches devices other than
    /// its primary. Without it, nothing reads their health.
    pub(super) fn device_health_subscription(&self) -> Option<Subscription<Message>> {
        self.watches_devices()
            .then(|| Subscription::run(devices_health_stream).map(Message::DeviceHealth))
    }
}

pub(super) fn daemon_health_stream()
-> impl cosmic::iced::futures::Stream<Item = crate::daemon_health::State> {
    cosmic::iced::futures::stream::unfold(
        (crate::daemon_health::subscribe(), true),
        |(mut receiver, first)| async move {
            if !first {
                receiver.changed().await.ok()?;
            }
            let state = receiver.borrow_and_update().clone();
            Some((state, (receiver, false)))
        },
    )
}

pub(super) fn devices_health_stream() -> impl cosmic::iced::futures::Stream<
    Item = Arc<HashMap<crate::device::DeviceKey, crate::daemon_health::State>>,
> {
    cosmic::iced::futures::stream::unfold(
        (crate::daemon_health::subscribe_devices(), true),
        |(mut receiver, first)| async move {
            if !first {
                receiver.changed().await.ok()?;
            }
            let states = receiver.borrow_and_update().clone();
            Some((states, (receiver, false)))
        },
    )
}

#[cfg(test)]
mod tests {
    /// Only a window that shows several devices reads their health.
    #[test]
    fn device_health_is_read_only_behind_the_experiment() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        assert!(app.device_health_subscription().is_none());
        app.settings
            .set_experiment(crate::settings::Experiment::MultiDeviceWindow, true);
        assert!(app.device_health_subscription().is_some());
    }
}
