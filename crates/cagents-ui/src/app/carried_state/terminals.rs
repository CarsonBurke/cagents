//! A terminal's place in its scrollback and its open Find bar.
//!
//! A terminal takes them up once its grid is present, before the reader acts
//! on it. Until then what was carried stays as it is, however many processes
//! come and go.

use super::*;

/// A terminal's [`Look`].
pub(super) const LOOK: &str = "terminal.look";

/// Where the reader sat in a terminal's scrollback, when above the bottom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Place {
    /// The lasting row at the top of the viewport (`pruned + offset`).
    top: u64,
    /// The lasting end of history when carried (`pruned + total`), used to
    /// locate the same row relative to the tail if a successor daemon kept
    /// only the newest scrollback.
    end: u64,
}

impl Place {
    fn of(scroll: crate::terminal::ScrollSnapshot) -> Option<Self> {
        (scroll.scrollable() && scroll.offset < scroll.max_offset()).then(|| Self {
            top: scroll.top(),
            end: scroll.end(),
        })
    }

    /// The row (relative to the oldest row still kept) to scroll to on `now`,
    /// or `None` if that place is already at or below the live bottom.
    fn target_row(self, now: crate::terminal::ScrollSnapshot, same_host: bool) -> Option<u64> {
        if !now.scrollable() {
            return None;
        }
        let row = if same_host {
            self.top.saturating_sub(now.pruned)
        } else {
            let from_end = self.end.saturating_sub(self.top);
            now.total.saturating_sub(from_end)
        };
        (row < now.max_offset()).then_some(row)
    }
}

/// What is open in a terminal's Find bar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptTerminalFind {
    pub(in crate::app) query: String,
    pub(in crate::app) case_sensitive: bool,
    /// The highlighted match when carried, in lasting row coordinates.
    pub(in crate::app) selected: Option<crate::terminal::SearchMatch>,
    /// How many matches after the highlighted one existed (`0` = newest), for
    /// re-selecting after a daemon handover where row coordinates reset.
    pub(in crate::app) selected_from_end: Option<usize>,
    /// Where the search began (lasting row below the reading view).
    pub(in crate::app) origin: Option<u64>,
}

/// What is carried for one terminal pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Look {
    terminal: Option<TerminalId>,
    /// The background service that owned the terminal when carried.
    host: Option<String>,
    place: Option<Place>,
    find: Option<KeptTerminalFind>,
}

impl Look {
    fn is_empty(&self) -> bool {
        self.place.is_none() && self.find.is_none()
    }
}

fn host_of(proof: Option<HostSessionProof>) -> Option<String> {
    proof.map(|proof| {
        [
            proof.host_session_id.as_str(),
            proof.boot_id.as_str(),
            proof.host_incarnation.as_str(),
        ]
        .join("/")
    })
}

/// What one terminal has still to take up once its grid arrives.
struct Owed {
    terminal: TerminalId,
    host: Option<String>,
    place: Option<Place>,
    find: Option<KeptTerminalFind>,
}

impl Owed {
    fn is_empty(&self) -> bool {
        self.place.is_none() && self.find.is_none()
    }

    fn same_host(&self, current: Option<&str>) -> bool {
        self.host
            .as_deref()
            .zip(current)
            .is_some_and(|(left, now)| left == now)
    }
}

/// A carried scroll that was sent to the daemon and has not yet reflected in a
/// returned snapshot. Protects the carried place from being forgotten before
/// the daemon's scrolled frame arrives.
struct Settling {
    terminal: TerminalId,
    host: Option<String>,
    surface: TerminalSurface,
    place: Place,
    target_row: u64,
    reader_moves: u64,
}

