//! Each pane's own inspector, docked on the pane's trailing edge.
//!
//! A pane opens and closes its inspector independently of every other pane.
//! Closed, the pane keeps only the toggle, floating over its content's
//! top-right corner, so it takes no row of its own. Open, the inspector docks
//! beside the pane's content, unless the pane is too narrow for both: such a
//! pane closes its inspector by itself, and one reopened there covers the
//! pane's content instead of squeezing it. A pane closed only for being too
//! narrow remembers that its inspector was open, so the inspector comes back
//! when the pane widens and a restart in a smaller window loses nothing.
//! Until then, the pane gives its content its full width and shows only the
//! toggle, which shows the inspector over the content without changing that
//! choice; Escape or the shortcut defers it again, and the toggle closes it.
//!
//! The window binds source control and files to one worktree at a time, so
//! only one open inspector draws them: the focused pane's, or, while the
//! focused pane's inspector is closed, the last one that drew them. Every
//! other open inspector counts its own changes and offers to show them.
//!
//! Only a pane whose work belongs to a worktree has an inspector; see
//! [`offers_inspector`].

use super::*;

/// The header control that shows or hides every pane's inspector.
pub(super) const ALL_INSPECTORS_CONTROL_ID: &str = "inspectors.all";

/// The narrowest a pane's content may become beside its docked inspector.
/// A pane narrower than this and the inspector together closes it.
pub(super) const PANE_CONTENT_MIN_WIDTH: f32 = 360.0;

/// The gap between the inspector's card and the edges of the pane it floats
/// in.
pub(super) const CARD_GAP: f32 = space::S;

/// The space inside the inspector's card around its toolbar, so its
/// controls sit concentric with the card's corners.
pub(super) const CARD_PADDING: f32 = space::XS;

/// The gap between the floating toggle and the top of the pane's content:
/// where the toggle sits in the open card's toolbar, so opening the
/// inspector leaves it in place.
pub(super) const TOGGLE_INSET: f32 = CARD_GAP + CARD_PADDING;

/// Content stops a standard gap before the floating toggle's leading edge,
/// wherever the pane puts it.
pub(super) const TOGGLE_CLEARANCE: f32 = TOGGLE_INSET + design::PRIMARY_CONTROL_SIZE + space::S;

/// Whether a pane of `kind` can have an inspector.
///
/// The inspector shows a pane's work: its conversation's pull requests, the
/// worktree's changes and files, an editor's language-server results. A
/// terminal, chat or editor names its worktree. A browser names none: it
/// shows the worktree a worktree's or channel's workspace is scoped to, so it
/// has an inspector only there; see [`Cagents::inspector_availability`].
///
/// A pull request pane reviews someone's branch with its own list, summary
/// and changed files, so a checkout's changes and files beside it would
/// describe a different branch from the one under review. An application
/// page - Settings, Accounts, Automations, the Work board of every worktree -
/// belongs to no worktree, so its inspector could only show whichever
/// worktree the window last bound, which has nothing to do with the page.
pub(super) fn offers_inspector(kind: &CardKind) -> bool {
    match kind {
        CardKind::Terminal(_)
        | CardKind::Chat(_)
        | CardKind::Browser(_)
        | CardKind::Repository(_) => true,
        CardKind::PullRequests(_)
        | CardKind::Settings
        | CardKind::Accounts
        | CardKind::Automations
        | CardKind::Work => false,
    }
}

/// Whether a pane has an inspector where the window shows it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    /// The pane's kind has no inspector, so none is ever opened or restored.
    Never,
    /// The pane has an inspector, but nothing to show in it here, as a
    /// browser in the unscoped home strip: an inspector left open waits,
    /// hidden, for the pane to be somewhere it has something to show.
    Unavailable,
    Available,
}

/// One pane's inspector.
#[derive(Debug, Clone, Copy, Default)]
struct PaneState {
    /// Whether the inspector is open: as the user left it, or, until they
    /// open or close it, as the default says.
    open: bool,
    /// Whether the user opened or closed it, so `open` is their choice and
    /// the default no longer applies. This is what is saved.
    chosen: bool,
    /// Open, but closed for now because the pane is too narrow for it.
    narrowed: bool,
    /// Open, but hidden for now because it has nothing to show here.
    unavailable: bool,
    transition: Option<InspectorTransition>,
    /// Opened while the pane was too narrow for it, so it covers the pane's
    /// content, and narrowness does not close it again.
    opened_narrow: bool,
    /// Over the content of a pane too narrow to dock it, shown while it
    /// was open but deferred, so putting it away defers it again rather
    /// than closing it.
    expanded: bool,
    /// Per-pane Files/Source control view override; `None` follows the
    /// window's saved `context_sections.workspace_view`.
    workspace_view: Option<context_sections::WorkspaceView>,
}

impl PaneState {
    /// Whether the inspector is open on screen.
    fn shown(&self) -> bool {
        self.open && !self.narrowed && !self.unavailable
    }

    /// Whether the inspector is open by choice in a pane too narrow to dock
    /// it: deferred until the pane widens, or expanded over the content
    /// meanwhile.
    fn deferred(&self) -> bool {
        self.open && !self.unavailable && (self.narrowed || self.expanded)
    }
}

/// The panes whose inspectors the user opened or closed, as a window view
/// saves them. Every other pane follows the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Choices {
    pub(super) opened: Vec<CardId>,
    pub(super) closed: Vec<CardId>,
}

/// Every pane's inspector, and which of them draws source control.
#[derive(Debug, Default)]
pub(super) struct PaneInspectors {
    panes: HashMap<CardId, PaneState>,
    /// What the user chose for panes this window has not seen yet: those
    /// saved, as a workspace restored after the window view brings them, and
    /// copies of panes whose inspectors the user opened or closed.
    restored: HashMap<CardId, bool>,
    /// Whether a pane the user has not opened or closed an inspector in has
    /// it open.
    open_by_default: bool,
    /// A window saved before inspectors were per pane, with its one
    /// inspector open: the first pane focused opens it.
    legacy_open: bool,
    /// The pane whose inspector draws the window's source control and files.
    source_control: Option<CardId>,
    /// Every pane that may be narrowed, hidden or opened narrow: at least
    /// each one with any of those set. Only these, the strip's panes and the
    /// panes whose kind is an exception can change those flags, so an
    /// incremental sync looks at them alone.
    constrained: HashSet<CardId>,
    /// The window's cards, in order, as the last incremental sync admitted
    /// them.
    known: Vec<CardId>,
    /// The cards whose inspectors are not simply available, as the last
    /// incremental sync found them: the few application pages and browsers.
    exceptions: Vec<(CardId, Availability)>,
    /// What the last incremental sync caught up with, until the inspectors
    /// themselves change.
    synced: Option<Synced>,
    /// The pane whose overlay stepped aside for a file opened from it, so
    /// its content, not its toggle, takes the keyboard once the slide ends.
    uncovered: Option<CardId>,
}

/// What an incremental sync of the inspectors depends on besides the durable
/// cards. Equal inputs over the same durable cards leave every pane's state
/// as it was; only the pane drawing source control is chosen again, from the
/// panes on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SyncInputs {
    pub(super) focused: Option<CardId>,
    /// Whether a browser has a worktree to show: the window is scoped.
    pub(super) browsers_available: bool,
    /// The strip's geometry, which says how wide each pane is.
    pub(super) geometry: u64,
}

#[derive(Debug)]
struct Synced {
    /// The durable workspace the cards came from. Copy-on-write gives every
    /// changed workspace a new address: while this weak reference lives,
    /// `Arc::make_mut` moves the value rather than changing it in place, and
    /// the old allocation cannot be reused. A change made through
    /// `Arc::get_mut` would fail while it lives instead.
    cards: std::sync::Weak<WorkspaceState>,
    inputs: SyncInputs,
}

