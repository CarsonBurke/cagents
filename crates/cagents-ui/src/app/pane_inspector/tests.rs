use super::*;

/// A pane's inspector toggle is a pressed toggle with a fixed name: an
/// open inspector stays announced, and drawn, as on while a dialog
/// disables the toggle.
#[test]
fn the_inspector_toggle_stays_pressed_while_a_dialog_disables_it() {
    use iced_accessibility::accesskit::Toggled;
    let card = CardId::new();
    let mut settings = AppSettings::default();
    for (every_pane, modal_open) in [(true, false), (true, true), (false, false), (false, true)] {
        settings.inspector_toggle_every_pane = every_pane;
        let name = if every_pane {
            "Inspectors"
        } else {
            "Toggle inspector"
        };
        for (open, toggled) in [(true, Toggled::True), (false, Toggled::False)] {
            let nodes = super::super::tests::accessible_nodes(
                &mut pane_inspector_toggle_view(
                    card,
                    widget::Id::new("inspector.toggle"),
                    open,
                    &ToggleReach::of(&settings),
                    None,
                    modal_open,
                ),
                &crate::ui_controls::accessibility_probe::headless_renderer(),
                iced::Size::new(200.0, 200.0),
            );
            let toggle = nodes
                .iter()
                .map(|node| node.node())
                .find(|node| node.toggled().is_some())
                .expect("a toggle");
            assert_eq!(
                toggle.toggled(),
                Some(toggled),
                "open {open}, dialog {modal_open}"
            );
            assert!(
                toggle.label().is_some_and(|label| label.starts_with(name)),
                "open {open}: {:?}",
                toggle.label()
            );
        }
    }
}

/// What a card is, for [`an_incremental_sync_reaches_what_a_full_one_does`].
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Page,
    Browser,
    Pane,
}

/// The window an incremental and a full sync both catch up with.
struct Window {
    cards: Vec<(CardId, Kind)>,
    strip: Vec<CardId>,
    narrow: HashSet<CardId>,
    on_screen: HashSet<CardId>,
    focused: Option<CardId>,
    browsers_available: bool,
    source: Arc<WorkspaceState>,
    geometry: u64,
}

impl Window {
    fn availability(&self, card: CardId) -> Availability {
        match self.cards.iter().find(|(id, _)| *id == card) {
            Some((_, Kind::Page)) => Availability::Never,
            Some((_, Kind::Browser)) if !self.browsers_available => Availability::Unavailable,
            _ => Availability::Available,
        }
    }

    fn sync_incremental(&self, inspectors: &mut PaneInspectors) {
        inspectors.sync_incremental(
            &self.source,
            SyncInputs {
                focused: self.focused,
                browsers_available: self.browsers_available,
                geometry: self.geometry,
            },
            || {
                self.cards
                    .iter()
                    .map(|(card, _)| (*card, self.availability(*card)))
                    .collect()
            },
            || self.strip.iter().copied(),
            |card| self.narrow.contains(&card),
            self.on_screen.iter().copied(),
            |card| self.on_screen.contains(&card),
            |card| self.cards.iter().position(|(id, _)| *id == card),
        );
    }

    fn sync(&self, inspectors: &mut PaneInspectors) {
        let cards: Vec<CardId> = self.cards.iter().map(|(card, _)| *card).collect();
        inspectors.sync(
            &cards,
            self.focused,
            |card| self.availability(card),
            |card| self.narrow.contains(&card),
            |card| self.on_screen.contains(&card),
        );
    }

    /// The durable cards changed, as copy-on-write gives them a new
    /// address.
    fn cards_changed(&mut self) {
        self.source = Arc::new(WorkspaceState::default());
    }
}

#[test]
fn an_incremental_sync_reaches_what_a_full_one_does() {
    // SplitMix64, so a failing sequence replays from its seed.
    let mut seed: u64 = 0x5eed_1a5e;
    let mut next = move |bound: usize| {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % bound as u64) as usize
    };
    for run in 0..40 {
        let saved = cards(6);
        let kinds = [Kind::Pane, Kind::Pane, Kind::Browser, Kind::Page];
        let mut window = Window {
            cards: saved.iter().map(|card| (*card, kinds[next(4)])).collect(),
            strip: Vec::new(),
            narrow: HashSet::new(),
            on_screen: HashSet::new(),
            focused: None,
            browsers_available: next(2) == 0,
            source: Arc::new(WorkspaceState::default()),
            geometry: 0,
        };
        window.strip = window.cards.iter().map(|(card, _)| *card).take(4).collect();
        window.focused = window.strip.first().copied();
        let (open, legacy) = match run % 3 {
            0 => (Some(saved[..3].to_vec()), false),
            1 => (None, true),
            _ => (None, false),
        };
        let by_default = run % 2 == 0;
        let mut incremental =
            PaneInspectors::restore(open.clone(), legacy).with_default(by_default);
        let mut full = PaneInspectors::restore(open, legacy).with_default(by_default);
        let now = Instant::now();
        for step in 0..200 {
            match next(14) {
                0 => {
                    let card = CardId::new();
                    let source = window.cards[next(window.cards.len())].0;
                    incremental.inherit(source, card);
                    full.inherit(source, card);
                    window.cards.push((card, kinds[next(4)]));
                    if next(2) == 0 {
                        window.strip.push(card);
                        window.geometry += 1;
                    }
                    window.cards_changed();
                }
                1 if window.cards.len() > 2 => {
                    let (card, _) = window.cards.remove(next(window.cards.len()));
                    if let Some(index) = window.strip.iter().position(|id| *id == card) {
                        window.strip.remove(index);
                        window.geometry += 1;
                    }
                    window.narrow.remove(&card);
                    window.on_screen.remove(&card);
                    if window.focused == Some(card) {
                        window.focused = window.strip.first().copied();
                    }
                    window.cards_changed();
                }
                2 => {
                    window.focused = (next(5) > 0)
                        .then(|| window.cards[next(window.cards.len())].0)
                        .filter(|card| window.strip.contains(card));
                }
                3 if !window.strip.is_empty() => {
                    let card = window.strip[next(window.strip.len())];
                    if !window.narrow.remove(&card) {
                        window.narrow.insert(card);
                    }
                    window.geometry += 1;
                }
                4 if !window.strip.is_empty() => {
                    let card = window.strip[next(window.strip.len())];
                    if !window.on_screen.remove(&card) {
                        window.on_screen.insert(card);
                    }
                }
                5 => window.browsers_available = !window.browsers_available,
                6 | 7 => {
                    let card = window.cards[next(window.cards.len())].0;
                    if window.availability(card) == Availability::Available {
                        let open = next(3) > 0;
                        let narrow = window.narrow.contains(&card);
                        let at = now + Duration::from_millis(step);
                        incremental.set_open(card, open, narrow, None, at);
                        full.set_open(card, open, narrow, None, at);
                    }
                }
                8 => {
                    let at = now + Duration::from_millis(step) + DIALOG_TRANSITION_DURATION;
                    incremental.advance(at);
                    full.advance(at);
                }
                // A pane leaves the strip, as a scope switch takes it
                // off screen, or comes back. Outside the strip it has no
                // width, so it is never narrow: only `constrained`
                // brings a narrowed pane that left back into the sync.
                9 => {
                    let card = window.cards[next(window.cards.len())].0;
                    if let Some(index) = window.strip.iter().position(|id| *id == card) {
                        window.strip.remove(index);
                        window.narrow.remove(&card);
                        window.on_screen.remove(&card);
                        if window.focused == Some(card) {
                            window.focused = window.strip.first().copied();
                        }
                    } else {
                        window.strip.push(card);
                    }
                    window.geometry += 1;
                }
                // The default flips, as Settings does.
                11 => {
                    let open = !incremental.open_by_default;
                    incremental.set_open_by_default(open, |card| window.availability(card));
                    full.set_open_by_default(open, |card| window.availability(card));
                }
                // A deferred inspector is shown, or Escape defers
                // again what was shown.
                12 => {
                    let card = window.cards[next(window.cards.len())].0;
                    let at = now + Duration::from_millis(step);
                    if next(2) == 0 {
                        incremental.expand(card, None, at);
                        full.expand(card, None, at);
                    } else {
                        incremental.collapse(card, None, at);
                        full.collapse(card, None, at);
                    }
                }
                // A card changes kind under the same card list.
                10 => {
                    let index = next(window.cards.len());
                    window.cards[index].1 = kinds[next(4)];
                    window.cards_changed();
                }
                _ => window.cards_changed(),
            }
            window.sync_incremental(&mut incremental);
            window.sync(&mut full);
            assert_eq!(
                incremental.projection_view(),
                full.projection_view(),
                "run {run}, step {step}",
            );
        }
    }
}

fn cards(count: usize) -> Vec<CardId> {
    (0..count).map(|_| CardId::new()).collect()
}

fn open(inspectors: &mut PaneInspectors, card: CardId) {
    let now = Instant::now();
    assert!(inspectors.set_open(card, true, false, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
}

fn close(inspectors: &mut PaneInspectors, card: CardId) {
    let now = Instant::now();
    assert!(inspectors.set_open(card, false, false, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
}

#[test]
fn each_pane_opens_and_closes_its_own_inspector() {
    let panes = cards(2);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!inspectors.is_open(panes[0]) && !inspectors.is_open(panes[1]));
    open(&mut inspectors, panes[0]);
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(inspectors.is_open(panes[0]));
    assert!(!inspectors.is_open(panes[1]), "the other pane stays closed");
    // Focus moving to the other pane leaves both as they were.
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(inspectors.is_open(panes[0]) && !inspectors.is_open(panes[1]));
}

#[test]
fn a_pane_opened_from_another_copies_its_inspector() {
    let panes = cards(1);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    open(&mut inspectors, panes[0]);
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    let split = CardId::new();
    inspectors.inherit(panes[0], split);
    // Saved before the workspace brings it, it is saved open.
    assert_eq!(inspectors.saved(|_| true).len(), 2);
    let both = [panes[0], split];
    inspectors.sync(
        &both,
        Some(split),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(
        inspectors.is_open(split),
        "copied from the pane it came from"
    );

    // From a pane with its inspector closed, the new pane's is closed,
    // and a pane merely opened beside an open one is closed too.
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    let split = CardId::new();
    inspectors.inherit(panes[0], split);
    inspectors.sync(
        &[panes[0], split],
        Some(split),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!inspectors.is_open(split));
    open(&mut inspectors, panes[0]);
    let beside = CardId::new();
    inspectors.sync(
        &[panes[0], split, beside],
        Some(beside),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!inspectors.is_open(beside));
}

#[test]
fn open_inspectors_survive_a_restart_and_a_legacy_window_keeps_its_one() {
    let panes = cards(3);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    open(&mut inspectors, panes[2]);
    let saved = inspectors.saved(|_| true);
    assert_eq!(saved, vec![panes[2]]);

    // The workspace may arrive after the window view.
    let mut restored = PaneInspectors::restore(Some(saved), false);
    restored.sync(&[], None, |_| Availability::Available, |_| false, |_| true);
    restored.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(restored.is_open(panes[2]));
    assert!(!restored.is_open(panes[0]) && !restored.is_open(panes[1]));
    // A pane saved open but not yet seen is still saved open.
    let unseen = PaneInspectors::restore(Some(vec![panes[1]]), false);
    assert_eq!(unseen.saved(|_| true), vec![panes[1]]);

    // A window saved with its one inspector open opens the focused
    // pane's; one saved closed opens none.
    let mut legacy = PaneInspectors::restore(None, true);
    legacy.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(legacy.is_open(panes[1]));
    assert!(!legacy.is_open(panes[0]) && !legacy.is_open(panes[2]));
    let mut closed = PaneInspectors::restore(None, false);
    closed.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(panes.iter().all(|pane| !closed.is_open(*pane)));
}

#[test]
fn inspectors_open_by_default_until_the_user_closes_one_and_that_choice_is_kept() {
    let panes = cards(3);
    let sync = |inspectors: &mut PaneInspectors, cards: &[CardId]| {
        inspectors.sync(
            cards,
            cards.first().copied(),
            |_| Availability::Available,
            |_| false,
            |_| true,
        );
    };
    let mut inspectors = PaneInspectors::default().with_default(true);
    sync(&mut inspectors, &panes);
    assert!(panes.iter().all(|pane| inspectors.is_open(*pane)));
    assert_eq!(
        inspectors.choices(|_| true),
        Choices::default(),
        "following the default is not a choice"
    );
    close(&mut inspectors, panes[1]);
    sync(&mut inspectors, &panes);
    assert!(!inspectors.is_open(panes[1]));
    let choices = inspectors.choices(|_| true);
    assert_eq!(choices.closed, vec![panes[1]]);
    assert!(choices.opened.is_empty());

    // After a restart the closed pane stays closed and the rest follow
    // the default, whether the workspace arrives before or after.
    let mut restored = PaneInspectors::restore_choices(choices.clone()).with_default(true);
    sync(&mut restored, &[]);
    sync(&mut restored, &panes);
    assert!(!restored.is_open(panes[1]));
    assert!(restored.is_open(panes[0]) && restored.is_open(panes[2]));
    assert_eq!(restored.choices(|_| true), choices);

    // Turning the default off closes only the panes it opened, and a
    // pane split from one that follows it follows it too.
    let mut chosen = PaneInspectors::default().with_default(true);
    sync(&mut chosen, &panes);
    // Closed, then opened again: the user's choice now.
    close(&mut chosen, panes[0]);
    open(&mut chosen, panes[0]);
    chosen.set_open_by_default(false, |_| Availability::Available);
    sync(&mut chosen, &panes);
    assert!(chosen.is_open(panes[0]), "opened by the user");
    assert!(!chosen.is_open(panes[1]) && !chosen.is_open(panes[2]));
    let split = CardId::new();
    chosen.inherit(panes[2], split);
    sync(&mut chosen, &[panes[0], panes[1], panes[2], split]);
    assert!(!chosen.is_open(split));
    chosen.set_open_by_default(true, |_| Availability::Available);
    sync(&mut chosen, &[panes[0], panes[1], panes[2], split]);
    assert!(chosen.is_open(split) && chosen.is_open(panes[2]));
}

#[test]
fn a_window_saved_before_inspectors_opened_by_default_closes_none_by_choice() {
    let panes = cards(3);
    // Inspectors were closed until opened, so the panes missing from an
    // older save were never closed by the user: they follow the default.
    let mut restored = PaneInspectors::restore(Some(vec![panes[2]]), false).with_default(true);
    restored.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(panes.iter().all(|pane| restored.is_open(*pane)));
    assert_eq!(
        restored.choices(|_| true),
        Choices {
            opened: vec![panes[2]],
            ..Choices::default()
        }
    );
    // As does a window saved with its one inspector closed.
    let mut legacy = PaneInspectors::restore(None, false).with_default(true);
    legacy.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(panes.iter().all(|pane| legacy.is_open(*pane)));
    // A page never has one, whatever the default.
    let mut pages = PaneInspectors::default().with_default(true);
    pages.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Never,
        |_| false,
        |_| true,
    );
    assert!(panes.iter().all(|pane| !pages.is_open(*pane)));
}

#[test]
fn a_pane_too_narrow_closes_its_inspector_but_may_reopen_it() {
    let panes = cards(1);
    let pane = panes[0];
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    open(&mut inspectors, pane);
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| true,
        |_| true,
    );
    assert!(!inspectors.is_open(pane), "narrowing closes it");
    assert!(!inspectors.is_visible(pane), "at once, without a slide");
    assert_eq!(
        inspectors.saved(|_| true),
        vec![pane],
        "a restart in a wider window brings it back"
    );
    // Widening brings it back.
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(inspectors.is_open(pane));
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| true,
        |_| true,
    );
    assert!(!inspectors.is_open(pane));

    // Reopened while narrow, it stays open, over the content.
    assert!(inspectors.set_open(pane, true, true, None, Instant::now()));
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| true,
        |_| true,
    );
    assert!(inspectors.is_open(pane) && inspectors.opened_narrow(pane));
    // Once the pane is wide again it docks, and narrowing closes it.
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(inspectors.is_open(pane) && !inspectors.opened_narrow(pane));
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| true,
        |_| true,
    );
    assert!(!inspectors.is_open(pane));

    // Closed by the user, it stays closed when the pane widens.
    let now = Instant::now();
    assert!(inspectors.set_open(pane, true, true, None, now));
    assert!(inspectors.set_open(pane, false, true, None, now));
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!inspectors.is_open(pane));
    assert!(inspectors.saved(|_| true).is_empty());
}

