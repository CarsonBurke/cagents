//! The workspace view (#7692), behind the `workspace_view` experiment: a mode
//! of the window whose pane strip shows a set of slots, each holding one pane
//! from any channel or worktree, which stay put while the person changes
//! another one.
//!
//! A slot is a reference. The pane it shows stays in its channel and keeps
//! its one session there; the workspace never copies, moves or publishes it.
//! Removing a slot drops the reference and leaves the session running;
//! closing the pane, a separate action, ends it as it does anywhere else.
//!
//! The strip the window draws in this mode is the ordinary pane strip, built
//! from the slots instead of from a channel's panes, so focus, hover,
//! scrolling, resizing and what is kept mounted and warm work as they do in
//! a channel. `durable.active_channel` and `active_workspace` keep naming
//! where the window goes back to when the mode is left.
use super::*;
use crate::model::ChannelId;
use crate::settings::Experiment;
use crate::sidebar::SelectionRow;

/// Window-level workspace-slots runtime state owned by [`Cagents`].
#[derive(Default)]
pub(super) struct State {
    /// The window's workspace: its slots and whether it shows them.
    pub(super) slots: Slots,
    /// Whether the strip on screen is built from the workspace's slots.
    pub(super) installed: bool,
    /// What the next scope shown while the workspace is on puts in its
    /// focused slot.
    pub(super) arrival: Option<Arrival>,
    /// Which slot the pane being opened in the workspace goes into.
    pub(super) placement: Placement,
    /// Whether the scope just installed in the workspace had no open pane
    /// to put in a slot; see [`Cagents::report_empty_arrival`].
    pub(super) arrived_empty: bool,
    /// The panes focused in this window, most recent first, which the slot
    /// picker lists the most recent of first.
    pub(super) recent_panes: Vec<CardId>,
    /// Whether the window's saved view, which holds the workspace, has been
    /// restored, so the strip may follow it.
    pub(super) ready: bool,
    /// Whether a slot's pane gave way to another that shows the same session,
    /// which the strip and the saved view have yet to show; see [`Cagents::replace_slot_pane`].
    replaced: bool,
    /// How far the strip was scrolled when the window was saved, for the
    /// first strip shown.
    pub(super) saved_offset: Option<f32>,
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn default_state_starts_uninstalled_and_marked() {
        let state = State::default();
        assert!(state.slots.is_empty());
        assert!(!state.installed);
        assert!(state.arrival.is_none());
        assert_eq!(state.placement, Placement::Marked);
        assert!(!state.arrived_empty);
        assert!(state.recent_panes.is_empty());
        assert!(!state.ready);
    }
}

/// The slots of a window's workspace, in order, and whether the window shows
/// them. Saved with the window's view, so a window saved before the
/// workspace existed loads with none, and an older build reading this window
/// back ignores it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Slots {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cards: Vec<CardId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    active: bool,
    /// The widths, as fractions of the window, of the slots the person
    /// resized. The others share the window as Fit panes to window would
    /// have them; a pane's own width, which its channel shows, is not used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    widths: Vec<(CardId, f32)>,
    /// The place the window showed when the workspace was entered, which
    /// leaving goes back to when no slot is marked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entered_from: Option<EnteredFrom>,
}

impl Slots {
    /// Has the window open without them. They keep their panes.
    pub(super) fn hide(&mut self) {
        self.active = false;
    }
}

/// A channel, or a worktree or folder outside every channel, that the window
/// showed.
#[derive(Debug, Clone, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) struct EnteredFrom {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
}

/// Where a pane in the workspace is filed, read before it closes so the pane
/// replacing it, as a terminal does a chat returned to it, is filed there.
#[derive(Debug, Clone)]
pub struct Home {
    replaced: CardId,
    /// The channels holding the pane, with its place in each.
    channels: Vec<(ChannelId, usize)>,
    /// The view it was filed in.
    scope: Option<PathBuf>,
}

/// What the slots made of a change in the strip that shows them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Followed {
    /// The slots changed.
    pub(super) changed: bool,
    /// The strip holds a pane no slot does, or lacks one a slot does, so it
    /// has to be built again from the slots.
    pub(super) rebuild: bool,
}

impl Slots {
    /// Whether there is nothing to save.
    pub(super) fn is_empty(&self) -> bool {
        self.cards.is_empty() && !self.active
    }

    /// Hashes what a saved view holds of the slots.
    pub(super) fn hash_saved(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let Self {
            cards,
            active,
            widths,
            entered_from,
        } = self;
        cards.hash(state);
        active.hash(state);
        for (card, width) in widths {
            card.hash(state);
            width.to_bits().hash(state);
        }
        entered_from.hash(state);
    }

    pub(super) fn cards(&self) -> &[CardId] {
        &self.cards
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    pub(super) fn contains(&self, card: CardId) -> bool {
        self.cards.contains(&card)
    }

    /// The width the person gave `card`'s slot, if they resized it.
    pub(super) fn width(&self, card: CardId) -> Option<f32> {
        self.widths
            .iter()
            .find(|(slot, _)| *slot == card)
            .map(|(_, width)| *width)
    }

    /// Keeps the width the person gave `card`'s slot.
    pub(super) fn set_width(&mut self, card: CardId, width: f32) {
        if !self.cards.contains(&card) {
            return;
        }
        match self.widths.iter_mut().find(|(slot, _)| *slot == card) {
            Some((_, kept)) => *kept = width,
            None => self.widths.push((card, width)),
        }
    }

    /// Lets every slot share the window again.
    pub(super) fn clear_widths(&mut self) {
        self.widths.clear();
    }

    /// Puts `card` in slot `slot`, which keeps its width.
    fn replace(&mut self, slot: usize, card: CardId) {
        let replaced = std::mem::replace(&mut self.cards[slot], card);
        for (holder, _) in &mut self.widths {
            if *holder == replaced {
                *holder = card;
            }
        }
    }

    /// Forgets the widths of slots that are gone.
    fn forget_widths(&mut self) {
        let cards = &self.cards;
        self.widths.retain(|(card, _)| cards.contains(card));
    }

    /// Fills an empty workspace with `cards`, the panes the window showed
    /// when the person first entered it.
    pub(super) fn fill_if_empty(&mut self, cards: impl IntoIterator<Item = CardId>) {
        if self.cards.is_empty() {
            for card in cards {
                if !self.cards.contains(&card) {
                    self.cards.push(card);
                }
            }
        }
    }

    /// Shows `card` in the slot that holds `focused`, replacing what that
    /// slot showed; in a new last slot when no slot holds `focused`. A pane
    /// already in a slot stays where it is. Whether the slots changed.
    pub(super) fn open(&mut self, card: CardId, focused: Option<CardId>) -> bool {
        if self.cards.contains(&card) {
            return false;
        }
        match focused.and_then(|focused| self.cards.iter().position(|id| *id == focused)) {
            Some(slot) => self.replace(slot, card),
            None => self.cards.push(card),
        }
        true
    }

    /// Shows `card` where `placement` asks, with `marked` the pane of the
    /// marked slot. Whether the slots changed.
    pub(super) fn place(
        &mut self,
        card: CardId,
        placement: Placement,
        marked: Option<CardId>,
    ) -> bool {
        match placement {
            Placement::Marked => self.open(card, marked),
            Placement::New => self.open(card, None),
            Placement::Slot(slot) => self.put(card, slot),
        }
    }

    /// Shows `card` in slot `slot`, counted from 0: a pane already in
    /// another slot trades places with the one there, and any other replaces
    /// it. Past the last slot, the pane takes a new last slot. Whether the
    /// slots changed.
    fn put(&mut self, card: CardId, slot: usize) -> bool {
        let last = self.cards.len().saturating_sub(1);
        match self.cards.iter().position(|id| *id == card) {
            Some(from) if from == slot.min(last) => false,
            Some(from) if slot < self.cards.len() => {
                // The panes trade places; each slot keeps its width.
                let other = self.cards[slot];
                self.cards.swap(from, slot);
                for (holder, _) in &mut self.widths {
                    if *holder == card {
                        *holder = other;
                    } else if *holder == other {
                        *holder = card;
                    }
                }
                true
            }
            Some(from) => {
                let card = self.cards.remove(from);
                self.cards.push(card);
                true
            }
            None if slot < self.cards.len() => {
                self.replace(slot, card);
                true
            }
            None => {
                self.cards.push(card);
                true
            }
        }
    }

    /// Takes `card`'s slot away. The pane itself is left alone.
    pub(super) fn remove(&mut self, card: CardId) -> bool {
        let before = self.cards.len();
        self.cards.retain(|id| *id != card);
        self.forget_widths();
        self.cards.len() != before
    }

    /// Keeps only the slots whose pane `is_open` says is still open.
    pub(super) fn retain_open(&mut self, is_open: impl Fn(CardId) -> bool) -> bool {
        let before = self.cards.len();
        self.cards.retain(|id| is_open(*id));
        self.forget_widths();
        self.cards.len() != before
    }

    /// Follows what the strip built from these slots has become since.
    ///
    /// The strip's own machinery still changes it: a pane opened here lands
    /// in it focused, beside the pane it was opened from; a closed pane
    /// leaves it; a drag reorders it; a pane arriving passively, as an
    /// adopted terminal does, joins it unfocused. A focused newcomer that
    /// arrived as a slot's pane left, as a chat switched to its terminal
    /// does, takes that slot; otherwise it was opened from the slot left of
    /// it, which it replaces. A slot whose pane
    /// left the strip goes, and the slots take the strip's order. Any other
    /// newcomer does not belong in the strip, which is then built again.
    /// `closing` is a pane the strip is closing, which neither takes a slot
    /// nor counts as one leaving.
    pub(super) fn follow_strip(
        &mut self,
        strip: &[CardId],
        focused: Option<CardId>,
        closing: Option<CardId>,
    ) -> Followed {
        let mut followed = Followed::default();
        let mut left = self
            .cards
            .iter()
            .enumerate()
            .filter(|(_, card)| !strip.contains(card))
            .map(|(slot, _)| slot)
            .collect::<std::collections::VecDeque<_>>();
        for (index, &card) in strip.iter().enumerate() {
            if self.cards.contains(&card) || Some(card) == closing {
                continue;
            }
            if Some(card) != focused {
                followed.rebuild = true;
                continue;
            }
            followed.changed = true;
            if let Some(slot) = left.pop_front() {
                self.replace(slot, card);
                continue;
            }
            let opener = strip[..index]
                .iter()
                .rev()
                .find(|id| self.cards.contains(id))
                .copied();
            match opener.and_then(|opener| self.cards.iter().position(|id| *id == opener)) {
                Some(slot) => {
                    self.replace(slot, card);
                    // The pane it replaced is still in the strip.
                    followed.rebuild = true;
                }
                None => self.cards.insert(0, card),
            }
        }
        let order = strip
            .iter()
            .copied()
            .filter(|card| self.cards.contains(card))
            .collect::<Vec<_>>();
        if order != self.cards {
            followed.changed = true;
            self.cards = order;
            self.forget_widths();
        }
        followed
    }
}

/// What the next scope the window installs while it shows the workspace puts
/// in the focused slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arrival {
    /// This pane, as opening it from the Attention list asks.
    Card(CardId),
    /// Whatever pane the scope focuses, as opening a channel or a checkout
    /// from the sidebar or the palette asks.
    ScopeFocus,
}