impl PaneInspectors {
    /// Every pane's inspector state, in a stable order, for the projection
    /// check.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "panes {} restored {} default {} legacy {} source control {:?}",
            super::projection_oracle::sorted_entries(&self.panes),
            super::projection_oracle::sorted_entries(&self.restored),
            self.open_by_default,
            self.legacy_open,
            self.source_control,
        )
    }

    /// What a window view saved before it kept [`Choices`]: the panes whose
    /// inspectors the user opened, or, from a window saved before they were
    /// per pane, whether its one inspector was. Inspectors were closed until
    /// opened then, so a pane missing from `open` was never closed by choice.
    pub(super) fn restore(open: Option<Vec<CardId>>, legacy_open: bool) -> Self {
        match open {
            Some(open) => Self {
                restored: open.into_iter().map(|card| (card, true)).collect(),
                ..Self::default()
            },
            None => Self {
                legacy_open,
                ..Self::default()
            },
        }
    }

    /// The inspectors the user opened or closed, as a window view saved them.
    pub(super) fn restore_choices(choices: Choices) -> Self {
        let closed = choices.closed.into_iter().map(|card| (card, false));
        Self {
            // A pane in both lists, which `choices` never writes, counts
            // as opened.
            restored: closed
                .chain(choices.opened.into_iter().map(|card| (card, true)))
                .collect(),
            ..Self::default()
        }
    }

    /// Opens the inspector of every pane the user has not opened or closed
    /// one in, or keeps them closed.
    pub(super) fn with_default(mut self, open: bool) -> Self {
        self.open_by_default = open;
        self
    }

    /// Opens or closes, at once, the inspector of every pane the user has not
    /// opened or closed one in, as `open` says, except in the panes
    /// `availability` says never have one.
    pub(super) fn set_open_by_default(
        &mut self,
        open: bool,
        availability: impl Fn(CardId) -> Availability,
    ) {
        if self.open_by_default == open {
            return;
        }
        self.open_by_default = open;
        for (card, pane) in &mut self.panes {
            if pane.chosen || availability(*card) == Availability::Never {
                continue;
            }
            *pane = PaneState {
                open,
                ..PaneState::default()
            };
        }
        self.synced = None;
    }

    /// The panes to save as open, in a stable order, among the cards `known`
    /// says still exist and can have an inspector: what a version that saves
    /// no [`Choices`] reads back. Only those the user opened: that version
    /// reads every pane listed as opened by choice.
    pub(super) fn saved(&self, known: impl Fn(CardId) -> bool) -> Vec<CardId> {
        let mut open: Vec<CardId> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.open && pane.chosen)
            .map(|(card, _)| *card)
            .chain(
                self.restored
                    .iter()
                    .filter(|(_, open)| **open)
                    .map(|(card, _)| *card),
            )
            .filter(|card| known(*card))
            .collect();
        open.sort_unstable();
        open.dedup();
        open
    }

    /// The inspectors the user opened or closed, in a stable order, among the
    /// cards `known` says still exist and can have an inspector.
    pub(super) fn choices(&self, known: impl Fn(CardId) -> bool) -> Choices {
        let mut choices = Choices::default();
        let chosen = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.chosen)
            .map(|(card, pane)| (*card, pane.open))
            .chain(self.restored.iter().map(|(card, open)| (*card, *open)));
        for (card, open) in chosen {
            if known(card) {
                if open {
                    choices.opened.push(card);
                } else {
                    choices.closed.push(card);
                }
            }
        }
        for list in [&mut choices.opened, &mut choices.closed] {
            list.sort_unstable();
            list.dedup();
        }
        choices
    }

    /// Starts `copy`, a pane split from `source`, with `source`'s inspector
    /// as the user left it, or, if they never opened or closed it, as the
    /// default says.
    pub(super) fn inherit(&mut self, source: CardId, copy: CardId) {
        let choice = match self.panes.get(&source) {
            Some(pane) => pane.chosen.then_some(pane.open),
            None => self.restored.get(&source).copied(),
        };
        if let Some(open) = choice {
            self.restored.insert(copy, open);
            self.synced = None;
        }
    }

    /// Whether the pane's inspector is open on screen.
    pub(super) fn is_open(&self, card: CardId) -> bool {
        self.panes.get(&card).is_some_and(PaneState::shown)
    }

    /// Whether the pane draws its inspector: open, or closing.
    pub(super) fn is_visible(&self, card: CardId) -> bool {
        self.panes
            .get(&card)
            .is_some_and(|pane| pane.shown() || pane.transition.is_some())
    }

    #[cfg(test)]
    pub(super) fn visible(&self) -> impl Iterator<Item = CardId> + '_ {
        self.panes
            .iter()
            .filter(|(_, pane)| pane.shown() || pane.transition.is_some())
            .map(|(card, _)| *card)
    }

    /// Whether the pane's inspector is open but deferred for want of room;
    /// see [`PaneState::deferred`]. Read from the state the last sync left,
    /// so a frame never measures a pane to draw it.
    pub(super) fn is_deferred(&self, card: CardId) -> bool {
        self.panes.get(&card).is_some_and(PaneState::deferred)
    }

    /// Whether the pane's inspector covers its content because it was shown
    /// while deferred, rather than because it was opened there.
    pub(super) fn is_expanded(&self, card: CardId) -> bool {
        self.panes.get(&card).is_some_and(|pane| pane.expanded)
    }

    pub(super) fn opened_narrow(&self, card: CardId) -> bool {
        self.panes.get(&card).is_some_and(|pane| pane.opened_narrow)
    }

    pub(super) fn is_animating(&self) -> bool {
        self.panes.values().any(|pane| pane.transition.is_some())
    }

    /// How far open the pane's inspector is drawn at `frame`.
    pub(super) fn progress(&self, card: CardId, frame: Option<Instant>) -> f32 {
        let Some(pane) = self.panes.get(&card) else {
            return 0.0;
        };
        pane.transition
            .map_or(if pane.shown() { 1.0 } else { 0.0 }, |transition| {
                transition.progress(frame.unwrap_or(transition.started_at))
            })
    }

    /// Opens or closes the pane's inspector, sliding from where it is drawn
    /// now. Returns whether anything changed.
    pub(super) fn set_open(
        &mut self,
        card: CardId,
        open: bool,
        narrow: bool,
        frame: Option<Instant>,
        now: Instant,
    ) -> bool {
        let from = self.progress(card, frame);
        self.uncovered = None;
        let pane = self.panes.entry(card).or_default();
        self.restored.remove(&card);
        if pane.shown() == open {
            return false;
        }
        pane.open = open;
        pane.chosen = true;
        pane.narrowed = false;
        pane.expanded = false;
        if open {
            pane.opened_narrow = narrow;
        }
        self.constrained.insert(card);
        self.synced = None;
        // Closing keeps its mounting mode until the panel has slid away.
        pane.transition = Some(InspectorTransition {
            started_at: now,
            from,
            to: if open { 1.0 } else { 0.0 },
        });
        true
    }

    /// Whether the pane keeps its inspector open: shown, or deferred for
    /// want of room.
    pub(super) fn keeps_open(&self, card: CardId) -> bool {
        self.panes
            .get(&card)
            .is_some_and(|pane| pane.open && !pane.unavailable)
    }

    /// Opens or closes, at once, the inspector of every pane in `cards`,
    /// each with whether it is too narrow to dock one, as the user's choice
    /// for each, as [`Self::set_open`] makes it for one.
    ///
    /// Closing takes every inspector away, a deferred one or one expanded
    /// over its pane's content included, each sliding from where it is
    /// drawn now. Opening docks the inspector of a pane wide enough for it,
    /// and defers a narrower pane's rather than covering its content:
    /// opening every pane's at once must never hide every pane's work.
    /// Returns whether anything changed.
    pub(super) fn set_all_open(
        &mut self,
        cards: impl IntoIterator<Item = (CardId, bool)>,
        open: bool,
        frame: Option<Instant>,
        now: Instant,
    ) -> bool {
        let mut changed = false;
        for (card, narrow) in cards {
            let from = self.progress(card, frame);
            let restored = self.restored.remove(&card);
            let pane = self.panes.entry(card).or_default();
            if pane.chosen && pane.open == open && restored.is_none() {
                continue;
            }
            changed = true;
            pane.chosen = true;
            if pane.open == open {
                continue;
            }
            pane.open = open;
            pane.expanded = false;
            if open && narrow {
                // Deferred, as an open inspector the pane has no room for.
                // An overlay still sliding away keeps covering the content,
                // as a collapsing one does, until `advance` lets go of it.
                pane.narrowed = true;
                pane.transition = (from > 0.0).then_some(InspectorTransition {
                    started_at: now,
                    from,
                    to: 0.0,
                });
                if pane.transition.is_none() {
                    pane.opened_narrow = false;
                }
            } else if open {
                pane.narrowed = false;
                pane.opened_narrow = false;
                pane.transition = Some(InspectorTransition {
                    started_at: now,
                    from,
                    to: 1.0,
                });
            } else {
                pane.narrowed = false;
                // An overlay keeps covering the content while it slides
                // away; `advance` then lets go of it.
                pane.transition = (from > 0.0).then_some(InspectorTransition {
                    started_at: now,
                    from,
                    to: 0.0,
                });
                if pane.transition.is_none() {
                    pane.opened_narrow = false;
                }
            }
            self.constrained.insert(card);
        }
        if changed {
            self.synced = None;
        }
        changed
    }

    /// Expands a pane's deferred inspector over its content, sliding from
    /// where it is drawn now. The pane's open or closed choice stays as it
    /// was, so widening the pane docks the inspector as before. Returns
    /// whether anything changed.
    pub(super) fn expand(&mut self, card: CardId, frame: Option<Instant>, now: Instant) -> bool {
        self.uncovered = None;
        let from = self.progress(card, frame);
        let Some(pane) = self.panes.get_mut(&card) else {
            return false;
        };
        if !pane.deferred() || pane.shown() {
            return false;
        }
        pane.narrowed = false;
        pane.opened_narrow = true;
        pane.expanded = true;
        pane.transition = Some(InspectorTransition {
            started_at: now,
            from,
            to: 1.0,
        });
        self.constrained.insert(card);
        self.synced = None;
        true
    }

    /// Defers again an inspector expanded over a narrow pane's content,
    /// sliding from where it is drawn now. It stays open, as it was before
    /// it was expanded; one opened over the content from a closed pane is
    /// not collapsed, as Escape closes it again instead. Returns whether
    /// anything changed.
    pub(super) fn collapse(&mut self, card: CardId, frame: Option<Instant>, now: Instant) -> bool {
        self.uncovered = None;
        let from = self.progress(card, frame);
        let Some(pane) = self.panes.get_mut(&card) else {
            return false;
        };
        if !pane.shown() || !pane.opened_narrow || !pane.expanded {
            return false;
        }
        // Covering the content until the slide ends, as a closing overlay
        // does; `advance` then lets it dock again once the pane widens.
        pane.narrowed = true;
        pane.transition = Some(InspectorTransition {
            started_at: now,
            from,
            to: 0.0,
        });
        self.constrained.insert(card);
        self.synced = None;
        true
    }

    /// Defers a narrow pane's overlay inspector after a file or change is
    /// picked from it, so the opened content shows without marking the
    /// inspector closed by choice. Pressing the toggle expands it again while
    /// narrow, and widening the pane docks it back automatically.
    pub(super) fn defer_narrow(
        &mut self,
        card: CardId,
        frame: Option<Instant>,
        now: Instant,
    ) -> bool {
        self.uncovered = None;
        let from = self.progress(card, frame);
        let Some(pane) = self.panes.get_mut(&card) else {
            return false;
        };
        if !pane.shown() || !pane.opened_narrow {
            return false;
        }
        pane.narrowed = true;
        pane.transition = Some(InspectorTransition {
            started_at: now,
            from,
            to: 0.0,
        });
        self.constrained.insert(card);
        self.synced = None;
        true
    }

    /// Per-pane workspace view override, if this pane chose one of its own.
    pub(super) fn workspace_view(&self, card: CardId) -> Option<context_sections::WorkspaceView> {
        self.panes.get(&card).and_then(|pane| pane.workspace_view)
    }

    /// Sets this pane's own workspace view without altering other panes or
    /// the window's saved default.
    pub(super) fn set_workspace_view(
        &mut self,
        card: CardId,
        view: context_sections::WorkspaceView,
    ) {
        self.panes.entry(card).or_default().workspace_view = Some(view);
    }

    /// Clears a pane's per-pane workspace view override so it follows the
    /// window's saved default again.
    pub(super) fn clear_workspace_view(&mut self, card: CardId) {
        if let Some(pane) = self.panes.get_mut(&card) {
            pane.workspace_view = None;
        }
    }

    /// Ends every slide that is complete at `now`; returns whether any did.
    pub(super) fn advance(&mut self, now: Instant) -> bool {
        let mut finished = false;
        for pane in self.panes.values_mut() {
            if pane
                .transition
                .is_some_and(|transition| transition.is_complete(now))
            {
                pane.transition = None;
                if !pane.open || pane.narrowed {
                    pane.opened_narrow = false;
                    pane.expanded = false;
                }
                finished = true;
            }
        }
        // Only the slides changed, and the pane drawing source control is
        // chosen on every sync, so the sync's inputs still hold.
        finished
    }

    pub(super) fn source_control(&self) -> Option<CardId> {
        self.source_control
    }

    /// Catches the inspectors up with the workspace: a pane seen for the
    /// first time opens as it was saved, or as the pane it was split from
    /// was; an open pane `narrow` says is too narrow closes until it widens,
    /// unless it was opened there; and source control follows the focused
    /// pane's open inspector,
    /// or stays with the one that last drew it, else goes to the first
    /// open one on screen. `cards` is every pane in the window, `focused`
    /// the focused one, `availability` says which have an inspector here,
    /// and `on_screen` says which the strip shows.
    ///
    /// A pane whose kind has no inspector restores none: whatever was saved
    /// open for it is dropped, and a legacy window focused on one forgets its
    /// one inspector rather than opening it on some later pane. An open
    /// inspector with nothing to show here is hidden at once, and comes back
    /// when it has.
    ///
    /// This visits every pane. [`Self::sync_incremental`] reaches the same
    /// state visiting only what its inputs say may have changed.
    #[cfg(test)]
    pub(super) fn sync(
        &mut self,
        cards: &[CardId],
        focused: Option<CardId>,
        availability: impl Fn(CardId) -> Availability,
        narrow: impl Fn(CardId) -> bool,
        on_screen: impl Fn(CardId) -> bool,
    ) {
        self.synced = None;
        self.admit(cards, focused, &availability);
        let panes: Vec<CardId> = self.panes.keys().copied().collect();
        self.constrain(panes, &availability, &narrow);
        self.forget_closed(cards);
        self.follow_focus(focused, &on_screen, |shown| {
            cards.iter().copied().find(|card| shown(*card))
        });
    }

    /// [`Self::sync`] for a window whose durable workspace is `source`,
    /// visiting only what may have changed since the last call.
    ///
    /// `cards` lists the window's cards and what each has, and is read only
    /// when `source` or whether browsers are available has changed. Every
    /// other input is in `inputs`: while they and `source` hold, no pane's
    /// state can change, and only the pane drawing source control is chosen
    /// again. When they change, only the panes `strip` lists, the
    /// exceptions among `cards` and the panes already constrained can be
    /// narrowed or hidden: a pane outside the strip has no width. `mounted`
    /// lists at least the panes `on_screen` accepts, and `index` gives a
    /// card's place among `cards`.
    pub(super) fn sync_incremental<I: IntoIterator<Item = CardId>>(
        &mut self,
        source: &Arc<WorkspaceState>,
        inputs: SyncInputs,
        cards: impl FnOnce() -> Vec<(CardId, Availability)>,
        strip: impl FnOnce() -> I,
        narrow: impl Fn(CardId) -> bool,
        mounted: impl Iterator<Item = CardId>,
        on_screen: impl Fn(CardId) -> bool,
        index: impl Fn(CardId) -> Option<usize>,
    ) {
        let synced = self.synced.as_ref();
        let cards_changed = synced.is_none_or(|synced| {
            synced.cards.as_ptr() != Arc::as_ptr(source)
                || synced.inputs.browsers_available != inputs.browsers_available
        });
        let changed = cards_changed || synced.is_none_or(|synced| synced.inputs != inputs);
        if changed {
            let mut admitted = Vec::new();
            if cards_changed {
                let cards = cards();
                self.exceptions.clear();
                self.exceptions.extend(
                    cards
                        .iter()
                        .copied()
                        .filter(|(_, availability)| *availability != Availability::Available),
                );
                if !self
                    .known
                    .iter()
                    .copied()
                    .eq(cards.iter().map(|(card, _)| *card))
                {
                    self.known.clear();
                    self.known.extend(cards.iter().map(|(card, _)| *card));
                    admitted.clone_from(&self.known);
                }
            }
            let exceptions = std::mem::take(&mut self.exceptions);
            let availability = |card: CardId| {
                exceptions
                    .iter()
                    .find(|(id, _)| *id == card)
                    .map_or(Availability::Available, |(_, availability)| *availability)
            };
            // Unchanged cards hold no pane this has not seen, so only the
            // legacy inspector's focus is settled.
            self.admit(&admitted, inputs.focused, &availability);
            let candidates: Vec<CardId> = strip()
                .into_iter()
                .chain(exceptions.iter().map(|(card, _)| *card))
                .chain(self.constrained.iter().copied())
                .collect();
            self.constrain(candidates, &availability, &narrow);
            if cards_changed {
                let known = std::mem::take(&mut self.known);
                self.forget_closed(&known);
                self.known = known;
            }
            self.exceptions = exceptions;
            self.synced = Some(Synced {
                cards: Arc::downgrade(source),
                inputs,
            });
        }
        // The panes on screen are few, and the first open one among the
        // window's cards is the one with the lowest place there.
        self.follow_focus(inputs.focused, &on_screen, |shown| {
            mounted
                .filter(|card| shown(*card))
                .filter_map(|card| Some((index(card)?, card)))
                .min()
                .map(|(_, card)| card)
        });
    }

    /// Opens each of `cards` this has not seen as it was saved, and settles
    /// a legacy window's one inspector on the focused pane.
    fn admit(
        &mut self,
        cards: &[CardId],
        focused: Option<CardId>,
        availability: &dyn Fn(CardId) -> Availability,
    ) {
        if self.legacy_open && focused.is_some_and(|card| availability(card) == Availability::Never)
        {
            self.legacy_open = false;
        }
        for card in cards {
            if self.panes.contains_key(card) {
                continue;
            }
            let legacy = self.legacy_open && Some(*card) == focused;
            if legacy {
                self.legacy_open = false;
            }
            let choice = self
                .restored
                .remove(card)
                .or(legacy.then_some(true))
                .filter(|_| availability(*card) != Availability::Never);
            self.panes.insert(
                *card,
                PaneState {
                    open: choice.unwrap_or(
                        self.open_by_default && availability(*card) != Availability::Never,
                    ),
                    chosen: choice.is_some(),
                    ..PaneState::default()
                },
            );
        }
        // A legacy window whose focused pane was already known.
        if self.legacy_open
            && let Some(focused) = focused
            && let Some(pane) = self.panes.get_mut(&focused)
        {
            pane.open = true;
            pane.chosen = true;
            self.legacy_open = false;
        }
    }

    /// Hides each open pane among `candidates` that has nothing to show here,
    /// and closes, until it widens, each that `narrow` says is too narrow,
    /// unless it was opened there. Only open inspectors care whether they
    /// have anything to show and how wide their panes are.
    fn constrain(
        &mut self,
        candidates: impl IntoIterator<Item = CardId>,
        availability: &dyn Fn(CardId) -> Availability,
        narrow: &dyn Fn(CardId) -> bool,
    ) {
        for card in candidates {
            let Some(pane) = self.panes.get_mut(&card) else {
                self.constrained.remove(&card);
                continue;
            };
            if !pane.open {
                continue;
            }
            let unavailable = availability(card) == Availability::Unavailable;
            if unavailable && !pane.unavailable {
                // At once, without a slide.
                pane.transition = None;
            }
            pane.unavailable = unavailable;
            if !narrow(card) {
                pane.narrowed = false;
                pane.opened_narrow = false;
                pane.expanded = false;
                // An overlay collapsing as the pane widens docks the
                // inspector at once rather than sliding it shut and back
                // open.
                if pane
                    .transition
                    .is_some_and(|transition| transition.to < 1.0)
                {
                    pane.transition = None;
                }
            } else if !pane.opened_narrow && !pane.narrowed {
                // At once, without a slide.
                pane.narrowed = true;
                pane.transition = None;
            }
            if pane.unavailable || pane.narrowed || pane.opened_narrow {
                self.constrained.insert(card);
            } else {
                self.constrained.remove(&card);
            }
        }
    }

    /// Drops the panes closed for good, here or in another window. Every
    /// pane in `cards` is known by now, so any more are gone.
    fn forget_closed(&mut self, cards: &[CardId]) {
        if !cards.is_empty() && self.panes.len() > cards.len() {
            let present: HashSet<CardId> = cards.iter().copied().collect();
            self.panes.retain(|card, _| present.contains(card));
            self.constrained.retain(|card| present.contains(card));
        }
    }

    /// Source control follows the focused pane's open inspector, or stays
    /// with the one that last drew it while that is on screen, else goes to
    /// the open inspector on screen that `first` finds among those `shown`.
    fn follow_focus(
        &mut self,
        focused: Option<CardId>,
        on_screen: &dyn Fn(CardId) -> bool,
        first: impl FnOnce(&dyn Fn(CardId) -> bool) -> Option<CardId>,
    ) {
        self.source_control = match focused {
            Some(focused) if self.is_visible(focused) => Some(focused),
            _ => {
                let shown = |card: CardId| self.is_visible(card) && on_screen(card);
                self.source_control
                    .filter(|card| shown(*card))
                    .or_else(|| first(&shown))
            }
        };
    }
}