#[test]
fn a_narrow_pane_defers_its_open_inspector_and_expands_it_over_the_content() {
    let panes = cards(2);
    let (pane, closed) = (panes[0], panes[1]);
    // Open by default, so nothing the user chose is saved, and nothing
    // deferring or expanding it does may make it a choice.
    let mut inspectors = PaneInspectors::default().with_default(true);
    let sync = |inspectors: &mut PaneInspectors, narrow: bool| {
        inspectors.sync(
            &panes,
            Some(pane),
            |_| Availability::Available,
            |_| narrow,
            |_| true,
        );
    };
    sync(&mut inspectors, false);
    close(&mut inspectors, closed);
    let choices = inspectors.choices(|_| true);
    assert!(inspectors.is_open(pane) && !inspectors.is_deferred(pane));

    // Too narrow to dock, the open inspector is deferred; the one the
    // user closed stays closed.
    sync(&mut inspectors, true);
    assert!(!inspectors.is_open(pane) && inspectors.is_deferred(pane));
    assert!(!inspectors.is_visible(pane), "at once, without a slide");
    assert!(!inspectors.is_deferred(closed));
    assert!(!inspectors.expand(closed, None, Instant::now()));

    // Shown, it expands over the content, still deferred beneath.
    let now = Instant::now();
    assert!(inspectors.expand(pane, None, now));
    assert!(!inspectors.expand(pane, None, now), "already expanded");
    sync(&mut inspectors, true);
    assert!(inspectors.is_open(pane) && inspectors.opened_narrow(pane));
    assert!(inspectors.is_deferred(pane));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    assert_eq!(inspectors.choices(|_| true), choices);

    // Escape defers it again, sliding away over the content first.
    let now = Instant::now();
    assert!(inspectors.collapse(pane, None, now));
    sync(&mut inspectors, true);
    assert!(!inspectors.is_open(pane) && inspectors.is_visible(pane));
    assert!(inspectors.opened_narrow(pane), "it covers the content");
    assert!(inspectors.is_deferred(pane));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    assert!(!inspectors.is_visible(pane) && !inspectors.opened_narrow(pane));
    assert!(inspectors.is_deferred(pane));
    assert!(!inspectors.collapse(pane, None, now), "already collapsed");
    assert_eq!(inspectors.choices(|_| true), choices);

    // Widening docks it as it was, with nothing chosen.
    sync(&mut inspectors, false);
    assert!(inspectors.is_open(pane) && !inspectors.is_deferred(pane));
    assert_eq!(inspectors.progress(pane, None), 1.0);
    assert_eq!(inspectors.choices(|_| true), choices);

    // Widened while collapsing, it docks at once rather than sliding
    // shut and open again.
    sync(&mut inspectors, true);
    let now = Instant::now();
    assert!(inspectors.expand(pane, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    assert!(inspectors.collapse(pane, None, now));
    sync(&mut inspectors, false);
    assert!(inspectors.is_open(pane) && !inspectors.is_animating());
    assert_eq!(inspectors.progress(pane, None), 1.0);

    // Closed by choice from over the content, it is no longer deferred.
    sync(&mut inspectors, true);
    assert!(inspectors.expand(pane, None, now));
    assert!(inspectors.set_open(pane, false, true, None, now));
    assert!(!inspectors.is_deferred(pane));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    assert!(!inspectors.is_deferred(pane) && !inspectors.opened_narrow(pane));

    // Opened over the content from closed, it was never deferred, so
    // Escape's collapse leaves it for closing instead.
    assert!(inspectors.set_open(pane, true, true, None, now));
    assert!(inspectors.is_open(pane) && !inspectors.is_expanded(pane));
    assert!(!inspectors.is_deferred(pane));
    assert!(!inspectors.collapse(pane, None, now));
    assert!(inspectors.is_open(pane));

    // An inspector with nothing to show here is not deferred either.
    let mut inspectors = PaneInspectors::default().with_default(true);
    inspectors.sync(
        &panes,
        Some(pane),
        |_| Availability::Unavailable,
        |_| true,
        |_| true,
    );
    assert!(!inspectors.is_deferred(pane));
    assert!(!inspectors.expand(pane, None, Instant::now()));
}

/// Showing or hiding every inspector at once makes each pane's choice
/// as its own toggle would: a deferred inspector or one expanded over its
/// pane goes too, a narrow pane's is deferred rather than covering its
/// content, and each pane's own toggle works as before afterwards.
#[test]
fn every_inspector_opens_and_closes_at_once_as_each_panes_choice() {
    let panes = cards(4);
    let (docked, deferred, expanded, closed) = (panes[0], panes[1], panes[2], panes[3]);
    let narrow = |card: CardId| card == deferred || card == expanded;
    let mut inspectors = PaneInspectors::default().with_default(true);
    let sync = |inspectors: &mut PaneInspectors| {
        inspectors.sync(
            &panes,
            Some(docked),
            |_| Availability::Available,
            narrow,
            |_| true,
        );
    };
    sync(&mut inspectors);
    close(&mut inspectors, closed);
    let now = Instant::now();
    assert!(inspectors.expand(expanded, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    sync(&mut inspectors);
    assert!(inspectors.is_open(docked));
    assert!(inspectors.is_deferred(deferred) && !inspectors.is_open(deferred));
    assert!(inspectors.is_expanded(expanded) && inspectors.is_open(expanded));
    assert!(panes[..3].iter().all(|card| inspectors.keeps_open(*card)));
    assert!(!inspectors.keeps_open(closed));

    // Closing them all takes the deferred and the expanded one too, each
    // sliding from where it is drawn.
    let all = || panes.iter().map(|card| (*card, narrow(*card)));
    let now = Instant::now();
    assert!(inspectors.set_all_open(all(), false, None, now));
    sync(&mut inspectors);
    assert!(inspectors.is_visible(docked), "it slides shut");
    assert!(
        inspectors.opened_narrow(expanded) && inspectors.is_visible(expanded),
        "the expanded one keeps covering its content while it slides"
    );
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    sync(&mut inspectors);
    for card in &panes {
        assert!(!inspectors.keeps_open(*card), "{card:?}");
        assert!(!inspectors.is_visible(*card) && !inspectors.is_deferred(*card));
        assert!(!inspectors.opened_narrow(*card) && !inspectors.is_expanded(*card));
    }
    // Each is the user's choice now, so it is saved and the default no
    // longer opens it.
    let mut choices = inspectors.choices(|_| true);
    let mut expected = panes.clone();
    expected.sort_unstable();
    assert_eq!(choices.closed, expected);
    assert!(choices.opened.is_empty());
    inspectors.set_open_by_default(false, |_| Availability::Available);
    inspectors.set_open_by_default(true, |_| Availability::Available);
    assert!(panes.iter().all(|card| !inspectors.keeps_open(*card)));
    assert!(
        !inspectors.set_all_open(all(), false, None, now),
        "closing them again changes nothing"
    );

    // Opening them all docks the wide pane's and defers each narrow
    // pane's, never an overlay over its content.
    let now = Instant::now();
    assert!(inspectors.set_all_open(all(), true, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    sync(&mut inspectors);
    assert!(inspectors.is_open(docked) && inspectors.is_open(closed));
    for card in [deferred, expanded] {
        assert!(inspectors.is_deferred(card) && !inspectors.is_open(card));
        assert!(!inspectors.opened_narrow(card) && !inspectors.is_visible(card));
    }
    choices = inspectors.choices(|_| true);
    assert_eq!(choices.opened, expected);
    assert!(choices.closed.is_empty());
    // Widened, the deferred ones dock.
    inspectors.sync(
        &panes,
        Some(docked),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(panes.iter().all(|card| inspectors.is_open(*card)));

    // Each pane's own toggle still works afterwards.
    close(&mut inspectors, docked);
    assert!(!inspectors.keeps_open(docked) && inspectors.keeps_open(closed));
    open(&mut inspectors, docked);
    assert!(inspectors.is_open(docked));

    // A choice restored for a pane not yet seen gives way to the bulk
    // choice, rather than coming back when the pane is admitted.
    let mut restored = PaneInspectors::restore_choices(Choices {
        opened: vec![docked],
        closed: Vec::new(),
        every: None,
    });
    assert!(restored.set_all_open([(docked, false)], false, None, now));
    restored.sync(
        &[docked],
        Some(docked),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!restored.keeps_open(docked));
    assert_eq!(restored.choices(|_| true).closed, vec![docked]);
}

/// Showing every inspector again while an expanded one is still sliding
/// away leaves it covering its pane's content until the slide ends,
/// rather than finishing it as a panel docked in a pane with no room.
#[test]
fn showing_all_again_mid_slide_keeps_the_closing_overlay_over_the_content() {
    let panes = cards(1);
    let pane = panes[0];
    let mut inspectors = PaneInspectors::default().with_default(true);
    let sync = |inspectors: &mut PaneInspectors| {
        inspectors.sync(
            &panes,
            Some(pane),
            |_| Availability::Available,
            |_| true,
            |_| true,
        );
    };
    sync(&mut inspectors);
    let now = Instant::now();
    assert!(inspectors.expand(pane, None, now));
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    assert!(inspectors.is_expanded(pane));

    let closed = Instant::now();
    assert!(inspectors.set_all_open([(pane, true)], false, None, closed));
    let midway = closed + DIALOG_TRANSITION_DURATION / 2;
    let from = inspectors.progress(pane, Some(midway));
    assert!(from > 0.0 && from < 1.0, "{from}");
    assert!(inspectors.set_all_open([(pane, true)], true, Some(midway), midway));
    sync(&mut inspectors);
    assert!(inspectors.keeps_open(pane) && inspectors.is_deferred(pane));
    assert!(
        inspectors.opened_narrow(pane) && inspectors.is_visible(pane),
        "it keeps covering the content while it slides"
    );
    assert_eq!(inspectors.progress(pane, Some(midway)), from);

    inspectors.advance(midway + DIALOG_TRANSITION_DURATION);
    sync(&mut inspectors);
    assert!(inspectors.is_deferred(pane) && !inspectors.is_visible(pane));
    assert!(!inspectors.opened_narrow(pane) && !inspectors.is_expanded(pane));
}

/// Hiding every inspector while the focused pane's is expanded over its
/// content hands the keyboard to that pane's toggle, as closing that
/// one alone does, so typing never lands in content that was hidden.
#[test]
fn hiding_all_returns_focus_from_the_focused_overlay_to_its_toggle() {
    let narrow = iced::Size::new(600.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let resize = |app: &mut Cagents, width: f32| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
    };
    let mut cache = cosmic::iced::runtime::user_interface::Cache::new();
    resize(&mut app, 1200.0);
    app.open_pane_inspector_now(card);
    resize(&mut app, narrow.width);
    let expand = app.update(Message::TogglePaneInspector(card));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, expand, &[]);
    assert_eq!(focused, Some(app.pane_inspector_toggle_id(card)));
    // The overlay's own controls hold the keyboard, as after tabbing in.
    let (_, focused) = pane_keyboard(
        &app,
        card,
        narrow,
        &mut cache,
        iced::widget::operation::focus_next(),
        &[],
    );
    assert!(
        focused
            .as_ref()
            .is_some_and(|id| *id != app.pane_inspector_toggle_id(card)),
        "{focused:?} is not a control of the overlay"
    );

    // The handler's own task, without the window save the update owes.
    let hide = app.toggle_all_pane_inspectors();
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, hide, &[]);
    assert_eq!(focused, Some(app.pane_inspector_toggle_id(card)));
    let settled =
        app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    assert!(!app.pane_inspectors.keeps_open(card));
    assert!(!app.pane_inspectors.is_deferred(card));
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, settled, &[]);
    assert_eq!(focused, Some(app.pane_inspector_toggle_id(card)));
}

/// Hiding every inspector while a docked inspector holds the keyboard
/// returns focus to that pane immediately and keeps it after the closing
/// slide unmounts the inspector; focus outside every closing inspector is
/// left alone.
#[test]
fn hiding_all_returns_focus_from_a_focused_docked_inspector_to_its_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, card) = worktree_app();
    // A terminal has the keyboard only in a window that does.
    app.refresh_ui.focused = true;
    let surface = super::super::tests::unconnected_surface(dir.path(), TerminalId::new());
    app.cards.insert(card, CardRuntime::Terminal(surface));
    drop(app.workspace.resize_viewport(1600.0));
    app.open_pane_inspector_now(card);
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    let control = app.card_keyboard_focus(card);
    let inspector_control = app.pane_inspector_toggle_id(card);
    assert_ne!(inspector_control, control);

    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.focus(&inspector_control);
    window.update(Message::ToggleAllInspectors);
    assert!(!window.app.pane_inspectors.keeps_open(card));
    assert_eq!(window.focused(), Some(control.clone()));

    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.app.pane_inspector_layout(card), None);
    assert_eq!(window.focused(), Some(control));

    // Reopening and hiding while sidebar search holds the keyboard leaves
    // focus in sidebar search.
    window.app.open_pane_inspector_now(card);
    window.update(Message::FocusProjectSearch);
    let search = crate::sidebar::search_focus_id();
    assert_eq!(window.focused(), Some(search.clone()));
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.focused(), Some(search.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.focused(), Some(search));
}

/// Hiding every inspector while a secondary (non-focused) pane's docked
/// inspector holds the keyboard focuses that pane without scrolling and
/// returns keyboard focus to it, rather than dropping focus when its
/// inspector unmounts.
#[test]
fn hiding_all_returns_focus_from_a_secondary_docked_inspector_to_its_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, secondary) = split_app();
    // A terminal has the keyboard only in a window that does.
    app.refresh_ui.focused = true;
    drop(app.clone_focused_pane());
    let primary = app.workspace.focused().unwrap();
    assert_ne!(primary, secondary);
    for card in [primary, secondary] {
        let surface = super::super::tests::unconnected_surface(dir.path(), TerminalId::new());
        app.cards.insert(card, CardRuntime::Terminal(surface));
    }
    app.open_pane_inspector_now(primary);
    app.sync_pane_inspectors();
    assert_eq!(app.workspace.focused(), Some(primary));
    assert_eq!(
        app.pane_inspector_layout(primary),
        Some(InspectorLayout::Docked)
    );
    assert_eq!(
        app.pane_inspector_layout(secondary),
        Some(InspectorLayout::Docked)
    );

    let secondary_control = app.card_keyboard_focus(secondary);
    let secondary_inspector = app.pane_inspector_toggle_id(secondary);
    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.focus(&secondary_inspector);
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.app.workspace.focused(), Some(secondary));
    assert_eq!(window.focused(), Some(secondary_control.clone()));

    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.app.pane_inspector_layout(primary), None);
    assert_eq!(window.app.pane_inspector_layout(secondary), None);
    assert_eq!(window.focused(), Some(secondary_control));
}

