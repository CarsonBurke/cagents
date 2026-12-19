//! Terminal IDs reserved ahead of time, one pool for each device.
//!
//! A daemon fences the IDs it reserves so a new pane's first save needs no
//! durable round trip. Only the daemon that reserved an ID knows it, so a
//! pane takes its ID from its own device's pool, and a pane on a device
//! without one gets an ID no daemon reserved, which every daemon accepts on
//! the slower path. A pool is keyed by the device's canonical key, so a
//! device named by its ID and as the primary shares the primary's pool.

use std::collections::{HashMap, VecDeque};

use cosmic::app::Task;

use crate::{device::DeviceKey, model::TerminalId};

use super::{Cagents, Message};

/// Each device's reserved IDs, and whether a refill for it is under way or
/// waiting for the workspace to become writable. A window that shows one
/// device holds only the primary's.
#[derive(Debug, Default)]
pub(super) struct TerminalIdPools(HashMap<DeviceKey, Pool>);

#[derive(Debug, Default)]
struct Pool {
    ids: VecDeque<TerminalId>,
    inflight: bool,
    waiting: bool,
}

impl TerminalIdPools {
    /// An ID `device`'s daemon reserved, if one is left.
    pub(super) fn take(&mut self, device: DeviceKey) -> Option<TerminalId> {
        self.0.get_mut(&device)?.ids.pop_front()
    }

    /// Bank the IDs `device`'s daemon reserved, and end its refill.
    pub(super) fn reserved(&mut self, device: DeviceKey, ids: Vec<TerminalId>) {
        let pool = self.0.entry(device).or_default();
        pool.inflight = false;
        pool.ids.extend(ids);
    }

    /// The devices whose refill waits for the workspace to become writable.
    pub(super) fn waiting(&self) -> Vec<DeviceKey> {
        self.0
            .iter()
            .filter(|(_, pool)| pool.waiting)
            .map(|(device, _)| *device)
            .collect()
    }

    #[cfg(test)]
    pub(super) fn is_waiting(&self, device: DeviceKey) -> bool {
        self.0.get(&device).is_some_and(|pool| pool.waiting)
    }

    #[cfg(test)]
    pub(super) fn is_inflight(&self, device: DeviceKey) -> bool {
        self.0.get(&device).is_some_and(|pool| pool.inflight)
    }
}

impl Cagents {
    /// Top up `device`'s pool from its own daemon. A device that isn't
    /// connected gets no refill: its panes take unreserved IDs.
    pub(super) fn refill_terminal_ids(&mut self, device: DeviceKey) -> Task<Message> {
        let device = crate::device::registry().canonical(device);
        let held = self.workspace_write_held();
        let pool = self.terminal_ids.0.entry(device).or_default();
        // Start a refill while a couple of opens can still use the last batch.
        if pool.inflight || pool.ids.len() > 2 {
            return Task::none();
        }
        if held {
            pool.waiting = true;
            return Task::none();
        }
        pool.waiting = false;
        let Ok(endpoint) = crate::device::registry().resolve(device) else {
            return Task::none();
        };
        pool.inflight = true;
        cosmic::task::future(async move {
            let ids = tokio::task::spawn_blocking(move || {
                let result = crate::terminal::connect_ready_daemon_at(
                    endpoint,
                    crate::notifications::Application::Cagents,
                )
                .map_err(|error| error.to_string())
                .and_then(|mut daemon| {
                    daemon
                        .client
                        .reserve_terminal_ids()
                        .map_err(|error| error.to_string())
                });
                result.unwrap_or_else(|error| {
                    tracing::debug!(%error, ?device, "Could not preallocate terminal IDs");
                    Vec::new()
                })
            })
            .await
            .unwrap_or_default();
            Message::TerminalIdsReserved(device, ids)
        })
    }

    /// Refill every pool that waited for the workspace to become writable.
    pub(super) fn resume_terminal_id_refills(&mut self) -> Task<Message> {
        Task::batch(
            self.terminal_ids
                .waiting()
                .into_iter()
                .map(|device| self.refill_terminal_ids(device))
                .collect::<Vec<_>>(),
        )
    }

    /// The ID for a terminal pane about to open: one its device's daemon
    /// reserved, or a fresh one. Another device's reservation is never
    /// used, since the pane's daemon would not know it.
    pub(super) fn new_terminal_id(&mut self) -> TerminalId {
        let device = crate::device::registry().canonical(self.new_pane_device());
        self.terminal_ids.take(device).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        device_keys::{away, place_card_on},
        tests::context_inspector_test_app,
    };
    use crate::model::{CardId, CardKind, TerminalSession};

    fn ids(count: usize) -> Vec<TerminalId> {
        (0..count).map(|_| TerminalId::new()).collect()
    }

