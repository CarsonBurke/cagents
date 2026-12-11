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

    /// Each device's health changed. One that answers again, or for the
    /// first time, has its lost terminals and conversations asked for now.
    pub(super) fn device_health_changed(&mut self, states: DeviceStates) -> Task<Message> {
        let previous = std::mem::replace(&mut self.daemon_health_ui.devices, states);
        let returned = self
            .daemon_health_ui
            .devices
            .iter()
            .filter(|&(device, state): &(&DeviceKey, &State)| {
                !state.unavailable() && previous.get(device).is_none_or(State::unavailable)
            })
            .map(|(device, _)| *device)
            .collect::<Vec<_>>();
        let now = Instant::now();
        let mut tasks = Vec::new();
        for device in returned {
            tracing::debug!(?device, "a device answers again");
            tasks.push(self.rejoin_lost_terminals_on(device));
            tasks.push(self.chat_device_reachable_again(device, now));
        }
        Task::batch(tasks)
    }
}