/// What a pane whose inspector is closed draws of it: the toggle floating
/// over its content's top-right corner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClosedInspectorProps {
    id: widget::Id,
    trailing_gap_bits: u32,
}

pub(super) fn pane_inspector_toggle_view(
    card: CardId,
    id: widget::Id,
    open: bool,
    toggle_shortcut: Option<&str>,
    modal_open: bool,
) -> Element<'static, Message> {
    let label = crate::interaction::RichTip::new(
        workspace_widget::shortcut_descriptor(workspace_widget::GlobalShortcut::ToggleInspector)
            .label,
    )
    .shortcut_maybe(toggle_shortcut.map(str::to_owned));
    // A pressed toggle, as the chrome's others are: open, it takes the
    // selected fill with its glyph in the ink, keeps it while a dialog
    // disables it, and is announced as pressed.
    crate::ui_controls::icon_button(Icon::SplitPanel, label)
        .pressed(open)
        .on_press_maybe((!modal_open).then_some(Message::TogglePaneInspector(card)))
        .id(id)
        .into()
}

/// Same tree shape as [`Cagents::with_pane_inspector`] while the inspector is
/// closed (`pane_inspector_layout(card).is_none()`), returning an owned
/// `'static` element from pure props.
pub(super) fn with_closed_pane_inspector_view(
    card: CardId,
    content: Element<'static, Message>,
    props: &ClosedInspectorProps,
    toggle_shortcut: Option<&str>,
    modal_open: bool,
) -> Element<'static, Message> {
    let toggle =
        pane_inspector_toggle_view(card, props.id.clone(), false, toggle_shortcut, modal_open);
    let toggle = floating_toggle(toggle, f32::from_bits(props.trailing_gap_bits));
    let row = crate::interaction::with_inspector(content, iced::widget::Space::new().into());
    let front = crate::interaction::layer(spanning_space(), toggle);
    crate::interaction::layer(row, front)
}

