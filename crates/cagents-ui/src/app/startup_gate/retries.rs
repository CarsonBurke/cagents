//! Saved terminals the gate is waiting on without anything settling them.
//!
//! An attach-only attempt or a saved terminal's inspection that ends without
//! a surface has nothing else retrying it while its card stays unopened, so
//! the gate tries again through the same attach-only paths. A pane held back
//! from attaching, or attached under a different terminal service than its
//! record names, is observed on every check instead, and forgotten once the
//! condition no longer holds.
//!
//! Either is reported once it has lasted a window measured from its first
//! occurrence. A replaced terminal starts that window again, and so does the
//! daemon saying it is still restoring. An attempt that found its terminal
//! missing from a daemon that had finished restoring is reported at once:
//! the window is for answers that can still change, and that one can't while
//! nothing but attaching is tried.
use super::*;

/// Paces retries so a refusal that returns at once does not spin.
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long a pane is left unsettled before the gate reports it.
pub(super) const RETRY_WINDOW: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(in crate::app) struct Retries {
    /// Attach-only attempts and inspections that ended without settling.
    attempts: HashMap<CardId, Record>,
    /// Conditions seen on the latest check, dropped once one no longer holds.
    observed: HashMap<CardId, Record>,
    /// Panes whose latest record was made while they could do nothing until
    /// the registry answered, so it says nothing once it has.
    awaiting_registry: HashSet<CardId>,
    /// Exact saved descriptors an attach-only attempt confirmed can relaunch.
    absent: HashMap<CardId, TerminalSession>,
}

struct Record {
    terminal: TerminalId,
    reason: String,
    since: Instant,
    /// The latest occurrence.
    at: Instant,
    /// The exact saved descriptor a ready daemon could not attach.
    unhosted: Option<Box<TerminalSession>>,
}

impl Record {
    fn applies_to(&self, session: &TerminalSession) -> bool {
        self.terminal == session.id
            && self
                .unhosted
                .as_deref()
                .is_none_or(|source| source == session)
    }

    fn exhausted(&self, session: &TerminalSession) -> bool {
        self.applies_to(session)
            && (self.unhosted.is_some() || self.since.elapsed() >= RETRY_WINDOW)
    }
}

/// Records one occurrence, and returns whether its reason is new.
fn note(
    records: &mut HashMap<CardId, Record>,
    card: CardId,
    terminal: TerminalId,
    reason: String,
    unhosted: Option<Box<TerminalSession>>,
) -> bool {
    let now = Instant::now();
    match records.entry(card) {
        std::collections::hash_map::Entry::Occupied(mut record) => {
            let record = record.get_mut();
            if record.terminal != terminal
                || (record.unhosted.is_some() && record.unhosted != unhosted)
            {
                record.terminal = terminal;
                record.since = now;
            }
            record.at = now;
            record.unhosted = unhosted;
            let changed = record.reason != reason;
            record.reason = reason;
            changed
        }
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(Record {
                terminal,
                reason,
                since: now,
                at: now,
                unhosted,
            });
            true
        }
    }
}

impl Retries {
    fn exhausted(&self, card: CardId, session: &TerminalSession) -> Option<&str> {
        [&self.observed, &self.attempts]
            .into_iter()
            .filter_map(|records| records.get(&card))
            .find(|record| record.exhausted(session))
            .map(|record| record.reason.as_str())
    }

    /// The latest reason `card` is not settled, if one is known.
    fn latest(&self, card: CardId, session: &TerminalSession) -> Option<&str> {
        [&self.observed, &self.attempts]
            .into_iter()
            .filter_map(|records| records.get(&card))
            .find(|record| record.applies_to(session))
            .map(|record| record.reason.as_str())
    }

    /// Paced per pane, so a terminal that keeps being replaced cannot speed it up.
    fn may_retry(&self, card: CardId, session: &TerminalSession) -> bool {
        self.attempts
            .get(&card)
            .is_none_or(|record| !record.exhausted(session) && record.at.elapsed() >= RETRY_DELAY)
    }

    /// Starts every pane's window again. A daemon still restoring is expected
    /// to refuse them, so that time does not count against them, and may yet
    /// host a terminal an earlier daemon was found not to.
    pub(in crate::app) fn restart_windows(&mut self) {
        let now = Instant::now();
        self.attempts.retain(|_, record| record.unhosted.is_none());
        for record in self.records_mut() {
            record.since = now;
        }
    }

    fn records_mut(&mut self) -> impl Iterator<Item = &mut Record> {
        self.attempts.values_mut().chain(self.observed.values_mut())
    }

