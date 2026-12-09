//! The daemon's per-terminal and per-client subscription state.

use std::{collections::BTreeMap, sync::Arc};

use crate::{model::TerminalId, terminal::RenderSnapshot, terminal_ipc::TerminalVisibility};

use super::{ClientId, presentation};

#[derive(Default)]
pub(super) struct OutputObservation {
    pub(super) epoch: u64,
    pub(super) after_sequence: u64,
    pub(super) notified: bool,
}

/// The frame last recorded as sent to one subscription.
pub(super) struct SentFrame {
    pub(super) snapshot: Arc<RenderSnapshot>,
    /// Whether the subscriber holds the frame, or will before any later one:
    /// it was queued in the same hold that recorded it, as a redraw
    /// broadcast's are, or the subscriber has since acknowledged it. A
    /// `ClientRequest::Snapshot` reply is recorded under the lock but queued
    /// by its connection after the lock is released, so a broadcast can reach
    /// the queue first: it must not be a delta against a frame the subscriber
    /// may not hold yet.
    pub(super) queued: bool,
}

#[derive(Default)]
pub(super) struct Subscriptions {
    pub(super) viewports: BTreeMap<(ClientId, TerminalId), presentation::Viewport>,
    pub(super) size_owners: BTreeMap<TerminalId, ClientId>,
    pub(super) by_client: BTreeMap<ClientId, BTreeMap<TerminalId, TerminalVisibility>>,
    pub(super) by_terminal: BTreeMap<TerminalId, BTreeMap<ClientId, TerminalVisibility>>,
    /// The exact capture last handed to each subscription.
    ///
    /// `VisualResources::capture` returns the same `Arc<RowSnapshot>` for every
    /// row it did not rebuild, so keeping the previous capture per subscriber
    /// lets the next repaint be diffed by pointer identity and sent as a row
    /// delta. Dropped on detach and disconnect so a stale base can never be
    /// used as a delta base, and so a departing client frees its rows.
    pub(super) sent: BTreeMap<(ClientId, TerminalId), SentFrame>,
    pub(super) output: BTreeMap<(ClientId, TerminalId), OutputObservation>,
}

impl Subscriptions {
    pub(super) fn attach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        visibility: TerminalVisibility,
    ) {
        self.by_client
            .entry(client_id)
            .or_default()
            .insert(terminal_id, visibility);
        self.by_terminal
            .entry(terminal_id)
            .or_default()
            .insert(client_id, visibility);
        self.output.entry((client_id, terminal_id)).or_default();
    }

    pub(super) fn detach(&mut self, client_id: ClientId, terminal_id: TerminalId) {
        if let Some(terminals) = self.by_client.get_mut(&client_id) {
            terminals.remove(&terminal_id);
            if terminals.is_empty() {
                self.by_client.remove(&client_id);
            }
        }
        if let Some(clients) = self.by_terminal.get_mut(&terminal_id) {
            clients.remove(&client_id);
            if clients.is_empty() {
                self.by_terminal.remove(&terminal_id);
            }
        }
        self.viewports.remove(&(client_id, terminal_id));
        self.sent.remove(&(client_id, terminal_id));
        self.output.remove(&(client_id, terminal_id));
    }

    /// Remembers the capture just sent to `client_id`, so the next repaint for
    /// that subscription can be a delta against it. `queued` says whether it
    /// was queued under this same hold; see [`SentFrame::queued`].
    pub(super) fn record_sent(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        snapshot: Arc<RenderSnapshot>,
        queued: bool,
    ) {
        self.sent
            .insert((client_id, terminal_id), SentFrame { snapshot, queued });
    }

    pub(super) fn last_sent(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Option<&Arc<RenderSnapshot>> {
        self.sent
            .get(&(client_id, terminal_id))
            .map(|sent| &sent.snapshot)
    }

    pub(super) fn disconnect(&mut self, client_id: ClientId) {
        let Some(terminals) = self.by_client.remove(&client_id) else {
            return;
        };
        self.sent
            .retain(|(sent_client, _), _| *sent_client != client_id);
        self.output.retain(|(client, _), _| *client != client_id);
        self.viewports.retain(|(client, _), _| *client != client_id);
        for terminal_id in terminals.keys() {
            if let Some(clients) = self.by_terminal.get_mut(terminal_id) {
                clients.remove(&client_id);
                if clients.is_empty() {
                    self.by_terminal.remove(terminal_id);
                }
            }
        }
    }

    pub(super) fn attached(&self, client_id: ClientId, terminal_id: TerminalId) -> bool {
        self.by_client
            .get(&client_id)
            .is_some_and(|terminals| terminals.contains_key(&terminal_id))
    }

    pub(super) fn drives_presentation(&self, client_id: ClientId, terminal_id: TerminalId) -> bool {
        self.by_client
            .get(&client_id)
            .and_then(|terminals| terminals.get(&terminal_id))
            == Some(&TerminalVisibility::Visible)
            && self
                .viewports
                .get(&(client_id, terminal_id))
                .is_some_and(|view| view.focused || view.size.is_some())
    }

    pub(super) fn clients(&self, terminal_id: TerminalId) -> Vec<ClientId> {
        self.by_terminal
            .get(&terminal_id)
            .map(|clients| clients.keys().copied().collect())
            .unwrap_or_default()
    }

    pub(super) fn visibility(&self, terminal_id: TerminalId) -> TerminalVisibility {
        let mut effective = TerminalVisibility::Hibernated;
        let Some(clients) = self.by_terminal.get(&terminal_id) else {
            return TerminalVisibility::Hidden;
        };
        for visibility in clients.values() {
            match visibility {
                TerminalVisibility::Visible => return TerminalVisibility::Visible,
                TerminalVisibility::Hidden => effective = TerminalVisibility::Hidden,
                TerminalVisibility::Hibernated => {}
            }
        }
        effective
    }

    pub(super) fn set_visibility(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        visibility: TerminalVisibility,
    ) {
        if let Some(terminals) = self.by_client.get_mut(&client_id) {
            terminals.insert(terminal_id, visibility);
        }
        if let Some(clients) = self.by_terminal.get_mut(&terminal_id) {
            clients.insert(client_id, visibility);
        }
    }
}