/// Even while the focused pane has an overlay inspector open, hiding all
/// inspectors leaves focus on outside controls such as sidebar search and
/// returns focus to a secondary pane when that pane's docked inspector held
/// the keyboard.
#[test]
fn hiding_all_with_a_focused_overlay_keeps_outside_focus_and_returns_secondary_docked_focus() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, secondary) = worktree_app();
    // A terminal has the keyboard only in a window that does.
    app.refresh_ui.focused = true;
    app.card_state_mut(secondary).unwrap().width_fraction = 0.65;
    app.workspace
        .set_card_width(secondary, crate::workspace::CardWidth::Fraction(0.65))
        .unwrap();
    drop(app.workspace.resize_viewport(1600.0));
    drop(app.clone_focused_pane());
    let primary = app.workspace.focused().unwrap();
    assert_ne!(primary, secondary);
    app.card_state_mut(primary).unwrap().width_fraction = 0.35;
    app.workspace
        .set_card_width(primary, crate::workspace::CardWidth::Fraction(0.35))
        .unwrap();
    for card in [primary, secondary] {
        let surface = super::super::tests::unconnected_surface(dir.path(), TerminalId::new());
        app.cards.insert(card, CardRuntime::Terminal(surface));
    }
    app.open_pane_inspector_now(secondary);
    app.open_pane_inspector_now(primary);
    app.sync_pane_inspectors();
    assert_eq!(app.workspace.focused(), Some(primary));
    assert_eq!(
        app.pane_inspector_layout(primary),
        Some(InspectorLayout::Overlay)
    );
    assert_eq!(
        app.pane_inspector_layout(secondary),
        Some(InspectorLayout::Docked)
    );

    let secondary_control = app.card_keyboard_focus(secondary);
    let secondary_inspector = app.pane_inspector_toggle_id(secondary);
    let mut window = super::super::tests::Keyboard::new(&mut app);

    // Sidebar search keeps focus instead of losing it to the focused overlay's toggle.
    window.update(Message::FocusProjectSearch);
    let search = crate::sidebar::search_focus_id();
    assert_eq!(window.focused(), Some(search.clone()));
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.focused(), Some(search.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.focused(), Some(search));

    // Reopen both; when the secondary pane's docked inspector holds focus,
    // hiding all focuses that secondary pane rather than the primary overlay's toggle.
    window.app.open_pane_inspector_now(secondary);
    window.app.open_pane_inspector_now(primary);
    window.app.sync_pane_inspectors();
    assert_eq!(window.app.workspace.focused(), Some(primary));
    assert_eq!(
        window.app.pane_inspector_layout(primary),
        Some(InspectorLayout::Overlay)
    );
    assert_eq!(
        window.app.pane_inspector_layout(secondary),
        Some(InspectorLayout::Docked)
    );
    window.focus(&secondary_inspector);
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.app.workspace.focused(), Some(secondary));
    assert_eq!(window.focused(), Some(secondary_control.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.app.pane_inspector_layout(primary), None);
    assert_eq!(window.app.pane_inspector_layout(secondary), None);
    assert_eq!(window.focused(), Some(secondary_control));
}

/// Closing a docked inspector on a chat whose input is still loading does
/// not record `keyboard_owed` when focus is outside the inspector, and does
/// record it when focus actually came from inside the closing inspector.
#[test]
fn hiding_all_records_owed_chat_keyboard_only_when_closing_inspector_held_focus() {
    let (mut app, card) = worktree_app();
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: PathBuf::from(FIX),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe,
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    app.cards.insert(card, CardRuntime::Loading);
    drop(app.workspace.resize_viewport(1600.0));
    app.sync_pane_inspectors();
    assert!(app.owes_chat_input(card));
    app.open_pane_inspector_now(card);
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );

    let inspector_control = app.pane_inspector_toggle_id(card);
    let chat_header = app.card_header_widget_id(card);
    let mut window = super::super::tests::Keyboard::new(&mut app);

    // When sidebar search holds focus, hiding inspectors leaves focus there
    // and must not mark `keyboard_owed`.
    window.app.input_focus.keyboard_owed = None;
    window.update(Message::FocusProjectSearch);
    let search = crate::sidebar::search_focus_id();
    assert_eq!(window.focused(), Some(search.clone()));
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.app.input_focus.keyboard_owed, None);
    assert_eq!(window.focused(), Some(search));

    // When the closing docked inspector itself held focus, hiding routes
    // through `LeavePaneInspector`, focusing the chat's placeholder header
    // and recording `keyboard_owed`.
    window.app.open_pane_inspector_now(card);
    window.app.input_focus.keyboard_owed = None;
    window.focus(&inspector_control);
    window.update(Message::ToggleAllInspectors);
    assert_eq!(window.app.input_focus.keyboard_owed, Some(card));
    assert_eq!(window.focused(), Some(chat_header));
}

/// Closing a docked inspector via its own toggle or by dragging it shut
/// returns keyboard focus to its pane when focus was inside the inspector,
/// and leaves focus elsewhere alone.
#[test]
fn closing_a_docked_inspector_directly_returns_focus_to_its_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, card) = worktree_app();
    // A terminal has the keyboard only in a window that does.
    app.refresh_ui.focused = true;
    let surface = super::super::tests::unconnected_surface(dir.path(), TerminalId::new());
    app.cards.insert(card, CardRuntime::Terminal(surface));
    drop(app.workspace.resize_viewport(1600.0));
    app.open_pane_inspector_now(card);
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    let control = app.card_keyboard_focus(card);
    let inspector_control = app.pane_inspector_toggle_id(card);

    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.focus(&inspector_control);
    window.update(Message::TogglePaneInspector(card));
    assert!(!window.app.pane_inspectors.is_open(card));
    assert_eq!(window.focused(), Some(control.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.app.pane_inspector_layout(card), None);
    assert_eq!(window.focused(), Some(control.clone()));

    // Dragging the docked inspector shut (InspectorAction::SetOpen { open: false })
    // also returns focus from inside the inspector to the pane.
    window.app.open_pane_inspector_now(card);
    window.focus(&inspector_control);
    window.update(Message::ContextInspector(InspectorAction::SetOpen {
        card,
        open: false,
    }));
    assert!(!window.app.pane_inspectors.is_open(card));
    assert_eq!(window.focused(), Some(control.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.focused(), Some(control));

    // Closing while sidebar search holds focus leaves sidebar search focused.
    window.app.open_pane_inspector_now(card);
    window.update(Message::FocusProjectSearch);
    let search = crate::sidebar::search_focus_id();
    assert_eq!(window.focused(), Some(search.clone()));
    window.update(Message::TogglePaneInspector(card));
    assert_eq!(window.focused(), Some(search.clone()));
    let settled = window
        .app
        .advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    window.run(settled);
    assert_eq!(window.focused(), Some(search));
}

/// The strip-wide toggle acts on every pane that has an inspector,
/// leaves an application page alone, says what it would do, and is
/// absent where no pane has an inspector.
#[test]
fn the_strip_toggle_skips_pages_and_hides_where_no_pane_has_an_inspector() {
    let (mut app, terminal, page) = page_app(&CardKind::Settings);
    app.settings.inspector_toggle_every_pane = false;
    assert_eq!(app.strip_inspectors_state(), Some(false));
    assert!(app.all_inspectors_control().is_some());
    let palette_label = |app: &Cagents| {
        app.palette_entries()
            .iter()
            .find(|(_, _, message)| {
                matches!(
                    message,
                    Message::RunCommand(workspace_widget::GlobalShortcut::ToggleAllInspectors)
                )
            })
            .map(|(label, _, _)| label.clone())
    };
    assert_eq!(palette_label(&app).as_deref(), Some("Show all inspectors"));

    // From the page, whose own inspector shortcut does nothing.
    drop(app.update(Message::RunCommand(
        workspace_widget::GlobalShortcut::ToggleAllInspectors,
    )));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));
    assert!(!app.pane_inspectors.is_visible(page));
    assert_eq!(app.strip_inspectors_state(), Some(true));
    assert_eq!(app.saved_open_inspectors(), vec![terminal]);
    assert_eq!(palette_label(&app).as_deref(), Some("Hide all inspectors"));

    drop(app.update(Message::ToggleAllInspectors));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_visible(terminal));
    assert_eq!(app.strip_inspectors_state(), Some(false));
    assert_eq!(app.saved_inspector_choices().closed, vec![terminal]);

    // The pane's own toggle still opens it.
    drop(app.update(Message::TogglePaneInspector(terminal)));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));

    // A pane hidden while it closes is off screen, so it neither shows
    // in the button's state nor changes with the toggle.
    drop(app.workspace.hide_card(terminal));
    assert_eq!(app.strip_inspectors_state(), None);
    assert!(app.all_inspectors_control().is_none());
    assert_eq!(palette_label(&app), None);
    drop(app.update(Message::ToggleAllInspectors));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));
    drop(app.workspace.show_card(terminal));
    assert_eq!(app.strip_inspectors_state(), Some(true));

    // With no pane that has an inspector, there is nothing to toggle.
    let mut empty = super::super::tests::context_inspector_test_app(false);
    empty.settings.inspector_toggle_every_pane = false;
    assert_eq!(empty.strip_inspectors_state(), None);
    assert!(empty.all_inspectors_control().is_none());
    assert_eq!(palette_label(&empty), None);
    drop(empty.update(Message::ToggleAllInspectors));
}

/// A press on one pane's toggle leaves every pane's inspector as it leaves
/// that one's, whatever each was: those of other channels and of panes opened
/// later too. The window header then has no second button for the same.
#[test]
fn a_panes_toggle_answers_for_every_pane_unless_the_setting_makes_it_its_own() {
    let (mut app, terminal) = split_app();
    drop(app.clone_focused_pane());
    let split = app.workspace.focused().unwrap();
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal) && !app.pane_inspectors.is_open(split));
    assert!(app.all_inspectors_control().is_none());

    // The closed one opens, and the open one stays open.
    drop(app.update(Message::ToggleInspectorsFrom(split)));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal) && app.pane_inspectors.is_open(split));

    // A pane that isn't on screen follows.
    drop(app.workspace.hide_card(split));
    drop(app.update(Message::ToggleInspectorsFrom(terminal)));
    app.settle_pane_inspectors();
    drop(app.workspace.show_card(split));
    app.sync_pane_inspectors();
    for card in [terminal, split] {
        assert!(!app.pane_inspectors.is_open(card));
        assert!(app.pane_shows_inspector_toggle(card));
    }

    // So does one opened afterwards, here or after a restart.
    assert!(app.settings.inspector_open_by_default);
    let choices = app.saved_inspector_choices();
    assert_eq!(choices.every, Some(false));
    let json = serde_json::to_string(&choices).unwrap();
    let mut restored =
        PaneInspectors::restore_choices(serde_json::from_str(&json).unwrap()).with_default(true);
    let later = CardId::new();
    for inspectors in [&mut app.pane_inspectors, &mut restored] {
        assert!(!inspectors.starts_open_by_default(later));
    }
    // Until the setting for new panes changes.
    app.set_inspectors_open_by_default(false);
    app.set_inspectors_open_by_default(true);
    assert!(app.pane_inspectors.starts_open_by_default(later));

    app.settings.inspector_toggle_every_pane = false;
    assert!(app.all_inspectors_control().is_some());
    drop(app.update(Message::TogglePaneInspector(split)));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(split) && !app.pane_inspectors.is_open(terminal));
}