    /// Ends every pause between retries.
    #[cfg(test)]
    pub(in crate::app) fn expire_delay(&mut self) {
        for record in self.records_mut() {
            record.at -= RETRY_DELAY;
        }
    }

    /// Ends every pause and every window.
    #[cfg(test)]
    pub(in crate::app) fn expire_window(&mut self) {
        self.expire_delay();
        for record in self.records_mut() {
            record.since -= RETRY_WINDOW;
        }
    }
}

impl Cagents {
    /// The saved terminal `card` names.
    fn saved_terminal_of(&self, card: CardId) -> Option<&TerminalSession> {
        match &self.card_state(card)?.kind {
            CardKind::Terminal(session) => Some(session),
            _ => None,
        }
    }

    /// The saved terminal `card` names, while a gate is waiting on it.
    fn startup_terminal(&self, card: CardId) -> Option<TerminalId> {
        if self.startup_gate.opened.is_none() || self.startup_gate.reported {
            return None;
        }
        self.saved_terminal_of(card).map(|session| session.id)
    }

    /// An attach-only attempt for `terminal` ended without a surface. Only a
    /// gate for that exact pane records it, and only then is it worth a
    /// warning: on an ordinary launch the pane just stays detached until it is
    /// opened. An attempt that outlives the gate's report still counts, so
    /// its pane says why rather than spinning until someone opens it.
    pub(in crate::app) fn startup_attach_failed(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        reason: String,
    ) {
        self.note_startup_attach(card, terminal, reason, None);
    }

    /// An attach-only attempt for `terminal` found that a daemon which had
    /// finished restoring doesn't host it. Trying again only asks the same
    /// question, so the gate reports it without waiting out the window.
    pub(in crate::app) fn startup_attach_unhosted(
        &mut self,
        card: CardId,
        source: Box<TerminalSession>,
        reason: &str,
    ) {
        self.note_startup_attach(card, source.id, reason.to_owned(), Some(source));
    }

    fn note_startup_attach(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        reason: String,
        unhosted: Option<Box<TerminalSession>>,
    ) {
        if self.startup_gate.opened.is_some()
            && self
                .saved_terminal_of(card)
                .is_some_and(|session| session.id == terminal)
        {
            tracing::warn!(?card, %terminal, %reason, conclusive = unhosted.is_some(), "startup terminal stays detached");
            self.startup_note_registry_wait(card);
            let retries = &mut self.startup_gate.retries;
            retries.absent.remove(&card);
            note(&mut retries.attempts, card, terminal, reason, unhosted);
        } else {
            tracing::debug!(?card, %terminal, %reason, "restored terminal stays detached");
        }
    }

    /// `card` is still not settled on this check, for `reason`, without an
    /// attempt having failed: it is held back from attaching, or attached
    /// under a different service than its record names. `detail` is the
    /// evidence for the log each time the reason changes.
    pub(in crate::app) fn startup_terminal_unsettled(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        reason: &str,
        detail: &str,
    ) {
        if self.startup_terminal(card) == Some(terminal) {
            self.startup_note_registry_wait(card);
        }
        if self.startup_terminal(card) == Some(terminal)
            && note(
                &mut self.startup_gate.retries.observed,
                card,
                terminal,
                reason.to_owned(),
                None,
            )
        {
            tracing::debug!(?card, %terminal, %reason, detail, "startup terminal is not settled");
        }
    }

    fn startup_note_registry_wait(&mut self, card: CardId) {
        if self.startup_pane_needs_registry(card) {
            self.startup_gate.retries.awaiting_registry.insert(card);
        } else {
            self.startup_gate.retries.awaiting_registry.remove(&card);
        }
    }

    /// Once the gate has reported, nothing checks its records again. One made
    /// while a pane waited for the registry is stale when the registry
    /// answers, and would have the tab read as failed while opening it works.
    pub(in crate::app) fn retire_startup_registry_waits(&mut self) {
        if !self.startup_gate.reported {
            return;
        }
        let waits = std::mem::take(&mut self.startup_gate.retries.awaiting_registry);
        for card in waits {
            if self.startup_pane_needs_registry(card) {
                self.startup_gate.retries.awaiting_registry.insert(card);
            } else {
                self.startup_gate.retries.attempts.remove(&card);
                self.startup_gate.retries.observed.remove(&card);
            }
        }
    }

    /// No condition holds `card` on this check.
    pub(in crate::app) fn startup_terminal_settled(&mut self, card: CardId) {
        self.startup_gate.retries.observed.remove(&card);
    }