/// Which slot the next pane opened in the workspace goes into.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Placement {
    /// The marked slot, replacing its pane, as opening anything does.
    #[default]
    Marked,
    /// A new last slot, as middle-clicking a row or its Open in new slot
    /// asks.
    New,
    /// This slot, counted from 0, as Put in slot N asks.
    Slot(usize),
}

/// What choosing a pane in the slot picker does with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pick {
    /// Puts it in the slot showing this pane, as that slot's Swap asks.
    Replace(CardId),
    /// Puts it in a new last slot, as Add slot asks.
    Add,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Enters the workspace, or leaves it for the place it was entered from.
    Toggle,
    /// Takes the pane's slot away, leaving the pane and its session as they
    /// are in its channel.
    Remove(CardId),
    /// Leaves the workspace for the channel or worktree that holds the pane,
    /// with the pane focused.
    OpenInChannel(CardId),
    /// Puts what Put in slot N names in slot `slot`, counted from 0: the
    /// sidebar `row` that has keyboard focus, or else the focused pane.
    Assign {
        slot: usize,
        row: Option<SelectionRow>,
    },
    /// Opens the slot picker, which lists the open panes no slot shows:
    /// the ones needing attention first, then the working ones, then the
    /// rest, most recently used first.
    Pick(Pick),
    /// Puts `card`, chosen in the slot picker, where `pick` says.
    Choose { pick: Pick, card: CardId },
}

/// How many panes the window remembers having focused, for the slot
/// picker's order.
const RECENT_PANES: usize = 64;

pub(super) const CONTROL_ID: &str = "workspace-view.control";

/// The mark of the slot what is opened next goes into.
const OPENS_HERE: &str = "Opens here";

/// The control in a slot's band that chooses another pane for it.
const SWAP: &str = "Swap";
/// The control that opens a pane in a new slot, beside the tab strip and on
/// an empty workspace alike.
const ADD_SLOT: &str = "Add slot";

pub(super) const ADD_CONTROL_ID: &str = "workspace-view.add";

/// The height of the accent indicator bar along the top of the marked slot.
const SLOT_TARGET_BAR_HEIGHT: f32 = 2.0;
/// Maximum number of quick-add open panes listed on an empty workspace page.
const EMPTY_WORKSPACE_QUICK_PANES: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SlotFrameProps {
    pub(super) slot: usize,
    pub(super) target: bool,
    /// Agent provider running in the slot, if any.
    pub(super) provider: Option<crate::agent::Provider>,
    /// Pane title shown ahead of `origin` when distinct from the channel/folder
    /// name, so two agents from the same channel tell apart in adjacent slots.
    pub(super) pane_title: Option<String>,
    /// Primary origin label (channel title, worktree branch, or folder name).
    pub(super) origin: String,
    /// Secondary project name, shown muted beside `origin` when distinct.
    pub(super) project: Option<String>,
    /// Full tooltip for the origin (e.g. "project · channel").
    pub(super) place: String,
    /// Action label for jumping to this pane's home outside the workspace.
    pub(super) home_label: Option<&'static str>,
    /// Whether another slot sits to the right, so the header aligns its
    /// trailing rule with the pane splitter below.
    pub(super) has_trailing_rule: bool,
}

fn slot_origin_label<'a>(props: &SlotFrameProps) -> Element<'a, Message> {
    let text: Element<'a, Message> = if let Some(pane_title) = props.pane_title.as_deref() {
        let mut combined = pane_title.to_owned();
        let muted_start = combined.len();
        if !props.origin.is_empty() {
            combined.push_str(" \u{b7} ");
            combined.push_str(&props.origin);
        }
        if let Some(project) = props.project.as_deref() {
            combined.push_str(" \u{b7} ");
            combined.push_str(project);
        }
        let end = combined.len();
        let fade = crate::ui_controls::fade_text(combined)
            .class(cosmic::theme::Text::Default)
            .width(Length::Fill);
        if end > muted_start {
            fade.tint(
                muted_start..end,
                cosmic::theme::Text::Custom(design::secondary_text),
            )
            .into()
        } else {
            fade.into()
        }
    } else if props.origin.is_empty() {
        iced::widget::Space::new().width(Length::Fill).into()
    } else if let Some(project) = props.project.as_deref() {
        let combined = format!("{} \u{b7} {project}", props.origin);
        let project_start = props.origin.len();
        let end = combined.len();
        crate::ui_controls::fade_text(combined)
            .class(cosmic::theme::Text::Default)
            .tint(
                project_start..end,
                cosmic::theme::Text::Custom(design::secondary_text),
            )
            .width(Length::Fill)
            .into()
    } else {
        crate::ui_controls::fade_text(props.origin.clone())
            .class(cosmic::theme::Text::Default)
            .width(Length::Fill)
            .into()
    };
    if props.place.is_empty() {
        text
    } else {
        crate::interaction::tooltip(text, props.place.clone())
    }
}