/// What stands in for the splitter's layer, which sizes the layer in front
/// of it, where there is no splitter: space spanning the pane.
fn spanning_space<'a>() -> Element<'a, Message> {
    iced::widget::Space::new()
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// `toggle`, floating over the top-right corner of the pane's content, where
/// it sits in the open inspector's toolbar.
fn floating_toggle<'a>(toggle: Element<'a, Message>, trailing_gap: f32) -> Element<'a, Message> {
    widget::container(
        widget::container(toggle).class(cosmic::theme::Container::custom(floating_toggle_style)),
    )
    .padding(
        Padding::ZERO
            .top(TOGGLE_INSET)
            .right(trailing_gap + CARD_PADDING),
    )
    .align_x(Alignment::End)
    .align_y(Alignment::Start)
    .width(Length::Fill)
    .height(Length::Shrink)
    .into()
}

impl Cagents {
    /// The width a pane gives its inspector: the one width every inspector
    /// shares when docked, narrowed to leave room for content. An overlay
    /// instead occupies the whole pane, including through its closing slide.
    pub(super) fn pane_inspector_width(&self, card: CardId) -> f32 {
        if self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay)
            && let Some(width) = pane_width(&self.workspace, card)
        {
            return width;
        }
        let width = self
            .settings
            .inspector_width
            .clamp(design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_MAX_WIDTH);
        pane_width(&self.workspace, card).map_or(width, |pane| {
            width
                .min(pane - PANE_CONTENT_MIN_WIDTH)
                .max(design::INSPECTOR_MIN_WIDTH)
                .min(pane)
        })
    }

    /// Whether the pane is too narrow for its content and a docked
    /// inspector together.
    pub(super) fn pane_too_narrow(&self, card: CardId) -> bool {
        pane_too_narrow(&self.workspace, card)
    }

    /// How the pane draws its open inspector: beside its content, or, in a
    /// pane too narrow for both, over it.
    pub(super) fn pane_inspector_layout(&self, card: CardId) -> Option<InspectorLayout> {
        if !self.pane_inspectors.is_visible(card) {
            return None;
        }
        Some(
            if self.pane_inspectors.opened_narrow(card) && self.pane_too_narrow(card) {
                InspectorLayout::Overlay
            } else {
                InspectorLayout::Docked
            },
        )
    }

    pub(super) fn pane_inspector_progress(&self, card: CardId) -> f32 {
        self.pane_inspectors
            .progress(card, self.frame_clock.frame())
    }

    /// The focused pane, whose inspector the keyboard shortcut and the
    /// commands that show their results there open, if it has one.
    pub(super) fn focused_inspector_pane(&self) -> Option<CardId> {
        self.workspace
            .focused()
            .filter(|card| self.pane_has_inspector(*card))
    }

    /// Whether the pane has an inspector where the window shows it now.
    pub(super) fn inspector_availability(&self, card: CardId) -> Availability {
        self.card_state(card).map_or(Availability::Never, |card| {
            self.kind_availability(&card.kind)
        })
    }

    fn kind_availability(&self, kind: &CardKind) -> Availability {
        kind_availability(kind, self.active_workspace.is_some())
    }

    /// Whether the pane shows its inspector's toggle rather than the
    /// inspector: it has one and does not draw it. A pane whose toolbar does
    /// not end with the toggle floats it over its content, which keeps clear
    /// of it only then.
    pub(super) fn pane_shows_inspector_toggle(&self, card: CardId) -> bool {
        self.pane_has_inspector(card) && self.pane_inspector_layout(card).is_none()
    }

    /// Whether the pane has an inspector to open and show now.
    pub(super) fn pane_has_inspector(&self, card: CardId) -> bool {
        self.inspector_availability(card) == Availability::Available
    }

    /// The panes whose inspectors a window view saves as open: any the user
    /// left open, including one hidden for now, but never an application
    /// page's.
    pub(super) fn saved_open_inspectors(&self) -> Vec<CardId> {
        self.pane_inspectors
            .saved(|card| self.keep_inspector_choice(card))
    }

    /// The inspectors the user opened or closed, for a window view to save.
    pub(super) fn saved_inspector_choices(&self) -> Choices {
        self.pane_inspectors
            .choices(|card| self.keep_inspector_choice(card))
    }

    fn keep_inspector_choice(&self, card: CardId) -> bool {
        // The window can save its view before the daemon's panes arrive.
        // Keep choices still waiting to be admitted unless retirement is known.
        self.card_state(card).map_or_else(
            || {
                self.pane_inspectors.restored.contains_key(&card)
                    && !self.shared_views.closed.contains(&card)
            },
            |card| offers_inspector(&card.kind),
        )
    }

    /// Opens or closes the pane's inspector. A pane without one never opens
    /// it.
    ///
    /// The update owes the full projection for it, which syncs the
    /// inspectors and then rebinds source control to the pane drawing it,
    /// and then saves which inspectors are open; doing any of these here
    /// would only be done again there, and a save made here would hold the
    /// binding the projection replaces.
    pub(super) fn set_pane_inspector_open(&mut self, card: CardId, open: bool) -> Task<Message> {
        if open && !self.pane_has_inspector(card) {
            return Task::none();
        }
        // A deferred inspector is already open, so opening it expands it
        // without making the pane's choice, and putting it away defers it
        // again.
        if open && self.pane_inspectors.is_deferred(card) && !self.pane_inspectors.is_open(card) {
            return self.expand_pane_inspector(card);
        }
        let closing_overlay =
            !open && self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay);
        let narrow = self.pane_too_narrow(card);
        if !self.pane_inspectors.set_open(
            card,
            open,
            narrow,
            self.frame_clock.frame(),
            Instant::now(),
        ) {
            return Task::none();
        }
        self.frame_clock.reset();
        self.owe_projection(OwedProjection::full().saving_view());
        // An inspector opened over the pane's content takes the keyboard
        // from it, so typing never lands in content it hides.
        if closing_overlay
            || (open && self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay))
        {
            iced::widget::operation::focus(self.pane_inspector_toggle_id(card))
                .map(cosmic::Action::App)
        } else {
            Task::none()
        }
    }

    /// Opens or closes the pane's inspector. A deferred inspector is open
    /// but has no room, so toggling it shows it over the pane rather than
    /// closing it; toggled there, it closes for good.
    pub(super) fn toggle_pane_inspector(&mut self, card: CardId) -> Task<Message> {
        let open = !self.pane_inspectors.is_open(card);
        self.set_pane_inspector_open(card, open)
    }

    /// The panes on screen in the strip that have an inspector to show now;
    /// one hidden while it closes counts for neither the button nor the
    /// toggle.
    fn strip_inspector_panes(&self) -> impl Iterator<Item = CardId> + '_ {
        self.workspace
            .shown()
            .filter(|card| self.pane_has_inspector(*card))
    }

    /// Whether any pane in the strip keeps its inspector open, or `None`
    /// when no pane there has one.
    pub(super) fn strip_inspectors_state(&self) -> Option<bool> {
        let mut panes = self.strip_inspector_panes().peekable();
        panes.peek()?;
        Some(panes.any(|card| self.pane_inspectors.keeps_open(card)))
    }

    /// Closes the inspector of every pane in the strip if any keeps one
    /// open, and opens every one otherwise. Each pane keeps the result as
    /// its own choice, as its own toggle would make it, so toggling one pane
    /// afterwards, or a restart, finds it as this left it; panes opened
    /// later still follow the open-by-default setting.
    pub(super) fn toggle_all_pane_inspectors(&mut self) -> Task<Message> {
        let Some(any_open) = self.strip_inspectors_state() else {
            return Task::none();
        };
        let open = !any_open;
        let focused_overlay = self.workspace.focused().filter(|card| {
            !open && self.pane_inspector_layout(*card) == Some(InspectorLayout::Overlay)
        });
        let cards: Vec<(CardId, bool)> = self
            .strip_inspector_panes()
            .map(|card| (card, self.pane_too_narrow(card)))
            .collect();
        if !self
            .pane_inspectors
            .set_all_open(cards, open, self.frame_clock.frame(), Instant::now())
        {
            return Task::none();
        }
        self.frame_clock.reset();
        self.owe_projection(OwedProjection::full().saving_view());
        // The inspector covering the focused pane's content held the
        // keyboard; its toggle takes it back, as closing that one alone does.
        focused_overlay.map_or_else(Task::none, |card| {
            iced::widget::operation::focus(self.pane_inspector_toggle_id(card))
                .map(cosmic::Action::App)
        })
    }

    /// The header's control showing or hiding every pane's inspector, which
    /// shows whether any is open. None while no pane in the strip has one.
    pub(super) fn all_inspectors_control(&self) -> Option<Element<'_, Message>> {
        let open = self.strip_inspectors_state()?;
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::ToggleAllInspectors,
            &self.settings.keyboard_shortcuts,
            if open {
                "Hide all inspectors"
            } else {
                "Show all inspectors"
            },
        );
        Some(
            // The tooltip says what a press does; the name stays put while
            // the pressed state says whether any is shown.
            crate::ui_controls::icon_button(Icon::SplitPanel, label)
                .id(widget::Id::new(ALL_INSPECTORS_CONTROL_ID))
                .name("Inspectors")
                .pressed(open)
                .on_press_maybe((!self.modal_is_open()).then_some(Message::RunCommand(
                    workspace_widget::GlobalShortcut::ToggleAllInspectors,
                )))
                .into(),
        )
    }

    /// Expands the pane's deferred inspector over its content, without
    /// changing whether the pane keeps it open, and gives the inspector the
    /// keyboard, as one opened over the content takes it.
    fn expand_pane_inspector(&mut self, card: CardId) -> Task<Message> {
        if !self.pane_has_inspector(card)
            || !self
                .pane_inspectors
                .expand(card, self.frame_clock.frame(), Instant::now())
        {
            return Task::none();
        }
        self.frame_clock.reset();
        self.sync_pane_inspectors();
        let binding = self.rebind_source_control();
        let focus = iced::widget::operation::focus(self.pane_inspector_toggle_id(card))
            .map(cosmic::Action::App);
        Task::batch([binding, focus])
    }

    /// Returns the inspector covering a narrow pane's content to what it
    /// was before it covered it: one expanded while deferred is deferred
    /// again, still open, so widening the pane docks it again; one opened
    /// there from a closed pane closes again. Either way the toggle takes
    /// the keyboard back once the panel has slid away. Escape never leaves
    /// a closed inspector open.
    pub(super) fn close_pane_inspector_overlay(&mut self, card: CardId) -> Task<Message> {
        if !self.pane_inspectors.is_open(card)
            || self.pane_inspector_layout(card) != Some(InspectorLayout::Overlay)
        {
            return Task::none();
        }
        // Escape belongs to the inspector whose descendants hold native
        // focus, even if the pointer last activated another pane.
        let update = self
            .workspace
            .focus_without_scrolling(card)
            .unwrap_or_else(|_| ViewportUpdate::unchanged());
        self.workspace.take_widget_focus_request();
        let viewport = self.apply_viewport(update, false, DurableChange::None);
        if !self.pane_inspectors.is_expanded(card) {
            return Task::batch([viewport, self.set_pane_inspector_open(card, false)]);
        }
        if !self
            .pane_inspectors
            .collapse(card, self.frame_clock.frame(), Instant::now())
        {
            return viewport;
        }
        self.frame_clock.reset();
        self.sync_pane_inspectors();
        Task::batch([viewport, self.rebind_source_control()])
    }

    /// Puts away the inspector laid over a narrow pane's content for a file
    /// or change opened in that pane, deferring it rather than closing it by
    /// choice so widening the pane brings it back docked and focus moves to
    /// what opened once the panel has slid away.
    pub(super) fn uncover_pane(&mut self, card: CardId) -> Task<Message> {
        if !self.pane_inspectors.is_open(card)
            || self.pane_inspector_layout(card) != Some(InspectorLayout::Overlay)
        {
            return Task::none();
        }
        let frame = self.frame_clock.frame();
        let now = Instant::now();
        if !self.pane_inspectors.defer_narrow(card, frame, now) {
            return Task::none();
        }
        self.pane_inspectors.uncovered = Some(card);
        self.frame_clock.reset();
        self.sync_pane_inspectors();
        self.rebind_source_control()
    }

    pub(super) fn advance_pane_inspector_transitions(&mut self, now: Instant) -> Task<Message> {
        // The pane's own toggle replaces the outgoing panel's once the slide
        // ends. Focus it, unless the user has moved to another pane or
        // opened a modal in the meantime. An overlay deferred again counts
        // as closing: it is no longer shown either.
        let closing_overlay = self.workspace.focused().filter(|card| {
            !self.modal_is_open()
                && !self.pane_inspectors.is_open(*card)
                && self.pane_inspector_layout(*card) == Some(InspectorLayout::Overlay)
        });
        if !self.pane_inspectors.advance(now) {
            return Task::none();
        }
        self.sync_pane_inspectors();
        // A frame skips the rebind, and a closed inspector no longer pins
        // the panels to the work it showed.
        let focus = match closing_overlay.filter(|card| self.pane_inspector_layout(*card).is_none())
        {
            Some(card) if self.pane_inspectors.uncovered.take() == Some(card) => {
                self.focus_pane_keyboard(card)
            }
            Some(card) => workspace_widget::focus_if_unheld(self.pane_inspector_toggle_id(card))
                .map(cosmic::Action::App),
            None => Task::none(),
        };
        Task::batch([self.rebind_source_control(), focus])
    }

    /// Runs at the tail of every update, before the source-control rebind;
    /// see [`PaneInspectors::sync`].
    /// Opens or closes every inspector the user has not opened or closed,
    /// as the open-by-default setting now says.
    pub(super) fn set_inspectors_open_by_default(&mut self, open: bool) {
        let browsers_available = self.active_workspace.is_some();
        let durable = &self.durable;
        let card_indices = &self.card_indices;
        self.pane_inspectors.set_open_by_default(open, |card| {
            card_indices
                .position(&durable.cards, card)
                .and_then(|index| durable.cards.get(index))
                .map_or(Availability::Never, |state| {
                    kind_availability(&state.kind, browsers_available)
                })
        });
    }

    pub(super) fn sync_pane_inspectors(&mut self) {
        let browsers_available = self.active_workspace.is_some();
        let inputs = SyncInputs {
            focused: self.workspace.focused(),
            browsers_available,
            geometry: self.workspace.geometry_revision(),
        };
        let durable = &self.durable;
        let workspace = &self.workspace;
        let card_indices = &self.card_indices;
        self.pane_inspectors.sync_incremental(
            durable,
            inputs,
            || {
                durable
                    .cards
                    .iter()
                    .map(|card| (card.id, kind_availability(&card.kind, browsers_available)))
                    .collect()
            },
            || workspace.order(),
            |card| pane_too_narrow(workspace, card),
            workspace.mounted_visibility().map(|(card, _)| card),
            |card| {
                workspace
                    .visibility(card)
                    .is_some_and(crate::workspace::VisibilityClass::is_mounted)
            },
            |card| card_indices.position(&durable.cards, card),
        );
        self.release_undrawn_agents_holds();
    }

    /// Whether this pane's inspector draws source control and files: any open
    /// inspector shows its worktree's changes without focus gating.
    #[cfg(test)]
    pub(super) fn pane_shows_source_control(&self, card: CardId) -> bool {
        self.pane_inspectors.is_visible(card)
    }

    fn pane_inspector_toggle_id(&self, card: CardId) -> widget::Id {
        self.card_chrome.get(&card).map_or_else(
            || card_control_id(card, "inspector.toggle"),
            |chrome| chrome.inspector_toggle_id.clone(),
        )
    }

    /// The toggle of the pane's inspector. It is mounted once per pane, so
    /// it keeps its identity, its focus and its tooltip whether it floats
    /// over the pane's content or ends the open inspector's toolbar.
    pub(super) fn pane_inspector_toggle(
        &self,
        card: CardId,
        open: bool,
    ) -> Element<'static, Message> {
        let shortcut = workspace_widget::primary_shortcut(
            workspace_widget::GlobalShortcut::ToggleInspector,
            &self.settings.keyboard_shortcuts,
        );
        pane_inspector_toggle_view(
            card,
            self.pane_inspector_toggle_id(card),
            open,
            shortcut.as_deref(),
            self.modal_is_open(),
        )
    }

    /// Owned props for [`with_closed_pane_inspector_view`] when the inspector
    /// is closed (`pane_inspector_layout(card).is_none()`).
    pub(super) fn closed_inspector_props(&self, card: CardId) -> ClosedInspectorProps {
        ClosedInspectorProps {
            id: self.pane_inspector_toggle_id(card),
            trailing_gap_bits: self.card_trailing_gap(card).to_bits(),
        }
    }

    pub(super) fn with_pane_inspector<'a>(
        &'a self,
        card: CardId,
        content: Element<'a, Message>,
        toolbar_hosts_toggle: bool,
    ) -> Element<'a, Message> {
        let layout = self.pane_inspector_layout(card);
        let width = self.pane_inspector_width(card);
        let progress = self.pane_inspector_progress(card);
        let open = self.pane_inspectors.is_open(card);
        let space = || -> Element<'a, Message> { iced::widget::Space::new().into() };
        let (docked, splitter, front): (
            Element<'a, Message>,
            Element<'a, Message>,
            Element<'a, Message>,
        ) = match layout {
            None if toolbar_hosts_toggle => (space(), spanning_space(), space()),
            None => (
                space(),
                spanning_space(),
                floating_toggle(
                    self.pane_inspector_toggle(card, false),
                    self.card_trailing_gap(card),
                ),
            ),
            Some(InspectorLayout::Docked) => {
                let panel = crate::interaction::reveal_width(
                    self.pane_inspector_panel(card, width, open, InspectorLayout::Docked),
                    width,
                    progress,
                );
                (panel, spanning_space(), space())
            }
            Some(InspectorLayout::Overlay) => {
                let panel = crate::interaction::reveal_width(
                    self.pane_inspector_panel(card, width, open, InspectorLayout::Overlay),
                    width,
                    progress,
                );
                let panel = widget::container(panel)
                    .align_x(Alignment::End)
                    .width(Length::Fill)
                    .height(Length::Fill);
                // The content stays in view, dimmed, around and below the
                // card; pressing it puts the inspector back as Escape does.
                let scrim = widget::container(iced::widget::Space::new())
                    .class(cosmic::theme::Container::custom(move |theme| {
                        iced::widget::container::Style {
                            background: Some(iced::Background::Color(
                                design::modal_scrim(theme).scale_alpha(progress.clamp(0.0, 1.0)),
                            )),
                            ..Default::default()
                        }
                    }))
                    .width(Length::Fill)
                    .height(Length::Fill);
                let mut scrim = iced::widget::mouse_area(scrim);
                if open {
                    scrim = scrim.on_press(Message::ClosePaneInspector(card));
                }
                let scrim = crate::interaction::opaque(scrim);
                (
                    space(),
                    spanning_space(),
                    crate::interaction::layer(scrim, panel.into()),
                )
            }
        };
        // The card floats on the pane's surface, which `card_view` paints
        // under this row as a whole.
        let row = crate::interaction::with_inspector(content, docked);
        let front = crate::interaction::layer(splitter, front);
        if layout == Some(InspectorLayout::Overlay) {
            crate::interaction::covering_layer(row, front)
        } else {
            crate::interaction::layer(row, front)
        }
    }

    fn pane_inspector_splitter(&self, card: CardId, width: f32) -> Element<'_, Message> {
        let id = self.card_chrome.get(&card).map_or_else(
            || card_control_id(card, "inspector.resize"),
            |chrome| chrome.inspector_resize_id.clone(),
        );
        // Dragged no wider than this pane leaves room for, so the width
        // every inspector shares is one this pane can show.
        let maximum =
            pane_width(&self.workspace, card).map_or(design::INSPECTOR_MAX_WIDTH, |pane| {
                (pane - PANE_CONTENT_MIN_WIDTH)
                    .clamp(design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_MAX_WIDTH)
            });
        Splitter::new(
            id,
            inspector::RESIZE_HANDLE_NAME,
            width,
            design::INSPECTOR_MIN_WIDTH,
            maximum,
            SplitterEdge::Leading,
            self.modal_is_open(),
            |width| Message::ContextInspector(InspectorAction::Resize { width }),
            || Message::ContextInspector(InspectorAction::ResizeFinished),
        )
        .default_width(design::INSPECTOR_DEFAULT_WIDTH)
        // The card's fill and shadow set it apart from the content; the
        // handle shows only while it is pointed at, held or focused.
        .quiet()
        .into()
    }

    /// The gap between `card`'s inspector card and the pane's trailing
    /// edge. Against the window's edge, the strip's inset for the window's
    /// resize border already sets the card apart, so the two make one gap.
    pub(super) fn card_trailing_gap(&self, card: CardId) -> f32 {
        if self.workspace.card_at_viewport_edge() == Some(card) {
            (CARD_GAP - self.trailing_edge_inset()).max(0.0)
        } else {
            CARD_GAP
        }
    }

    /// The open inspector `width` wide, gaps included: a card floating on
    /// the pane, as tall as what it holds up to the pane's height, with
    /// its toolbar and the toggle at its top. Docking puts the
    /// inspector's resize handle on the card's leading edge, where it draws
    /// nothing until it is pointed at.
    fn pane_inspector_panel(
        &self,
        card: CardId,
        width: f32,
        open: bool,
        layout: InspectorLayout,
    ) -> Element<'_, Message> {
        let trailing = self.card_trailing_gap(card);
        let sections = self.context_card_view(card, self.pane_inspector_toggle(card, open));
        // A docked inspector already checks its focus before routing keys.
        let sections = if layout == InspectorLayout::Overlay {
            let dismissible = open && !self.modal_is_open();
            crate::interaction::focused_key(sections, move |event| {
                (dismissible
                    && matches!(
                        event,
                        keyboard::Event::KeyPressed {
                            key: keyboard::Key::Named(keyboard::key::Named::Escape),
                            ..
                        }
                    ))
                .then_some(Message::ClosePaneInspector(card))
            })
        } else {
            sections
        };
        let surface: Element<'_, Message> =
            widget::container(design::floating_primary_layer(sections).width(Length::Fill))
                .padding(Padding::ZERO.left(CARD_GAP))
                .width(Length::Fill)
                .into();
        // The handle stands in the gap before the card, along its straight
        // edge between the corners, so its accent never crosses the card.
        let handle: Element<'_, Message> = if layout == InspectorLayout::Docked {
            widget::container(self.pane_inspector_splitter(card, width))
                .padding(
                    Padding::ZERO
                        .top(design::RADIUS_M)
                        .bottom(design::RADIUS_M)
                        .left((CARD_GAP - crate::splitter::WIDTH) / 2.0),
                )
                .height(Length::Fill)
                .into()
        } else {
            iced::widget::Space::new().into()
        };
        // Only the card stops the pointer; below it, an overlay's scrim
        // takes the press.
        widget::container(crate::interaction::opaque(crate::interaction::layer(
            surface, handle,
        )))
        .id(card_control_id(card, "inspector.panel"))
        .padding(Padding::ZERO.top(CARD_GAP).bottom(CARD_GAP).right(trailing))
        .align_y(Alignment::Start)
        .width(width)
        .height(Length::Fill)
        .into()
    }
}