    /// A current attachment or confirmed absence supersedes earlier failures.
    pub(in crate::app) fn startup_terminal_attempt_settled(&mut self, card: CardId) {
        self.startup_gate.retries.attempts.remove(&card);
        self.startup_gate.retries.absent.remove(&card);
    }

    pub(in crate::app) fn startup_terminal_confirmed_absent(
        &mut self,
        card: CardId,
        source: TerminalSession,
    ) {
        if !self.card_state(card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Terminal(session) if session == &source)
        }) {
            return;
        }
        self.startup_gate.initial_panes.settled(card, source.id);
        self.startup_terminal_settled(card);
        self.startup_terminal_attempt_settled(card);
        self.startup_gate.retries.awaiting_registry.remove(&card);
        self.startup_gate.retries.absent.insert(card, source);
    }

    pub(super) fn startup_terminal_is_absent(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> bool {
        self.startup_gate.retries.absent.get(&card) == Some(session)
    }

    /// The gate reported `card` as not reconnected and nothing is trying it
    /// now, so its tab must not read as still starting.
    pub(in crate::app) fn startup_terminal_gave_up(&self, card: CardId) -> bool {
        self.startup_gate.reported
            && !self.terminal_start_in_flight(card)
            && self.startup_terminal_latest(card).is_some()
    }

    /// A restored terminal whose cached descriptor is still waiting for the
    /// registry's first answer. The workspace observer retries independently
    /// of the startup handshake and releases the pane when it connects.
    pub(in crate::app) fn restored_terminal_waiting_for_registry(&self, card: CardId) -> bool {
        !self.startup_gate.retained
            && self.shared_registry_connecting()
            && self.shared_views.attached.contains(&card)
            && !self.shared_views.quarantined.contains(&card)
            && !self.shared_views.defaults.contains_key(&card)
            && !self.durable.pending_terminal_creations.contains(&card)
            && self.startup_pane_needs_registry(card)
            && self.saved_terminal_of(card).is_some()
    }

    /// What the tab of a loading saved terminal shows: the label and whether
    /// it is still waiting. A terminal left unopened with nothing holding it
    /// attaches when opened, so it needs no status mark after the gate reports.
    pub(in crate::app) fn startup_terminal_tab_status(
        &self,
        card: CardId,
    ) -> Option<Option<(&'static str, bool)>> {
        if self.startup_terminal_gave_up(card) {
            let waiting = self.startup_pane_held(card) && !self.startup_gate.retained;
            let label = if waiting {
                self.startup_gave_up_title(card)
            } else {
                // The opened pane has the reason and what can be done.
                "Couldn't reconnect. Open it to see why."
            };
            return Some(Some((label, waiting)));
        }
        if self.restored_terminal_waiting_for_registry(card) {
            return Some(Some((self.startup_gave_up_title(card), true)));
        }
        let unopened = self.card_state(card).is_some()
            && !matches!(self.residency(card), Residency::Hydrating { .. });
        (self.startup_gate.reported
            && unopened
            && self.saved_terminal_of(card).is_some()
            && !self.terminal_start_in_flight(card)
            && !self.startup_pane_needs_registry(card))
        .then_some(None)
    }

    /// The pane title of a terminal that gave up, and its tab's while it is
    /// held: one held for the registry is still waiting, where any other
    /// needs something done.
    pub(in crate::app) fn startup_gave_up_title(&self, card: CardId) -> &'static str {
        if self.startup_pane_held(card) && !self.startup_gate.retained {
            "Waiting for your projects to load"
        } else {
            "Couldn't reconnect"
        }
    }

    pub(in crate::app) fn startup_gave_up_caption(&self, card: CardId) -> String {
        let reason = self.startup_terminal_latest(card);
        if self.startup_gate.retained {
            super::RETAINED_TERMINAL_CAPTION.to_owned()
        } else if self.startup_pane_held(card) {
            super::held_terminal_caption(reason)
        } else {
            super::unavailable_terminal_caption(reason)
        }
    }

    /// The latest reason `card` is not settled, if one is known.
    pub(in crate::app) fn startup_terminal_latest(&self, card: CardId) -> Option<&str> {
        let session = self.saved_terminal_of(card)?;
        self.startup_gate.retries.latest(card, session)
    }

    /// Why `card` is reported, once it has stayed unsettled too long.
    pub(super) fn startup_attach_exhausted(&self, card: CardId) -> Option<&str> {
        let session = self.saved_terminal_of(card)?;
        self.startup_gate.retries.exhausted(card, session)
    }

    pub(super) fn startup_attach_may_retry(&self, card: CardId) -> bool {
        self.saved_terminal_of(card)
            .is_some_and(|session| self.startup_gate.retries.may_retry(card, session))
    }
}