/// A pane beside another on its worktree starts closed, but not once every
/// inspector was opened at once.
#[test]
fn a_pane_opened_since_every_inspector_was_shown_has_its_own() {
    let (mut app, terminal) = split_app();
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));
    let later = CardId::new();
    assert!(app.pane_inspectors.starts_open_by_default(later));
    for open in [false, true] {
        drop(app.update(Message::ToggleInspectorsFrom(terminal)));
        app.settle_pane_inspectors();
        assert_eq!(app.pane_inspectors.is_open(terminal), open);
    }
    assert!(!app.pane_inspectors.starts_open_by_default(later));
    drop(app.clone_focused_pane());
    let split = app.workspace.focused().unwrap();
    app.settle_pane_inspectors();
    assert!(split != terminal && app.pane_inspectors.is_open(split));
}

/// Pressed in a pane too narrow to dock its inspector, the toggle shows it
/// there over the content, and leaves the others beside theirs.
#[test]
fn a_narrow_panes_toggle_shows_its_inspector_over_the_content() {
    let (mut app, terminal) = split_app();
    drop(app.clone_focused_pane());
    let narrow = app.workspace.focused().unwrap();
    app.workspace
        .set_card_width(narrow, crate::workspace::CardWidth::Fraction(0.25))
        .unwrap();
    drop(app.update(Message::ToggleInspectorsFrom(terminal)));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_open(terminal) && app.pane_too_narrow(narrow));

    drop(app.update(Message::ToggleInspectorsFrom(narrow)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(narrow),
        Some(InspectorLayout::Overlay)
    );
    assert_eq!(
        app.pane_inspector_layout(terminal),
        Some(InspectorLayout::Docked)
    );
}

#[test]
fn a_wider_inspector_narrows_itself_to_its_pane_rather_than_closing() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(800.0));
    app.open_pane_inspector_now(card);
    // Another pane's inspector dragged to the widest.
    app.settings.inspector_width = design::INSPECTOR_MAX_WIDTH;
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(card));
    assert_eq!(
        app.pane_inspector_width(card),
        240.0,
        "a side's worth of a narrow pane"
    );

    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );

    // Too narrow for even the narrowest, it closes, and comes back as
    // the pane widens.
    drop(app.workspace.resize_viewport(600.0));
    app.sync_pane_inspectors();
    assert!(!app.pane_inspectors.is_open(card));
    drop(app.workspace.resize_viewport(1200.0));
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(card));
    assert_eq!(app.pane_inspector_width(card), 360.0);
    drop(app.workspace.resize_viewport(1800.0));
    app.sync_pane_inspectors();
    assert_eq!(app.pane_inspector_width(card), design::INSPECTOR_MAX_WIDTH);
}

/// Resizing a pane back and forth about the narrowest that docks an
/// inspector gives the inspector up once and takes it back once.
#[test]
fn a_pane_resized_about_the_limit_keeps_what_it_did_with_its_inspector() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let docks = |app: &mut Cagents, width: f32| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
        app.pane_inspector_layout(card) == Some(InspectorLayout::Docked)
    };
    assert!(!docks(&mut app, 1200.0), "closed until opened");
    app.open_pane_inspector_now(card);
    for (width, docked) in [
        (1200.0, true),
        (width::DOCK_WIDTH, true),
        (width::DOCK_WIDTH - 1.0, false),
        (width::DOCK_WIDTH, false),
        (width::DOCK_WIDTH + 20.0, false),
        (width::DOCK_WIDTH + 30.0, true),
        (width::DOCK_WIDTH + 1.0, true),
    ] {
        assert_eq!(docks(&mut app, width), docked, "at {width}");
        assert!(app.pane_inspectors.keeps_open(card));
    }

    // Asked for where it just fits, it docks at once.
    assert!(!docks(&mut app, width::DOCK_WIDTH - 1.0));
    assert!(!docks(&mut app, width::DOCK_WIDTH + 1.0));
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
}

/// A pointer dragging the handle of `card`'s inspector in a pane `size`
/// large, through the pane's own view.
struct EdgeDrag {
    card: CardId,
    size: iced::Size,
    cache: cosmic::iced::runtime::user_interface::Cache,
}

impl EdgeDrag {
    fn new(card: CardId, size: iced::Size) -> Self {
        Self {
            card,
            size,
            cache: cosmic::iced::runtime::user_interface::Cache::new(),
        }
    }

    /// Delivers `event` with the pointer `inward` from the pane's trailing
    /// edge, and updates the app with what the view published.
    fn send(&mut self, app: &mut Cagents, event: iced::mouse::Event, inward: f32) {
        let at = iced::Point::new(self.size.width - inward, self.size.height - 60.0);
        let event = match event {
            iced::mouse::Event::CursorMoved { .. } => {
                iced::mouse::Event::CursorMoved { position: at }
            }
            event => event,
        };
        let (messages, _) = pane_input(
            app,
            self.card,
            self.size,
            &mut self.cache,
            Task::none(),
            &[iced::Event::Mouse(event)],
            iced::mouse::Cursor::Available(at),
        );
        for message in messages {
            drop(app.update(message));
        }
    }

    fn press(&mut self, app: &mut Cagents) {
        // The handle runs down the inspector's leading edge.
        let inward = app.pane_inspector_width(self.card) - crate::splitter::WIDTH / 2.0;
        let press = iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left);
        self.send(app, press, inward);
    }

    /// Moves the pointer to where it asks for an inspector `width` wide.
    fn drag(&mut self, app: &mut Cagents, width: f32) {
        let moved = iced::mouse::Event::CursorMoved {
            position: iced::Point::ORIGIN,
        };
        self.send(app, moved, width - crate::splitter::WIDTH / 2.0);
    }

    fn release(&mut self, app: &mut Cagents) {
        let release = iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left);
        self.send(app, release, 0.0);
    }
}

#[test]
fn dragging_a_split_panes_inspector_resizes_it_there_and_leaves_wide_panes_alone() {
    let size = iced::Size::new(830.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(size.width));
    app.open_pane_inspector_now(card);
    assert_eq!(app.pane_inspector_width(card), 249.0);
    let mut edge = EdgeDrag::new(card, size);
    edge.press(&mut app);
    for width in [260.0, 300.0, 340.0] {
        edge.drag(&mut app, width);
        assert_eq!(
            app.pane_inspector_width(card),
            width,
            "it follows the pointer"
        );
    }
    edge.release(&mut app);
    assert!(!app.pane_inspectors.is_dragged(card));
    drop(app.workspace.resize_viewport(1800.0));
    assert_eq!(
        app.pane_inspector_width(card),
        design::INSPECTOR_DEFAULT_WIDTH
    );
}

#[test]
fn an_inspector_dragged_shut_closes_and_comes_back_in_the_same_movement() {
    for (width, layout) in [
        (1200.0, InspectorLayout::Docked),
        (600.0, InspectorLayout::Overlay),
    ] {
        let size = iced::Size::new(width, 800.0);
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        drop(app.workspace.resize_viewport(size.width));
        app.open_pane_inspector_now(card);
        assert_eq!(app.pane_inspector_layout(card), Some(layout));
        let chosen = app.pane_inspector_width(card);

        let mut edge = EdgeDrag::new(card, size);
        edge.press(&mut app);
        edge.drag(&mut app, CLOSE_BELOW + 10.0);
        assert_eq!(app.pane_inspector_width(card), design::INSPECTOR_MIN_WIDTH);
        assert!(
            app.pane_inspectors.is_open(card),
            "it holds at its narrowest for a while"
        );
        edge.drag(&mut app, CLOSE_BELOW - 10.0);
        assert!(!app.pane_inspectors.is_open(card), "then snaps shut");
        app.settle_pane_inspectors();
        assert_eq!(app.pane_inspector_layout(card), None);
        assert!(app.pane_inspectors.is_dragged(card));

        // Out again without letting go.
        edge.drag(&mut app, 260.0);
        app.settle_pane_inspectors();
        assert_eq!(app.pane_inspector_layout(card), Some(layout));
        assert_eq!(app.pane_inspector_width(card), 260.0);

        // Let go while shut, its toggle opens it as wide as it was before.
        edge.drag(&mut app, 60.0);
        app.settle_pane_inspectors();
        edge.release(&mut app);
        assert!(!app.pane_inspectors.is_dragged(card));
        assert!(!app.pane_inspectors.is_open(card));
        drop(app.update(Message::TogglePaneInspector(card)));
        app.settle_pane_inspectors();
        assert_eq!(app.pane_inspector_layout(card), Some(layout));
        assert_eq!(app.pane_inspector_width(card), chosen);
    }
}

/// A dialog that opens during a drag refuses its steps, but the drag ends.
#[test]
fn a_dialog_ends_a_drag_rather_than_holding_it() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(1200.0));
    app.open_pane_inspector_now(card);
    let step = |width| Message::ContextInspector(InspectorAction::Resize { card, width });
    drop(app.update(step(300.0)));
    assert!(app.pane_inspectors.is_dragged(card));
    app.device_ui.open = true;
    drop(app.update(step(250.0)));
    assert_eq!(app.pane_inspector_width(card), 300.0);
    drop(app.update(Message::ContextInspector(InspectorAction::ResizeFinished)));
    assert!(!app.pane_inspectors.is_dragged(card));
}

/// The handle runs the pane's whole height in the gap before the card,
/// however short the card is.
#[test]
fn the_handle_runs_along_the_inspectors_whole_edge() {
    for (width, layout) in [
        (1200.0, InspectorLayout::Docked),
        (600.0, InspectorLayout::Overlay),
    ] {
        let size = iced::Size::new(width, 800.0);
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        drop(app.workspace.resize_viewport(size.width));
        app.open_pane_inspector_now(card);
        assert_eq!(app.pane_inspector_layout(card), Some(layout));
        let (panel, controls) = panel_and_controls(&app, card, size);
        let handle = card_control_id(card, "inspector.resize");
        let (_, handle) = controls
            .iter()
            .find(|(id, _)| id.as_ref() == Some(&handle))
            .expect("the inspector has its handle");
        assert_eq!((handle.y, handle.height), (0.0, size.height));
        let middle = panel.x + crate::splitter::WIDTH / 2.0;
        assert!(
            (handle.center_x() - middle).abs() <= 0.5,
            "{handle:?} on the leading edge of {panel:?}"
        );
    }
}

/// Where the pane's view lays out its inspector toggle.
fn toggle_bounds(app: &Cagents, card: CardId, size: iced::Size) -> iced::Rectangle {
    mounted_toggle(app, card, size).expect("the pane mounts its inspector toggle")
}

/// Where the pane's view lays out its inspector toggle, if it mounts one.
fn mounted_toggle(app: &Cagents, card: CardId, size: iced::Size) -> Option<iced::Rectangle> {
    mounted_control(app, card, size, app.pane_inspector_toggle_id(card))
}

/// Where the pane's view lays out the focusable control `id`, if it
/// mounts one.
fn mounted_control(
    app: &Cagents,
    card: CardId,
    size: iced::Size,
    id: widget::Id,
) -> Option<iced::Rectangle> {
    use cosmic::iced::advanced::widget::{Operation, Tree, operation::Focusable};
    use cosmic::iced::advanced::{Layout, layout};

    struct Find(widget::Id, Option<iced::Rectangle>);
    impl Operation for Find {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            if id == Some(&self.0) {
                self.1 = Some(bounds);
            }
        }
    }

    let renderer = super::super::tests::headless_renderer();
    let mut element = app.card_view(card, true, false);
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    let mut find = Find(id, None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut find);
    find.1
}

/// Runs `task`'s focus changes against the pane's mounted view, then
/// delivers `events` to it, as the native runtime does, keeping widget
/// state in `cache` from one call to the next. Returns what the view
/// published and the control left with focus.
pub(in crate::app) fn pane_keyboard(
    app: &Cagents,
    card: CardId,
    size: iced::Size,
    cache: &mut cosmic::iced::runtime::user_interface::Cache,
    task: Task<Message>,
    events: &[iced::Event],
) -> (Vec<Message>, Option<widget::Id>) {
    pane_input(
        app,
        card,
        size,
        cache,
        task,
        events,
        iced::mouse::Cursor::Unavailable,
    )
}

pub(in crate::app) fn pane_input(
    app: &Cagents,
    card: CardId,
    size: iced::Size,
    cache: &mut cosmic::iced::runtime::user_interface::Cache,
    task: Task<Message>,
    events: &[iced::Event],
    cursor: iced::mouse::Cursor,
) -> (Vec<Message>, Option<widget::Id>) {
    use cosmic::iced::advanced::widget::{Operation, operation};
    use cosmic::iced::futures::StreamExt;
    use cosmic::iced::runtime::user_interface::{Cache, UserInterface};

    struct Focused(Option<widget::Id>);
    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }

    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.card_view(card, true, false),
        size,
        std::mem::replace(cache, Cache::new()),
        &mut renderer,
    );
    iced::futures::executor::block_on(async {
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Widget(mut operation) = action {
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        operation::Outcome::Chain(next) => operation = next,
                        _ => break,
                    }
                }
            }
        }
    });
    let mut messages = Vec::new();
    let mut clipboard = iced::advanced::clipboard::Null;
    drop(ui.update(events, cursor, &mut renderer, &mut clipboard, &mut messages));
    let mut focused = Focused(None);
    ui.operate(&renderer, &mut focused);
    *cache = ui.into_cache();
    (messages, focused.0)
}