    /// A terminal opened in a channel on another device never takes an ID
    /// the primary reserved, and the primary's pool stays for its own panes.
    #[test]
    fn a_pane_on_another_device_takes_no_primary_reservation() {
        let mut app = context_inspector_test_app(false);
        let primary = ids(3);
        app.terminal_ids
            .reserved(DeviceKey::Primary, primary.clone());
        assert_eq!(app.new_terminal_id(), primary[0]);

        let opener = CardId::new();
        place_card_on(&mut app, opener, away());
        let channel = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&opener))
            .unwrap()
            .id;
        std::sync::Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        assert_eq!(app.new_pane_device(), away());
        drop(app.add_terminal_recipe(crate::app::tests::launch_recipe("/elsewhere")));
        let opened = app.workspace.focused().unwrap();
        assert_eq!(app.card_device(opened), away());
        assert!(!primary.contains(&terminal(&app, opened).id));

        // That device's own reservations are used for its panes.
        let reserved = ids(1);
        app.terminal_ids.reserved(away(), reserved.clone());
        assert_eq!(app.new_terminal_id(), reserved[0]);

        std::sync::Arc::make_mut(&mut app.durable).active_channel = None;
        assert_eq!(app.new_pane_device(), DeviceKey::Primary);
        assert_eq!(app.new_terminal_id(), primary[1]);
    }

    /// In the workspace of slots a terminal opens on the device of the pane
    /// it opens beside, whichever channel the window last showed, as
    /// `register_slots_card` files it.
    #[test]
    fn a_slot_opened_beside_a_pane_elsewhere_takes_no_primary_reservation() {
        let mut app = context_inspector_test_app(false);
        let primary = ids(3);
        app.terminal_ids
            .reserved(DeviceKey::Primary, primary.clone());
        drop(app.add_terminal_recipe(crate::app::tests::launch_recipe("/primary")));
        let opener = app.workspace.focused().unwrap();
        assert_eq!(terminal(&app, opener).id, primary[0]);
        place_card_on(&mut app, opener, away());
        app.slots_ui.installed = true;
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.placement_anchor(), Some(opener));
        assert_eq!(app.new_pane_device(), away());

        drop(app.add_terminal_recipe(crate::app::tests::launch_recipe("/elsewhere")));
        let opened = app.workspace.focused().unwrap();
        assert_ne!(opened, opener);
        assert_eq!(app.card_device(opened), away());
        assert!(!primary.contains(&terminal(&app, opened).id));

        // Beside a pane filed in no channel, the primary's pool serves again.
        std::sync::Arc::make_mut(&mut app.durable).channels.clear();
        assert_eq!(app.placement_anchor(), Some(opened));
        assert_eq!(app.new_pane_device(), DeviceKey::Primary);
        assert_eq!(app.new_terminal_id(), primary[1]);
    }

    /// The primary named by its own device ID, as a project recorded before
    /// the primary reported that ID, shares the primary's pool rather than
    /// holding a second one for the same daemon. The ID is process-wide, so
    /// the test runs in a process of its own.
    #[test]
    fn the_primary_named_by_its_id_shares_the_primarys_pool() {
        const MARKER: &str = "CAGENTS_TEST_TERMINAL_ID_POOL_ALIAS";
        const TEST: &str =
            "app::terminal_ids::tests::the_primary_named_by_its_id_shares_the_primarys_pool";
        if std::env::var_os(MARKER).is_none() {
            let root = cagents::test_fixture::tempdir().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(MARKER, "1")
                .env("XDG_RUNTIME_DIR", root.path())
                .output()
                .unwrap();
            assert!(
                child.status.success()
                    && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr),
            );
            return;
        }
        let id: crate::device::DeviceId = "0b0f3a51-8a0e-4c47-9a39-5d8e3f0f6c21".parse().unwrap();
        let named = DeviceKey::Device(id);
        let mut app = context_inspector_test_app(false);
        // The project is recorded on the ID while it is still unknown here.
        let opener = CardId::new();
        place_card_on(&mut app, opener, named);
        cagents::device::test_support::record_local_device_id(id);
        assert_eq!(
            crate::device::registry().canonical(named),
            DeviceKey::Primary
        );

        let reserved = ids(1);
        app.terminal_ids
            .reserved(DeviceKey::Primary, reserved.clone());
        // A refill asked for under the ID is the primary's.
        drop(app.refill_terminal_ids(named));
        assert!(app.terminal_ids.is_inflight(DeviceKey::Primary));
        assert!(!app.terminal_ids.is_inflight(named));

        let channel = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&opener))
            .unwrap()
            .id;
        std::sync::Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        assert_eq!(app.new_pane_device(), named);
        assert_eq!(app.new_terminal_id(), reserved[0]);
    }

    fn terminal(app: &Cagents, card: CardId) -> &TerminalSession {
        match app.card_state(card).map(|card| &card.kind) {
            Some(CardKind::Terminal(session)) => session,
            _ => panic!("a terminal opened"),
        }
    }

    /// A device that isn't connected is never asked for IDs, and it does
    /// not hold back the primary's refill.
    #[test]
    fn a_device_that_is_away_is_not_asked_for_ids() {
        let mut app = context_inspector_test_app(false);
        assert_eq!(app.refill_terminal_ids(away()).units(), 0);
        assert!(!app.terminal_ids.is_inflight(away()));
        assert!(app.refill_terminal_ids(DeviceKey::Primary).units() > 0);
        assert!(app.terminal_ids.is_inflight(DeviceKey::Primary));
        app.terminal_ids.reserved(DeviceKey::Primary, Vec::new());
        assert!(!app.terminal_ids.is_inflight(DeviceKey::Primary));
    }
}
