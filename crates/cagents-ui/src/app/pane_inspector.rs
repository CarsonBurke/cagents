//! Each pane's own inspector, docked on the pane's trailing edge.
//!
//! Each pane keeps its own inspector open or closed. The toggle in a pane's
//! corner answers for all of them unless the setting makes it that pane's
//! alone; the shortcut has a chord for each.
//! Only how a pane starts looks at the others: one opened beside a pane that
//! already has its inspector open on the same worktree starts closed, so the
//! two don't squeeze both panes' content to say one thing.
//! Closed, the pane keeps only the toggle, floating over its content's
//! top-right corner, so it takes no row of its own. Open, the inspector docks
//! beside the pane's content, taking a part of the pane that [`width`] works
//! out, unless the pane is too narrow for both: such a pane closes its
//! inspector by itself, and one reopened there floats over a side of the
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

use super::inspector_toolbar::Menu;
use super::*;

mod width;

use width::{InspectorWidths, Place, WidthDrag, too_narrow_to_dock};

/// The header control that shows or hides every pane's inspector.
pub(super) const ALL_INSPECTORS_CONTROL_ID: &str = "inspectors.all";

/// The narrowest a pane's content may become beside its docked inspector:
/// enough for a readable line of chat. A pane narrower than this and a
/// compact inspector together closes it.
pub(super) const PANE_CONTENT_MIN_WIDTH: f32 = 400.0;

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

/// An inspector dragged narrower than this closes: well inside its narrowest
/// width, so it takes a deliberate pull.
const CLOSE_BELOW: f32 = design::INSPECTOR_MIN_WIDTH - 56.0;

/// Height of the top-of-pane hover trigger band that reveals the split-view
/// slot actions beside the pane's closed inspector toggle, which always shows.
pub(super) const CORNER_TRIGGER_BAND: f32 = 56.0;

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
    /// Whether the user opened or closed it, or it started closed beside
    /// one on the same worktree, so the default no longer applies. This is
    /// what is saved.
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
    /// The view a search took the place of, which leaving it shows again.
    searched_from: Option<context_sections::WorkspaceView>,
    /// Whether the workspace section is folded in this pane, where the pane
    /// follows no conversation and so the window's fold doesn't decide it;
    /// see `Cagents::workspace_folds_in_pane`.
    workspace_folded: bool,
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

/// The panes whose inspectors the user opened or closed, or which started
/// closed beside another on the same worktree, as a window view saves them.
/// Every other pane follows the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct Choices {
    pub(super) opened: Vec<CardId>,
    pub(super) closed: Vec<CardId>,
    /// How the user last left every pane's inspector at once, which panes
    /// opened since start as too.
    pub(super) every: Option<bool>,
}