#[test]
fn pressing_the_content_beneath_an_overlay_puts_it_back() {
    use cosmic::iced::runtime::user_interface::{Cache, UserInterface};
    let narrow = iced::Size::new(600.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    for width in [1200.0, narrow.width] {
        if width == narrow.width {
            app.open_pane_inspector_now(card);
        }
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
    }
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );

    let press = |at: iced::Point| {
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.card_view(card, true, false),
            narrow,
            Cache::new(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        drop(ui.update(
            &[
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )),
            ],
            iced::mouse::Cursor::Available(at),
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        ));
        messages
            .iter()
            .any(|message| matches!(message, Message::ClosePaneInspector(id) if *id == card))
    };
    // The dimmed content beside the inspector answers the press as Escape
    // does, and nothing of the content beneath it.
    assert!(press(iced::Point::new(20.0, narrow.height - 4.0)));
    // The inspector's own top edge, above its controls, does not.
    let panel = app.pane_inspector_width(card);
    assert!(!press(iced::Point::new(
        narrow.width - panel / 2.0,
        CARD_GAP + 1.0
    )));
}

#[test]
fn a_docked_inspector_lies_on_the_panes_surface() {
    use cosmic::iced::advanced::{
        Renderer as _,
        renderer::{self, Headless as _},
    };
    use cosmic::iced::runtime::user_interface::{Cache, UserInterface};
    let size = iced::Size::new(1200.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(size.width),
    }));
    app.open_pane_inspector_now(card);
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    let mut renderer = super::super::tests::headless_renderer();
    let mut ui = UserInterface::build(
        app.card_view(card, true, false),
        size,
        Cache::new(),
        &mut renderer,
    );
    renderer.reset(iced::Rectangle::with_size(size));
    let theme = cosmic::theme::active();
    ui.draw(
        &mut renderer,
        &theme,
        &renderer::Style::default(),
        iced::mouse::Cursor::Unavailable,
    );
    // The window beneath the pane is cleared to transparent, as a
    // frosted window's background lets the desktop through.
    let pixels = renderer.screenshot(
        iced::Size::new(size.width as u32, size.height as u32),
        1.0,
        iced::Color::TRANSPARENT,
    );
    let surface = iced::Color::from(theme.cosmic().bg_color()).into_rgba8();
    let at = |x: f32, y: f32| {
        let start = ((y as usize) * size.width as usize + x as usize) * 4;
        [
            pixels[start],
            pixels[start + 1],
            pixels[start + 2],
            pixels[start + 3],
        ]
    };
    // Below its content and in the margin before it, past the rule that
    // tells it from the pane's content.
    let width = app.pane_inspector_width(card);
    for (x, y) in [
        (size.width - width / 2.0, size.height - 40.0),
        (size.width - width + CARD_GAP - 1.0, size.height / 2.0),
    ] {
        let pixel = at(x, y);
        assert!(
            pixel
                .iter()
                .zip(surface)
                .all(|(drawn, wanted)| drawn.abs_diff(wanted) <= 2),
            "the inspector at ({x}, {y}) is {pixel:?}, not the pane's {surface:?}"
        );
    }
}

#[test]
fn escape_returns_focus_to_the_toggle_of_a_deferred_inspector() {
    use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};
    let narrow = iced::Size::new(600.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let resize = |app: &mut Cagents, width: f32| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
    };
    let escape = iced::Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: Key::Named(Named::Escape),
        key: Key::Named(Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    });
    // One window's widget state, kept through the whole sequence.
    let mut cache = cosmic::iced::runtime::user_interface::Cache::new();

    // Open where it docks, then deferred by a narrower pane.
    resize(&mut app, 1200.0);
    app.open_pane_inspector_now(card);
    resize(&mut app, narrow.width);
    assert!(app.pane_inspectors.is_deferred(card));
    drop(pane_keyboard(
        &app,
        card,
        narrow,
        &mut cache,
        Task::none(),
        &[],
    ));

    // Shown over the content, its toggle there takes the keyboard.
    let expand = app.update(Message::TogglePaneInspector(card));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_expanded(card));
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, expand, &[]);
    assert_eq!(focused, Some(app.pane_inspector_toggle_id(card)));

    // Escape there slides the panel away, and the pane's own toggle
    // takes the keyboard, as it does once a panel closes.
    let (messages, _) = pane_keyboard(&app, card, narrow, &mut cache, Task::none(), &[escape]);
    let escape = messages
        .into_iter()
        .find(|message| matches!(message, Message::ClosePaneInspector(id) if *id == card))
        .expect("Escape in the overlay closes it");
    let sliding = app.update(escape);
    drop(pane_keyboard(&app, card, narrow, &mut cache, sliding, &[]));
    let settled =
        app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
    assert!(app.pane_inspectors.is_deferred(card));
    assert_eq!(app.pane_inspector_layout(card), None);
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, settled, &[]);
    assert_eq!(focused, Some(app.pane_inspector_toggle_id(card)));
}

#[test]
fn the_toggle_sits_in_the_panes_top_right_corner_however_the_inspector_is_drawn() {
    // Within the inset of the floating toggle or the header's gutter.
    const CORNER: f32 = 2.0 * space::S;
    let size = iced::Size::new(600.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(size.width));
    assert!(app.pane_too_narrow(card));
    let in_corner = |bounds: iced::Rectangle, state: &str| {
        assert!(
            bounds.width > 0.0 && bounds.height > 0.0,
            "{state}: the toggle is drawn: {bounds:?}"
        );
        assert!(
            size.width - bounds.x - bounds.width <= CORNER,
            "{state}: at the pane's right edge: {bounds:?}"
        );
        assert!(bounds.y <= CORNER, "{state}: at its top: {bounds:?}");
    };
    in_corner(toggle_bounds(&app, card, size), "closed");
    // Reopened in the narrow pane, over its content.
    app.open_pane_inspector_now(card);
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    in_corner(toggle_bounds(&app, card, size), "over the content");
    // Docked beside the content of a wider pane.
    let size = iced::Size::new(1200.0, 800.0);
    drop(app.workspace.resize_viewport(size.width));
    app.sync_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    in_corner(toggle_bounds(&app, card, size), "docked");
}

/// The open inspector's panel and every focusable control the pane
/// lays out, as `(id, bounds)`.
fn panel_and_controls(
    app: &Cagents,
    card: CardId,
    size: iced::Size,
) -> (iced::Rectangle, Vec<(Option<widget::Id>, iced::Rectangle)>) {
    use cosmic::iced::advanced::widget::{Operation, Tree, operation::Focusable};
    use cosmic::iced::advanced::{Layout, layout};

    struct Find {
        panel_id: widget::Id,
        panel: Option<iced::Rectangle>,
        controls: Vec<(Option<widget::Id>, iced::Rectangle)>,
    }
    impl Operation for Find {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: iced::Rectangle) {
            if id == Some(&self.panel_id) {
                self.panel = Some(bounds);
            }
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn Focusable,
        ) {
            self.controls.push((id.cloned(), bounds));
        }
    }

    let renderer = super::super::tests::headless_renderer();
    let mut element = app.card_view(card, true, false);
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    let mut find = Find {
        panel_id: card_control_id(card, "inspector.panel"),
        panel: None,
        controls: Vec::new(),
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut find);
    (
        find.panel.expect("the pane draws its open inspector"),
        find.controls,
    )
}

/// The toggle ends the open card's toolbar, in the card's top-right
/// corner at the card's padding, a toolbar control level with the controls
/// beside it.
#[test]
fn the_open_inspectors_toggle_ends_its_toolbar() {
    let size = iced::Size::new(1400.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(size.width));
    app.open_pane_inspector_now(card);
    app.sync_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    let toggle = toggle_bounds(&app, card, size);
    let (panel, controls) = panel_and_controls(&app, card, size);
    assert_eq!(
        (toggle.width, toggle.height),
        (design::PRIMARY_CONTROL_SIZE, design::PRIMARY_CONTROL_SIZE),
        "the toggle is a toolbar control"
    );
    let card_top = panel.y + CARD_GAP;
    let card_right = panel.x + panel.width - app.card_trailing_gap(card);
    assert!(
        (toggle.y - (card_top + CARD_PADDING)).abs() <= 0.5,
        "at the card's top padding: {toggle:?} in {panel:?}"
    );
    assert!(
        (card_right - CARD_PADDING - (toggle.x + toggle.width)).abs() <= 0.5,
        "at the card's trailing padding: {toggle:?} in {panel:?}"
    );
    // The controls on its line are level with it.
    let line: Vec<iced::Rectangle> = controls
        .iter()
        .filter(|(id, bounds)| {
            id.as_ref() != Some(&app.pane_inspector_toggle_id(card))
                    // The resize handle runs down the card's leading edge.
                    && bounds.width > crate::splitter::WIDTH
                    && bounds.x >= panel.x
                    && bounds.y < toggle.y + toggle.height
                    && toggle.y < bounds.y + bounds.height
        })
        .map(|(_, bounds)| *bounds)
        .collect();
    assert!(!line.is_empty(), "the header holds the pane's controls");
    for other in &line {
        assert!(
            (other.center_y() - toggle.center_y()).abs() <= 0.5,
            "{other:?} beside the toggle {toggle:?}"
        );
    }
    // The branch leads the line; the controls close up to the toggle, with
    // no more between any two than the view switch's own edge.
    let mut line = line;
    line.sort_by(|a, b| a.x.total_cmp(&b.x));
    let mut edge = toggle.x;
    let mut cluster = 0;
    for control in line.iter().rev() {
        if edge - (control.x + control.width) > 2.0 * space::XXS + 0.5 {
            break;
        }
        edge = control.x;
        cluster += 1;
    }
    assert_eq!(
        cluster,
        line.len() - 1,
        "only the branch stands apart from the toggle: {line:?} {toggle:?}"
    );
    assert!(
        !controls.iter().any(|(id, _)| {
            id.as_ref()
                == Some(&super::super::context_sections::section_grip_id(
                    card,
                    super::super::context_sections::Section::Environment,
                ))
        }),
        "Environment always heads the inspector, so it has no grip"
    );
}

/// The actions on the pane's folder have a line of their own beneath the
/// title at every width, from its leading edge, with their menu under the
/// toggle. A narrow inspector loses none of them, nor another line to them,
/// nor the branch its room.
#[test]
fn a_narrow_inspectors_header_keeps_every_control() {
    use super::super::inspector_toolbar::{Kind, ORDER, action_id};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let mut drawn = |width: f32| {
        let size = iced::Size::new(width, 800.0);
        drop(app.workspace.resize_viewport(size.width));
        app.sync_pane_inspectors();
        app.open_pane_inspector_now(card);
        assert_eq!(
            app.pane_inspector_layout(card),
            Some(InspectorLayout::Docked),
            "{width}"
        );
        let (panel, controls) = panel_and_controls(&app, card, size);
        let controls: Vec<_> = controls
            .into_iter()
            .filter(|(_, bounds)| bounds.width > crate::splitter::WIDTH && bounds.x >= panel.x)
            .collect();
        // The header's first line keeps its title room to the left of its
        // controls.
        let header =
            context_sections::section_header_id(card, context_sections::Section::Workspace);
        let first_line = controls
            .iter()
            .map(|(_, bounds)| bounds.center_y())
            .fold(f32::INFINITY, f32::min);
        let title_room = controls
            .iter()
            .filter(|(id, bounds)| {
                id.as_ref() != Some(&header) && (bounds.center_y() - first_line).abs() < 1.0
            })
            .map(|(_, bounds)| bounds.x)
            .fold(f32::INFINITY, f32::min)
            - panel.x;
        assert!(title_room >= 120.0, "{width}: the title keeps {title_room}");
        let actions: Vec<widget::Id> = ORDER.map(|kind: Kind| action_id(card, kind)).into();
        let (actions, controls): (Vec<_>, Vec<_>) = controls
            .into_iter()
            .partition(|(id, _)| id.as_ref().is_some_and(|id| actions.contains(id)));
        let bounds_of = |id: widget::Id| {
            controls
                .iter()
                .find(|(control, _)| control.as_ref() == Some(&id))
                .map(|(_, bounds)| *bounds)
                .expect("the header draws it")
        };
        let toggle = bounds_of(app.pane_inspector_toggle_id(card));
        let menu = bounds_of(Menu::Inspector(card).opener());
        assert!(
            menu.y >= toggle.y + toggle.height && (menu.center_x() - toggle.center_x()).abs() < 1.0,
            "{width}: the menu {menu:?} is under the toggle {toggle:?}"
        );
        let mut edge = panel.x + CARD_GAP + CARD_PADDING;
        for (_, action) in &actions {
            assert!(
                (action.center_y() - menu.center_y()).abs() < 1.0,
                "{width}: {action:?} is on the menu's line {menu:?}"
            );
            assert!(
                (action.x - edge).abs() <= 1.0,
                "{width}: {action:?} follows from the leading edge, at {edge}"
            );
            edge = action.x + action.width + space::XXS;
        }
        let controls: Vec<iced::Rectangle> =
            controls.into_iter().map(|(_, bounds)| bounds).collect();
        for bounds in &controls {
            assert!(
                bounds.x + bounds.width <= panel.x + panel.width + 0.5,
                "{width}: {bounds:?} in {panel:?}"
            );
        }
        let lines: std::collections::BTreeSet<i32> = controls
            .iter()
            .map(|bounds| bounds.center_y().round() as i32)
            .collect();
        (controls.len(), actions.len(), lines.len(), panel.width)
    };
    let (wide, all, lines, _) = drawn(1600.0);
    // A terminal's inspector lists its changes itself, so it has every
    // action but View changes.
    assert_eq!(all, ORDER.len() - 1);
    let (narrow, still, narrow_lines, room) = drawn(800.0);
    assert!(room < 250.0, "a narrow inspector: {room}");
    assert_eq!((narrow, still, narrow_lines), (wide, all, lines));
}