pub(super) fn slot_frame_view<'a>(
    card: CardId,
    props: &SlotFrameProps,
    modal_open: bool,
    pane: Element<'a, Message>,
) -> Element<'a, Message> {
    let slot = props.slot;
    let target = props.target;
    let enabled = !modal_open;

    let mut trailing: Vec<Element<'a, Message>> = Vec::with_capacity(4);
    if target {
        trailing.push(crate::interaction::tooltip(
            crate::ui_controls::badge(OPENS_HERE, design::Tone::Themed(design::accent_color)),
            "What you open next replaces this slot",
        ));
    }
    trailing.push(crate::interaction::tooltip(
        crate::ui_controls::button::quiet(SWAP)
            .icon(Icon::Repeat)
            .compact()
            .name(format!("Swap slot {}", slot + 1))
            .on_press_maybe(enabled.then_some(Message::Slots(Action::Pick(Pick::Replace(card))))),
        "Choose another pane for this slot",
    ));
    if let Some(home_label) = props.home_label {
        trailing.push(
            crate::ui_controls::icon_button(Icon::Open, home_label)
                .dense()
                .name(format!("{home_label} (slot {})", slot + 1))
                .on_press_maybe(enabled.then_some(Message::Slots(Action::OpenInChannel(card))))
                .into(),
        );
    }
    trailing.push(
        crate::ui_controls::icon_button(Icon::Close, "Remove from workspace (keeps pane open)")
            .dense()
            .name(format!("Remove slot {} from workspace", slot + 1))
            .on_press_maybe(enabled.then_some(Message::Slots(Action::Remove(card))))
            .into(),
    );

    let mut band_children: Vec<Element<'a, Message>> = Vec::with_capacity(4);
    band_children.push(slot_number(slot, target));
    if let Some(provider) = props.provider {
        band_children.push(crate::ui_controls::passive_icon(
            crate::ui_controls::provider_icon(provider),
            design::LEADING_ICON_SIZE,
        ));
    }
    band_children.push(slot_origin_label(props));
    band_children.push(
        widget::row::with_children(trailing)
            .spacing(space::XXS)
            .align_y(Alignment::Center)
            .into(),
    );
    let band_row = widget::row::with_children(band_children)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .padding([space::XXS, space::S])
        .width(Length::Fill);

    // Every slot keeps the exact same 2px top indicator band so moving the
    // target mark between slots never shifts pane content vertically.
    let target_bar = widget::container(iced::widget::Space::new())
        .width(Length::Fill)
        .height(Length::Fixed(SLOT_TARGET_BAR_HEIGHT))
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(if target {
                    design::accent_color(theme)
                } else {
                    iced::Color::TRANSPARENT
                })),
                ..Default::default()
            }
        }));

    let header_body = widget::container(widget::column::with_children(vec![
        target_bar.into(),
        band_row.into(),
    ]))
    .width(Length::Fill)
    .class(cosmic::theme::Container::custom(move |theme| {
        let base = design::raised(theme);
        let fill = if target {
            design::mix(base, design::accent_color(theme), 0.10)
        } else {
            base
        };
        widget::container::Style {
            background: Some(iced::Background::Color(fill)),
            ..Default::default()
        }
    }));

    let header: Element<'a, Message> = if props.has_trailing_rule {
        widget::row::with_children(vec![header_body.into(), design::vertical_rule()])
            .height(Length::Shrink)
            .width(Length::Fill)
            .into()
    } else {
        header_body.into()
    };

    widget::column::with_children(vec![header, design::horizontal_rule(), pane])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

impl Cagents {
    /// Whether the experiment is on.
    pub(super) fn slots_enabled(&self) -> bool {
        self.settings.experiment(Experiment::WorkspaceView)
    }

    /// The shortcuts the window does not offer now, so their chords reach
    /// the panes as before: the workspace's while its experiment is off,
    /// Put in slot N while the window shows no slots, the checkouts toggle
    /// while the sidebar's checkouts experiment is off, and Open candidates
    /// while candidates are turned off.
    pub(super) fn withheld_shortcuts(&self) -> workspace_widget::ShortcutSet {
        use workspace_widget::GlobalShortcut;
        let mut withheld = workspace_widget::ShortcutSet::EMPTY;
        if !self.slots_enabled() {
            withheld.insert(GlobalShortcut::ToggleWorkspace);
        }
        if !self.slots_enabled() || !self.slots_ui.installed {
            for slot in GlobalShortcut::ASSIGN_SLOTS {
                withheld.insert(slot);
            }
        }
        if !self.sidebar_checkouts_enabled() {
            withheld.insert(GlobalShortcut::ToggleCheckouts);
        }
        if !self.candidates_enabled() {
            withheld.insert(GlobalShortcut::OpenCandidates);
        }
        withheld
    }

    /// The shortcut `event` presses that the window offers now, so a
    /// withheld one is typing like any other key.
    pub(super) fn offered_global_shortcut(
        &self,
        event: &keyboard::Event,
    ) -> Option<workspace_widget::GlobalShortcut> {
        let shortcuts = &self.settings.keyboard_shortcuts;
        // The terminal's find field answers to what the terminal does, so
        // the chord that opened it finds there again, and to all the rest.
        let in_find = (self.settings.terminal_keeps_shell_keys
            && !self.input_focus.input_trace.keyboard(event).in_field()
            && self
                .workspace
                .focused()
                .is_some_and(|card| self.finding_in_terminal(card)))
        .then_some(workspace_widget::FocusedPane::Terminal {
            keeps_shell_keys: true,
        });
        in_find
            .and_then(|pane| workspace_widget::global_shortcut(event, shortcuts, pane))
            .or_else(|| {
                workspace_widget::global_shortcut(event, shortcuts, self.pressed_pane(event))
            })
            .filter(|command| !self.withheld_shortcuts().contains(*command))
    }

    /// Whether the window is to show its workspace.
    pub(super) fn slots_on(&self) -> bool {
        self.slots_ui.slots.active() && self.slots_enabled()
    }

    /// Whether the strip on screen is the workspace's.
    pub(super) fn slots_shown(&self) -> bool {
        self.slots_ui.installed
    }

    /// The slot what is opened next goes into: the one last clicked or
    /// typed in, which its tab marks "Opens here". A pane the pointer only
    /// crossed on its way elsewhere does not take the mark.
    pub(super) fn slots_target(&self) -> Option<CardId> {
        if !self.slots_ui.installed {
            return None;
        }
        let in_slot = |card: &CardId| self.slots_ui.slots.contains(*card);
        self.placement_anchor()
            .filter(in_slot)
            .or_else(|| self.workspace.focused().filter(in_slot))
    }

    /// Whether `card` is one of the workspace's slots on screen.
    pub(super) fn is_workspace_slot(&self, card: CardId) -> bool {
        self.slots_ui.installed && self.slots_ui.slots.contains(card)
    }

    /// The message a pane's close control and the close shortcut send: in
    /// the workspace they take the slot away, and the pane menu's Close pane
    /// is what ends the session.
    pub(super) fn close_control_message(&self, card: CardId) -> Message {
        if self.is_workspace_slot(card) {
            Message::Slots(Action::Remove(card))
        } else {
            Message::CloseCard(card)
        }
    }