impl Settling {
    fn same_host(&self, current: Option<&str>) -> bool {
        self.host
            .as_deref()
            .zip(current)
            .is_some_and(|(left, now)| left == now)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Observed {
    terminal: TerminalId,
    generation: u64,
    reader_moves: u64,
    find_revision: u64,
}

#[derive(Default)]
pub(super) struct Terminals {
    /// Terminals whose carried place or find has yet to be applied.
    owed: HashMap<CardId, Owed>,
    /// Terminals whose carried scroll command is in flight to the daemon.
    settling: HashMap<CardId, Settling>,
    /// The last value handed over to `carried.sqlite3` for each terminal card.
    carried: HashMap<CardId, Look>,
    /// Fast-path guard so unchanged terminals cost nothing in `carry_changes`.
    observed: HashMap<CardId, Observed>,
    /// Cards whose carried scrollback place was yielded before a live primary
    /// grid arrived, preventing `sync_carried_terminal` from resurrecting it
    /// from `carried` while `Loading`/detached/`rows == 0`.
    place_cleared: HashSet<CardId>,
    /// Cards whose owed/settling state was yielded and need re-syncing even if
    /// no live `CardRuntime::Terminal` is currently attached.
    dirty: Vec<CardId>,
    /// `durable.cards.structural_revision()` when stale tracked cards were last
    /// swept, so unrelated updates skip scanning the maps.
    cards_revision: Option<u64>,
}

impl Cagents {
    /// The `TerminalId` of `card` if it is currently an open terminal pane.
    fn open_terminal_id(&self, card: CardId) -> Option<TerminalId> {
        let state = self.card_state(card)?;
        if !state.existence.is_open() {
            return None;
        }
        match &state.kind {
            CardKind::Terminal(session) => Some(session.id),
            _ => None,
        }
    }

    fn forget_carried_terminal(&mut self, card: CardId) {
        self.carried.terminals.owed.remove(&card);
        self.carried.terminals.settling.remove(&card);
        self.carried.terminals.observed.remove(&card);
        self.carried.terminals.place_cleared.remove(&card);
        if self.carried.terminals.carried.remove(&card).is_some() {
            self.carried.set::<()>(CarriedKey::Card(card), LOOK, None);
        }
    }

    /// Drops any unapplied carried Find for `card` because the reader acted on
    /// Find themselves.
    pub(in crate::app) fn yield_carried_terminal_find(&mut self, card: CardId) {
        let mut changed = false;
        if let Some(owed) = self.carried.terminals.owed.get_mut(&card)
            && owed.find.take().is_some()
        {
            changed = true;
            if owed.is_empty() {
                self.carried.terminals.owed.remove(&card);
            }
        }
        if changed {
            self.carried.terminals.observed.remove(&card);
            self.carried.terminals.dirty.push(card);
        }
    }

    /// Drops any unapplied or in-flight carried scrollback place for `card`
    /// because the reader moved or cleared the terminal themselves.
    pub(in crate::app) fn yield_carried_terminal_place(&mut self, card: CardId) {
        let mut changed = self.carried.terminals.settling.remove(&card).is_some();
        if let Some(owed) = self.carried.terminals.owed.get_mut(&card)
            && owed.place.take().is_some()
        {
            changed = true;
            if owed.is_empty() {
                self.carried.terminals.owed.remove(&card);
            }
        }
        if changed {
            self.carried.terminals.place_cleared.insert(card);
            self.carried.terminals.observed.remove(&card);
            self.carried.terminals.dirty.push(card);
        }
    }

    /// Takes over what the process before this one left for each terminal pane.
    pub(super) fn restore_terminals(&mut self) {
        for card in self.carried.found.cards(LOOK) {
            let key = CarriedKey::Card(card);
            let Some((look, missed)) = self.carried.found.take::<Look>(key, LOOK) else {
                continue;
            };
            let Some(terminal) = self.open_terminal_id(card) else {
                self.carried.set::<()>(key, LOOK, None);
                continue;
            };
            // One that a version without this had open since, or a relaunched
            // terminal, isn't where the reader left it.
            if missed || look.terminal != Some(terminal) || look.is_empty() {
                self.carried.set::<()>(key, LOOK, None);
                continue;
            }
            let owed = Owed {
                terminal,
                host: look.host.clone(),
                place: look.place,
                find: look.find.clone(),
            };
            self.carried.terminals.carried.insert(card, look);
            self.carried.terminals.owed.insert(card, owed);
        }
    }

    /// Applies carried scrollback place and Find to terminals whose grid has
    /// arrived, yielding immediately if the reader has already interacted.
    pub(super) fn take_up_terminals(&mut self) {
        self.settle_carried_terminal_scrolls();
        if self.carried.terminals.owed.is_empty() {
            return;
        }
        let cards: Vec<_> = self.carried.terminals.owed.keys().copied().collect();
        for card in cards {
            let Some(terminal) = self.open_terminal_id(card) else {
                self.carried.terminals.owed.remove(&card);
                self.carried.terminals.observed.remove(&card);
                continue;
            };
            if self.carried.terminals.owed[&card].terminal != terminal {
                self.carried.terminals.owed.remove(&card);
                self.carried.terminals.observed.remove(&card);
                continue;
            }
            let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
                continue;
            };
            let handle = handle.clone();
            if handle.terminal_id() != terminal {
                continue;
            }
            let reader_moves = handle.reader_moves();
            if reader_moves != 0 {
                // The reader already scrolled, typed, or cleared this terminal
                // before its carried place could be applied.
                if let Some(owed) = self.carried.terminals.owed.get_mut(&card)
                    && owed.place.take().is_some()
                {
                    self.carried.terminals.place_cleared.insert(card);
                    self.carried.terminals.dirty.push(card);
                }
                self.carried.terminals.observed.remove(&card);
            }
            let snapshot = handle.snapshot();
            if snapshot.detached || snapshot.rows == 0 {
                if self
                    .carried
                    .terminals
                    .owed
                    .get(&card)
                    .is_some_and(Owed::is_empty)
                {
                    self.carried.terminals.owed.remove(&card);
                }
                continue;
            }
            let current_host = host_of(handle.host_proof());
            let (same_host, owed_host) = {
                let owed = &self.carried.terminals.owed[&card];
                (owed.same_host(current_host.as_deref()), owed.host.clone())
            };

            let place_to_restore = if !snapshot.scroll.alternate_screen {
                self.carried
                    .terminals
                    .owed
                    .get_mut(&card)
                    .and_then(|owed| owed.place.take())
            } else {
                None
            };
            if let Some(place) = place_to_restore {
                if let Some(target_row) = place.target_row(snapshot.scroll, same_host)
                    && snapshot.scroll.offset != target_row
                {
                    if handle.restore_scroll_to_row(target_row).is_ok() {
                        self.carried.terminals.settling.insert(
                            card,
                            Settling {
                                terminal,
                                host: owed_host,
                                surface: handle.clone(),
                                place,
                                target_row,
                                reader_moves,
                            },
                        );
                    } else if let Some(owed) = self.carried.terminals.owed.get_mut(&card) {
                        owed.place = Some(place);
                    }
                }
                self.carried.terminals.observed.remove(&card);
            }

            let find_to_restore = self
                .carried
                .terminals
                .owed
                .get_mut(&card)
                .and_then(|owed| owed.find.take());
            if let Some(kept) = find_to_restore {
                let already_open = self
                    .terminal_ui
                    .find
                    .get(&card)
                    .is_some_and(|find| find.open);
                if !already_open {
                    self.reopen_terminal_find(card, kept, same_host);
                }
                self.carried.terminals.observed.remove(&card);
            }

            if self
                .carried
                .terminals
                .owed
                .get(&card)
                .is_some_and(Owed::is_empty)
            {
                self.carried.terminals.owed.remove(&card);
            }
        }
    }

    fn settle_carried_terminal_scrolls(&mut self) {
        if self.carried.terminals.settling.is_empty() {
            return;
        }
        let cards: Vec<_> = self.carried.terminals.settling.keys().copied().collect();
        for card in cards {
            let Some(terminal) = self.open_terminal_id(card) else {
                self.carried.terminals.settling.remove(&card);
                self.carried.terminals.observed.remove(&card);
                continue;
            };
            let Some(CardRuntime::Terminal(handle)) = self.cards.get(&card) else {
                continue;
            };
            let handle = handle.clone();
            if handle.terminal_id() != terminal {
                self.carried.terminals.settling.remove(&card);
                self.carried.terminals.observed.remove(&card);
                continue;
            }
            let snapshot = handle.snapshot();
            let (done, resend) = {
                let settling = &self.carried.terminals.settling[&card];
                if handle.reader_moves() != settling.reader_moves {
                    // Reader scrolled, typed, or cleared while restore was in flight.
                    (true, None)
                } else if !handle.same_surface(&settling.surface) {
                    // Surface was replaced before the carried scroll landed.
                    if !snapshot.detached && snapshot.rows > 0 && !snapshot.scroll.alternate_screen
                    {
                        let current_host = host_of(handle.host_proof());
                        let same_host = settling.same_host(current_host.as_deref());
                        (
                            false,
                            Some((settling.place, same_host, handle.reader_moves())),
                        )
                    } else {
                        (false, None)
                    }
                } else if !snapshot.detached
                    && snapshot.rows > 0
                    && !snapshot.scroll.alternate_screen
                {
                    let arrived = snapshot.scroll.offset < snapshot.scroll.max_offset()
                        || !snapshot.scroll.scrollable()
                        || settling.target_row >= snapshot.scroll.max_offset();
                    (arrived, None)
                } else {
                    (false, None)
                }
            };
            if done {
                if handle.reader_moves() != self.carried.terminals.settling[&card].reader_moves {
                    self.carried.terminals.place_cleared.insert(card);
                    self.carried.terminals.dirty.push(card);
                }
                self.carried.terminals.settling.remove(&card);
                self.carried.terminals.observed.remove(&card);
            } else if let Some((place, same_host, moves)) = resend {
                if let Some(target_row) = place.target_row(snapshot.scroll, same_host)
                    && snapshot.scroll.offset != target_row
                {
                    if handle.restore_scroll_to_row(target_row).is_ok()
                        && let Some(settling) = self.carried.terminals.settling.get_mut(&card)
                    {
                        settling.surface = handle;
                        settling.target_row = target_row;
                        settling.reader_moves = moves;
                    }
                } else {
                    self.carried.terminals.settling.remove(&card);
                    self.carried.terminals.observed.remove(&card);
                }
            }
        }
    }

    pub(super) fn carry_terminals(&mut self) {
        let cards_revision = self.durable.cards.structural_revision();
        if self.carried.terminals.cards_revision != Some(cards_revision) {
            self.carried.terminals.cards_revision = Some(cards_revision);
            let has_stale = self
                .carried
                .terminals
                .carried
                .iter()
                .any(|(&card, look)| self.open_terminal_id(card) != look.terminal)
                || self
                    .carried
                    .terminals
                    .owed
                    .iter()
                    .any(|(&card, owed)| self.open_terminal_id(card) != Some(owed.terminal))
                || self
                    .carried
                    .terminals
                    .settling
                    .iter()
                    .any(|(&card, settling)| {
                        self.open_terminal_id(card) != Some(settling.terminal)
                    })
                || self
                    .carried
                    .terminals
                    .observed
                    .iter()
                    .any(|(&card, observed)| {
                        self.open_terminal_id(card) != Some(observed.terminal)
                    });
            if has_stale {
                let stale: Vec<_> = self
                    .carried
                    .terminals
                    .carried
                    .keys()
                    .chain(self.carried.terminals.owed.keys())
                    .chain(self.carried.terminals.settling.keys())
                    .chain(self.carried.terminals.observed.keys())
                    .copied()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .filter(|&card| {
                        let current = self.open_terminal_id(card);
                        current.is_none()
                            || self
                                .carried
                                .terminals
                                .carried
                                .get(&card)
                                .is_some_and(|look| look.terminal != current)
                            || self
                                .carried
                                .terminals
                                .owed
                                .get(&card)
                                .is_some_and(|owed| Some(owed.terminal) != current)
                            || self
                                .carried
                                .terminals
                                .settling
                                .get(&card)
                                .is_some_and(|settling| Some(settling.terminal) != current)
                            || self
                                .carried
                                .terminals
                                .observed
                                .get(&card)
                                .is_some_and(|observed| Some(observed.terminal) != current)
                    })
                    .collect();
                for card in stale {
                    self.forget_carried_terminal(card);
                }
            }
        }

        if !self.carried.terminals.dirty.is_empty() {
            let dirty = std::mem::take(&mut self.carried.terminals.dirty);
            for card in dirty {
                self.sync_carried_terminal(card, None);
            }
        }

        let mut changed = Vec::new();
        for (&card, runtime) in &self.cards {
            let CardRuntime::Terminal(handle) = runtime else {
                continue;
            };
            let Some(terminal) = self.open_terminal_id(card) else {
                continue;
            };
            if handle.terminal_id() != terminal {
                continue;
            }
            let find_revision = self
                .terminal_ui
                .find
                .get(&card)
                .map_or(0, terminal_ui::Find::carry_revision);
            let observed = Observed {
                terminal,
                generation: handle.generation(),
                reader_moves: handle.reader_moves(),
                find_revision,
            };
            if self.carried.terminals.observed.get(&card) == Some(&observed) {
                continue;
            }
            changed.push((card, observed));
        }
        for (card, observed) in changed {
            self.sync_carried_terminal(card, Some(observed));
        }
    }

    fn sync_carried_terminal(&mut self, card: CardId, observed: Option<Observed>) {
        let Some(terminal) = self.open_terminal_id(card) else {
            self.forget_carried_terminal(card);
            return;
        };
        let handle = match self.cards.get(&card) {
            Some(CardRuntime::Terminal(handle)) if handle.terminal_id() == terminal => Some(handle),
            _ => None,
        };
        let live_primary_scroll = handle.and_then(|handle| {
            let snapshot = handle.snapshot();
            (!snapshot.detached && snapshot.rows > 0 && !snapshot.scroll.alternate_screen)
                .then_some(snapshot.scroll)
        });
        if live_primary_scroll.is_some() {
            self.carried.terminals.place_cleared.remove(&card);
        }

        let previous = self.carried.terminals.carried.get(&card);
        let owed = self.carried.terminals.owed.get(&card);
        let settling = self.carried.terminals.settling.get(&card);
        let owed_place = owed.and_then(|owed| owed.place);
        let settling_place = settling.map(|settling| settling.place);
        let owed_find = owed.and_then(|owed| owed.find.clone());

        let place = if let Some(place) = owed_place {
            Some(place)
        } else if let Some(place) = settling_place {
            Some(place)
        } else if let Some(scroll) = live_primary_scroll {
            Place::of(scroll)
        } else if self.carried.terminals.place_cleared.contains(&card) {
            None
        } else {
            // Hibernated, still connecting, or on alternate screen:
            // preserve the last known primary-screen scrollback place.
            previous.and_then(|look| look.place)
        };

        let has_owed_find = owed_find.is_some();
        let find = if let Some(find) = owed_find {
            Some(find)
        } else {
            self.terminal_ui
                .find
                .get(&card)
                .and_then(terminal_ui::Find::carried)
        };

        // While unapplied or settling state still carries coordinates from the
        // previous daemon, preserve that daemon's host identity so a kill
        // before it settles does not re-tag old coordinates with the successor.
        let host = if owed_place.is_some() || has_owed_find {
            owed.and_then(|owed| owed.host.clone())
        } else if settling_place.is_some() {
            settling.and_then(|settling| settling.host.clone())
        } else {
            handle
                .and_then(|handle| host_of(handle.host_proof()))
                .or_else(|| previous.and_then(|look| look.host.clone()))
        };

        let next = Look {
            terminal: Some(terminal),
            host,
            place,
            find,
        };
        if let Some(observed) = observed {
            self.carried.terminals.observed.insert(card, observed);
        }
        if next.is_empty() {
            if self.carried.terminals.carried.remove(&card).is_some() {
                self.carried.set::<()>(CarriedKey::Card(card), LOOK, None);
            }
        } else if self.carried.terminals.carried.get(&card) != Some(&next) {
            self.carried.set(CarriedKey::Card(card), LOOK, Some(&next));
            self.carried.terminals.carried.insert(card, next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::window::tests::{settle, store};
    use super::*;
    use crate::app::tests::context_inspector_test_app;
    use crate::model::{BootId, HostIncarnation, HostSessionId};
    use crate::terminal::{RenderSnapshot, ScrollSnapshot, SearchMatch, ipc::TerminalScroll};
    use cagents_terminal_client::QueuedCommandForTest;

    fn proof(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("session-1"),
            boot_id: BootId::new("boot-1"),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn grid_snapshot(generation: u64, offset: u64, total: u64, pruned: u64) -> RenderSnapshot {
        RenderSnapshot {
            generation,
            columns: 80,
            rows: 24,
            scroll: ScrollSnapshot {
                total,
                offset,
                len: 24,
                pruned,
                ..ScrollSnapshot::default()
            },
            ..RenderSnapshot::empty()
        }
    }

    fn search_match(row: u64) -> SearchMatch {
        SearchMatch {
            start_row: row,
            start_column: 0,
            end_row: row,
            end_column: 6,
        }
    }

    struct Window {
        app: Cagents,
        card: CardId,
        terminal: TerminalId,
        store: StateStore,
        _directory: tempfile::TempDir,
        commands: Box<dyn Fn() -> Vec<QueuedCommandForTest>>,
        generation: u64,
    }

    impl Window {
        fn new(incarnation: &str) -> Self {
            let (directory, store) = store();
            let mut app = context_inspector_test_app(true);
            let card = app.durable.focused.unwrap();
            let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
                panic!("terminal fixture");
            };
            let terminal = session.id;
            app.carried = State::open(&store, app.durable.id);
            let mut window = Self {
                app,
                card,
                terminal,
                store,
                _directory: directory,
                commands: Box::new(Vec::new),
                generation: 0,
            };
            window.attach_surface(incarnation);
            window
        }

        fn attach_surface(&mut self, incarnation: &str) -> TerminalSurface {
            let (handle, drain) = HostedTerminalHandle::queued_commands_for_test(self.terminal);
            let surface = TerminalSurface::from(handle);
            let expected = proof(incarnation);
            surface.set_proof_for_test(expected.clone());
            assert_eq!(surface.host_proof(), Some(expected));
            self.app
                .cards
                .insert(self.card, CardRuntime::Terminal(surface.clone()));
            self.commands = Box::new(drain);
            self.generation = 0;
            surface
        }

        fn surface(&self) -> TerminalSurface {
            let Some(CardRuntime::Terminal(surface)) = self.app.cards.get(&self.card) else {
                panic!("terminal surface");
            };
            surface.clone()
        }

        fn publish(&mut self, offset: u64, total: u64, pruned: u64) {
            self.generation += 1;
            let snapshot = grid_snapshot(self.generation, offset, total, pruned);
            self.surface().publish_snapshot_for_test(snapshot);
            drop(self.app.update(Message::TerminalWake {
                card: self.card,
                generation: self.generation,
            }));
        }

        fn take_commands(&self) -> Vec<QueuedCommandForTest> {
            (self.commands)()
        }

        /// Kills this process once carried changes are on disk and opens the
        /// next process in the same window state, with the terminal still
        /// loading until [`Self::attach_surface`] is called.
        fn killed(&mut self) {
            settle(&mut self.app);
            assert!(self.app.carried.flush());
            std::mem::forget(std::mem::take(&mut self.app.carried));
            let durable = self.app.durable.clone();
            let mut next = context_inspector_test_app(false);
            next.durable = durable;
            next.workspace = Cagents::rebuild_workspace(&next.durable);
            next.cards.insert(self.card, CardRuntime::Loading);
            next.carried = State::open(&self.store, next.durable.id);
            next.restore_carried();
            settle(&mut next);
            self.app = next;
            self.commands = Box::new(Vec::new);
            self.generation = 0;
        }

        fn stored_look(&self) -> Option<Look> {
            assert!(self.app.carried.flush());
            let mut next = State::open(&self.store, self.app.durable.id);
            next.found
                .take::<Look>(CarriedKey::Card(self.card), LOOK)
                .map(|(look, _)| look)
        }
    }

    #[test]
    fn scrolled_terminal_survives_kill_and_restores_once_grid_attaches() {
        let mut window = Window::new("inc-1");
        // Live terminal with 500 rows (pruned 20), scrolled up to offset 120
        // (lasting top = 140, end = 520).
        window.publish(120, 500, 20);
        let carried = window.stored_look().expect("scrolled place carried");
        assert_eq!(carried.place, Some(Place { top: 140, end: 520 }));
        assert_eq!(carried.find, None);

        // Kill twice before the terminal attaches: carried state stays intact.
        window.killed();
        window.killed();
        assert_eq!(
            window.stored_look().and_then(|look| look.place),
            Some(Place { top: 140, end: 520 })
        );

        // Attach to the same host, where 10 more rows were pruned and 30 added.
        window.attach_surface("inc-1");
        // First snapshot arrives at live bottom (offset = 520 - 24 = 496).
        window.publish(496, 520, 30);
        // Should restore to lasting row 140 - pruned 30 = offset 110.
        assert_eq!(
            window.take_commands(),
            vec![QueuedCommandForTest::Scroll(TerminalScroll::Row(110))]
        );
        // Even before the daemon replies with the scrolled snapshot, a kill
        // must not lose the carried scrollback place.
        assert_eq!(
            window.stored_look().and_then(|look| look.place),
            Some(Place { top: 140, end: 520 })
        );

        // Daemon delivers the scrolled frame: settling finishes.
        window.publish(110, 520, 30);
        assert!(window.app.carried.terminals.settling.is_empty());
        assert_eq!(
            window.stored_look().and_then(|look| look.place),
            Some(Place { top: 140, end: 550 })
        );
    }

    #[test]
    fn scrolled_terminal_on_successor_daemon_restores_relative_to_tail() {
        let mut window = Window::new("inc-1");
        // top = 750 + 100 = 850, end = 1000 + 100 = 1100 (250 rows above end).
        window.publish(750, 1000, 100);
        window.killed();

        // Successor daemon kept the newest 400 rows (pruned = 0, total = 400).
        window.attach_surface("inc-2");
        window.publish(376, 400, 0);
        // 400 - 250 = 150.
        assert_eq!(
            window.take_commands(),
            vec![QueuedCommandForTest::Scroll(TerminalScroll::Row(150))]
        );
    }

    #[test]
    fn terminal_find_survives_kill_and_restores_query_options_and_match() {
        let mut window = Window::new("inc-1");
        window.publish(476, 500, 0);
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Open(
                    window.card,
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Query(
                    window.card,
                    "needle".into(),
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Case(
                    window.card,
                ))),
        );
        let search_request = window
            .take_commands()
            .into_iter()
            .rev()
            .find_map(|cmd| match cmd {
                QueuedCommandForTest::Search { request, .. } => Some(request),
                _ => None,
            })
            .expect("search issued");
        window.app.terminal_search_results(
            window.card,
            search_request,
            "needle".into(),
            vec![search_match(50), search_match(180), search_match(420)],
            false,
        );
        // Step backwards once so match 1 (row 180) is selected.
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Next(
                    window.card,
                    true,
                ))),
        );
        assert_eq!(window.app.terminal_ui.find[&window.card].selected, 1);

        window.killed();
        window.attach_surface("inc-1");
        window.publish(476, 500, 0);

        let commands = window.take_commands();
        let reopened_request = commands
            .iter()
            .find_map(|cmd| match cmd {
                QueuedCommandForTest::Search {
                    request,
                    query,
                    case_sensitive,
                } => {
                    assert_eq!(query, "needle");
                    assert!(*case_sensitive);
                    Some(*request)
                }
                _ => None,
            })
            .expect("reopened find runs search once grid attaches");
        let props = window
            .app
            .terminal_find_props(window.card)
            .expect("find bar reopened");
        assert_eq!(props.query, "needle");
        assert!(props.case_sensitive);
        assert!(
            !props.focused,
            "reopening carried find must not steal focus"
        );

        // Search results arrive: re-selects the carried match without jumping
        // the viewport away from where the reader was.
        window.app.terminal_search_results(
            window.card,
            reopened_request,
            "needle".into(),
            vec![search_match(50), search_match(180), search_match(420)],
            false,
        );
        assert_eq!(window.app.terminal_ui.find[&window.card].selected, 1);
        assert!(
            window.take_commands().is_empty(),
            "restored search results must not override viewport scroll"
        );

        // Closing Find forgets the carried row when at bottom.
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Close(
                    window.card,
                ))),
        );
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn terminal_at_bottom_with_find_closed_leaves_no_stale_row() {
        let mut window = Window::new("inc-1");
        // Starts at bottom -> nothing stored.
        window.publish(476, 500, 0);
        assert_eq!(window.stored_look(), None);

        // Scroll up -> stored.
        window.publish(100, 500, 0);
        assert!(window.stored_look().is_some());

        // Scroll back to bottom -> forgotten.
        window.publish(476, 500, 0);
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn closing_or_converting_terminal_forgets_carried_state() {
        // Closing the terminal card forgets carried state.
        let mut window = Window::new("inc-1");
        window.publish(100, 500, 0);
        assert!(window.stored_look().is_some());
        Arc::make_mut(&mut window.app.durable)
            .cards
            .retain(|card| card.id != window.card);
        settle(&mut window.app);
        assert_eq!(window.stored_look(), None);

        // Replacing a terminal card's kind (e.g. switching to a chat or editor)
        // forgets carried state too.
        let mut window = Window::new("inc-1");
        window.publish(100, 500, 0);
        assert!(window.stored_look().is_some());
        let durable = Arc::make_mut(&mut window.app.durable);
        durable.cards[0].kind = CardKind::Repository(RepositoryView {
            project: ProjectId::new(),
            repository: "/repo/.git".into(),
            worktree: "/repo".into(),
            selected_file: None,
            reveal: None,
        });
        settle(&mut window.app);
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn active_user_scroll_and_closing_find_before_restore_yield_carried_state() {
        let mut window = Window::new("inc-1");
        window.publish(120, 500, 0);
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Open(
                    window.card,
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Query(
                    window.card,
                    "needle".into(),
                ))),
        );
        window.killed();

        // Reader closes Find before the terminal even finishes attaching.
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Close(
                    window.card,
                ))),
        );

        // Surface attaches, and reader scrolls themselves before first grid.
        let surface = window.attach_surface("inc-1");
        surface.scroll_lines(-3).unwrap();
        let _ = window.take_commands();

        // First grid arrives: neither carried scroll nor carried Find fires.
        window.publish(476, 500, 0);
        assert!(window.take_commands().is_empty());
        assert!(window.app.terminal_find_props(window.card).is_none());
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn active_user_typing_before_restore_yields_carried_scrollback_place() {
        let mut window = Window::new("inc-1");
        window.publish(120, 500, 0);
        window.killed();

        let surface = window.attach_surface("inc-1");
        surface.input(b"echo hi\n").unwrap();
        let _ = window.take_commands();

        window.publish(476, 500, 0);
        assert!(window.take_commands().is_empty());
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn oversized_find_query_is_not_written_to_carried_state() {
        let mut window = Window::new("inc-1");
        window.publish(476, 500, 0);
        let oversized = "x".repeat(terminal_ui::MAX_CARRIED_QUERY_BYTES + 1);
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Open(
                    window.card,
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Query(
                    window.card,
                    oversized,
                ))),
        );
        let carried = window.stored_look().expect("open find bar carried");
        let find = carried.find.expect("find carried");
        assert!(find.query.is_empty(), "oversized query must be withheld");
        assert_eq!(find.selected, None);
    }

    #[test]
    fn kill_during_daemon_handover_before_settling_preserves_provenance_and_find_selection() {
        let mut window = Window::new("inc-1");
        // top = 750 + 100 = 850, end = 1000 + 100 = 1100 (250 rows above end).
        window.publish(750, 1000, 100);
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Open(
                    window.card,
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Query(
                    window.card,
                    "needle".into(),
                ))),
        );
        let request = window
            .take_commands()
            .into_iter()
            .rev()
            .find_map(|cmd| match cmd {
                QueuedCommandForTest::Search { request, .. } => Some(request),
                _ => None,
            })
            .expect("search issued");
        window.app.terminal_search_results(
            window.card,
            request,
            "needle".into(),
            vec![search_match(500), search_match(900), search_match(1050)],
            false,
        );
        // Step so index 1 (row 900, selected_from_end = 1) is selected.
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Next(
                    window.card,
                    false,
                ))),
        );
        assert_eq!(window.app.terminal_ui.find[&window.card].selected, 1);
        let original_host = host_of(Some(proof("inc-1")));

        window.killed();

        // Attach to successor daemon `inc-2`; before any grid arrives, carried
        // state must keep `inc-1` provenance rather than re-tagging with `inc-2`.
        window.attach_surface("inc-2");
        settle(&mut window.app);
        let before_grid = window.stored_look().expect("carried before grid");
        assert_eq!(before_grid.host, original_host);
        assert_eq!(
            before_grid.place,
            Some(Place {
                top: 850,
                end: 1100
            })
        );

        // Successor daemon delivers initial bottom grid (400 rows, pruned = 0).
        window.publish(376, 400, 0);
        let commands = window.take_commands();
        assert!(commands.contains(&QueuedCommandForTest::Scroll(TerminalScroll::Row(150))));
        assert!(commands.iter().any(|cmd| matches!(
            cmd,
            QueuedCommandForTest::Search { query, .. } if query == "needle"
        )));

        // Still settling (no scrolled frame and no SearchResults yet): host
        // remains `inc-1` for the settling place, and stale `inc-1` match
        // coordinates were stripped from Find while `selected_from_end` stayed.
        let while_settling = window.stored_look().expect("carried while settling");
        assert_eq!(while_settling.host, original_host);
        assert_eq!(
            while_settling.place,
            Some(Place {
                top: 850,
                end: 1100
            })
        );
        let kept_find = while_settling.find.expect("find still carried");
        assert_eq!(kept_find.selected, None);
        assert_eq!(kept_find.selected_from_end, Some(1));

        // Kill again before `inc-2` replies with the scrolled frame or results.
        window.killed();
        window.attach_surface("inc-2");
        window.publish(376, 400, 0);
        let commands = window.take_commands();
        assert!(commands.contains(&QueuedCommandForTest::Scroll(TerminalScroll::Row(150))));
        let reopened_request = commands
            .iter()
            .find_map(|cmd| match cmd {
                QueuedCommandForTest::Search { request, query, .. } if query == "needle" => {
                    Some(*request)
                }
                _ => None,
            })
            .expect("find re-searched after second kill");

        // Search results arrive on `inc-2`: re-selects index 1 via `selected_from_end`.
        window.app.terminal_search_results(
            window.card,
            reopened_request,
            "needle".into(),
            vec![search_match(10), search_match(200), search_match(350)],
            false,
        );
        assert_eq!(window.app.terminal_ui.find[&window.card].selected, 1);

        // Once the scrolled frame arrives, settling finishes and host updates to `inc-2`.
        window.publish(150, 400, 0);
        assert!(window.app.carried.terminals.settling.is_empty());
        let settled = window.stored_look().expect("carried after settling");
        assert_eq!(settled.host, host_of(Some(proof("inc-2"))));
        assert_eq!(settled.place, Some(Place { top: 150, end: 400 }));
    }

    #[test]
    fn yielding_carried_place_while_loading_or_detached_clears_it_on_disk() {
        // Case 1: yielding place while still `Loading` removes place on disk
        // without resurrecting it from `previous`, while keeping Find intact.
        let mut window = Window::new("inc-1");
        window.publish(120, 500, 0);
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Open(
                    window.card,
                ))),
        );
        drop(
            window
                .app
                .update(Message::TerminalFind(terminal_ui::Action::Query(
                    window.card,
                    "needle".into(),
                ))),
        );
        window.killed();
        window.app.yield_carried_terminal_place(window.card);
        settle(&mut window.app);
        let after_yield = window.stored_look().expect("find still carried");
        assert_eq!(after_yield.place, None);
        assert_eq!(
            after_yield.find.as_ref().map(|f| f.query.as_str()),
            Some("needle")
        );

        // Case 2: user scrolls while surface is attached with `rows == 0`
        // (no grid yet): carried place is cleared on disk immediately.
        let mut window = Window::new("inc-1");
        window.publish(120, 500, 0);
        window.killed();
        let surface = window.attach_surface("inc-1");
        surface.scroll_lines(-3).unwrap();
        let _ = window.take_commands();
        settle(&mut window.app);
        assert_eq!(window.stored_look(), None);
    }

    #[test]
    fn carried_terminal_state_missed_by_older_version_is_forgotten() {
        let mut window = Window::new("inc-1");
        window.publish(120, 500, 0);
        settle(&mut window.app);
        assert!(window.app.carried.flush());
        std::mem::forget(std::mem::take(&mut window.app.carried));
        // Simulate an older version that does not know `terminal.look` opening
        // the same window.
        drop(
            cagents_window_store::Carried::open(&window.store, window.app.durable.id, &[])
                .0
                .unwrap(),
        );
        let durable = window.app.durable.clone();
        let mut next = context_inspector_test_app(false);
        next.durable = durable;
        next.workspace = Cagents::rebuild_workspace(&next.durable);
        next.cards.insert(window.card, CardRuntime::Loading);
        next.carried = State::open(&window.store, next.durable.id);
        next.restore_carried();
        settle(&mut next);
        window.app = next;
        window.attach_surface("inc-1");
        window.publish(476, 500, 0);
        assert!(window.take_commands().is_empty());
        assert_eq!(window.stored_look(), None);
    }
}