/// Every pane's inspector, and which of them draws source control.
#[derive(Debug, Default)]
pub(super) struct PaneInspectors {
    panes: HashMap<CardId, PaneState>,
    /// How panes this window has not seen yet start, other than as the
    /// default says: those saved, as a workspace restored after the window
    /// view brings them, copies of panes whose inspectors the user opened or
    /// closed, and those that [start closed](Self::start_closed).
    restored: HashMap<CardId, bool>,
    /// Whether a pane the user has not opened or closed an inspector in has
    /// it open.
    open_by_default: bool,
    /// How the user last left every pane's inspector at once, which stands
    /// in for the default until they change the setting.
    every: Option<bool>,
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
    /// The drag resizing an inspector, from its first step to its end.
    drag: Option<WidthDrag>,
    /// The open menu of an inspector.
    menu: Option<Menu>,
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
            "panes {} restored {} default {} every {:?} legacy {} source control {:?}",
            super::projection_oracle::sorted_entries(&self.panes),
            super::projection_oracle::sorted_entries(&self.restored),
            self.open_by_default,
            self.every,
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
            every: choices.every,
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
        self.every = None;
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
        let mut choices = Choices {
            every: self.every,
            ..Choices::default()
        };
        for (card, open) in self.chosen(known) {
            if open {
                choices.opened.push(card);
            } else {
                choices.closed.push(card);
            }
        }
        for list in [&mut choices.opened, &mut choices.closed] {
            list.sort_unstable();
            list.dedup();
        }
        choices
    }

    fn chosen(&self, known: impl Fn(CardId) -> bool) -> impl Iterator<Item = (CardId, bool)> {
        (self.panes.iter())
            .filter(|(_, pane)| pane.chosen)
            .map(|(card, pane)| (*card, pane.open))
            .chain(self.restored.iter().map(|(card, open)| (*card, *open)))
            .filter(move |(card, _)| known(*card))
    }

    /// Starts `copy`, a pane split from `source`, with `source`'s inspector
    /// as the user left it, or, if they never opened or closed it, as any
    /// new pane's starts.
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

    /// Starts `successor`, a pane about to take `replaced`'s place, with
    /// `replaced`'s inspector: as the user left it, or following the default
    /// whatever the panes beside it show.
    pub(super) fn succeed(&mut self, replaced: CardId, successor: CardId) {
        self.inherit(replaced, successor);
        if !self.restored.contains_key(&successor) {
            self.panes.insert(
                successor,
                PaneState {
                    open: self.new_panes_open(),
                    ..PaneState::default()
                },
            );
            self.synced = None;
        }
    }

    /// Whether a pane whose inspector the user has not opened or closed has
    /// it open.
    fn new_panes_open(&self) -> bool {
        self.every.unwrap_or(self.open_by_default)
    }

    /// Whether `card` is a pane not seen yet, whose inspector would open only
    /// because the setting says so. One opened since the user opened every
    /// pane's at once follows that.
    fn starts_open_by_default(&self, card: CardId) -> bool {
        self.every.is_none()
            && self.open_by_default
            && !self.panes.contains_key(&card)
            && !self.restored.contains_key(&card)
    }

    /// Starts `card`, a pane not seen yet, with its inspector closed. It is
    /// kept as the user's own choice is, so a restart doesn't open it.
    fn start_closed(&mut self, card: CardId) {
        self.restored.insert(card, false);
        self.synced = None;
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

    /// Whether the pane gave up docking its inspector for want of room, so
    /// it docks it again only with some to spare.
    fn gave_up_docking(&self, card: CardId) -> bool {
        self.panes
            .get(&card)
            .is_some_and(|pane| pane.narrowed || pane.opened_narrow)
    }

    /// Whether the pane's inspector is being dragged, which may have closed
    /// it for now.
    pub(super) fn is_dragged(&self, card: CardId) -> bool {
        self.drag.is_some_and(|drag| drag.card == card)
    }

    /// The menu an open inspector shows.
    pub(super) fn menu(&self) -> Option<Menu> {
        self.menu.filter(|menu| self.is_open(menu.card()))
    }

    /// Opens `menu` in place of any other, or closes it if it is open;
    /// returns whether it opened.
    pub(super) fn toggle_menu(&mut self, menu: Menu) -> bool {
        self.menu = (self.menu() != Some(menu)).then_some(menu);
        self.menu.is_some()
    }

    /// Closes the open menu, and returns which it was.
    pub(super) fn close_menu(&mut self) -> Option<Menu> {
        let open = self.menu();
        self.menu = None;
        open
    }

    pub(super) fn finish_drag(&mut self) {
        self.drag = None;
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
        self.menu = None;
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
        self.menu = None;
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

    /// Leaves every inspector open or closed: those of `unseen`, the panes
    /// not on screen, at once, as the user's choice for each, and those of
    /// the panes opened from now on. The panes on screen slide; see
    /// [`Self::set_all_open`].
    fn set_every_unseen(&mut self, unseen: impl IntoIterator<Item = CardId>, open: bool) {
        self.every = Some(open);
        // Those saved for panes that haven't arrived yet.
        self.restored.values_mut().for_each(|choice| *choice = open);
        for card in unseen {
            self.restored.remove(&card);
            let pane = self.panes.entry(card).or_default();
            *pane = PaneState {
                open,
                chosen: true,
                workspace_view: pane.workspace_view,
                searched_from: pane.searched_from,
                workspace_folded: pane.workspace_folded,
                ..PaneState::default()
            };
            self.constrained.insert(card);
        }
        self.synced = None;
    }

    /// Expands a pane's deferred inspector over its content, sliding from
    /// where it is drawn now. The pane's open or closed choice stays as it
    /// was, so widening the pane docks the inspector as before. Returns
    /// whether anything changed.
    pub(super) fn expand(&mut self, card: CardId, frame: Option<Instant>, now: Instant) -> bool {
        self.uncovered = None;
        self.menu = None;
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
        self.menu = None;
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
        self.menu = None;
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

    /// The view of `card`'s worktree that its search took the place of.
    pub(super) fn searched_from(&self, card: CardId) -> Option<context_sections::WorkspaceView> {
        self.panes.get(&card).and_then(|pane| pane.searched_from)
    }

    /// Remembers the view a search of `card`'s worktree takes the place of.
    pub(super) fn set_searched_from(
        &mut self,
        card: CardId,
        view: context_sections::WorkspaceView,
    ) {
        self.panes.entry(card).or_default().searched_from = Some(view);
    }

    /// Whether the pane folded its workspace section in that pane alone.
    pub(super) fn workspace_folded(&self, card: CardId) -> bool {
        self.panes
            .get(&card)
            .is_some_and(|pane| pane.workspace_folded)
    }

    /// Folds or unfolds the pane's workspace section in that pane alone.
    pub(super) fn set_workspace_folded(&mut self, card: CardId, folded: bool) {
        // Only a drawn inspector's header folds it, so its pane is known.
        if let Some(pane) = self.panes.get_mut(&card) {
            pane.workspace_folded = folded;
        }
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
        let new_panes_open = self.new_panes_open();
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
                    open: choice
                        .unwrap_or(new_panes_open && availability(*card) != Availability::Never),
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
            self.drag = self.drag.filter(|drag| present.contains(&drag.card));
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

/// What pressing a pane's inspector toggle does, for every pane's alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToggleReach {
    /// Whether it opens or closes every pane's inspector, not its own alone.
    every_pane: bool,
    /// The chord that does the same.
    shortcut: Option<String>,
}

impl ToggleReach {
    pub(super) fn of(settings: &AppSettings) -> Self {
        let every_pane = settings.inspector_toggle_every_pane;
        let action = if every_pane {
            workspace_widget::GlobalShortcut::ToggleAllInspectors
        } else {
            workspace_widget::GlobalShortcut::ToggleInspector
        };
        Self {
            every_pane,
            shortcut: workspace_widget::primary_shortcut(action, &settings.keyboard_shortcuts),
        }
    }
}

/// What pressing the control for every pane's inspector does now.
pub(super) fn all_inspectors_label(open: bool) -> &'static str {
    if open {
        "Hide all inspectors"
    } else {
        "Show all inspectors"
    }
}

/// What a chat's closed inspector says of the plan its agent keeps: how many
/// of its steps are done, and the one in hand or next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlanSign {
    pub(super) done: usize,
    pub(super) of: usize,
    pub(super) step: String,
}

impl PlanSign {
    fn progress(&self) -> f32 {
        self.done as f32 / self.of.max(1) as f32
    }
}

#[cfg(test)]
thread_local! {
    /// How many times a retained closed pane-inspector toggle rebuilt.
    static CLOSED_TOGGLE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn closed_toggle_builds() -> usize {
    CLOSED_TOGGLE_BUILDS.with(std::cell::Cell::get)
}

#[derive(Clone, PartialEq, Eq)]
struct ClosedToggleProps {
    app_theme: settings::AppTheme,
    system_is_dark: bool,
    system_is_high_contrast: bool,
    ui_scale_bits: u32,
    scale_factor_bits: u32,
    typography_epoch: u64,
    card: CardId,
    id: widget::Id,
    reach: ToggleReach,
    plan: Option<PlanSign>,
    modal_open: bool,
}

fn build_closed_toggle(props: &ClosedToggleProps) -> Element<'static, Message> {
    #[cfg(test)]
    CLOSED_TOGGLE_BUILDS.with(|builds| builds.set(builds.get() + 1));

    pane_inspector_toggle_view(
        props.card,
        props.id.clone(),
        false,
        &props.reach,
        props.plan.clone(),
        props.modal_open,
    )
}

/// The toggle of `card`'s inspector. With `plan`, while the inspector is
/// closed, a quiet line under its glyph shows how far along the plan is, and
/// its tooltip says the step.
pub(super) fn pane_inspector_toggle_view(
    card: CardId,
    id: widget::Id,
    open: bool,
    reach: &ToggleReach,
    plan: Option<PlanSign>,
    modal_open: bool,
) -> Element<'static, Message> {
    // The tooltip says what a press does; the name stays put while the
    // pressed state says whether the inspector is shown.
    let (label, name, press) = if reach.every_pane {
        (
            all_inspectors_label(open),
            "Inspectors",
            Message::ToggleInspectorsFrom(card),
        )
    } else {
        let label = workspace_widget::shortcut_descriptor(
            workspace_widget::GlobalShortcut::ToggleInspector,
        )
        .label;
        (label, label, Message::TogglePaneInspector(card))
    };
    let progress = plan.as_ref().map(PlanSign::progress);
    let mut tip = crate::interaction::RichTip::new(label).shortcut_maybe(reach.shortcut.clone());
    if let Some(PlanSign { done, of, step }) = plan {
        tip = tip
            .row(crate::interaction::TipRow::new(
                "Plan",
                format!("{done} of {of}"),
            ))
            .note(step);
    }
    // A pressed toggle, as the chrome's others are: open, it takes the
    // selected fill with its glyph in the ink, keeps it while a dialog
    // disables it, and is announced as pressed.
    crate::ui_controls::icon_button(Icon::SplitPanel, tip)
        .name(name)
        .pressed(open)
        .progress(progress)
        .on_press_maybe((!modal_open).then_some(press))
        .id(id)
        .into()
}