#[test]
fn a_deferred_inspector_leaves_the_pane_only_its_toggle() {
    let narrow = iced::Size::new(600.0, 800.0);
    let wide = iced::Size::new(1200.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let resize = |app: &mut Cagents, size: iced::Size| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(size.width),
        }));
    };
    resize(&mut app, wide);
    app.open_pane_inspector_now(card);
    let choices = app.saved_inspector_choices();

    // Too narrow to dock: the content keeps the pane's whole width, and
    // only the toggle, in its corner, stands for the open inspector.
    resize(&mut app, narrow);
    assert!(app.pane_inspectors.is_deferred(card));
    assert_eq!(app.pane_inspector_layout(card), None);
    assert!(app.pane_shows_inspector_toggle(card));
    let toggle = mounted_toggle(&app, card, narrow).expect("the toggle is drawn");
    assert!(
        (narrow.width - (toggle.x + toggle.width))
            <= app.card_trailing_gap(card) + CARD_PADDING + 0.5,
        "at the pane's right edge: {toggle:?}"
    );
    assert!((toggle.y - TOGGLE_INSET).abs() <= 0.5, "{toggle:?}");
    assert!(!app.pane_content_inputs_blocked(card));

    // Pressed, it shows the inspector over the content, which owns the
    // keyboard, without changing the pane's choice.
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    assert!(app.pane_inspectors.is_expanded(card));
    assert!(mounted_toggle(&app, card, narrow).is_some());
    assert_eq!(app.saved_inspector_choices(), choices);

    // Escape defers it again.
    drop(app.update(Message::ClosePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(app.pane_inspector_layout(card), None);
    assert!(app.pane_inspectors.is_deferred(card));
    assert!(mounted_toggle(&app, card, narrow).is_some());
    assert_eq!(app.saved_inspector_choices(), choices);

    // The inspector shortcut shows it too, as it is an open inspector,
    // and pressed again defers it as Escape does.
    drop(app.update(Message::ToggleContextInspector));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    drop(app.update(Message::ToggleContextInspector));
    app.settle_pane_inspectors();
    assert_eq!(app.pane_inspector_layout(card), None);
    assert!(app.pane_inspectors.is_deferred(card));
    assert_eq!(app.saved_inspector_choices(), choices);

    // A command that reveals a section there shows it over the
    // content, and leaves the pane's choice alone too.
    drop(app.reveal_context_section(card, context_sections::Section::Problems));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_expanded(card));
    drop(app.update(Message::ClosePaneInspector(card)));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_deferred(card));
    assert_eq!(app.saved_inspector_choices(), choices);

    // Widening docks the inspector as it was.
    resize(&mut app, wide);
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    assert_eq!(app.saved_inspector_choices(), choices);

    // Closed from over the content with its toggle, it is closed, and
    // nothing docks once the pane widens.
    resize(&mut app, narrow);
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_deferred(card));
    assert!(mounted_toggle(&app, card, narrow).is_some());

    // Opened over the content from closed, Escape closes it again, as
    // it was, and still closed once the pane widens.
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );
    assert!(!app.pane_inspectors.is_deferred(card));
    drop(app.update(Message::ClosePaneInspector(card)));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_open(card));
    assert!(!app.pane_inspectors.is_deferred(card));
    assert!(mounted_toggle(&app, card, narrow).is_some());
    assert!(app.saved_inspector_choices().closed.contains(&card));
    resize(&mut app, wide);
    assert_eq!(app.pane_inspector_layout(card), None);
}

#[test]
fn source_control_follows_the_focused_open_inspector_or_stays_where_it_was() {
    let panes = cards(3);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), None);
    open(&mut inspectors, panes[0]);
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), Some(panes[0]));
    // Focusing a pane with its inspector closed keeps it where it is.
    inspectors.sync(
        &panes,
        Some(panes[2]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), Some(panes[0]));
    // Focusing another open one moves it there.
    open(&mut inspectors, panes[1]);
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), Some(panes[1]));
    // Closing that one hands it to the inspector still open.
    let now = Instant::now();
    inspectors.set_open(panes[1], false, false, None, now);
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), Some(panes[0]));
    // With none open, none draws it.
    inspectors.set_open(panes[0], false, false, None, now);
    inspectors.advance(now + DIALOG_TRANSITION_DURATION);
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), None);
}

#[test]
fn source_control_leaves_an_inspector_the_strip_scrolled_away() {
    let panes = cards(3);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    open(&mut inspectors, panes[0]);
    open(&mut inspectors, panes[2]);
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert_eq!(inspectors.source_control(), Some(panes[0]));
    // Focus moves to a closed pane and the strip scrolls the owner away:
    // the open inspector still in view draws it.
    let on_screen = |card| card != panes[0];
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        on_screen,
    );
    assert_eq!(inspectors.source_control(), Some(panes[2]));
    assert!(inspectors.is_open(panes[0]), "scrolled away, still open");
    // With no open inspector in view, none draws it.
    inspectors.sync(
        &panes,
        Some(panes[1]),
        |_| Availability::Available,
        |_| false,
        |card| card == panes[1],
    );
    assert_eq!(inspectors.source_control(), None);
}

/// The application pages, which belong to no worktree.
const PAGES: [CardKind; 4] = [
    CardKind::Settings,
    CardKind::Accounts,
    CardKind::Automations,
    CardKind::Work,
];

#[test]
fn only_panes_whose_work_belongs_to_a_worktree_offer_an_inspector() {
    let directory = PathBuf::from("/work/project");
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: directory.clone(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    let url = Url::parse("http://localhost:8080/").unwrap();
    let with_work = [
        ("terminal", super::super::tests::terminal_card_state().kind),
        (
            "chat",
            CardKind::Chat(crate::chat::Session {
                id: crate::model::TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Omp,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            }),
        ),
        (
            "browser",
            CardKind::Browser(crate::model::BrowserSession {
                id: crate::model::BrowserId::new(),
                current_url: url.clone(),
                history: vec![url],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
            }),
        ),
        (
            "repository",
            CardKind::Repository(crate::model::RepositoryView {
                project: ProjectId::new(),
                repository: directory.clone(),
                worktree: directory.clone(),
                selected_file: None,
                reveal: None,
            }),
        ),
        (
            "editor",
            CardKind::Repository(crate::model::RepositoryView {
                project: ProjectId::new(),
                repository: directory.clone(),
                worktree: directory,
                selected_file: Some("src/main.rs".into()),
                reveal: None,
            }),
        ),
    ];
    for (name, kind) in &with_work {
        assert!(offers_inspector(kind), "a {name} pane has an inspector");
    }
    for page in &PAGES {
        assert!(!offers_inspector(page), "{page:?} has no inspector");
    }
    let review = CardKind::PullRequests(crate::model::PullRequestView {
        repository: PathBuf::from("/work/project"),
        selected_number: Some(1),
        file_panel_width: None,
        file_panel_collapsed: None,
    });
    assert!(
        !offers_inspector(&review),
        "a pull request pane has no inspector"
    );
}

/// A listed worktree of the sidebar's test model, and its primary one.
const FIX: &str = "/repo/fix-sidebar";
const MAIN: &str = "/repo/main";

/// An app whose focused terminal works in [`FIX`], a worktree Projects
/// lists.
pub(in crate::app) fn worktree_app() -> (Cagents, CardId) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.sidebar_model = crate::sidebar::test_support::panel_model();
    let terminal = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(terminal).unwrap().kind else {
        unreachable!("the test app's pane is a terminal")
    };
    session.launch.working_directory = FIX.into();
    drop(app.rebind_source_control());
    assert_eq!(active_worktree(&app).as_deref(), Some(Path::new(FIX)));
    (app, terminal)
}

/// The worktree the window's source control and files are bound to.
fn active_worktree(app: &Cagents) -> Option<PathBuf> {
    app.sidebar_state
        .active_worktree()
        .map(|key| key.canonical_path.clone())
}

/// Two half-width panes fit beside each other, and inspectors open by
/// default. The app's terminal, in the fix worktree, shows its own.
fn split_app() -> (Cagents, CardId) {
    let (mut app, terminal) = worktree_app();
    app.card_state_mut(terminal).unwrap().width_fraction = 0.5;
    app.workspace
        .set_card_width(terminal, crate::workspace::CardWidth::Fraction(0.5))
        .unwrap();
    app.workspace.resize_viewport(1800.0);
    app.set_inspectors_open_by_default(true);
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));
    (app, terminal)
}

/// Beside a pane whose inspector shows the same worktree, a second card
/// would only repeat it.
#[test]
fn a_pane_opened_beside_its_worktrees_inspector_starts_closed() {
    let (mut app, terminal) = split_app();
    drop(app.clone_focused_pane());
    let split = app.workspace.focused().unwrap();
    assert_ne!(split, terminal);
    assert!(app.workspace.rests_in_view(terminal) && app.workspace.rests_in_view(split));
    assert!(app.pane_inspectors.is_open(terminal), "left as it was");
    assert!(!app.pane_inspectors.is_open(split));
    assert!(app.pane_shows_inspector_toggle(split));
    // A restart finds both as they were.
    let choices = app.saved_inspector_choices();
    assert_eq!(choices.closed, vec![split]);
    assert!(choices.opened.is_empty());

    // Opened by the user, it stays open beside the other.
    app.open_pane_inspector_now(split);
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal) && app.pane_inspectors.is_open(split));
}

/// Nothing is repeated where the neighbour's inspector is closed, is on
/// another worktree, or is out of view.
#[test]
fn a_pane_opened_beside_no_such_inspector_follows_the_default() {
    let (mut app, terminal) = split_app();
    drop(app.set_pane_inspector_open(terminal, false));
    app.settle_pane_inspectors();
    let id = app.new_terminal_id();
    let launch = super::super::tests::launch_recipe(FIX);
    drop(app.insert_terminal_card(terminal_session_with_id(launch, id), None));
    let beside_closed = app.workspace.focused().unwrap();
    assert_ne!(beside_closed, terminal);
    assert!(app.pane_inspectors.is_open(beside_closed));

    let (mut app, _) = split_app();
    let id = app.new_terminal_id();
    let launch = super::super::tests::launch_recipe(MAIN);
    drop(app.insert_terminal_card(terminal_session_with_id(launch, id), None));
    let elsewhere = app.workspace.focused().unwrap();
    assert!(app.pane_inspectors.is_open(elsewhere));

    let (mut app, terminal) = split_app();
    app.card_state_mut(terminal).unwrap().width_fraction = 1.0;
    app.workspace
        .set_card_width(terminal, crate::workspace::CardWidth::Fraction(1.0))
        .unwrap();
    drop(app.clone_focused_pane());
    let alone = app.workspace.focused().unwrap();
    assert!(!app.workspace.rests_in_view(terminal));
    assert!(app.pane_inspectors.is_open(alone));
}

/// A pane taking another's place isn't one more beside it.
#[test]
fn a_successor_keeps_the_inspector_of_the_pane_it_replaces() {
    let panes = cards(1);
    let mut inspectors = PaneInspectors::default().with_default(true);
    let sync = |inspectors: &mut PaneInspectors, cards: &[CardId]| {
        inspectors.sync(
            cards,
            cards.first().copied(),
            |_| Availability::Available,
            |_| false,
            |_| true,
        );
    };
    sync(&mut inspectors, &panes);
    let successor = CardId::new();
    inspectors.succeed(panes[0], successor);
    assert!(!inspectors.starts_open_by_default(successor));
    sync(&mut inspectors, &[panes[0], successor]);
    assert!(inspectors.is_open(successor));
    assert_eq!(inspectors.choices(|_| true), Choices::default());

    close(&mut inspectors, successor);
    let next = CardId::new();
    inspectors.succeed(successor, next);
    sync(&mut inspectors, &[successor, next]);
    assert!(!inspectors.is_open(next));
}

/// The shortcut opens an inspector that started closed, and closes it again.
#[test]
fn the_shortcut_opens_an_inspector_that_started_closed() {
    let (mut app, _) = split_app();
    drop(app.clone_focused_pane());
    let split = app.workspace.focused().unwrap();
    assert!(!app.pane_inspectors.is_open(split));
    for open in [true, false] {
        drop(app.update(Message::ToggleContextInspector));
        assert_eq!(app.pane_inspectors.is_open(split), open);
    }
}

/// Nothing in the header moves the toggle as the inspector opens.
#[test]
fn the_toggle_stays_put_as_the_inspector_opens() {
    let (mut app, terminal) = worktree_app();
    let size = iced::Size::new(1400.0, 800.0);
    app.workspace.resize_viewport(size.width);
    app.sync_pane_inspectors();
    let closed = toggle_bounds(&app, terminal, size);
    app.open_pane_inspector_now(terminal);
    assert!(app.workspace_heads(terminal));
    let open = toggle_bounds(&app, terminal, size);
    assert!(
        (open.y - closed.y).abs() <= 0.01,
        "from {closed:?} to {open:?}"
    );
}

/// A menu left open in a pane that leaves the screen closes, rather than
/// hiding the pages of browsers it no longer covers.
#[test]
fn an_inspectors_menu_closes_once_its_pane_leaves_the_screen() {
    let (mut app, terminal) = split_app();
    assert!(app.pane_inspectors.toggle_menu(Menu::Inspector(terminal)));
    app.sync_pane_inspectors();
    assert_eq!(app.pane_inspectors.menu(), Some(Menu::Inspector(terminal)));

    // Three more half-width panes page it away from the focused one.
    for _ in 0..3 {
        drop(app.clone_focused_pane());
    }
    while app.workspace.is_animating() {
        app.workspace.tick(Duration::from_millis(100));
    }
    app.sync_pane_inspectors();
    assert!(!app.workspace.is_in_viewport(terminal));
    assert!(app.pane_inspectors.is_open(terminal), "the inspector stays");
    assert_eq!(app.pane_inspectors.menu(), None);
    #[cfg(target_os = "linux")]
    assert!(!app.pane_page_covered(app.workspace.focused().unwrap()));
}

/// Toggling an inspector, by its shortcut or its button, saves the
/// window's view once and rebinds source control once: the update's
/// projection syncs the inspectors and rebinds after them, so the toggle
/// itself does neither.
#[test]
fn toggling_an_inspector_saves_and_rebinds_once() {
    use super::super::terminal_output_tests::{settings_captures, source_control_rebinds};
    let (mut app, card) = worktree_app();
    for (message, open) in [
        (Message::ToggleContextInspector, true),
        (Message::ToggleContextInspector, false),
        (Message::TogglePaneInspector(card), true),
        (Message::TogglePaneInspector(card), false),
    ] {
        let (captures, rebinds) = (settings_captures(), source_control_rebinds());
        drop(app.update(message));
        assert_eq!(app.pane_inspectors.is_open(card), open);
        assert_eq!(settings_captures() - captures, 1, "settings captured");
        assert_eq!(
            source_control_rebinds() - rebinds,
            1,
            "source control rebound"
        );
        app.settle_pane_inspectors();
    }
    // Still bound to what the pane's inspector draws.
    assert_eq!(active_worktree(&app).as_deref(), Some(Path::new(FIX)));
}