/// The surface the inspector's rows sit on: the floating primary layer's own
/// background, which a row's hover actions are drawn over.
pub(super) fn inspector_ground(theme: &cosmic::Theme) -> iced::Color {
    theme.cosmic().primary(false).base.into()
}

/// The scrollable of `card`'s inspector card, which holds its sections.
pub(super) fn card_sections_id(card: CardId) -> widget::Id {
    card_control_id(card, "inspector.sections")
}

/// Whether a pane of `kind` has an inspector where the window shows it now.
/// `browsers_available` says whether the window is scoped to a worktree.
fn kind_availability(kind: &CardKind, browsers_available: bool) -> Availability {
    match kind {
        _ if !offers_inspector(kind) => Availability::Never,
        // A browser names no worktree; it shows the one a worktree's or
        // channel's workspace is scoped to, as `sidebar_focus` binds it.
        // Only the unscoped home strip leaves it nothing to show: a browser
        // a strip owns is never on screen there.
        CardKind::Browser(_) if !browsers_available => Availability::Unavailable,
        _ => Availability::Available,
    }
}

/// The width the strip gives the pane, once it has measured it.
fn pane_width(workspace: &crate::workspace::Workspace, card: CardId) -> Option<f32> {
    workspace
        .card_geometry(card)
        .map(|geometry| geometry.width())
        .filter(|width| *width > 0.0)
}