/// Wraps `content` with a top-right corner group in a single horizontal row:
/// optional workspace slot actions, revealed on hover or focus, and the
/// closed pane inspector's toggle, which always shows. Keeps the same outer widget shape even
/// when no actions are mounted so toggling the inspector or workspace never
/// remounts `content`.
pub(super) fn pane_corner_actions<'a>(
    card: CardId,
    content: Element<'a, Message>,
    slot: Option<&slots::SlotCornerProps>,
    toggle: Option<Element<'a, Message>>,
    fade: crate::ui_controls::Fade,
    modal_open: bool,
    inset: Padding,
    band_height: f32,
    dense: bool,
    tip_above: bool,
) -> Element<'a, Message> {
    let mut buttons: Vec<Element<'a, Message>> = Vec::with_capacity(4);
    if let Some(slot) = slot {
        buttons.extend(slots::slot_corner_buttons(
            card,
            slot,
            modal_open,
            fade.clone(),
            dense,
            tip_above,
        ));
    }
    let resting = if toggle.is_some() {
        crate::ui_controls::Resting::Last
    } else {
        crate::ui_controls::Resting::Hidden
    };
    buttons.extend(toggle);
    let actions = (!buttons.is_empty()).then(|| {
        widget::row::with_children(buttons)
            .spacing(space::XXS)
            .align_y(Alignment::Center)
            .into()
    });
    crate::ui_controls::corner_actions(content, actions, resting, fade, band_height, inset)
}

/// Same tree shape as [`Cagents::with_pane_inspector`] while the inspector is
/// closed (`pane_inspector_layout(card).is_none()`), returning an owned
/// `'static` element from pure props.
pub(super) fn with_closed_pane_inspector_view(
    card: CardId,
    content: Element<'static, Message>,
    props: &ClosedInspectorProps,
    slot: Option<&slots::SlotCornerProps>,
    reach: &ToggleReach,
    modal_open: bool,
) -> Element<'static, Message> {
    let fade = crate::ui_controls::Fade::new();
    let trailing_gap = f32::from_bits(props.trailing_gap_bits);
    let inset = Padding::ZERO
        .top(TOGGLE_INSET)
        .right(trailing_gap + CARD_PADDING);
    let toggle = pane_inspector_toggle_view(card, props.id.clone(), false, reach, None, modal_open);
    let content = pane_corner_actions(
        card,
        content,
        slot,
        Some(toggle),
        fade,
        modal_open,
        inset,
        CORNER_TRIGGER_BAND,
        false,
        false,
    );
    let row = crate::interaction::with_inspector(content, iced::widget::Space::new().into());
    let front = crate::interaction::layer(spanning_space(), iced::widget::Space::new().into());
    let front = crate::interaction::layer(front, iced::widget::Space::new().into());
    crate::interaction::layer(row, front)
}