/// The view an inspector toggle saves is the one its rebind leaves. A
/// browser's inspector in the main worktree's workspace takes source
/// control from the fix worktree, whose file filter does not carry over,
/// so the one save holds no trace of it.
#[test]
fn an_inspector_toggle_saves_the_view_it_rebinds() {
    use super::super::terminal_output_tests::{captured_sidebar_view, settings_captures};
    let (mut app, browser) = worktree_app();
    let settings = tempfile::tempdir().unwrap();
    app.settings_write_blocked = false;
    app.settings_path = Some(settings.path().join("settings.toml"));
    let url = Url::parse("http://localhost:8080/").unwrap();
    app.card_state_mut(browser).unwrap().kind = CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
    });
    drop(app.workspace.resize_viewport(1200.0));
    app.active_workspace = Some(MAIN.into());
    app.sync_pane_inspectors();
    let key = app.sidebar_state.active_worktree().cloned().unwrap();
    assert_eq!(key.canonical_path, Path::new(FIX));
    app.sidebar_state.apply(&SidebarAction::FilesQueryChanged {
        key,
        query: "draft".into(),
    });
    drop(captured_sidebar_view());

    let captures = settings_captures();
    drop(app.update(Message::ToggleContextInspector));
    assert!(app.pane_inspectors.is_open(browser));
    assert_eq!(active_worktree(&app).as_deref(), Some(Path::new(MAIN)));
    assert_eq!(settings_captures() - captures, 1);
    let mut restored = crate::sidebar::SidebarState::default();
    restored.restore_view(captured_sidebar_view().expect("the toggle saved the view"));
    assert_eq!(
        restored.files_query(),
        "",
        "the fix worktree's filter was saved"
    );
    assert!(!restored.files_filter_open());
}

/// A terminal app with `page` opened beside its terminal and focused.
fn page_app(page: &CardKind) -> (Cagents, CardId, CardId) {
    let (mut app, terminal) = worktree_app();
    drop(app.open_utility_card(page.clone()));
    let page = app.workspace.focused().unwrap();
    assert_ne!(page, terminal, "the page opens as its own pane");
    drop(app.workspace.resize_viewport(1200.0));
    app.sync_pane_inspectors();
    (app, terminal, page)
}

#[test]
fn an_application_page_has_no_toggle_and_nothing_opens_its_inspector() {
    let size = iced::Size::new(1200.0, 800.0);
    for kind in &PAGES {
        let (mut app, terminal, page) = page_app(kind);
        assert!(!app.pane_has_inspector(page), "{kind:?}");
        assert_eq!(
            mounted_toggle(&app, page, size),
            None,
            "{kind:?} mounts no toggle, so it takes no room or focus stop"
        );
        assert_eq!(app.focused_inspector_pane(), None, "{kind:?}");

        // Neither the shortcut, the toggle's message nor a command that
        // shows its result in the inspector opens one.
        drop(app.update(Message::ToggleContextInspector));
        drop(app.update(Message::TogglePaneInspector(page)));
        drop(app.set_pane_inspector_open(page, true));
        app.settle_pane_inspectors();
        assert!(!app.pane_inspectors.is_visible(page), "{kind:?}");
        assert_eq!(app.pane_inspector_layout(page), None, "{kind:?}");
        assert_eq!(app.pane_inspectors.source_control(), None, "{kind:?}");
        assert!(app.saved_open_inspectors().is_empty(), "{kind:?}");

        // The terminal beside it keeps its toggle and its inspector,
        // which keeps source control and the panels' worktree while the
        // page has focus.
        assert!(mounted_toggle(&app, terminal, size).is_some(), "{kind:?}");
        app.open_pane_inspector_now(terminal);
        assert!(app.pane_inspectors.is_open(terminal), "{kind:?}");
        drop(app.workspace.focus(page));
        app.sync_pane_inspectors();
        drop(app.rebind_source_control());
        assert_eq!(
            app.pane_inspectors.source_control(),
            Some(terminal),
            "{kind:?} never takes source control from the open inspector"
        );
        assert_eq!(
            app.inspector_panel_pin().as_deref(),
            Some(Path::new(FIX)),
            "{kind:?}: the panels stay pinned to the terminal's worktree"
        );
        assert_eq!(
            active_worktree(&app).as_deref(),
            Some(Path::new(FIX)),
            "{kind:?}"
        );
        drop(app.update(Message::ToggleContextInspector));
        assert!(
            app.pane_inspectors.is_open(terminal),
            "{kind:?}: the shortcut on the page leaves another pane's inspector alone"
        );
    }
}

#[test]
fn a_page_saved_open_restores_closed_and_leaves_other_panes_saved_open() {
    let panes = cards(3);
    let page = panes[1];
    let availability = |card: CardId| {
        if card == page {
            Availability::Never
        } else {
            Availability::Available
        }
    };
    // `saved` lists its panes sorted.
    let mut others = vec![panes[0], panes[2]];
    others.sort_unstable();
    let mut restored = PaneInspectors::restore(Some(panes.clone()), false);
    restored.sync(&panes, Some(page), availability, |_| false, |_| true);
    assert!(!restored.is_open(page) && !restored.is_visible(page));
    assert!(restored.is_open(panes[0]) && restored.is_open(panes[2]));
    assert_eq!(restored.source_control(), Some(panes[0]));
    assert_eq!(
        restored.saved(|_| true),
        others,
        "the page's saved state is dropped, the others' kept"
    );

    // A legacy window restored focused on a page forgets its one
    // inspector, rather than opening it whenever another pane is focused.
    let mut legacy = PaneInspectors::restore(None, true);
    legacy.sync(&panes, Some(page), availability, |_| false, |_| true);
    legacy.sync(&panes, Some(panes[2]), availability, |_| false, |_| true);
    assert!(panes.iter().all(|card| !legacy.is_open(*card)));
    // Restored focused on a pane with one, it opens there.
    let mut legacy = PaneInspectors::restore(None, true);
    legacy.sync(&panes, Some(panes[2]), availability, |_| false, |_| true);
    assert!(legacy.is_open(panes[2]));
}

/// The window view saves what the user left open, but never a page's,
/// even before the workspace brings the page.
#[test]
fn the_window_view_never_saves_a_pages_inspector_open() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let terminal = app.workspace.focused().unwrap();
    drop(app.open_utility_card(CardKind::Settings));
    let page = app.workspace.focused().unwrap();
    drop(app.workspace.resize_viewport(1200.0));
    app.pane_inspectors = PaneInspectors::restore(Some(vec![terminal, page]), false);
    assert_eq!(app.saved_open_inspectors(), vec![terminal]);
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(terminal));
    assert!(!app.pane_inspectors.is_visible(page));
    assert_eq!(app.saved_open_inspectors(), vec![terminal]);
}

/// A browser names no worktree: it shows the one the window is scoped
/// to, so it has an inspector only in a worktree's workspace. Outside
/// one, an inspector left open is hidden, still saved, and comes back.
#[test]
fn a_browser_has_an_inspector_only_in_a_worktrees_workspace() {
    let (mut app, browser) = worktree_app();
    let url = Url::parse("http://localhost:8080/").unwrap();
    app.card_state_mut(browser).unwrap().kind = CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
    });
    drop(app.workspace.resize_viewport(1200.0));
    app.sync_pane_inspectors();

    let size = iced::Size::new(1200.0, 800.0);

    // In the unscoped home strip.
    assert!(mounted_toggle(&app, browser, size).is_none());
    assert_eq!(
        app.inspector_availability(browser),
        Availability::Unavailable
    );
    assert_eq!(
        app.focused_pane(),
        workspace_widget::FocusedPane::NoInspector
    );
    drop(app.update(Message::ToggleContextInspector));
    drop(app.update(Message::TogglePaneInspector(browser)));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_visible(browser));

    // In a worktree's or channel's workspace, it shows that worktree.
    app.active_workspace = Some(MAIN.into());
    assert!(app.pane_has_inspector(browser));
    assert!(mounted_toggle(&app, browser, size).is_some());
    assert_eq!(app.focused_pane(), workspace_widget::FocusedPane::Other);
    drop(app.update(Message::ToggleContextInspector));
    app.settle_pane_inspectors();
    assert!(app.pane_inspectors.is_open(browser));
    assert_eq!(app.pane_inspectors.source_control(), Some(browser));
    assert_eq!(active_worktree(&app).as_deref(), Some(Path::new(MAIN)));

    // Back outside one, it hides at once but stays saved open.
    app.active_workspace = None;
    app.sync_pane_inspectors();
    assert!(!app.pane_inspectors.is_visible(browser));
    assert_eq!(app.pane_inspectors.source_control(), None);
    assert_eq!(app.saved_open_inspectors(), vec![browser]);
    app.active_workspace = Some(MAIN.into());
    app.sync_pane_inspectors();
    assert!(app.pane_inspectors.is_open(browser));
}

/// A pull request pane reviews its branch in its own list, summary and
/// files, so it mounts no toggle, and neither the shortcut, the toggle's
/// message nor a command that shows its result in the inspector opens
/// one, even when a saved layout kept it open.
#[test]
fn a_pull_request_pane_has_no_inspector() {
    let (mut app, card) = worktree_app();
    app.pane_inspectors = PaneInspectors::restore(Some(vec![card]), false);
    app.card_state_mut(card).unwrap().kind =
        CardKind::PullRequests(crate::model::PullRequestView {
            repository: MAIN.into(),
            selected_number: Some(38),
            file_panel_width: None,
            file_panel_collapsed: None,
        });
    app.sync_pane_inspectors();
    assert!(!app.pane_has_inspector(card));
    assert_eq!(
        mounted_toggle(&app, card, iced::Size::new(1200.0, 800.0)),
        None
    );
    assert_eq!(app.focused_inspector_pane(), None);

    drop(app.update(Message::ToggleContextInspector));
    drop(app.update(Message::TogglePaneInspector(card)));
    drop(app.set_pane_inspector_open(card, true));
    app.settle_pane_inspectors();
    assert!(!app.pane_inspectors.is_visible(card));
    assert_eq!(app.pane_inspector_layout(card), None);
    assert_eq!(app.pane_inspectors.source_control(), None);
    assert!(app.saved_open_inspectors().is_empty());
}

/// Focusing a review pane selects its repository's main checkout in the
/// sidebar, unlike a page, which selects nothing. A terminal's open
/// inspector still keeps source control and the panels on the
/// terminal's worktree, and the shortcut on the review pane leaves it
/// alone.
#[test]
fn a_review_pane_leaves_another_panes_open_inspector_its_worktree() {
    let size = iced::Size::new(1200.0, 800.0);
    let (mut app, terminal) = worktree_app();
    app.open_pane_inspector_now(terminal);
    let (review, _) = app.add_pull_requests_card(MAIN.into());
    drop(app.workspace.resize_viewport(1200.0));
    drop(app.workspace.focus(review));
    app.sync_pane_inspectors();
    drop(app.rebind_source_control());
    assert!(matches!(
        app.sidebar_focus(),
        crate::sidebar::SidebarFocus::Repository { worktree } if worktree == Path::new(MAIN)
    ));

    assert_eq!(app.pane_inspectors.source_control(), Some(terminal));
    assert_eq!(app.inspector_panel_pin().as_deref(), Some(Path::new(FIX)));
    assert_eq!(active_worktree(&app).as_deref(), Some(Path::new(FIX)));
    assert!(mounted_toggle(&app, terminal, size).is_some());
    drop(app.update(Message::ToggleContextInspector));
    assert!(app.pane_inspectors.is_open(terminal));
}

/// The shortcut that docks an inspector leaves the keyboard to what is being
/// typed in the pane. Escape in the inspector, and the shortcut that closes
/// it, bring the keyboard back to the pane.
#[test]
fn a_docked_inspector_gives_the_keyboard_back_to_its_pane() {
    use super::super::tests::task_focuses;
    use crate::input_trace::KeyboardPlace;
    let (mut app, card) = worktree_app();
    drop(app.workspace.resize_viewport(1600.0));
    let control = app.card_keyboard_focus(card);

    let opened = app.toggle_inspector_by_key(KeyboardPlace::Pane);
    assert!(app.pane_inspectors.is_open(card));
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Docked)
    );
    assert_eq!(task_focuses(opened, &control), (false, true));
    app.settle_pane_inspectors();

    let left = app.update(Message::LeavePaneInspector(card));
    assert_eq!(task_focuses(left, &control), (true, false));
    assert!(app.pane_inspectors.is_open(card), "Escape only leaves it");

    let closed = app.toggle_inspector_by_key(KeyboardPlace::InspectorControl);
    assert!(!app.pane_inspectors.is_open(card));
    assert_eq!(task_focuses(closed, &control), (true, false));
}