    pub(super) fn handle_slots(&mut self, action: Action) -> Task<Message> {
        if !self.slots_enabled() {
            return Task::none();
        }
        match action {
            Action::Toggle => {
                let entering = !self.slots_ui.slots.active();
                if entering {
                    // Slots whose panes closed since go first, so a
                    // workspace left with none open fills as a new one.
                    let durable = Arc::clone(&self.durable);
                    self.slots_ui
                        .slots
                        .retain_open(|card| card_is_open(&durable, card));
                    let shown = self.workspace.shown().collect::<Vec<_>>();
                    self.slots_ui.slots.fill_if_empty(shown);
                    self.slots_ui.slots.entered_from = Some(EnteredFrom {
                        channel: self.durable.active_channel,
                        path: self.active_workspace.clone(),
                    });
                } else if let Some(card) = self.aim_leaving() {
                    return self.handle_slots(Action::OpenInChannel(card));
                }
                self.slots_ui.slots.set_active(entering);
                let strip = self.reconcile_slots().unwrap_or_else(Task::none);
                Task::batch([strip, self.save_window_view_soon()])
            }
            Action::Remove(card) => {
                if !self.slots_ui.slots.remove(card) {
                    return Task::none();
                }
                // Its pane goes on out of sight; the other slots' panes stay
                // mounted, and share the window again.
                let strip = if self.slots_ui.installed {
                    self.hide_departing_surface(card);
                    let removed = self.workspace.remove_cards(&HashSet::from([card]));
                    let removed = self.apply_viewport(removed, true, DurableChange::None);
                    Task::batch([removed, self.refit_slots()])
                } else {
                    Task::none()
                };
                Task::batch([strip, self.save_window_view_soon()])
            }
            Action::OpenInChannel(card) => {
                // A pane with no place of its own would leave the window
                // somewhere it is not.
                if self.slot_home_label(card).is_none() {
                    return Task::none();
                }
                self.slots_ui.slots.set_active(false);
                let leave = self.reconcile_slots().unwrap_or_else(Task::none);
                let open = self.dispatch(Message::Sidebar(SidebarAction::OpenCard { card }));
                Task::batch([leave, open, self.save_window_view_soon()])
            }
            Action::Assign { slot, row } => {
                if !self.slots_ui.installed {
                    return Task::none();
                }
                if let Some(row) = row {
                    return self.open_row_in_slot(row, Placement::Slot(slot)).1;
                }
                let Some(card) = self
                    .workspace
                    .focused()
                    .filter(|card| self.slots_ui.slots.contains(*card))
                else {
                    return Task::none();
                };
                if !self.slots_ui.slots.place(card, Placement::Slot(slot), None) {
                    return Task::none();
                }
                Task::batch([self.install_slots(), self.save_window_view_soon()])
            }
            Action::Pick(pick) => self.update_palette(palette_ui::Action::PickSlotPane(pick)),
            // As its row in the Attention list would: the channel,
            // selection and read state follow the pane into its slot.
            Action::Choose { pick, card } => match self.slot_pick_placement(pick, card) {
                Some(placement) => self.open_row_in_slot(SelectionRow::Card(card), placement).1,
                None => Task::none(),
            },
        }
    }

    /// The slot picker's `pick`, for slot `card` shows, or a new one: the
    /// slot it fills, counted from 0, or `None` for a new slot or a slot
    /// gone since.
    pub(super) fn picked_slot(&self, pick: Pick) -> Option<usize> {
        match pick {
            Pick::Replace(card) => self
                .slots_ui
                .slots
                .cards()
                .iter()
                .position(|id| *id == card),
            Pick::Add => None,
        }
    }