/// What sizes the layers in front of a pane's content: space spanning the
/// pane.
fn spanning_space<'a>() -> Element<'a, Message> {
    iced::widget::Space::new()
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

impl Cagents {
    /// The width a pane gives its inspector, or would: a part of the pane
    /// when docked, and a width of its own when floating over the content;
    /// see [`InspectorWidths`].
    pub(super) fn pane_inspector_width(&self, card: CardId) -> f32 {
        // A pane not measured yet is taken to have room.
        let pane = pane_width(&self.workspace, card).unwrap_or(f32::MAX);
        InspectorWidths::of(&self.settings).width(pane, self.inspector_place(card))
    }

    /// Where the pane draws its inspector, or would if it were open.
    fn inspector_place(&self, card: CardId) -> Place {
        match self.pane_inspector_layout(card) {
            Some(InspectorLayout::Overlay) => Place::Floating,
            Some(InspectorLayout::Docked) => Place::Docked,
            None if self.pane_too_narrow(card) => Place::Floating,
            None => Place::Docked,
        }
    }

    /// Takes a step of a drag making the pane's inspector `width` wide.
    /// Returns whether that changed any width.
    pub(super) fn resize_pane_inspector(&mut self, card: CardId, width: f32) -> bool {
        let Some(pane) = pane_width(&self.workspace, card) else {
            return false;
        };
        let now = InspectorWidths::of(&self.settings);
        let place = self.inspector_place(card);
        let (drag, next) =
            WidthDrag::step(self.pane_inspectors.drag, card, now, pane, place, width);
        self.pane_inspectors.drag = Some(drag);
        next.store(&mut self.settings);
        next != now
    }

    /// Whether the pane is too narrow for its content and a docked
    /// inspector together.
    pub(super) fn pane_too_narrow(&self, card: CardId) -> bool {
        pane_too_narrow(&self.workspace, card, false)
    }

    /// How the pane draws its open inspector: beside its content, or, in a
    /// pane too narrow for both, over it.
    pub(super) fn pane_inspector_layout(&self, card: CardId) -> Option<InspectorLayout> {
        if !self.pane_inspectors.is_visible(card) {
            return None;
        }
        Some(
            if self.pane_inspectors.opened_narrow(card)
                && pane_too_narrow(&self.workspace, card, true)
            {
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

    /// A number that stays the same while [`Self::saved_inspector_choices`]
    /// does.
    pub(super) fn inspector_choices_stamp(&self) -> u64 {
        use std::hash::BuildHasher;
        let hasher = foldhash::fast::FixedState::default();
        (self
            .pane_inspectors
            .chosen(|card| self.keep_inspector_choice(card)))
        .fold(
            hasher.hash_one(self.pane_inspectors.every),
            |all, choice| all.wrapping_add(hasher.hash_one(choice)),
        )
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
        // again. A pane with just enough room docks it when asked to, though
        // not by itself.
        let narrow = self.pane_too_narrow(card);
        if open
            && narrow
            && self.pane_inspectors.is_deferred(card)
            && !self.pane_inspectors.is_open(card)
        {
            return self.expand_pane_inspector(card);
        }
        let closing_layout = if open {
            None
        } else {
            self.pane_inspector_layout(card)
        };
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
        // from it, so typing never lands in content it hides. Closing a
        // docked inspector returns the keyboard to its pane when a control
        // inside it held focus.
        let load_bot = if open
            && let Some(bot_id) = self.card_bot_id(card)
            && !self.bot_inspector.cache.contains_key(&bot_id)
        {
            self.ensure_bot_loaded(bot_id)
        } else {
            Task::none()
        };
        let focus = if closing_layout == Some(InspectorLayout::Overlay)
            || (open && self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay))
        {
            iced::widget::operation::focus(self.pane_inspector_toggle_id(card))
                .map(cosmic::Action::App)
        } else if closing_layout == Some(InspectorLayout::Docked) {
            self.return_focus_from_closing_inspectors([card])
        } else {
            Task::none()
        };
        Task::batch([focus, load_bot])
    }

    /// Closes the pane's inspector as dragging it shut does: one floating
    /// over the content goes back to what it was before it did.
    pub(super) fn close_pane_inspector(&mut self, card: CardId) -> Task<Message> {
        if self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay) {
            self.close_pane_inspector_overlay(card)
        } else {
            self.set_pane_inspector_open(card, false)
        }
    }

    /// Opens or closes the pane's inspector. A deferred inspector is open
    /// but has no room, so toggling it shows it over the pane rather than
    /// closing it; toggled there, it closes for good.
    pub(super) fn toggle_pane_inspector(&mut self, card: CardId) -> Task<Message> {
        let open = !self.pane_inspectors.is_open(card);
        let toggled = self.set_pane_inspector_open(card, open);
        Task::batch([toggled, self.lead_with_plan(card, open)])
    }

    /// Scrolls `card`'s inspector to its Plan, opened from a toggle that
    /// said how far along the plan is, wherever the reader stacked it. The
    /// section stays folded where they folded it.
    fn lead_with_plan(&self, card: CardId, opened: bool) -> Task<Message> {
        if !opened || self.plan_sign(card).is_none() {
            return Task::none();
        }
        crate::ui_controls::reveal_at_top(
            context_sections::section_header_id(card, context_sections::Section::Plan),
            card_sections_id(card),
            false,
        )
        .map(cosmic::Action::App)
    }

    /// Whether the pane's inspector is open beside its content.
    fn inspector_docked_open(&self, card: CardId) -> bool {
        self.pane_inspectors.is_open(card)
            && self.pane_inspector_layout(card) == Some(InspectorLayout::Docked)
    }

    /// Answers the inspector shortcut, pressed with the keyboard at `place`.
    ///
    /// A docked inspector covers nothing, and is often opened for a glance,
    /// so what is being typed in the pane goes on. The next Tab leads into
    /// it. One closed with the keyboard inside gives that back to the pane.
    pub(super) fn toggle_inspector_by_key(
        &mut self,
        place: crate::input_trace::KeyboardPlace,
    ) -> Task<Message> {
        let pane = self.focused_inspector_pane();
        let was_docked = pane.is_some_and(|card| self.inspector_docked_open(card));
        let toggled = self.run_workspace_command(
            workspace_widget::GlobalShortcut::ToggleInspector,
            keyboard::Modifiers::empty(),
        );
        match pane {
            Some(card) if !was_docked && self.inspector_docked_open(card) => {
                // The card's first header: the workspace's where it heads it.
                let first = if self.workspace_heads(card) {
                    context_sections::Section::Workspace
                } else {
                    context_sections::Section::Environment
                };
                crate::interaction::lead_tab_to(context_sections::section_header_id(card, first));
                toggled
            }
            Some(card)
                if was_docked && !self.pane_inspectors.is_open(card) && place.in_inspector() =>
            {
                Task::batch([toggled, self.focus_pane_keyboard(card)])
            }
            _ => toggled,
        }
    }

    /// Returns the keyboard from `card`'s docked inspector to the pane's own
    /// control, and leaves the inspector open.
    pub(super) fn leave_pane_inspector(&mut self, card: CardId) -> Task<Message> {
        // The pointer may have activated another pane since.
        let update = self
            .workspace
            .focus_without_scrolling(card)
            .unwrap_or_else(|_| ViewportUpdate::unchanged());
        self.workspace.take_widget_focus_request();
        let viewport = self.apply_viewport(update, false, DurableChange::None);
        Task::batch([viewport, self.focus_pane_keyboard(card)])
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

    /// Moves keyboard focus out of any closing inspector in `closing` that
    /// currently holds it, leaving focus alone when another control in the
    /// window holds it.
    ///
    /// For the focused pane, focus goes straight to its own control (or its
    /// toggle while an overlay is sliding away) in the same frame, except when
    /// a chat's input is still loading so [`Message::LeavePaneInspector`]
    /// records `keyboard_owed` only if focus actually came from the inspector.
    /// For a secondary pane, [`Message::LeavePaneInspector`] focuses that pane
    /// without scrolling and hands it the keyboard. When a click on a toggle
    /// button already blurred a field inside the closing inspector, focus
    /// returns to the focused pane's control (or closing overlay's toggle) if
    /// mounted.
    fn return_focus_from_closing_inspectors(
        &self,
        closing: impl IntoIterator<Item = CardId>,
    ) -> Task<Message> {
        let focused = self.workspace.focused();
        let mut focused_overlay = None;
        let containers: Vec<(widget::Id, workspace_widget::ContainerExit<Message>)> = closing
            .into_iter()
            .map(|card| {
                let is_overlay = self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay);
                if focused == Some(card) && is_overlay {
                    focused_overlay = Some(card);
                }
                let exit = if focused == Some(card) && is_overlay {
                    workspace_widget::ContainerExit::Focus(self.pane_inspector_toggle_id(card))
                } else if focused == Some(card) && !self.owes_chat_input(card) {
                    workspace_widget::ContainerExit::Focus(self.pane_control_for_keys(card))
                } else {
                    workspace_widget::ContainerExit::Notify(Message::LeavePaneInspector(card))
                };
                (pane_inspector_panel_id(card), exit)
            })
            .collect();
        if containers.is_empty() {
            return Task::none();
        }
        let unheld_fallback = if let Some(card) =
            focused_overlay.filter(|_| !self.modal_is_open() && !self.workspace_inputs_blocked())
        {
            Some(self.pane_inspector_toggle_id(card))
        } else {
            focused
                .filter(|card| !self.modal_is_open() && self.card_holds_keyboard(*card))
                .map(|card| self.pane_control_for_keys(card))
        };
        workspace_widget::leave_focused_container(containers, unheld_fallback)
            .map(cosmic::Action::App)
    }

    /// Closes every pane's inspector if any pane in the strip keeps one open,
    /// and opens every one otherwise; see [`Self::set_every_inspector`].
    pub(super) fn toggle_all_pane_inspectors(&mut self) -> Task<Message> {
        match self.strip_inspectors_state() {
            Some(any_open) => self.set_every_inspector(!any_open),
            None => Task::none(),
        }
    }

    /// Answers the toggle in `card`'s corner where it is every pane's: all of
    /// them end up as a press leaves this one, whatever each was before. A
    /// pane too narrow to dock its inspector shows it over its content, as
    /// it was asked for there.
    pub(super) fn toggle_inspectors_from(&mut self, card: CardId) -> Task<Message> {
        let open = !self.pane_inspectors.is_open(card);
        if !open {
            return self.set_every_inspector(false);
        }
        let narrow = self.pane_too_narrow(card);
        let every = self.set_every_inspector(true);
        let own = if narrow {
            self.set_pane_inspector_open(card, true)
        } else {
            Task::none()
        };
        Task::batch([every, own, self.lead_with_plan(card, true)])
    }

    /// Opens or closes every pane's inspector: those in the strip, those of
    /// every other channel, and those of panes opened later. Each pane keeps
    /// the result as its own choice, as [`Self::toggle_pane_inspector`]
    /// would make it, so toggling one pane afterwards, or a restart, finds it
    /// as this left it.
    fn set_every_inspector(&mut self, open: bool) -> Task<Message> {
        let in_strip: HashSet<CardId> = self.strip_inspector_panes().collect();
        let unseen: Vec<CardId> = (self.durable.cards.iter())
            .filter(|card| offers_inspector(&card.kind) && !in_strip.contains(&card.id))
            .map(|card| card.id)
            .collect();
        let cards: Vec<(CardId, bool)> = self
            .strip_inspector_panes()
            .map(|card| (card, self.pane_too_narrow(card)))
            .collect();
        let closing: Vec<CardId> = if open {
            Vec::new()
        } else {
            cards
                .iter()
                .filter_map(|(card, _)| {
                    self.pane_inspector_layout(*card).is_some().then_some(*card)
                })
                .collect()
        };
        self.pane_inspectors
            .set_all_open(cards, open, self.frame_clock.frame(), Instant::now());
        self.pane_inspectors.set_every_unseen(unseen, open);
        self.frame_clock.reset();
        self.owe_projection(OwedProjection::full().saving_view());
        // Any closing inspector that held the keyboard returns it to its pane
        // (or, for a closing overlay on the focused pane, to its toggle)
        // before the panel unmounts, while leaving focus elsewhere alone.
        let load_bots: Vec<Task<Message>> = if open {
            in_strip
                .iter()
                .filter_map(|card| self.card_bot_id(*card))
                .filter(|bot_id| !self.bot_inspector.cache.contains_key(bot_id))
                .collect::<HashSet<_>>()
                .into_iter()
                .map(|bot_id| self.ensure_bot_loaded(bot_id))
                .collect()
        } else {
            Vec::new()
        };
        let focus = self.return_focus_from_closing_inspectors(closing);
        if load_bots.is_empty() {
            focus
        } else {
            Task::batch(std::iter::once(focus).chain(load_bots))
        }
    }

    /// Whether any pane in the strip keeps its inspector open, for the window
    /// header's control over all of them. None where no pane there has one,
    /// or where each pane's own toggle is that control.
    pub(super) fn header_inspectors_state(&self) -> Option<bool> {
        (!self.settings.inspector_toggle_every_pane)
            .then(|| self.strip_inspectors_state())
            .flatten()
    }

    /// The header's control showing or hiding every pane's inspector, which
    /// shows whether any is open; see [`Self::header_inspectors_state`].
    pub(super) fn all_inspectors_control(&self) -> Option<Element<'_, Message>> {
        let open = self.header_inspectors_state()?;
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::ToggleAllInspectors,
            &self.settings.keyboard_shortcuts,
            all_inspectors_label(open),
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
        let Some(binding) = self.uncover_inspector(card) else {
            return Task::none();
        };
        let focus = iced::widget::operation::focus(self.pane_inspector_toggle_id(card))
            .map(cosmic::Action::App);
        Task::batch([binding, focus])
    }

    /// Shows a deferred inspector over the pane's content, for a caller that
    /// gives the keyboard to something in it. `None` if it is not deferred.
    pub(super) fn uncover_inspector(&mut self, card: CardId) -> Option<Task<Message>> {
        if !self.pane_has_inspector(card)
            || !self
                .pane_inspectors
                .expand(card, self.frame_clock.frame(), Instant::now())
        {
            return None;
        }
        self.frame_clock.reset();
        self.sync_pane_inspectors();
        Some(self.rebind_source_control())
    }

    /// Returns the inspector covering a narrow pane's content to what it
    /// was before it covered it: one expanded while deferred is deferred
    /// again, still open, so widening the pane docks it again; one opened
    /// there from a closed pane closes again. Either way the toggle, or the
    /// page in a browser, takes the keyboard back once the panel has slid
    /// away. Escape never leaves a closed inspector open.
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
        // ends. Focus it (the page, in a browser), unless the user has moved
        // to another pane or opened a modal in the meantime. An overlay
        // deferred again counts as closing: it is no longer shown either.
        let closing_overlay = self.workspace.focused().filter(|card| {
            !self.modal_is_open()
                && !self.pane_inspectors.is_open(*card)
                && self.pane_inspector_layout(*card) == Some(InspectorLayout::Overlay)
        });
        let closing_other: Vec<CardId> = if self.modal_is_open() {
            Vec::new()
        } else {
            self.workspace
                .shown()
                .filter(|card| {
                    !self.pane_inspectors.is_open(*card)
                        && self.pane_inspector_layout(*card).is_some()
                        && Some(*card) != closing_overlay
                })
                .collect()
        };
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
            // That toggle is in a page's own toolbar, and the page hears no
            // keys while a control there has them.
            #[cfg(target_os = "linux")]
            Some(card) if matches!(self.cards.get(&card), Some(CardRuntime::Browser(_))) => {
                workspace_widget::focus_after_loading(
                    self.pane_inspector_toggle_id(card),
                    self.card_keyboard_focus(card),
                )
                .map(cosmic::Action::App)
            }
            Some(card) => workspace_widget::focus_if_unheld(self.pane_inspector_toggle_id(card))
                .map(cosmic::Action::App),
            None if closing_other
                .iter()
                .any(|card| self.pane_inspector_layout(*card).is_none()) =>
            {
                self.workspace
                    .focused()
                    .filter(|card| self.card_holds_keyboard(*card))
                    .map_or_else(Task::none, |card| {
                        workspace_widget::focus_if_unheld(self.pane_control_for_keys(card))
                            .map(cosmic::Action::App)
                    })
            }
            None => Task::none(),
        };
        Task::batch([self.rebind_source_control(), focus])
    }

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

    /// The worktree whose changes and files `card`'s inspector shows, which
    /// a chat's shows none of.
    fn inspector_worktree(&self, card: CardId) -> Option<ActiveWorktreeKey> {
        if !self.inspects_checkout(card) {
            return None;
        }
        self.pane_worktree_key(card, &self.work_summary(card).scope)
    }

    /// Whether another pane in view with `card` keeps its inspector open on
    /// the worktree `card`'s own would show.
    fn worktree_shown_beside(&self, card: CardId) -> bool {
        if !self.workspace.rests_in_view(card) {
            return false;
        }
        let Some(worktree) = self.inspector_worktree(card) else {
            return false;
        };
        self.workspace.shown().any(|other| {
            other != card
                && self.pane_inspectors.keeps_open(other)
                && self.workspace.rests_in_view(other)
                && self.inspector_worktree(other).as_ref() == Some(&worktree)
        })
    }

    /// Runs at the tail of every update, before the source-control rebind;
    /// see [`PaneInspectors::sync`].
    pub(super) fn sync_pane_inspectors(&mut self) {
        // Panes opened since the last sync, in the strip that shows them.
        let beside: Vec<CardId> = self
            .workspace
            .shown()
            .filter(|card| {
                self.pane_inspectors.starts_open_by_default(*card)
                    && self.pane_has_inspector(*card)
                    && self.worktree_shown_beside(*card)
            })
            .collect();
        for card in beside {
            self.pane_inspectors.start_closed(card);
        }
        let browsers_available = self.active_workspace.is_some();
        let inputs = SyncInputs {
            focused: self.workspace.focused(),
            browsers_available,
            geometry: self.workspace.geometry_revision(),
        };
        let durable = &self.durable;
        let workspace = &self.workspace;
        let card_indices = &self.card_indices;
        let gave_up: Vec<CardId> = self
            .pane_inspectors
            .constrained
            .iter()
            .copied()
            .filter(|card| self.pane_inspectors.gave_up_docking(*card))
            .collect();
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
            |card| pane_too_narrow(workspace, card, gave_up.contains(&card)),
            workspace.mounted_visibility().map(|(card, _)| card),
            |card| {
                workspace
                    .visibility(card)
                    .is_some_and(crate::workspace::VisibilityClass::is_mounted)
            },
            |card| card_indices.position(&durable.cards, card),
        );
        // A pane taken off screen during a drag takes the handle with it, so
        // nothing else ends the drag.
        if self.pane_inspectors.drag.is_some_and(|drag| {
            !workspace
                .visibility(drag.card)
                .is_some_and(crate::workspace::VisibilityClass::is_mounted)
        }) {
            self.pane_inspectors.finish_drag();
        }
        // Nor does anything close the menu of a pane gone from the screen,
        // which would keep every browser's page hidden for it.
        if self.pane_inspectors.menu.is_some_and(|menu| {
            workspace.visibility(menu.card()) != Some(crate::workspace::VisibilityClass::Visible)
        }) {
            self.pane_inspectors.close_menu();
        }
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
        let id = self.pane_inspector_toggle_id(card);
        let reach = ToggleReach::of(&self.settings);
        let modal_open = self.modal_is_open();
        if open {
            let live = pane_inspector_toggle_view(card, id, true, &reach, None, modal_open);
            return cagents_ui_kit::retained_subtree::RetainedSubtree::<ClosedToggleProps, Message>::live(live)
                .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
                .into();
        }
        let system = self.core.system_theme().cosmic();
        let props = ClosedToggleProps {
            app_theme: self.settings.app_theme,
            system_is_dark: system.is_dark,
            system_is_high_contrast: system.is_high_contrast,
            ui_scale_bits: self.settings.ui_scale.to_bits(),
            scale_factor_bits: self.window_geometry.scale_factor.to_bits(),
            typography_epoch: design::typography_epoch(),
            card,
            id,
            reach,
            plan: self.plan_sign(card),
            modal_open,
        };
        cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_closed_toggle)
            .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
            .into()
    }

    /// What `card`'s inspector says while closed of the plan its chat's agent
    /// keeps, while steps of it are left.
    fn plan_sign(&self, card: CardId) -> Option<PlanSign> {
        self.inspected_chat(card)
            .and_then(chat_ui::Runtime::plan_sign)
    }

    /// Owned props for [`with_closed_pane_inspector_view`] when the inspector
    /// is closed (`pane_inspector_layout(card).is_none()`).
    pub(super) fn closed_inspector_props(&self, card: CardId) -> ClosedInspectorProps {
        ClosedInspectorProps {
            id: self.pane_inspector_toggle_id(card),
            trailing_gap_bits: self.card_trailing_gap(card).to_bits(),
        }
    }

    /// The trailing clearance content centered in a pane, and at most
    /// `measure` wide, needs to stay out from under the closed inspector's
    /// toggle: none where the margin beside it already has room.
    pub(super) fn inspector_toggle_clearance(&self, card: CardId, measure: f32) -> f32 {
        if !self.pane_shows_inspector_toggle(card) {
            return 0.0;
        }
        let toggle =
            self.card_trailing_gap(card) + CARD_PADDING + design::PRIMARY_CONTROL_SIZE + space::S;
        let margin = pane_width(&self.workspace, card).map_or(0.0, |pane| (pane - measure) / 2.0);
        (toggle - margin.max(0.0)).max(0.0)
    }

    /// Trailing horizontal clearance needed by transient top bars (active Find
    /// bar, active image viewer toolbar) so their right-edge controls stay
    /// clickable beside the pane's top-right corner group, revealed or not.
    /// Resting pane content (chat messages, terminal rows) uses `0.0`.
    pub(super) fn pane_corner_clearance(&self, card: CardId) -> f32 {
        let layout = self.pane_inspector_layout(card);
        let toggle_count = usize::from(self.pane_has_inspector(card) && layout.is_none());
        let slot_count = if self.is_workspace_slot(card) {
            2 + usize::from(self.slot_home_label(card).is_some())
        } else {
            0
        };
        let count = toggle_count + slot_count;
        if count == 0 {
            return 0.0;
        }
        let right_offset = if layout.is_none() {
            self.card_trailing_gap(card) + CARD_PADDING
        } else {
            space::S
        };
        right_offset
            + count as f32 * design::PRIMARY_CONTROL_SIZE
            + count.saturating_sub(1) as f32 * space::XXS
            + space::S
    }

    pub(super) fn with_pane_inspector<'a>(
        &'a self,
        card: CardId,
        content: Element<'a, Message>,
        toolbar_hosts_toggle: bool,
        slot: Option<&slots::SlotCornerProps>,
    ) -> Element<'a, Message> {
        let layout = self.pane_inspector_layout(card);
        let width = self.pane_inspector_width(card);
        let progress = self.pane_inspector_progress(card);
        let open = self.pane_inspectors.is_open(card);
        let space = || -> Element<'a, Message> { iced::widget::Space::new().into() };

        // Panes with their own top toolbar (Browser, open file in Repository)
        // mount their inspector toggle in the toolbar and host workspace slot
        // actions clear of those toolbar buttons, so keep the outer wrapper's
        // actions empty (preserving constant widget tree shape).
        let fade = crate::ui_controls::Fade::new();
        let show_floating_toggle = layout.is_none() && !toolbar_hosts_toggle;
        let right_offset = if layout.is_none() {
            self.card_trailing_gap(card) + CARD_PADDING
        } else {
            space::S
        };
        let toggle = show_floating_toggle.then(|| self.pane_inspector_toggle(card, false));
        let content = pane_corner_actions(
            card,
            content,
            if toolbar_hosts_toggle { None } else { slot },
            toggle,
            fade,
            self.modal_is_open(),
            Padding::ZERO.top(TOGGLE_INSET).right(right_offset),
            CORNER_TRIGGER_BAND,
            false,
            false,
        );

        let (docked, front): (Element<'a, Message>, Element<'a, Message>) = match layout {
            None => (space(), space()),
            Some(InspectorLayout::Docked) => {
                let panel = crate::interaction::reveal_width(
                    self.pane_inspector_panel(card, width, open, InspectorLayout::Docked),
                    width,
                    progress,
                );
                (panel, space())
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
                (space(), crate::interaction::layer(scrim, panel.into()))
            }
        };
        // The card floats on the pane's surface, which `card_view` paints
        // under this row as a whole.
        let row = crate::interaction::with_inspector(content, docked);
        let front = crate::interaction::layer(spanning_space(), front);
        // The handle is in front of everything and outside the sliding panel,
        // so a drag that closes the inspector still holds it, and can bring
        // the inspector back.
        let splitter = if layout.is_some() || self.pane_inspectors.is_dragged(card) {
            self.pane_inspector_splitter(card, width, progress)
        } else {
            space()
        };
        let front = crate::interaction::layer(front, splitter);
        if layout == Some(InspectorLayout::Overlay) {
            crate::interaction::covering_layer(row, front)
        } else {
            crate::interaction::layer(row, front)
        }
    }

    /// The handle resizing the pane's inspector, `width` wide and drawn
    /// `progress` of the way open: down the middle of the gap between the
    /// content and the card, as tall as the pane however short the card is.
    fn pane_inspector_splitter(
        &self,
        card: CardId,
        width: f32,
        progress: f32,
    ) -> Element<'_, Message> {
        let id = self.card_chrome.get(&card).map_or_else(
            || card_control_id(card, "inspector.resize"),
            |chrome| chrome.inspector_resize_id.clone(),
        );
        let pane = pane_width(&self.workspace, card).unwrap_or(f32::MAX);
        let place = self.inspector_place(card);
        let maximum = InspectorWidths::most(pane, place);
        let default_width = InspectorWidths::of(&self.settings).default_width(pane, place);
        let splitter = Splitter::new(
            id,
            inspector::RESIZE_HANDLE_NAME,
            width,
            design::INSPECTOR_MIN_WIDTH,
            maximum,
            SplitterEdge::Leading,
            self.modal_is_open(),
            move |width| Message::ContextInspector(InspectorAction::Resize { card, width }),
            || Message::ContextInspector(InspectorAction::ResizeFinished),
        )
        .default_width(default_width)
        .closes(
            !self.pane_inspectors.is_open(card),
            0.0,
            CLOSE_BELOW,
            move |closed| {
                Message::ContextInspector(InspectorAction::SetOpen {
                    card,
                    open: !closed,
                })
            },
        )
        // The card's fill and shadow set it apart from the content; the
        // handle shows only while it is pointed at, held or focused.
        .quiet();
        widget::container(splitter)
            .padding(
                Padding::ZERO
                    .right((width * progress - (CARD_GAP + crate::splitter::WIDTH) / 2.0).max(0.0)),
            )
            .align_x(Alignment::End)
            .width(Length::Fill)
            .height(Length::Fill)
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
    /// its toolbar and the toggle at its top.
    fn pane_inspector_panel(
        &self,
        card: CardId,
        width: f32,
        open: bool,
        layout: InspectorLayout,
    ) -> Element<'_, Message> {
        let trailing = self.card_trailing_gap(card);
        let sections = self.context_card_view(card, self.pane_inspector_toggle(card, open));
        let dismissible = open && !self.modal_is_open();
        let overlay = layout == InspectorLayout::Overlay;
        // Escape acts on the inspector only once no control inside it (such as
        // a non-empty search field) has a use for the key.
        let sections = crate::interaction::focused_unclaimed_key(sections, move |event| {
            (dismissible && is_escape_press(event)).then_some(if overlay {
                Message::ClosePaneInspector(card)
            } else {
                Message::LeavePaneInspector(card)
            })
        });
        let surface: Element<'_, Message> =
            widget::container(design::floating_primary_layer(sections).width(Length::Fill))
                .padding(Padding::ZERO.left(CARD_GAP))
                .width(Length::Fill)
                .into();
        // Only the card stops the pointer; below it, an overlay's scrim
        // takes the press.
        crate::input_trace::inspector(
            card,
            widget::container(crate::interaction::opaque(surface))
                .id(pane_inspector_panel_id(card))
                .padding(Padding::ZERO.top(CARD_GAP).bottom(CARD_GAP).right(trailing))
                .align_y(Alignment::Start)
                .width(width)
                .height(Length::Fill),
        )
    }
}