#[test]
fn closing_a_pane_forgets_its_inspector() {
    let panes = cards(2);
    let mut inspectors = PaneInspectors::default();
    inspectors.sync(
        &panes,
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    open(&mut inspectors, panes[1]);
    inspectors.sync(
        &panes[..1],
        Some(panes[0]),
        |_| Availability::Available,
        |_| false,
        |_| true,
    );
    assert!(!inspectors.is_visible(panes[1]));
    assert!(inspectors.saved(|_| true).is_empty());
}

#[test]
fn terminal_and_fileless_repository_keep_floating_toggle_without_resting_clearance() {
    let wide = iced::Size::new(1200.0, 800.0);
    let narrow = iced::Size::new(600.0, 800.0);
    let dir = tempfile::tempdir().unwrap();
    let mut app = super::super::tests::context_inspector_test_app(true);
    let terminal = app.workspace.focused().unwrap();
    let surface = super::super::tests::unconnected_surface(dir.path(), TerminalId::new());
    app.cards.insert(terminal, CardRuntime::Terminal(surface));
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(wide.width),
    }));
    app.settle_pane_inspectors();

    // With the inspector closed, the terminal shows its toggle only on top-band
    // hover or keyboard focus and reserves no resting top clearance.
    assert!(app.pane_shows_inspector_toggle(terminal));
    let _toggle = mounted_toggle(&app, terminal, wide).expect("floating toggle in focus tree");

    // Docking the inspector moves the toggle into the inspector header.
    app.open_pane_inspector_now(terminal);
    assert!(!app.pane_shows_inspector_toggle(terminal));

    // Narrowing defers the inspector and returns the toggle to the top-right
    // hover group while still keeping full terminal height at rest.
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(narrow.width),
    }));
    app.settle_pane_inspectors();
    assert!(app.pane_shows_inspector_toggle(terminal));
    let _narrow_toggle = mounted_toggle(&app, terminal, narrow).expect("deferred floating toggle");

    // A file-less Repository pane keeps its toggle in the hover/focus corner
    // group without reserving resting top clearance.
    let descriptor = crate::model::RepositoryView {
        project: ProjectId::new(),
        repository: PathBuf::from("/srv/demo/.git"),
        worktree: PathBuf::from("/srv/demo"),
        selected_file: None,
        reveal: None,
    };
    let runtime = crate::repository_widget::RepositoryRuntime::new(descriptor.clone());
    let repo = terminal;
    app.card_state_mut(repo).unwrap().kind = CardKind::Repository(descriptor);
    app.cards
        .insert(repo, CardRuntime::Repository(Box::new(runtime)));
    app.sync_pane_inspectors();
    assert!(app.pane_shows_inspector_toggle(repo));

    let short = iced::Size::new(420.0, 140.0);
    let toggle = mounted_toggle(&app, repo, short).expect("floating toggle");
    assert!((toggle.y - TOGGLE_INSET).abs() <= 0.5, "{toggle:?}");
}

/// Where `element` lays out the text `wanted`, if it shows it.
fn shown_text(
    mut element: Element<'_, Message>,
    size: iced::Size,
    wanted: &str,
) -> Option<iced::Rectangle> {
    use cosmic::iced::advanced::widget::{Operation, Tree};
    use cosmic::iced::advanced::{Layout, layout};

    struct Find<'a>(&'a str, Option<iced::Rectangle>);
    impl Operation for Find<'_> {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            if text == self.0 {
                self.1 = Some(bounds);
            }
        }
    }

    let renderer = super::super::tests::headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, size),
    );
    let mut find = Find(wanted, None);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut find);
    find.1
}

/// An editor with no file says so in the part of its pane that an inspector
/// over it leaves uncovered, or not at all where that is too narrow.
#[test]
fn an_empty_editor_says_so_beside_the_inspector_that_covers_it() {
    let descriptor = crate::model::RepositoryView {
        project: ProjectId::new(),
        repository: PathBuf::from("/srv/demo/.git"),
        worktree: PathBuf::from("/srv/demo"),
        selected_file: None,
        reveal: None,
    };
    for (width, layout) in [
        (1200.0, InspectorLayout::Docked),
        (600.0, InspectorLayout::Overlay),
        (440.0, InspectorLayout::Overlay),
    ] {
        let size = iced::Size::new(width, 800.0);
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.card_state_mut(card).unwrap().kind = CardKind::Repository(descriptor.clone());
        app.cards.insert(
            card,
            CardRuntime::Repository(Box::new(
                crate::repository_widget::RepositoryRuntime::file_list_fixture(
                    descriptor.clone(),
                    &["src/main.rs"],
                ),
            )),
        );
        drop(app.workspace.resize_viewport(size.width));
        app.sync_pane_inspectors();
        drop(app.set_pane_inspector_open(card, false));
        app.settle_pane_inspectors();
        let text = |app: &Cagents| {
            // An inspector over the pane keeps operations from all beneath
            // it, so what it lies over is laid out by itself.
            let over = app.pane_inspector_layout(card) == Some(InspectorLayout::Overlay);
            let element = match app.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) if over => {
                    app.repository_body(card, runtime)
                }
                _ => app.card_view(card, true, false),
            };
            shown_text(element, size, "No file selected")
        };
        let middle = text(&app).expect("the pane is empty").center_x();
        assert!((middle - width / 2.0).abs() <= 1.0, "{width}: {middle}");

        app.open_pane_inspector_now(card);
        assert_eq!(app.pane_inspector_layout(card), Some(layout), "{width}");
        let (panel, _) = panel_and_controls(&app, card, size);
        if panel.x < EMPTY_PANE_MIN_WIDTH {
            assert_eq!(width, 440.0);
            assert_eq!(text(&app), None);
        } else {
            let middle = text(&app).expect("the pane is empty").center_x();
            assert!(
                (middle - panel.x / 2.0).abs() <= 1.0,
                "{width}: {middle} beside {panel:?}"
            );
        }
    }
}

/// A chord pressed on a control in the inspector is known to be there, so
/// the terminal beside it keeps none of the window's shortcuts.
#[test]
fn a_chord_in_the_inspector_is_placed_there() {
    use crate::input_trace::{KeyboardPlace, observe};
    use cosmic::iced::advanced::widget::{Tree, operation::focusable};
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout};

    let app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let trace = &app.input_focus.input_trace;
    let chord = super::super::tests::KeyPress::character("w")
        .modifiers(keyboard::Modifiers::COMMAND)
        .event();
    let mut panel = observe(
        app.pane_inspector_panel(card, 300.0, true, InspectorLayout::Docked),
        trace,
    );
    let renderer = super::super::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(300.0, 600.0));
    let mut tree = Tree::new(&panel);
    let node = panel.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, viewport.size()),
    );
    panel.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut focusable::focus::<()>(app.pane_inspector_toggle_id(card)),
    );
    panel.as_widget_mut().update(
        &mut tree,
        &iced::Event::Keyboard(chord.clone()),
        Layout::new(&node),
        iced::mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &viewport,
    );
    assert_eq!(trace.keyboard(&chord), KeyboardPlace::InspectorControl);
}

#[test]
fn escape_in_overlay_inspector_clears_files_filter_before_closing_overlay() {
    use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};

    let narrow = iced::Size::new(600.0, 800.0);
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.context_sections.workspace_view = context_sections::WorkspaceView::Files;
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    let resize = |app: &mut Cagents, width: f32| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(width),
        }));
    };
    let escape = iced::Event::Keyboard(keyboard::Event::KeyPressed {
        modified_key: Key::Named(Named::Escape),
        key: Key::Named(Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let mut cache = cosmic::iced::runtime::user_interface::Cache::new();

    resize(&mut app, 1200.0);
    app.open_pane_inspector_now(card);
    resize(&mut app, narrow.width);
    drop(pane_keyboard(
        &app,
        card,
        narrow,
        &mut cache,
        Task::none(),
        &[],
    ));
    drop(app.update(Message::TogglePaneInspector(card)));
    app.settle_pane_inspectors();
    assert_eq!(
        app.pane_inspector_layout(card),
        Some(InspectorLayout::Overlay)
    );

    drop(app.update(Message::InspectorSidebar(
        card,
        SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: "main".into(),
        },
    )));
    let filter_id = sidebar::files_filter_focus_id_for(sidebar::PanelScope::Pane(card), &key);
    let focus_filter = iced::widget::operation::focus(filter_id.clone()).map(cosmic::Action::App);
    let (_, focused) = pane_keyboard(&app, card, narrow, &mut cache, focus_filter, &[]);
    assert_eq!(focused, Some(filter_id.clone()));

    // First Escape clears the non-empty filter, keeps focus there, and leaves
    // the overlay inspector open.
    let (messages, focused) = pane_keyboard(
        &app,
        card,
        narrow,
        &mut cache,
        Task::none(),
        std::slice::from_ref(&escape),
    );
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::ClosePaneInspector(_))),
        "first Escape must clear the filter before closing the overlay: {messages:?}"
    );
    let clear = messages
        .into_iter()
        .find(|message| {
            matches!(
                message,
                Message::InspectorSidebar(id, SidebarAction::FilesQueryChanged { query, .. })
                    if *id == card && query.is_empty()
            )
        })
        .expect("Escape clears the non-empty Files filter");
    assert_eq!(focused, Some(filter_id));

    drop(app.update(clear));
    assert!(app.sidebar_state.files_query().is_empty());

    // Second Escape on the now-empty filter closes the overlay inspector.
    let (messages, _) = pane_keyboard(
        &app,
        card,
        narrow,
        &mut cache,
        Task::none(),
        std::slice::from_ref(&escape),
    );
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::ClosePaneInspector(id) if *id == card)),
        "Escape on an empty filter closes the overlay: {messages:?}"
    );
}

/// Fetching from a menu brings an arrow to pull with, before the menu in its
/// row. The menu's button, which has the keyboard, keeps it: in the card's
/// bar, and in the header a checkout the card doesn't name has of its own,
/// which has that menu at every width.
#[test]
fn a_menus_button_keeps_the_keyboard_as_an_arrow_appears_before_it() {
    use crate::sidebar::{SourceControlModel, test_support};
    use cosmic::iced::runtime::user_interface::Cache;

    for (directory, width) in [
        ("/repo/main", 1400.0),
        ("/elsewhere/scratch", 1400.0),
        ("/elsewhere/scratch", 1000.0),
        ("/elsewhere/scratch", 800.0),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.sidebar_model = test_support::panel_model();
        app.sidebar_state = test_support::panel_state(&app.sidebar_model);
        let card = app.workspace.focused().unwrap();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!("the test app's pane is a terminal")
        };
        session.launch.working_directory = directory.into();
        let size = iced::Size::new(width, 800.0);
        drop(app.workspace.resize_viewport(width));
        app.open_pane_inspector_now(card);
        app.sync_pane_inspectors();
        let menu = if app.workspace_heads(card) {
            Menu::Inspector(card)
        } else {
            Menu::Checkout(card)
        };
        assert_eq!(
            menu == Menu::Inspector(card),
            directory == "/repo/main",
            "{directory}"
        );
        let compared = |behind: u64| {
            let mut snapshot = test_support::snapshot();
            snapshot.status.tracking = crate::repository::TrackingState::Compared {
                upstream: "refs/remotes/origin/main".into(),
                ahead: 0,
                behind,
            };
            Some(SourceControlModel::ready(
                test_support::main_key(),
                &snapshot,
            ))
        };
        let arrow = crate::sidebar::pull_focus_id(
            crate::sidebar::PanelScope::Pane(card),
            &test_support::main_key(),
        );
        let drawn = |app: &Cagents| {
            panel_and_controls(app, card, size)
                .1
                .into_iter()
                .any(|(id, _)| id.as_ref() == Some(&arrow))
        };
        let mut cache = Cache::new();

        app.sidebar_model.source_control = compared(0);
        assert!(!drawn(&app), "{directory} at {width}");
        let focus = iced::widget::operation::focus(menu.opener()).map(cosmic::Action::App);
        let (_, focused) = pane_keyboard(&app, card, size, &mut cache, focus, &[]);
        assert_eq!(focused, Some(menu.opener()), "{directory} at {width}");

        app.sidebar_model.source_control = compared(3);
        assert!(drawn(&app), "{directory} at {width}");
        let (_, focused) = pane_keyboard(&app, card, size, &mut cache, Task::none(), &[]);
        assert_eq!(focused, Some(menu.opener()), "{directory} at {width}");
    }
}

/// Amending from the menu goes on in the commit message, and leaving a
/// search shows what it took the place of.
#[test]
fn a_menus_command_and_a_search_lead_where_the_reader_was_going() {
    use super::super::{inspector_toolbar::Action, tests::task_focuses};
    use crate::sidebar::{PanelScope, SidebarAction, test_support};
    use context_sections::WorkspaceView;

    let (mut app, card) = worktree_app();
    drop(app.workspace.resize_viewport(1400.0));
    app.open_pane_inspector_now(card);
    let key = test_support::fix_key();
    let press = |app: &mut Cagents, action| app.update(Message::InspectorToolbar(action));
    drop(press(&mut app, Action::Menu(Menu::Inspector(card))));
    let task = press(
        &mut app,
        Action::Command {
            card,
            action: SidebarAction::AmendChanged {
                key: key.clone(),
                amend: true,
            },
        },
    );
    assert_eq!(app.pane_inspectors.menu(), None);
    let message = crate::sidebar::commit_message_focus_id_for(PanelScope::Pane(card), &key);
    assert_eq!(task_focuses(task, &message), (true, false));

    for view in [WorkspaceView::Files, WorkspaceView::SourceControl] {
        let section = |app: &mut Cagents, action| drop(app.update(Message::ContextSection(action)));
        section(&mut app, context_sections::Action::ShowIn { card, view });
        section(&mut app, context_sections::Action::ToggleSearch(card));
        assert_eq!(app.workspace_view_for(card), WorkspaceView::Search);
        section(&mut app, context_sections::Action::ToggleSearch(card));
        assert_eq!(app.workspace_view_for(card), view);
    }
}

/// The narrowest inspector's bar has room for what may appear in it, as its
/// menu has the file manager.
#[test]
fn the_narrowest_inspectors_bar_fits_everything_in_it() {
    use super::super::inspector_toolbar::{Kind, action_id};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.settings.inspector_width = design::INSPECTOR_MIN_WIDTH;
    let size = iced::Size::new(1400.0, 800.0);
    drop(app.workspace.resize_viewport(size.width));
    app.open_pane_inspector_now(card);
    let (panel, controls) = panel_and_controls(&app, card, size);
    assert!(panel.width <= design::INSPECTOR_MIN_WIDTH, "{panel:?}");
    let has = |id: widget::Id| {
        controls
            .iter()
            .any(|(control, _)| control.as_ref() == Some(&id))
    };
    assert!(has(action_id(card, Kind::OpenInEditor)));
    assert!(!has(action_id(card, Kind::ShowFiles)));
    assert!(has(Menu::Inspector(card).opener()));
}