/// Whether the pane is too narrow for its content beside the narrowest
/// inspector. A wider inspector narrows itself to fit instead, so dragging
/// one wider never closes another.
fn pane_too_narrow(workspace: &crate::workspace::Workspace, card: CardId) -> bool {
    pane_width(workspace, card)
        .is_some_and(|pane| pane < design::INSPECTOR_MIN_WIDTH + PANE_CONTENT_MIN_WIDTH)
}

/// The floating toggle's surface: the pane's background, so the content it
/// covers does not show through, with a quiet edge.
fn floating_toggle_style(theme: &cosmic::Theme) -> iced::widget::container::Style {
    iced::widget::container::Style {
        background: Some(iced::Background::Color(theme.cosmic().bg_color().into())),
        border: iced::Border {
            color: design::muted_icon_color(theme).scale_alpha(0.35),
            width: design::BORDER_WIDTH,
            radius: design::RADIUS_S.into(),
        },
        ..Default::default()
    }
}

#[cfg(test)]
impl Cagents {
    /// Opens `card`'s inspector and lets its slide finish.
    pub(super) fn open_pane_inspector_now(&mut self, card: CardId) {
        drop(self.set_pane_inspector_open(card, true));
        self.settle_pane_inspectors();
    }

    /// Finishes every inspector's slide.
    pub(super) fn settle_pane_inspectors(&mut self) {
        drop(self.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A pane's inspector toggle is a pressed toggle with a fixed name: an
    /// open inspector stays announced, and drawn, as on while a dialog
    /// disables the toggle.
    #[test]
    fn the_inspector_toggle_stays_pressed_while_a_dialog_disables_it() {
        use iced_accessibility::accesskit::Toggled;
        let card = CardId::new();
        for modal_open in [false, true] {
            for (open, toggled) in [(true, Toggled::True), (false, Toggled::False)] {
                let nodes = super::super::tests::accessible_nodes(
                    &mut pane_inspector_toggle_view(
                        card,
                        widget::Id::new("inspector.toggle"),
                        open,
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
                    toggle
                        .label()
                        .is_some_and(|name| name.starts_with("Toggle inspector")),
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
                closed: Vec::new(),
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

    /// The strip-wide toggle acts on every pane that has an inspector,
    /// leaves an application page alone, says what it would do, and is
    /// absent where no pane has an inspector.
    #[test]
    fn the_strip_toggle_skips_pages_and_hides_where_no_pane_has_an_inspector() {
        let (mut app, terminal, page) = page_app(&CardKind::Settings);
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
        assert_eq!(empty.strip_inspectors_state(), None);
        assert!(empty.all_inspectors_control().is_none());
        assert_eq!(palette_label(&empty), None);
        drop(empty.update(Message::ToggleAllInspectors));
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
            800.0 - PANE_CONTENT_MIN_WIDTH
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
        assert_eq!(app.pane_inspector_width(card), design::INSPECTOR_MAX_WIDTH);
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
                    iced::Event::Mouse(iced::mouse::Event::ButtonPressed(
                        iced::mouse::Button::Left,
                    )),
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
        // The card is as tall as what it holds, so the pane's foot is the
        // dimmed content, which answers the press as Escape does, and
        // nothing of the content beneath it.
        assert!(press(iced::Point::new(
            narrow.width / 2.0,
            narrow.height - 4.0
        )));
        // The card's own top edge, between its controls, does not.
        assert!(!press(iced::Point::new(narrow.width / 2.0, CARD_GAP + 1.0)));
    }

    #[test]
    fn a_docked_card_floats_on_the_panes_surface_not_the_window() {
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
        // Below the card, which is as tall as its content, and in the gap
        // beside it: the slot is the pane's, so it shows the pane's surface.
        let width = app.pane_inspector_width(card);
        for (x, y) in [
            (size.width - width / 2.0, size.height - 40.0),
            (size.width - width + CARD_GAP / 2.0, size.height / 2.0),
        ] {
            let pixel = at(x, y);
            assert!(
                pixel
                    .iter()
                    .zip(surface)
                    .all(|(drawn, wanted)| drawn.abs_diff(wanted) <= 2),
                "the slot at ({x}, {y}) is {pixel:?}, not the pane's {surface:?}"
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
    /// corner at the card's padding, a toolbar control the size of the
    /// quick actions beside it and level with them.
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
        // The quick actions on its line are the same size and level with it.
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
        assert!(!line.is_empty(), "the toolbar holds the quick actions");
        for other in &line {
            assert_eq!(
                (other.y, other.height),
                (toggle.y, toggle.height),
                "{other:?} beside the toggle {toggle:?}"
            );
        }
        // The Environment section's disclosure leads the line; the grip and
        // the quick actions close up to the toggle with no gap among them,
        // the grip's space taken before them even while it is hidden.
        let mut line = line;
        line.sort_by(|a, b| a.x.total_cmp(&b.x));
        let mut edge = toggle.x;
        let mut cluster = 0;
        for control in line.iter().rev() {
            if edge - (control.x + control.width) > space::XXS + 0.5 {
                break;
            }
            edge = control.x;
            cluster += 1;
        }
        assert_eq!(
            cluster,
            line.len() - 1,
            "only the disclosure stands apart from the toggle: {line:?} {toggle:?}"
        );
        let grip = controls
            .iter()
            .find(|(id, _)| {
                id.as_ref()
                    == Some(&super::super::context_sections::section_grip_id(
                        card,
                        super::super::context_sections::Section::Environment,
                    ))
            })
            .map(|(_, bounds)| *bounds)
            .expect("the Environment section has a grip");
        assert_eq!(grip.x, line[1].x, "the grip leads the cluster");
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
                }),
            ),
            (
                "editor",
                CardKind::Repository(crate::model::RepositoryView {
                    project: ProjectId::new(),
                    repository: directory.clone(),
                    worktree: directory,
                    selected_file: Some("src/main.rs".into()),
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
    fn worktree_app() -> (Cagents, CardId) {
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
        app.card_state_mut(browser).unwrap().kind =
            CardKind::Browser(crate::model::BrowserSession {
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
        app.card_state_mut(browser).unwrap().kind =
            CardKind::Browser(crate::model::BrowserSession {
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
    fn terminal_and_fileless_repository_reserve_clearance_while_toggle_floats() {
        use cosmic::iced::advanced::{layout, widget::Tree};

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

        // With the inspector closed, the terminal shows a floating toggle and
        // reserves top clearance so row 0 at the top-right stays uncovered.
        assert!(app.pane_shows_inspector_toggle(terminal));
        let CardRuntime::Terminal(handle) = &app.cards[&terminal] else {
            panic!("expected terminal card");
        };
        let props = app.terminal_content_props(
            terminal,
            handle,
            app.card_state(terminal),
            app.card_chrome.get(&terminal),
            true,
        );
        assert!(props.reserve_toggle_clearance);

        // Docking the inspector moves the toggle into the inspector header so
        // the terminal reclaims its full height.
        app.open_pane_inspector_now(terminal);
        assert!(!app.pane_shows_inspector_toggle(terminal));
        let CardRuntime::Terminal(handle) = &app.cards[&terminal] else {
            panic!("expected terminal card");
        };
        let docked_props = app.terminal_content_props(
            terminal,
            handle,
            app.card_state(terminal),
            app.card_chrome.get(&terminal),
            true,
        );
        assert!(!docked_props.reserve_toggle_clearance);

        // Narrowing defers the inspector and floats the toggle again, so the
        // terminal restores clearance automatically.
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Resized(narrow.width),
        }));
        app.settle_pane_inspectors();
        assert!(app.pane_shows_inspector_toggle(terminal));
        let CardRuntime::Terminal(handle) = &app.cards[&terminal] else {
            panic!("expected terminal card");
        };
        let narrow_props = app.terminal_content_props(
            terminal,
            handle,
            app.card_state(terminal),
            app.card_chrome.get(&terminal),
            true,
        );
        assert!(narrow_props.reserve_toggle_clearance);

        // A file-less Repository pane with a floating toggle reserves top
        // clearance so its centered placeholder stays below the toggle even
        // when the pane is short.
        let descriptor = crate::model::RepositoryView {
            project: ProjectId::new(),
            repository: PathBuf::from("/srv/demo/.git"),
            worktree: PathBuf::from("/srv/demo"),
            selected_file: None,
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
        let mut view = app.card_view(repo, true, false);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(view.as_widget());
        let root =
            view.as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(short, short));
        let mut cleared_body_y: Option<f32> = None;
        let mut stack = vec![cosmic::iced::advanced::Layout::new(&root)];
        while let Some(node) = stack.pop() {
            let bounds = node.bounds();
            if bounds.y >= TOGGLE_CLEARANCE - 0.5
                && bounds.height > 0.0
                && bounds.width > 0.0
                && (bounds.x - toggle.x).abs() > 1.0
            {
                cleared_body_y = Some(cleared_body_y.map_or(bounds.y, |best| best.min(bounds.y)));
            }
            stack.extend(node.children());
        }
        assert!(
            cleared_body_y.is_some_and(|y| y >= toggle.y + toggle.height),
            "placeholder should clear floating toggle {toggle:?}, got {cleared_body_y:?}"
        );
    }
}