/// The container of `card`'s open or closing inspector panel.
fn pane_inspector_panel_id(card: CardId) -> widget::Id {
    card_control_id(card, "inspector.panel")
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

/// Whether the pane is too narrow for its content beside a compact
/// inspector, `held` saying whether it already gave its docked one up; see
/// [`too_narrow_to_dock`]. A wider inspector narrows itself to fit instead,
/// so dragging one wider never closes another.
fn pane_too_narrow(workspace: &crate::workspace::Workspace, card: CardId, held: bool) -> bool {
    pane_width(workspace, card).is_some_and(|pane| too_narrow_to_dock(pane, held))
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
pub(super) mod tests;

#[cfg(test)]
mod closed_toggle_retention_tests {
    use super::*;
    use cosmic::iced::advanced::{layout, widget::Tree};

    #[test]
    fn closed_inspector_toggle_retains_across_unchanged_frames_and_invalidates_on_change() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = app.workspace.focused().expect("focused card");
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(200.0, 48.0));

        let mut tree = Tree::empty();
        let mut render = |app: &Cagents, open: bool| {
            let mut element = app.pane_inspector_toggle(card, open);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        };

        let builds0 = closed_toggle_builds();
        render(&app, false);
        let builds1 = closed_toggle_builds();
        assert_eq!(builds1, builds0 + 1);

        render(&app, false);
        render(&app, false);
        assert_eq!(closed_toggle_builds(), builds1);

        // Transitioning to open uses live mode, then closing rebuilds retained.
        render(&app, true);
        assert_eq!(closed_toggle_builds(), builds1);
        render(&app, false);
        assert_eq!(closed_toggle_builds(), builds1 + 1);

        // Changing theme invalidates the retained closed toggle.
        app.settings.app_theme = settings::AppTheme::Light;
        render(&app, false);
        assert_eq!(closed_toggle_builds(), builds1 + 2);
    }
}