    /// Where `card`, chosen in the slot picker, goes for `pick`, or `None`
    /// with the reason in `status` when it cannot go there. Checked before
    /// the picker closes, so a refusal stays in it.
    pub(super) fn slot_pick_placement(&mut self, pick: Pick, card: CardId) -> Option<Placement> {
        if !self.slots_ui.installed || self.refuse_palette_pane(card) {
            return None;
        }
        let placement = match pick {
            Pick::Replace(_) => match self.picked_slot(pick) {
                Some(slot) => Placement::Slot(slot),
                None => {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "That slot has left the workspace. Close this list and choose a slot again.",
                    ));
                    return None;
                }
            },
            Pick::Add => Placement::New,
        };
        (!self.refuse_slot_past_most(SelectionRow::Card(card), placement)).then_some(placement)
    }

    /// Whether going to `card`, chosen in the palette, would be refused once
    /// the palette closed, saying why in `status`; checked while the
    /// palette can still show the reason.
    pub(super) fn refuse_palette_pane(&mut self, card: CardId) -> bool {
        if !card_is_open(&self.durable, card) || self.closes_out_of_sight(card) {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That pane is no longer open. Choose another.",
            ));
            return true;
        }
        // Going to the pane waits for the focused repository's save, as
        // any open does.
        if self.focused_repository_is_saving() {
            self.report_command_awaits_save();
            return true;
        }
        false
    }

    /// Notes the focused pane as the most recently used, for the slot
    /// picker's order. Run at the end of every update; a pane already first
    /// costs a comparison.
    pub(super) fn note_recent_pane(&mut self) {
        let Some(card) = self.workspace.focused() else {
            return;
        };
        if self.slots_ui.recent_panes.first() == Some(&card) {
            return;
        }
        self.slots_ui.recent_panes.retain(|id| *id != card);
        self.slots_ui.recent_panes.insert(0, card);
        self.slots_ui.recent_panes.truncate(RECENT_PANES);
    }

    /// Where the slot picker lists `card` when nothing is typed, smallest
    /// first: by what it needs (attention or a look, then work in progress, then
    /// neither), with an application page such as Settings after the
    /// conversations and terminals that need as much, then by how recently
    /// it was used: focused here, chosen in the palette (`palette_recent`,
    /// its place among the palette's recent results), or else opened, the
    /// newest first.
    pub(super) fn slot_pick_rank(&self, card: CardId, palette_recent: usize) -> (usize, usize) {
        let attention = self.sidebar_state.card_attention(card);
        let need = if attention.needs_attention() || attention.unread != 0 {
            0
        } else if attention.only_in_progress() {
            1
        } else {
            2
        };
        let index = self.card_index(card);
        let page = index
            .and_then(|index| self.durable.cards.get(index))
            .is_some_and(|state| state.kind.is_utility());
        let recency = self
            .slots_ui
            .recent_panes
            .iter()
            .position(|id| *id == card)
            .or_else(|| (palette_recent != usize::MAX).then(|| RECENT_PANES + palette_recent))
            .or_else(|| index.map(|index| 2 * RECENT_PANES + (self.durable.cards.len() - index)))
            .unwrap_or(usize::MAX);
        (2 * need + usize::from(page), recency)
    }

    /// The pane opening `row` brings: the pane itself, or the one a channel
    /// focuses, if it has one open.
    fn arriving_pane(&self, row: SelectionRow) -> Option<CardId> {
        match row {
            SelectionRow::Card(card) => Some(card),
            SelectionRow::Channel(id) => worktree_ui::channel_focus(&self.durable, id),
            SelectionRow::Project(_) | SelectionRow::Worktree(..) => None,
        }
    }

    /// Whether opening `row` in a new slot would add one, rather than go to
    /// the slot already showing its pane.
    pub(super) fn opens_a_new_slot(&self, row: SelectionRow) -> bool {
        self.arriving_pane(row)
            .is_some_and(|card| !self.slots_ui.slots.contains(card))
    }

    /// Whether the workspace has as many slots as Panes side by side allows.
    pub(super) fn slots_full(&self) -> bool {
        self.slots_ui.slots.cards().len() >= self.panes_side_by_side()
    }

    /// Whether opening `row` at `placement` would add a slot past the most
    /// Panes side by side allows, which is refused with a notice saying so.
    /// A pane a slot already holds only moves, which adds none, and a
    /// channel brings the pane it would focus, or none when it has none.
    pub(super) fn refuse_slot_past_most(
        &mut self,
        row: SelectionRow,
        placement: Placement,
    ) -> bool {
        let slots = self.slots_ui.slots.cards().len();
        let adds = match placement {
            Placement::Marked => false,
            Placement::New => true,
            Placement::Slot(slot) => slot >= slots,
        };
        let new_pane = self.opens_a_new_slot(row);
        let most = self.panes_side_by_side();
        if !adds || !new_pane || slots < most {
            return false;
        }
        self.status = Some(
            TransientNotice::warning(Raised::Asked, if slots == most {
                format!("The workspace has {most} slots, the most your settings allow.")
            } else {
                format!("The workspace has {slots} slots, and your settings allow {most}.")
            })
            .with_details(
                "Put the pane in one of the slots instead, remove a slot, or raise Most panes side by side in Settings > Appearance.",
            )
            .with_key(NoticeKey::SlotLimit),
        );
        true
    }

    /// Starts Put in slot `slot`, counted from 0, which asks which sidebar
    /// row has keyboard focus before it chooses what to put there.
    pub(super) fn begin_assign_slot(&mut self, slot: usize) -> Task<Message> {
        if !self.slots_ui.installed {
            return Task::none();
        }
        // Every row drawn, and every channel and pane wherever its row is:
        // under its project, in the Attention list or under In progress. A
        // focused checkout row is found too, and puts nothing anywhere rather
        // than move a pane the person is not looking at.
        let shown = self.visible_sidebar_rows();
        let channels = self
            .durable
            .channels
            .iter()
            .map(|channel| SelectionRow::Channel(channel.id));
        let cards = self
            .durable
            .cards
            .iter()
            .map(|card| SelectionRow::Card(card.id));
        let rows = shown.into_iter().chain(channels).chain(cards).collect();
        sidebar::focused_row(rows)
            .map(move |row| cosmic::Action::App(Message::Slots(Action::Assign { slot, row })))
    }

    /// Puts `card`, which something asked to focus, in the marked slot when
    /// the workspace shows and no slot holds it, so every way of going to a
    /// pane (the palette, a notification, an automation) works as opening
    /// it does. Whether it did.
    pub(super) fn open_in_slot(&mut self, card: CardId) -> Option<Task<Message>> {
        let placement = std::mem::take(&mut self.slots_ui.placement);
        // Only a numbered slot moves a pane a slot already holds.
        let held = self.slots_ui.slots.contains(card) && !matches!(placement, Placement::Slot(_));
        if !self.slots_ui.installed || held || !card_is_open(&self.durable, card) {
            return None;
        }
        let target = self.slots_target();
        if !self.slots_ui.slots.place(card, placement, target) {
            return None;
        }
        Some(Task::batch([
            self.install_slots(),
            self.save_window_view_soon(),
        ]))
    }

    /// Shows `card` in `opener`'s slot (or the marked slot when `opener` is
    /// absent or not in a slot) and focuses it, when the workspace is showing
    /// and no slot holds `card` yet. Returns `None` when `card` is already in
    /// a slot or the workspace is not showing.
    pub(super) fn show_in_slot_for(
        &mut self,
        card: CardId,
        opener: Option<CardId>,
    ) -> Option<Task<Message>> {
        if !self.slots_ui.installed
            || self.slots_ui.slots.contains(card)
            || !card_is_open(&self.durable, card)
        {
            return None;
        }
        let anchor = opener
            .filter(|id| self.slots_ui.slots.contains(*id))
            .or_else(|| self.slots_target());
        if !self.slots_ui.slots.open(card, anchor) {
            return None;
        }
        self.slots_ui.placement = Placement::Marked;
        self.slots_ui.arrival = Some(Arrival::Card(card));
        Some(Task::batch([
            self.install_slots(),
            self.save_window_view_soon(),
        ]))
    }

    /// Notes that the next scope installed while the workspace shows puts
    /// `arrival` in the focused slot rather than replacing the strip.
    pub(super) fn arrive_in_slots(&mut self, arrival: Arrival) {
        if self.slots_ui.installed {
            self.slots_ui.arrival = Some(arrival);
        }
    }

    /// Puts what was arriving in the focused slot now, when no scope was
    /// installed to take it, as when the pane's own scope was already the
    /// one the window returns to. Whether a slot changed.
    pub(super) fn settle_slots_arrival(&mut self) -> Task<Message> {
        match self.slots_ui.arrival.take() {
            Some(Arrival::Card(card)) if self.slots_ui.installed => {
                let target = self.slots_target();
                let placement = std::mem::take(&mut self.slots_ui.placement);
                if self.slots_ui.slots.place(card, placement, target) {
                    Task::batch([self.install_slots(), self.save_window_view_soon()])
                } else {
                    Task::none()
                }
            }
            _ => Task::none(),
        }
    }

    /// The strip the workspace shows: its slots' open panes, in order, with
    /// the pane arriving, if any, in the focused slot. `scope_focus` is the
    /// pane the scope being installed would have focused.
    pub(super) fn slots_strip(&mut self, scope_focus: Option<CardId>) -> (Workspace, bool) {
        let before = self.slots_ui.slots.clone();
        let target = self.slots_target();
        let arrival = self.slots_ui.arrival.take();
        let arrived = match arrival {
            Some(Arrival::Card(card)) => Some(card),
            Some(Arrival::ScopeFocus) => scope_focus,
            None => None,
        };
        let durable = Arc::clone(&self.durable);
        let arrived = arrived.filter(|card| card_is_open(&durable, *card));
        let placement = std::mem::take(&mut self.slots_ui.placement);
        if let Some(card) = arrived {
            self.slots_ui.slots.place(card, placement, target);
        }
        // A slot whose pane was closed while the strip showed something
        // else, or before a restart, goes.
        self.slots_ui
            .slots
            .retain_open(|card| card_is_open(&durable, card));
        let cards = self
            .slots_ui
            .slots
            .cards()
            .iter()
            .filter_map(|card| self.card_state(*card))
            .map(Self::workspace_card)
            .collect::<Vec<_>>();
        let mut strip = Self::fitted_slots_strip(
            &self.slots_ui.slots,
            cards,
            self.workspace.viewport_width(),
            self.panes_side_by_side(),
        );
        if let Some(card) = [
            arrived,
            target,
            self.workspace.focused(),
            self.durable.focused,
        ]
        .into_iter()
        .flatten()
        .find(|card| self.slots_ui.slots.contains(*card))
        {
            let _ = strip.focus(card);
        }
        let changed = self.slots_ui.slots != before;
        (strip, changed)
    }

    /// Installs `strip`, the workspace's, saving the window's view soon when
    /// its slots `changed` on the way.
    pub(super) fn install_slots_strip(
        &mut self,
        (strip, changed): (Workspace, bool),
        change: DurableChange,
    ) -> Task<Message> {
        self.slots_ui.installed = true;
        let offset = self.slots_ui.saved_offset.take();
        let installed = self.install_strip(strip, offset, change);
        if changed {
            Task::batch([installed, self.save_window_view_soon()])
        } else {
            installed
        }
    }

    /// A strip of `cards` in a viewport `viewport` wide. A slot the person
    /// resized keeps its width; the others are as wide as Fit panes to
    /// window would make them, as many side by side as the minimum pane
    /// width and the person's `most` allow. The widths are the workspace's; the panes keep theirs
    /// in their channels.
    fn fitted_slots_strip(
        slots: &Slots,
        mut cards: Vec<WorkspaceCard>,
        viewport: f32,
        most: usize,
    ) -> Workspace {
        let strip = |cards| Workspace::with_cards(WorkspaceConfig::default(), cards);
        let fitted = strip(cards.clone()).ok().and_then(|mut measured| {
            measured.resize_viewport(viewport);
            measured.fitted_width(most)
        });
        for card in &mut cards {
            if let Some(width) = slots.width(card.id).map(CardWidth::Fraction).or(fitted) {
                card.width = width;
            }
        }
        strip(cards).unwrap_or_default()
    }

    /// Shows the workspace's slots in the strip, in place of whatever it
    /// showed.
    pub(super) fn install_slots(&mut self) -> Task<Message> {
        let strip = self.slots_strip(None);
        self.install_slots_strip(strip, DurableChange::Navigation)
    }

    /// Gives the slot showing `replaced` to `card`, which shows the same
    /// session in its place, as a shared pane does this window's own.
    pub(super) fn replace_slot_pane(&mut self, replaced: CardId, card: CardId) {
        let slots = &mut self.slots_ui.slots;
        let Some(slot) = slots.cards.iter().position(|id| *id == replaced) else {
            return;
        };
        if slots.contains(card) {
            return;
        }
        slots.replace(slot, card);
        self.slots_ui.replaced = true;
        if self.slots_shown() && self.workspace.focused() == Some(replaced) {
            self.slots_ui.arrival = Some(Arrival::Card(card));
        }
    }

    /// Records where leaving the workspace returns when a restored workspace
    /// has none yet, as one saved while the experiment was off does.
    pub(super) fn ensure_slots_entered_from(&mut self) -> Task<Message> {
        if self.slots_ui.slots.entered_from.is_none() {
            self.slots_ui.slots.entered_from = Some(EnteredFrom {
                channel: self.durable.active_channel,
                path: self.active_workspace.clone(),
            });
            self.save_window_view_soon()
        } else {
            Task::none()
        }
    }

    /// Brings the strip in line with the mode: shows the workspace while it
    /// is on, shows the place the window returns to once it is off (the
    /// person left it, or turned the experiment off), and otherwise follows
    /// what the strip's own machinery did to the slots. `None` when nothing
    /// changed.
    pub(super) fn reconcile_slots(&mut self) -> Option<Task<Message>> {
        if !self.slots_ui.ready {
            return None;
        }
        let on = self.slots_on();
        let replaced = std::mem::take(&mut self.slots_ui.replaced);
        if on && self.slots_ui.installed && replaced {
            return Some(Task::batch([
                self.install_slots(),
                self.save_window_view_soon(),
            ]));
        }
        if !on && !self.slots_ui.installed && replaced {
            return Some(self.save_window_view_soon());
        }
        if on != self.slots_ui.installed {
            return Some(if on {
                // The scope keeps its camera, focus and order as the
                // window leaves it for the workspace.
                self.snapshot_workspace_scope();
                // Back on after the experiment was off: entered from here.
                let save = self.ensure_slots_entered_from();
                Task::batch([self.install_slots(), save])
            } else if self.slots_enabled() {
                self.slots_ui.arrival = None;
                self.leave_slots()
            } else {
                // The experiment was turned off with the workspace showing:
                // the window leaves it as Leave workspace would.
                self.slots_ui.arrival = None;
                let open = self.aim_leaving();
                // Turned back on, the workspace is entered from wherever the
                // window is then.
                self.slots_ui.slots.entered_from = None;
                let save = self.save_window_view_soon();
                let leave = self.leave_slots();
                let open = open.map_or_else(Task::none, |card| {
                    self.dispatch(Message::Sidebar(SidebarAction::OpenCard { card }))
                });
                Task::batch([leave, open, save])
            });
        }
        if !on
            || self
                .workspace
                .order()
                .eq(self.slots_ui.slots.cards().iter().copied())
        {
            return None;
        }
        let strip = self.workspace.order().collect::<Vec<_>>();
        let slots = self.slots_ui.slots.cards().len();
        let closing = self
            .workspace
            .pending_close()
            .map(|pending| pending.unmounting);
        let followed = self
            .slots_ui
            .slots
            .follow_strip(&strip, self.workspace.focused(), closing);
        let rebuild = if followed.rebuild {
            self.install_slots()
        } else if self.slots_ui.slots.cards().len() < slots {
            // A slot whose pane closed goes as a removed one does, and the
            // others share the window again.
            self.refit_slots()
        } else {
            Task::none()
        };
        let save = if followed.changed {
            self.save_window_view_soon()
        } else {
            Task::none()
        };
        (followed.changed || followed.rebuild).then(|| Task::batch([rebuild, save]))
    }

    /// Where leaving the workspace goes: to what the person was last
    /// working in, the home of the marked slot's pane, which is returned
    /// for the caller to open; or with no such pane, back to the place the
    /// workspace was entered from, which this makes the window's scope.
    fn aim_leaving(&mut self) -> Option<CardId> {
        if !self.slots_ui.installed {
            return None;
        }
        if let Some(card) = self
            .slots_target()
            .filter(|card| self.slot_home_label(*card).is_some())
        {
            return Some(card);
        }
        if let Some(EnteredFrom { channel, path }) = self.slots_ui.slots.entered_from.clone() {
            let channel = channel.filter(|id| {
                self.durable
                    .channels
                    .iter()
                    .any(|candidate| candidate.id == *id)
            });
            Arc::make_mut(&mut self.durable).active_channel = channel;
            if channel.is_none() {
                self.active_workspace = path;
            }
        }
        None
    }

    /// Gives the slots nobody sized the fitted width again, as a slot
    /// leaving lets the rest share the window.
    fn refit_slots(&mut self) -> Task<Message> {
        let most = self.panes_side_by_side();
        let slots = &self.slots_ui.slots;
        let Some(update) = self
            .workspace
            .fit_panes_keeping(most, |card| slots.width(card).is_some())
        else {
            return Task::none();
        };
        self.apply_viewport(update, true, DurableChange::None)
    }

    /// Shows the channel, worktree or home the window returns to when it
    /// leaves the workspace. The workspace's strip stays installed until
    /// that scope replaces it, so nothing of it is taken for the scope's
    /// own order, focus or camera on the way out.
    fn leave_slots(&mut self) -> Task<Message> {
        let shown = if let Some(channel) = self.durable.active_channel {
            self.show_channel(channel, DurableChange::Navigation)
        } else if let Some(path) = self.active_workspace.clone() {
            self.show_worktree(path, false, DurableChange::Navigation).1
        } else {
            Task::none()
        };
        // Home, or a scope that refused to show, as a worktree being
        // deleted does.
        if self.slots_ui.installed {
            return Task::batch([shown, self.restore_home(true, false)]);
        }
        shown
    }

    /// Files `card`, opened in the workspace, with the pane it was opened
    /// from: the pane whose inspector emitted the action when present, else
    /// the marked pane, in its channel or in the view that pane was filed in.
    /// A pane in neither belongs where its directory puts it.
    pub(super) fn register_slots_card(&mut self, card: CardId) {
        let opener = self
            .inspector_action_card
            .filter(|opener| *opener != card && self.workspace.card(*opener).is_some())
            .or_else(|| self.placement_anchor().filter(|opener| *opener != card));
        if let Some(opener) = opener {
            self.file_beside(card, opener);
        }
    }

    /// Files `card` where `opener` is filed: in its channel or its view.
    pub(super) fn file_beside(&mut self, card: CardId, opener: CardId) {
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(channel) = durable
            .channels
            .iter_mut()
            .find(|channel| channel.cards.contains(&opener))
        {
            if !channel.cards.contains(&card) {
                channel.cards.push(card);
            }
            return;
        }
        if !durable.card_scopes.contains_key(&card)
            && let Some(view) = durable.card_scopes.get(&opener).cloned()
        {
            durable.card_scopes.insert(card, view);
        }
    }

    /// Where `card` is filed while the window shows its workspace, for the
    /// pane that replaces it to take: none otherwise, where the strip is the
    /// card's channel and a newcomer is filed there anyway.
    pub(super) fn slots_home(&self, card: CardId) -> Option<Home> {
        self.slots_shown().then(|| Home {
            replaced: card,
            channels: self
                .durable
                .channels
                .iter()
                .filter_map(|channel| {
                    let index = channel.cards.iter().position(|held| *held == card)?;
                    Some((channel.id, index))
                })
                .collect(),
            scope: self.durable.card_scopes.get(&card).cloned(),
        })
    }

    /// Files `card`, which replaces the pane `home` was read from, where
    /// that pane was: in its channels at its place, or in its view. The pane
    /// beside it in the workspace may come from anywhere, so filing it by
    /// its opener, as a new pane is, would move it to another channel.
    pub(super) fn file_slots_replacement(&mut self, card: CardId, home: Home) {
        let durable = Arc::make_mut(&mut self.durable);
        for (id, index) in home.channels {
            if let Some(channel) = durable.channels.iter_mut().find(|channel| channel.id == id)
                && !channel.cards.contains(&card)
            {
                channel.cards.insert(index.min(channel.cards.len()), card);
                if channel.focused == Some(home.replaced) {
                    channel.focused = Some(card);
                }
            }
        }
        if let Some(scope) = home.scope {
            durable.card_scopes.insert(card, scope);
        }
    }

    /// The workspace's control in the header: shows whether the window
    /// shows its workspace, and enters or leaves it.
    pub(super) fn slots_control(&self) -> Option<Element<'_, Message>> {
        if !self.slots_enabled() {
            return None;
        }
        let shown = self.slots_ui.installed;
        let tip = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::ToggleWorkspace,
            &self.settings.keyboard_shortcuts,
            if shown {
                "Leave workspace"
            } else {
                "Enter workspace"
            },
        );
        Some(
            crate::ui_controls::icon_button(Icon::Grid, tip)
                .id(widget::Id::new(CONTROL_ID))
                .selected(shown)
                .on_press_maybe((!self.modal_is_open()).then_some(Message::Slots(Action::Toggle)))
                .into(),
        )
    }

    /// Says that the channel or checkout `name` just opened in the
    /// workspace had no open pane to put in a slot, when it had none, as
    /// the slots then stay as they were.
    pub(super) fn report_empty_arrival(&mut self, name: Option<String>) {
        if !std::mem::take(&mut self.slots_ui.arrived_empty) || !self.slots_ui.installed {
            return;
        }
        let subject = name.map_or_else(
            || "That place".to_owned(),
            |name| format!("\u{201c}{name}\u{201d}"),
        );
        self.status = Some(
            TransientNotice::warning(
                Raised::Asked,
                format!("{subject} has no open panes to put in a slot."),
            )
            .with_details("To start one, leave the workspace, then open it."),
        );
    }

    /// What the window shows in a workspace with no slots: what the workspace
    /// does, quick one-click access to open panes from any channel, and the
    /// primary action to pick or leave.
    pub(super) fn slots_empty_view(&self) -> Element<'_, Message> {
        let enabled = !self.modal_is_open();
        let mut available: Vec<CardId> = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                card.existence.is_open()
                    && !self.slots_ui.slots.contains(card.id)
                    && !self.closes_out_of_sight(card.id)
            })
            .map(|card| card.id)
            .collect();
        available.sort_by_key(|card| self.slot_pick_rank(*card, usize::MAX));
        let total_open = available.len();

        let actions = widget::row::with_children(vec![
            crate::ui_controls::button::primary(ADD_SLOT)
                .icon(Icon::Plus)
                .on_press_maybe(enabled.then_some(Message::Slots(Action::Pick(Pick::Add))))
                .into(),
            crate::interaction::tooltip(
                crate::ui_controls::button::quiet("Leave workspace")
                    .on_press_maybe(enabled.then_some(Message::Slots(Action::Toggle))),
                workspace_widget::shortcut_tooltip(
                    workspace_widget::GlobalShortcut::ToggleWorkspace,
                    &self.settings.keyboard_shortcuts,
                ),
            ),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);

        let mut content: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::passive_icon(Icon::Grid, 32),
            design::display("Workspace").into(),
            design::body(
                "Keep panes from any project or channel side by side without moving them.",
            )
            .into(),
            actions.into(),
        ];

        if total_open > 0 {
            let mut rows: Vec<Element<'_, Message>> = Vec::new();
            for (index, card) in available
                .into_iter()
                .take(EMPTY_WORKSPACE_QUICK_PANES)
                .enumerate()
            {
                if index > 0 {
                    rows.push(design::horizontal_rule());
                }
                let title = self.slot_card_title(card);
                let origin = self.slot_origin_summary(card, &title);
                let attention = self.sidebar_state.card_attention(card);
                let mut cells: Vec<Element<'_, Message>> = vec![
                    widget::icon(self.card_icon(card))
                        .size(design::ROW_ICON_SIZE)
                        .into(),
                    if let Some(origin) = origin.as_deref() {
                        let line = format!("{title} \u{b7} {origin}");
                        let origin_start = title.len();
                        let end = line.len();
                        crate::ui_controls::fade_text(line)
                            .tint(
                                origin_start..end,
                                cosmic::theme::Text::Custom(design::secondary_text),
                            )
                            .width(Length::Fill)
                            .into()
                    } else {
                        crate::ui_controls::fade_text(title.clone())
                            .width(Length::Fill)
                            .into()
                    },
                ];
                if let Some(indicator) = sidebar::pane_attention_indicator(attention) {
                    cells.push(indicator);
                }
                cells.push(crate::ui_controls::passive_icon(
                    Icon::Plus,
                    design::LEADING_ICON_SIZE,
                ));
                let accessible_name = match origin.as_deref() {
                    Some(origin) => format!("Add {title} ({origin}) to workspace"),
                    None => format!("Add {title} to workspace"),
                };
                let row = widget::button::custom(
                    widget::row::with_children(cells)
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .height(Length::Fill)
                        .width(Length::Fill),
                )
                .name(accessible_name)
                .class(sidebar::highlighted_row_style(false))
                .padding([0.0, space::S])
                .height(Length::Fixed(40.0))
                .width(Length::Fill)
                .on_press_maybe(enabled.then_some(Message::Slots(Action::Choose {
                    pick: Pick::Add,
                    card,
                })));
                rows.push(row.into());
            }

            let mut list_header: Vec<Element<'_, Message>> = vec![
                design::caption("Open panes").into(),
                crate::ui_controls::count_badge(
                    total_open.to_string(),
                    crate::ui_controls::CountTone::Neutral,
                ),
            ];
            if total_open > EMPTY_WORKSPACE_QUICK_PANES {
                list_header.push(iced::widget::Space::new().width(Length::Fill).into());
                list_header.push(
                    design::caption(format!(
                        "Showing {EMPTY_WORKSPACE_QUICK_PANES} of {total_open}"
                    ))
                    .into(),
                );
            }

            let card_list = widget::container(widget::column::with_children(rows))
                .padding([space::XXS, space::XXS])
                .width(Length::Fill)
                .class(design::surface(
                    Some(design::raised),
                    [design::RADIUS_M; 4],
                    true,
                ));

            content.push(
                widget::column::with_children(vec![
                    widget::row::with_children(list_header)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into(),
                    card_list.into(),
                ])
                .spacing(space::XS)
                .width(Length::Fill)
                .into(),
            );
        } else {
            content.push(
                design::caption(
                    "No panes are open yet. Leave workspace, then open a channel from Projects to start one.",
                )
                .into(),
            );
        }

        let mut hints: Vec<(&[&str], &str)> = vec![(&["Middle-click"][..], "open in new slot")];
        let toggle_chord = workspace_widget::primary_shortcut(
            workspace_widget::GlobalShortcut::ToggleWorkspace,
            &self.settings.keyboard_shortcuts,
        );
        let toggle_keys: Vec<&str> = toggle_chord.as_deref().into_iter().collect();
        if !toggle_keys.is_empty() {
            hints.push((toggle_keys.as_slice(), "toggle workspace"));
        }
        content.push(crate::interaction::key_hints(hints));

        widget::container(
            widget::container(widget::column::with_children(content).spacing(space::L))
                .padding(space::XL)
                .width(Length::Fill)
                .max_width(480),
        )
        .center(Length::Fill)
        .padding(space::XL)
        .into()
    }

    /// Whether the header compacts `Add slot` to an icon-only target so narrow
    /// viewports keep room for the tab strip.
    pub(super) fn slots_add_compact(&self) -> bool {
        let width = self.workspace.viewport_width();
        width > 0.0 && width < design::NARROW_WORKSPACE_WIDTH
    }

    /// Add slot, beside the workspace's control while the window shows it:
    /// chooses a pane for a new last slot, or says the workspace is full.
    pub(super) fn slots_add_control(&self) -> Option<Element<'_, Message>> {
        if !self.slots_enabled() || !self.slots_ui.installed {
            return None;
        }
        let full = self.slots_full();
        let pressable = !full && !self.modal_is_open();
        let used = self.slots_ui.slots.cards().len();
        let most = self.panes_side_by_side();
        let full_reason = format!(
            "Slots full ({used} of {most}): raise Most panes side by side in Settings > Appearance"
        );
        let open_tip = format!("Add slot ({used} of {most})");
        if self.slots_add_compact() {
            let mut control = crate::ui_controls::icon_button(Icon::Plus, open_tip)
                .name(ADD_SLOT)
                .id(widget::Id::new(ADD_CONTROL_ID))
                .on_press_maybe(pressable.then_some(Message::Slots(Action::Pick(Pick::Add))));
            if full {
                control = control.disabled_reason(full_reason);
            }
            return Some(control.into());
        }
        // Named rather than a bare plus on wide viewports, where the tab
        // strip's New tab already sits on the left.
        let mut control = crate::ui_controls::button::quiet(ADD_SLOT)
            .icon(Icon::Plus)
            .compact()
            .id(widget::Id::new(ADD_CONTROL_ID))
            .on_press_maybe(pressable.then_some(Message::Slots(Action::Pick(Pick::Add))));
        if full {
            control = control.disabled_reason(full_reason);
            Some(control.into())
        } else {
            Some(crate::interaction::tooltip(control, open_tip))
        }
    }

    /// The number a slot's tab leads with, which the accent fills on the
    /// slot what is opened next goes into, so a slot scrolled out of sight
    /// can still be told apart and reached with Alt and its number.
    pub(super) fn slots_tab_mark(&self, card: CardId) -> Option<Element<'_, Message>> {
        let (slot, target) = self.slots_tab_slot(card)?;
        Some(slot_number(slot, target))
    }

    /// What a slot's tab tip adds: its number, and on the marked slot what
    /// the mark means.
    pub(super) fn slots_tab_note(&self, card: CardId) -> Option<String> {
        let (slot, target) = self.slots_tab_slot(card)?;
        let slot = slot + 1;
        Some(if target {
            format!("Slot {slot} \u{b7} {OPENS_HERE}: what you open next replaces this pane")
        } else {
            format!("Slot {slot}")
        })
    }

    /// The slot `card` is in, and whether it is the marked one, while the
    /// window shows its workspace.
    fn slots_tab_slot(&self, card: CardId) -> Option<(usize, bool)> {
        if !self.slots_ui.installed {
            return None;
        }
        let slot = self
            .slots_ui
            .slots
            .cards()
            .iter()
            .position(|id| *id == card)?;
        Some((slot, self.slots_target() == Some(card)))
    }

    /// Owned props for [`slot_frame_view`].
    pub(super) fn slot_frame_props(&self, card: CardId) -> SlotFrameProps {
        let (slot, target) = self.slots_tab_slot(card).unwrap_or_default();
        let (origin, project, mut place, home_label) = self.slot_frame_origin(card);
        let provider = self.card_provider(card);
        let pane_title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned())
            .filter(|title| !title.is_empty() && *title != origin);
        if let Some(title) = &pane_title {
            if place.is_empty() {
                place = title.clone();
            } else {
                place = format!("{title} \u{b7} {place}");
            }
        }
        if let Some(provider) = provider.map(crate::agent::Provider::label) {
            if place.is_empty() {
                place = provider.to_owned();
            } else if !place.contains(provider) {
                place.push_str(" \u{b7} ");
                place.push_str(provider);
            }
        }
        let has_trailing_rule = slot + 1 < self.slots_ui.slots.cards().len();
        SlotFrameProps {
            slot,
            target,
            provider,
            pane_title,
            origin,
            project,
            place,
            home_label,
            has_trailing_rule,
        }
    }

    /// Resolves a slot's origin, secondary project, full tooltip place, and
    /// home-navigation label in a single lookup of its home place.
    fn slot_frame_origin(
        &self,
        card: CardId,
    ) -> (String, Option<String>, String, Option<&'static str>) {
        match self.slot_home_place(card) {
            Some(HomePlace::Channel(channel)) => {
                let project = self.sidebar_model.project(channel.project_id);
                let title = channel_ui::channel_display_title(channel, project).into_owned();
                let (project_name, place) = match project {
                    Some(project) => {
                        let place = format!("{} \u{b7} {title}", project.name);
                        let secondary = (project.name != title).then(|| project.name.clone());
                        (secondary, place)
                    }
                    None => (None, title.clone()),
                };
                (title, project_name, place, Some("Open in its channel"))
            }
            Some(HomePlace::Checkout(path)) => {
                let Some(folder) = path.file_name().map(|name| name.to_string_lossy()) else {
                    return (String::new(), None, String::new(), None);
                };
                match self.checkout_project(path) {
                    Some((project, None)) => (
                        project.name.clone(),
                        None,
                        project.name.clone(),
                        Some("Open in its folder"),
                    ),
                    Some((project, Some(worktree))) => {
                        let branch = worktree
                            .branch
                            .as_deref()
                            .map(|branch| branch.strip_prefix("refs/heads/").unwrap_or(branch));
                        let origin = branch.unwrap_or(&folder).to_owned();
                        let place = format!("{} \u{b7} {origin}", project.name);
                        let project_name = (project.name != origin).then(|| project.name.clone());
                        (origin, project_name, place, Some("Open in its worktree"))
                    }
                    None => {
                        let name = folder.into_owned();
                        (name.clone(), None, name, None)
                    }
                }
            }
            None => (String::new(), None, String::new(), None),
        }
    }

    /// The origin parts for a slot header: primary origin (channel title,
    /// worktree branch, or folder) and optional secondary project name.
    fn slot_origin_parts(&self, card: CardId) -> (String, Option<String>) {
        let (origin, project, _, _) = self.slot_frame_origin(card);
        (origin, project)
    }

    /// The title to display for `card` in workspace lists (empty-state quick
    /// add and slot picker context), resolving a primary chat's channel name
    /// even when the pane is off-screen and has no synced tab chrome.
    pub(super) fn slot_card_title(&self, card: CardId) -> String {
        if let Some(chrome) = self.card_chrome.get(&card) {
            return chrome.title.clone();
        }
        let Some(state) = self.card_state(card) else {
            return "Pane".into();
        };
        self.card_display_title_in_channel(state, || {
            self.leading_channel(
                state,
                channels_holding(&self.durable.channels, card)
                    .find(|channel| !channel.title.is_empty()),
            )
        })
        .to_owned()
    }

    /// Concise origin metadata for `card` beside its `title`, deduplicating
    /// the channel name when it already matches `title`.
    pub(super) fn slot_origin_summary(&self, card: CardId, title: &str) -> Option<String> {
        let (origin, project) = self.slot_origin_parts(card);
        let origin = (!origin.is_empty() && origin != title).then_some(origin);
        match (origin, project) {
            (Some(origin), Some(project)) => Some(format!("{origin} / {project}")),
            (Some(origin), None) => Some(origin),
            (None, Some(project)) => Some(project),
            (None, None) => None,
        }
    }

    /// Frames a slot's pane under a band naming its slot, outlined in the
    /// accent with "Opens here" in the band on the slot what is opened next
    /// goes into. Every slot has the same frame and band, so the mark moving
    /// changes no pane's widgets, and the label shows at any slot width
    /// without covering the pane.
    pub(super) fn slot_frame<'a>(
        &self,
        card: CardId,
        pane: Element<'a, Message>,
    ) -> Element<'a, Message> {
        slot_frame_view(
            card,
            &self.slot_frame_props(card),
            self.modal_is_open(),
            pane,
        )
    }

    /// Where a slot's pane lives outside the workspace: the channel holding
    /// it, or else the checkout it works in, as opening the pane from the
    /// sidebar finds it.
    fn slot_home_place(&self, card: CardId) -> Option<HomePlace<'_>> {
        if let Some(channel) = channels_holding(&self.durable.channels, card).next() {
            return Some(HomePlace::Channel(channel));
        }
        let state = self.card_state(card)?;
        self.unchanneled_card_worktree(state)
            .map(HomePlace::Checkout)
    }

    /// The project holding checkout `path`, with the worktree it is, or
    /// `None` for the project's own folder.
    fn checkout_project(
        &self,
        path: &Path,
    ) -> Option<(&SidebarProject, Option<&sidebar::SidebarWorktree>)> {
        self.sidebar_model.projects.iter().find_map(|project| {
            if project.kind == ProjectKind::Folder && project.repository == path {
                return Some((project, None));
            }
            project
                .worktrees
                .iter()
                .find(|worktree| worktree.path == path)
                .map(|worktree| (project, Some(worktree)))
        })
    }

    /// The pane menu's way out of the workspace to the slot's own place,
    /// named for that place; `None` for a pane with no channel and no
    /// checkout the sidebar lists, which leaving would not show.
    pub(super) fn slot_home_label(&self, card: CardId) -> Option<&'static str> {
        match self.slot_home_place(card)? {
            HomePlace::Channel(_) => Some("Open in its channel"),
            HomePlace::Checkout(path) => match self.checkout_project(path)? {
                (_, None) => Some("Open in its folder"),
                (_, Some(_)) => Some("Open in its worktree"),
            },
        }
    }

    /// Where a slot's pane lives, as its band names it: the project and the
    /// channel, or the project and the worktree's branch.
    #[cfg(test)]
    fn slot_place(&self, card: CardId) -> Option<String> {
        let (_, _, place, _) = self.slot_frame_origin(card);
        (!place.is_empty()).then_some(place)
    }
}

/// Where a slot's pane lives outside the workspace.
enum HomePlace<'a> {
    Channel(&'a crate::model::ProjectChannel),
    Checkout(&'a Path),
}

/// Slot `slot`'s number, filled with the accent on the slot what is opened
/// next goes into.
pub(super) fn slot_number<'a>(slot: usize, target: bool) -> Element<'a, Message> {
    crate::ui_controls::count_badge(
        (slot + 1).to_string(),
        if target {
            crate::ui_controls::CountTone::Accent
        } else {
            crate::ui_controls::CountTone::Neutral
        },
    )
}

pub(super) fn card_is_open(durable: &WorkspaceState, card: CardId) -> bool {
    durable
        .cards
        .iter()
        .any(|state| state.id == card && state.existence.is_open())
}

#[cfg(test)]
mod tests;
