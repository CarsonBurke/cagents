//! Choosing several of a list, or all of it, from one quiet value.
//!
//! Closed, it is a [`Select`](super::Select) that says more: the words for
//! everything, or what was chosen as pills on one line, the rest counted. Open,
//! it is the kit's popover around the kit's search field and list box, so it
//! takes keys, closes and is read as every other picker is.
//!
//! The application keeps a [`MultiSelectState`] beside the [`Chosen`] it edits,
//! draws the control with [`multi_select`], and passes each action back:
//!
//! ```ignore
//! let (changed, task) = self.devices.update(action, &mut self.draft.devices);
//! ```

use std::{borrow::Cow, ops::Range, sync::Arc};

use cosmic::{
    Element,
    iced::{self, Length, keyboard},
    widget,
};

use super::{
    Close, Icon, Shedding, at_level,
    button::secondary_fill,
    culled_column, fade_text, field, keep_in_place, listbox, option_row,
    option_row::Tick,
    popover::parted_popover,
    return_focus,
    select::{
        MENU_GAP, TRIGGER_CHEVRON_GAP, TRIGGER_CHEVRON_SIZE, TRIGGER_PAD_LEFT, TRIGGER_PAD_RIGHT,
    },
    shedding, shown_at, trailing,
};
use crate::{
    design::{self, space},
    interaction::{self, Ends, ListStep},
};

/// The most options shown without a search: as many as are seen at once.
const SEEN_WHOLE: usize = 7;
/// How many rows a page of the list goes.
const PAGE_ROWS: usize = 8;
/// The list's own height at most: a page of rows and half of the next, which
/// says that there are more.
const LIST_MAX_HEIGHT: f32 =
    (PAGE_ROWS as f32 + 0.5) * (design::DENSE_ROW_HEIGHT + design::POPOVER_ROW_GAP) + PART_INSET;
/// Between a part of the popover and the rules above and below it.
const PART_INSET: f32 = space::XS + space::XXS;
const POPOVER_WIDTH: f32 = 292.0;
/// How wide the value grows before it counts what is left, unless told.
const VALUE_MAX_WIDTH: f32 = 320.0;
/// More pills than ever fit are counted without being tried.
const PILLS_TRIED: usize = 12;
const PILL_HEIGHT: f32 = space::L + space::XS;
const PILL_GAP: f32 = space::XS;

/// What is chosen: everything, whatever there comes to be, or these.
///
/// A key that no option has is kept, but neither shown nor counted, and the
/// reader can't take it out: offer everything that can be among them, such as
/// a device that is away, with a note that says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chosen<K> {
    All,
    These(Vec<K>),
}

/// One of the things a [`multi_select`] offers, `key` to the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiOption<K> {
    key: K,
    name: String,
    icon: Option<Icon>,
    note: Option<String>,
    fixed: bool,
    left_out: bool,
    taken_in: bool,
}

impl<K> MultiOption<K> {
    pub fn new(key: K, name: impl Into<String>) -> Self {
        Self {
            key,
            name: name.into(),
            icon: None,
            note: None,
            fixed: false,
            left_out: false,
            taken_in: false,
        }
    }

    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    /// A few muted words at the end of its row.
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// Always one of those chosen: it can't be taken out. It shows as chosen
    /// whether or not [`Chosen::These`] has its key, which it gets with the
    /// reader's first change, so the application counts it in by itself.
    pub fn fixed(mut self) -> Self {
        self.fixed = true;
        self
    }

    /// Not among everything as that is chosen now, which its note says why.
    /// Picking it then asks for it as well, and everything stays chosen: see
    /// [`Changed::Included`].
    pub fn left_out(mut self) -> Self {
        self.left_out = true;
        self
    }

    /// Among everything only because it was picked as [left out](Self::left_out).
    /// Picking it again undoes that: see [`Changed::Excluded`].
    pub fn taken_in(mut self) -> Self {
        self.taken_in = true;
        self
    }

    pub fn is_left_out(&self) -> bool {
        self.left_out
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

/// What an action did to what is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Changed<K> {
    /// Nothing.
    No,
    /// [`Chosen`] is another.
    Chosen,
    /// Everything stays chosen, and is to take in this one, which it had
    /// [left out](MultiOption::left_out). The application does that.
    Included(K),
    /// Everything stays chosen, but no longer takes in this one, which it had
    /// [taken in](MultiOption::taken_in). The application does that.
    Excluded(K),
}

/// A row of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place<K> {
    Every,
    One(K),
}

/// What a control offers, which its actions carry: each is answered by what
/// was on offer as the reader acted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Offer<K> {
    id: Cow<'static, str>,
    every: Option<(String, Option<Icon>)>,
    options: Vec<MultiOption<K>>,
    /// See [`MultiSelect::waiting`].
    waiting: bool,
}

/// A row that a search leaves, and the part of its name it found.
struct Found {
    /// The option's index, or `None` for the row that chooses everything.
    option: Option<usize>,
    matching: Option<Range<usize>>,
}

impl<K: Clone + Eq> Offer<K> {
    fn part(&self, name: &str) -> widget::Id {
        listbox::option_id(format!("{}.{name}", self.id))
    }

    fn trigger(&self) -> widget::Id {
        self.part("value")
    }

    fn search(&self) -> widget::Id {
        self.part("search")
    }

    fn scroll(&self) -> widget::Id {
        self.part("scroll")
    }

    fn row(&self, option: Option<usize>) -> widget::Id {
        match option {
            Some(index) => self.part(&format!("option.{index}")),
            None => self.part("every"),
        }
    }

    /// Whether a list that opens now needs a search.
    fn needs_search(&self) -> bool {
        self.options.len() > SEEN_WHOLE
    }

    fn name(&self, option: Option<usize>) -> &str {
        match option {
            Some(index) => &self.options[index].name,
            None => self.every.as_ref().map_or("", |(name, _)| name),
        }
    }

    fn place(&self, option: Option<usize>) -> Place<K> {
        option.map_or(Place::Every, |index| {
            Place::One(self.options[index].key.clone())
        })
    }

    /// The rows that `query` leaves. The one that chooses everything is not
    /// one of the things searched for: it is there only without a query, or
    /// Enter on a few letters of its name would choose the lot.
    fn find(&self, query: &str) -> Vec<Found> {
        let query = query.trim().to_lowercase();
        self.every
            .iter()
            .filter(|_| query.is_empty())
            .map(|_| None)
            .chain((0..self.options.len()).map(Some))
            .filter_map(|option| {
                let matching = (!query.is_empty())
                    .then(|| matching(self.name(option), &query))
                    .map_or(Some(None), |range| range.map(Some))?;
                Some(Found { option, matching })
            })
            .collect()
    }

    /// Where the highlight is among the rows `found`. The row it was on may be
    /// gone, as when a device is unlinked: it is then on the one that took its
    /// place, though never on the one for everything, which the reader didn't
    /// go to.
    fn highlighted(&self, open: &Open<K>, found: &[Found]) -> Option<usize> {
        let (place, at) = open.highlighted.as_ref()?;
        found
            .iter()
            .position(|row| self.place(row.option) == *place)
            .or_else(|| {
                let row = (*at).min(found.len().checked_sub(1)?);
                found[row].option.map(|_| row)
            })
    }

    /// The row the keyboard starts on: the first that is chosen, or else the
    /// first there is.
    fn start(&self, found: &[Found], chosen: &Chosen<K>) -> usize {
        found
            .iter()
            .position(|row| {
                row.option.map_or(*chosen == Chosen::All, |option| {
                    self.is_chosen(&self.options[option], chosen)
                })
            })
            .unwrap_or_default()
    }

    /// Row `row` of `found`, as the highlight is kept.
    fn highlight(&self, found: &[Found], row: usize) -> Option<(Place<K>, usize)> {
        found.get(row).map(|found| (self.place(found.option), row))
    }

    fn is_chosen(&self, option: &MultiOption<K>, chosen: &Chosen<K>) -> bool {
        match chosen {
            Chosen::All => false,
            Chosen::These(keys) => option.fixed || keys.contains(&option.key),
        }
    }

    /// The names chosen one by one, in the list's order.
    fn chosen_names<'b>(&'b self, chosen: &'b Chosen<K>) -> impl Iterator<Item = &'b str> {
        self.options
            .iter()
            .filter(|option| self.is_chosen(option, chosen))
            .map(|option| option.name.as_str())
    }

    /// `keys` with those always chosen among them.
    fn with_fixed(&self, mut keys: Vec<K>) -> Chosen<K> {
        for option in self.options.iter().filter(|option| option.fixed) {
            if !keys.contains(&option.key) {
                keys.push(option.key.clone());
            }
        }
        Chosen::These(keys)
    }

    /// The option picked with `place`, if everything is chosen and picking it
    /// only adds it to that, or takes it out again.
    fn apart(&self, place: &Place<K>, chosen: &Chosen<K>) -> Option<&MultiOption<K>> {
        let Place::One(key) = place else {
            return None;
        };
        let mut options = self.options.iter();
        options
            .find(|option| option.key == *key)
            .filter(|option| *chosen == Chosen::All && (option.left_out || option.taken_in))
    }

    /// Turns `place` on or off, and says what came of it. `chosen` is left as
    /// it is where the place can't be taken out, or is gone.
    fn toggle(&self, place: &Place<K>, chosen: &mut Chosen<K>) -> Option<String> {
        let done = match place {
            Place::Every => {
                let (name, _) = self.every.as_ref()?;
                if *chosen == Chosen::All {
                    *chosen = self.with_fixed(Vec::new());
                    format!("{name} removed")
                } else {
                    *chosen = Chosen::All;
                    return Some(format!("{name} chosen"));
                }
            }
            Place::One(key) => {
                let option = self.options.iter().find(|option| option.key == *key)?;
                let was = self.is_chosen(option, chosen);
                if was && option.fixed {
                    return Some(format!("{} can't be removed", option.name));
                }
                let mut keys = match std::mem::replace(chosen, Chosen::All) {
                    Chosen::All => Vec::new(),
                    Chosen::These(keys) => keys,
                };
                if was {
                    keys.retain(|other| other != key);
                } else {
                    keys.push(key.clone());
                }
                *chosen = self.with_fixed(keys);
                format!("{} {}", option.name, if was { "removed" } else { "added" })
            }
        };
        let count = self.chosen_names(chosen).count();
        Some(format!("{done}, {count} chosen"))
    }
}

/// Where the lowercased `query` is in `name`, in bytes of `name`, whose own
/// lowercase can be longer or shorter.
fn matching(name: &str, query: &str) -> Option<Range<usize>> {
    let mut lower = String::with_capacity(name.len());
    let mut from = Vec::with_capacity(name.len());
    for (at, letter) in name.char_indices() {
        for folded in letter.to_lowercase() {
            lower.push(folded);
            from.resize(lower.len(), at..at + letter.len_utf8());
        }
    }
    let found = crate::search_match::contiguous_range(&lower, query)?;
    Some(from[found.start].start..from[found.end - 1].end)
}

/// The trigger button's widget ID for a [`multi_select`] with `id`.
pub fn trigger_id(id: &str) -> widget::Id {
    listbox::option_id(format!("{id}.value"))
}

/// What the reader did to a [`multi_select`], for
/// [`MultiSelectState::update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiSelectAction<K>(Act<K>);

impl<K> MultiSelectAction<K> {
    /// Whether this action only closes an open list (for example, on an
    /// outside click or when a modal opens above it).
    pub fn is_close(&self) -> bool {
        matches!(self.0, Act::Close)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Act<K> {
    /// A press of the value.
    Toggle(Arc<Offer<K>>),
    Search(String, Arc<Offer<K>>),
    Step(ListStep, Arc<Offer<K>>),
    /// The pointer came to a row, which was this far down.
    Point(Place<K>, usize),
    Pick(Place<K>, Arc<Offer<K>>),
    /// Enter or Space, for the highlighted row.
    PickHighlighted(Arc<Offer<K>>),
    /// Tab, or Shift+Tab when `back`.
    Leave {
        back: bool,
        from: widget::Id,
    },
    Close,
    Dismiss(widget::Id),
    /// A key that does nothing here, and nothing beneath either.
    Kept,
}

/// Whether a [`multi_select`]'s list is open, and where the reader is in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiSelectState<K> {
    open: Option<Open<K>>,
    /// What a screen reader hears of what the reader last did.
    said: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Open<K> {
    query: String,
    /// Whether it opened with a search. It keeps that until it closes: one
    /// that came or went as the options changed would leave the keyboard
    /// nowhere, or a query that nothing could clear.
    searched: bool,
    /// The highlighted row, and how far down it was: see
    /// [`Offer::highlighted`].
    highlighted: Option<(Place<K>, usize)>,
}

impl<K> Default for MultiSelectState<K> {
    fn default() -> Self {
        Self {
            open: None,
            said: None,
        }
    }
}

impl<K: Clone + Eq> MultiSelectState<K> {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn close(&mut self) {
        self.open = None;
        self.said = None;
    }

    /// Answers `action`: what it did to `chosen`, and what moves the keyboard
    /// and the list with it.
    pub fn update<T: Send + 'static>(
        &mut self,
        MultiSelectAction(act): MultiSelectAction<K>,
        chosen: &mut Chosen<K>,
    ) -> (Changed<K>, iced::Task<T>) {
        let task = match act {
            Act::Toggle(offer) if self.is_open() => {
                self.close();
                interaction::leave_keyboard_on(offer.trigger())
            }
            Act::Toggle(offer) => {
                let found = offer.find("");
                let row = offer.start(&found, chosen);
                let searched = offer.needs_search();
                self.open = Some(Open {
                    query: String::new(),
                    searched,
                    highlighted: offer.highlight(&found, row),
                });
                let shown = reveal(&offer, &found, row);
                if searched {
                    iced::widget::operation::focus(offer.search()).chain(shown)
                } else {
                    shown
                }
            }
            Act::Search(query, offer) => {
                let Some(open) = &mut self.open else {
                    return (Changed::No, iced::Task::none());
                };
                let found = offer.find(&query);
                open.highlighted = offer.highlight(&found, 0);
                self.said = (!query.trim().is_empty()).then(|| match found.len() {
                    0 => NO_MATCHES.to_owned(),
                    1 => "1 match".to_owned(),
                    count => format!("{count} matches"),
                });
                open.query = query;
                reveal(&offer, &found, 0)
            }
            Act::Step(step, offer) => {
                let Some(open) = &mut self.open else {
                    return (Changed::No, iced::Task::none());
                };
                let found = offer.find(&open.query);
                let next = step.target(
                    offer.highlighted(open, &found),
                    found.len(),
                    Ends::Stop,
                    |_| true,
                    |from, to| to - from < PAGE_ROWS,
                );
                open.highlighted = next.and_then(|row| offer.highlight(&found, row));
                next.map_or_else(iced::Task::none, |row| reveal(&offer, &found, row))
            }
            Act::Point(place, row) => {
                // A row that a key scrolled under a still pointer isn't
                // where the reader is.
                if let Some(open) = &mut self.open
                    && interaction::pointer_used_last()
                {
                    open.highlighted = Some((place, row));
                }
                iced::Task::none()
            }
            Act::Pick(place, offer) => return self.pick(&place, &offer, chosen),
            Act::PickHighlighted(offer) => {
                let place = self.open.as_ref().and_then(|open| {
                    let found = offer.find(&open.query);
                    let row = offer.highlighted(open, &found)?;
                    Some(offer.place(found[row].option))
                });
                return match place {
                    Some(place) => self.pick(&place, &offer, chosen),
                    None => (Changed::No, iced::Task::none()),
                };
            }
            Act::Leave { back, from } => {
                self.close();
                iced::widget::operation::focus(from)
                    .chain(if back {
                        iced::widget::operation::focus_previous()
                    } else {
                        iced::widget::operation::focus_next()
                    })
                    .chain(interaction::reveal_focused())
            }
            Act::Close => {
                self.close();
                iced::Task::none()
            }
            Act::Dismiss(opener) => {
                self.close();
                return_focus(opener)
            }
            Act::Kept => iced::Task::none(),
        };
        (Changed::No, task)
    }

    fn pick<T: Send + 'static>(
        &mut self,
        place: &Place<K>,
        offer: &Offer<K>,
        chosen: &mut Chosen<K>,
    ) -> (Changed<K>, iced::Task<T>) {
        let Some(open) = &mut self.open else {
            return (Changed::No, iced::Task::none());
        };
        // A click on a row takes the keyboard from the search. What it found
        // stays, selected, so the next words typed take its place.
        let keyboard = if open.searched {
            iced::widget::operation::focus(offer.search())
                .chain(iced::widget::operation::select_all(offer.search()))
        } else {
            interaction::leave_keyboard_on(offer.trigger())
        };
        if offer.waiting {
            return (Changed::No, keyboard);
        }
        let found = offer.find(&open.query);
        if let Some(row) = found
            .iter()
            .position(|row| offer.place(row.option) == *place)
        {
            open.highlighted = offer.highlight(&found, row);
        }
        let changed = if let Some(option) = offer.apart(place, chosen) {
            let every = offer.name(None);
            let (done, changed) = if option.left_out {
                ("added", Changed::Included(option.key.clone()))
            } else {
                ("removed", Changed::Excluded(option.key.clone()))
            };
            self.said = Some(format!("{} {done}, {every} chosen", option.name));
            changed
        } else {
            let before = chosen.clone();
            self.said = offer.toggle(place, chosen);
            if *chosen == before {
                Changed::No
            } else {
                Changed::Chosen
            }
        };
        (changed, keyboard)
    }
}

const NO_MATCHES: &str = "No matches";

/// How many of `found` stay above the list that scrolls: the row that
/// chooses everything, where it is there.
fn above(found: &[Found]) -> usize {
    usize::from(found.first().is_some_and(|row| row.option.is_none()))
}

fn reveal<K: Clone + Eq, T: Send + 'static>(
    offer: &Offer<K>,
    found: &[Found],
    row: usize,
) -> iced::Task<T> {
    interaction::reveal_list_selection(
        offer.scroll(),
        row.saturating_sub(above(found)),
        design::DENSE_ROW_HEIGHT,
        design::POPOVER_ROW_GAP,
    )
}

/// The action a key takes in the list, with the search's text empty or not
/// where the search has the keyboard.
fn pressed<K: Clone + Eq>(
    event: &keyboard::Event,
    offer: &Arc<Offer<K>>,
    search_empty: Option<bool>,
) -> Option<MultiSelectAction<K>> {
    use keyboard::{Key, key::Named};
    let step = match search_empty {
        Some(empty) => ListStep::pressed_in_field(event, empty),
        None => ListStep::pressed(event),
    };
    if let Some(step) = step {
        return Some(MultiSelectAction(Act::Step(step, offer.clone())));
    }
    let in_list = search_empty.is_none();
    let keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    let act = match key {
        Key::Named(Named::Tab) if !interaction::is_chord(*modifiers) && !modifiers.alt() => {
            Act::Leave {
                back: modifiers.shift(),
                from: offer.trigger(),
            }
        }
        Key::Named(Named::Enter) if modifiers.is_empty() => {
            if *repeat {
                // Held since it opened the list, or chose the row.
                Act::Kept
            } else {
                Act::PickHighlighted(offer.clone())
            }
        }
        Key::Character(typed) if in_list && modifiers.is_empty() && typed == " " => {
            if *repeat {
                Act::Kept
            } else {
                Act::PickHighlighted(offer.clone())
            }
        }
        _ if in_list && interaction::typed_text(event).is_some() => Act::Kept,
        _ => return None,
    };
    Some(MultiSelectAction(act))
}

/// A control that chooses any of a list, or all of it: see
/// [the module](self).
pub struct MultiSelect<'a, K> {
    offer: Offer<K>,
    name: Cow<'a, str>,
    chosen: Chosen<K>,
    placeholder: Cow<'a, str>,
    search: Cow<'a, str>,
    footer: Option<Cow<'a, str>>,
    max_width: f32,
    enabled: bool,
    filled: bool,
}

/// Chooses `chosen` from `options`. `id` is the control's own in the window,
/// and `name` what is being chosen: the words of the label beside it, for
/// assistive technology.
pub fn multi_select<'a, K: Clone>(
    id: impl Into<Cow<'static, str>>,
    name: impl Into<Cow<'a, str>>,
    options: Vec<MultiOption<K>>,
    chosen: &Chosen<K>,
) -> MultiSelect<'a, K> {
    MultiSelect {
        offer: Offer {
            id: id.into(),
            every: None,
            options,
            waiting: false,
        },
        name: name.into(),
        chosen: chosen.clone(),
        placeholder: "None".into(),
        search: "Search".into(),
        footer: None,
        max_width: VALUE_MAX_WIDTH,
        enabled: true,
        filled: false,
    }
}

impl<'a, K> MultiSelect<'a, K>
where
    K: Clone + Eq + Send + Sync + 'static,
{
    /// Offers everything at once, first and apart, in these words: "Every
    /// device".
    pub fn every(mut self, name: impl Into<String>, icon: Option<Icon>) -> Self {
        self.offer.every = Some((name.into(), icon));
        self
    }

    /// What the value says while nothing is chosen.
    pub fn placeholder(mut self, placeholder: impl Into<Cow<'a, str>>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// What the search says while it is empty: "Find a device".
    pub fn search(mut self, search: impl Into<Cow<'a, str>>) -> Self {
        self.search = search.into();
        self
    }

    /// Words under the list about what choosing from it does.
    pub fn footer(mut self, footer: impl Into<Cow<'a, str>>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    /// How wide the value may be before it counts what is left.
    pub fn max_width(mut self, width: f32) -> Self {
        self.max_width = width;
        self
    }

    /// Whether the control can be opened right now.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Whether the last change waits for an answer, as one that another
    /// computer saves does. Nothing is chosen until it's there. The list
    /// doesn't open meanwhile, but one that is open stays, and the keyboard
    /// and the search in it, so that several can be changed in one go.
    pub fn waiting(mut self, waiting: bool) -> Self {
        self.offer.waiting = waiting;
        self
    }

    /// Draws the resting trigger on the shared lifted control surface, as
    /// [`Select`](super::Select) does, so multi-selects and single-choice
    /// selects in the same Settings group share one silhouette.
    pub fn filled(mut self) -> Self {
        self.filled = true;
        self
    }

    pub fn view(self, state: &MultiSelectState<K>) -> Element<'a, MultiSelectAction<K>> {
        let Self {
            offer,
            name,
            chosen,
            placeholder,
            search,
            footer,
            max_width,
            enabled,
            filled,
        } = self;
        let enabled = enabled && (!offer.waiting || state.is_open());
        let offer = Arc::new(offer);
        let trigger = value(
            &offer,
            name.clone(),
            &chosen,
            placeholder,
            max_width,
            enabled,
            filled,
            state,
        );
        let searched = state.open.as_ref().is_some_and(|open| open.searched);
        let room = room(&offer, searched, footer.is_some());
        let popup = enabled
            .then(|| {
                state
                    .open
                    .as_ref()
                    .map(|open| list(&offer, name, chosen, search, footer, open))
            })
            .flatten();
        parted_popover(
            trigger,
            popup,
            widget::popover::Position::BelowEnd {
                gap: MENU_GAP,
                room,
            },
            Close::new(MultiSelectAction(Act::Close), offer.trigger(), |opener| {
                MultiSelectAction(Act::Dismiss(opener))
            }),
        )
    }
}

/// About how high the popover opens, before a search shortens its list.
fn room<K: Clone + Eq>(offer: &Offer<K>, searched: bool, footer: bool) -> f32 {
    const ROW: f32 = design::DENSE_ROW_HEIGHT;
    let rows = offer.options.len() as f32 * (ROW + design::POPOVER_ROW_GAP);
    let mut room = (rows + 2.0 * PART_INSET).min(LIST_MAX_HEIGHT);
    if searched {
        room += ROW + 2.0 * space::XS + design::BORDER_WIDTH;
    }
    if offer.every.is_some() {
        room += ROW + 2.0 * PART_INSET + design::BORDER_WIDTH;
    }
    if footer {
        room += 2.0 * (design::line_description() + space::S) + design::BORDER_WIDTH;
    }
    room
}

/// The closed control: a select trigger around the value.
#[allow(clippy::too_many_arguments)]
fn value<'a, K>(
    offer: &Arc<Offer<K>>,
    name: Cow<'a, str>,
    chosen: &Chosen<K>,
    placeholder: Cow<'a, str>,
    max_width: f32,
    enabled: bool,
    filled: bool,
    state: &MultiSelectState<K>,
) -> Element<'a, MultiSelectAction<K>>
where
    K: Clone + Eq + Send + Sync + 'static,
{
    let open = enabled && state.is_open();
    let names: Vec<_> = offer.chosen_names(chosen).map(str::to_owned).collect();
    let (words, spoken) = match (chosen, &offer.every) {
        (Chosen::All, Some((every, _))) => (
            design::body(every.clone())
                .wrapping(iced::widget::text::Wrapping::None)
                .into(),
            every.clone(),
        ),
        (Chosen::All, None) => (design::body("All").into(), "All".to_owned()),
        (Chosen::These(_), _) if names.is_empty() => (
            Element::from(
                fade_text(placeholder.clone()).class(cosmic::theme::Text::Custom(|theme| {
                    iced::widget::text::Style {
                        color: Some(design::field_placeholder_color(theme)),
                        ..Default::default()
                    }
                })),
            ),
            placeholder.into_owned(),
        ),
        (Chosen::These(_), _) => {
            let spoken = format!("{} chosen: {}", names.len(), named(&names));
            (pills(names), spoken)
        }
    };
    let chevron = widget::icon(Icon::ChevronDown.handle()).size(TRIGGER_CHEVRON_SIZE as u16);
    let content = widget::container(trailing(words, chevron, TRIGGER_CHEVRON_GAP))
        .class(design::transparent())
        .center_y(Length::Fill);
    let offers = enabled && (!offer.options.is_empty() || offer.every.is_some());
    let trigger = widget::button::custom(content)
        .id(offer.trigger())
        .name(name)
        .description(spoken)
        .class(value_class(open, filled))
        .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
        .padding(iced::Padding {
            top: 0.0,
            right: TRIGGER_PAD_RIGHT,
            bottom: 0.0,
            left: TRIGGER_PAD_LEFT,
        })
        .on_press_maybe(offers.then(|| MultiSelectAction(Act::Toggle(offer.clone()))))
        // Until the answer is there and it can be pressed again.
        .focus_stop(offer.waiting);
    widget::row::with_children([
        widget::container(interaction::expanded(trigger, open))
            .class(design::transparent())
            .max_width(max_width)
            .into(),
        interaction::said(offer.part("said"), state.said.clone()),
    ])
    .into()
}

/// `names` for a reader who hears them: the first few, and how many more.
fn named(names: &[String]) -> String {
    const FEW: usize = 3;
    match names.len().checked_sub(FEW) {
        None | Some(0) => names.join(", "),
        Some(more) => format!("{} and {more} more", names[..FEW].join(", ")),
    }
}

/// A select trigger: quiet by default, or filled on the shared lifted surface
/// when `filled` is set.
fn value_class(open: bool, filled: bool) -> cosmic::theme::Button {
    let look = move |focused: bool, hovered: bool, theme: &cosmic::Theme| {
        let on: iced::Color = theme.current_container().on.into();
        let active = open || hovered;
        let style = widget::button::Style {
            background: (filled || active)
                .then(|| iced::Background::Color(secondary_fill(theme, hovered, open))),
            border_radius: design::RADIUS_S.into(),
            text_color: Some(on),
            icon_color: Some(if active {
                on
            } else {
                design::muted_icon_color(theme)
            }),
            ..design::button_style()
        };
        // The open list shows where the keyboard is.
        super::focus_ring(style, focused && !open, theme)
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| look(focused, false, theme)),
        hovered: Box::new(move |focused, theme| look(focused, true, theme)),
        pressed: Box::new(move |focused, theme| look(focused, true, theme)),
        disabled: Box::new(move |theme| {
            let muted = Some(design::disabled_color(theme));
            widget::button::Style {
                background: filled.then(|| iced::Background::Color(design::lift_disabled(theme))),
                border_radius: design::RADIUS_S.into(),
                text_color: muted,
                icon_color: muted,
                ..design::button_style()
            }
        }),
    }
}

/// `names` as pills on one line, as many as fit, then how many more there
/// are. The last one left fades rather than go.
fn pills<'a, Message: 'a>(names: Vec<String>) -> Element<'a, Message> {
    let count = names.len();
    let tried = count.min(PILLS_TRIED);
    let group = Shedding::default();
    let shown = names
        .into_iter()
        .take(tried)
        .enumerate()
        .map(|(index, name)| {
            let gap = if index == 0 { 0.0 } else { PILL_GAP };
            // Level by level, the last pill goes.
            let levels = (0..tried).map(|level| index < tried - level).collect();
            shown_at(&group, levels, pill(name, gap, None))
        });
    let shown = widget::row::with_children(shown.collect::<Vec<_>>());
    let more = at_level(
        &group,
        (0..tried).map(|level| match count - (tried - level) {
            0 => widget::Space::new().into(),
            more => pill(format!("+{more}"), PILL_GAP, Some(design::muted_text)),
        }),
    );
    shedding(group.clone(), tried, trailing(shown, more, 0.0))
}

fn pill<'a, Message: 'a>(
    words: String,
    gap: f32,
    ink: Option<fn(&cosmic::Theme) -> iced::widget::text::Style>,
) -> Element<'a, Message> {
    let words = fade_text(words)
        .size(design::text_description())
        .line_height(iced::widget::text::LineHeight::Absolute(
            design::line_description().into(),
        ))
        .class(ink.map_or(cosmic::theme::Text::Default, cosmic::theme::Text::Custom));
    widget::container(
        widget::container(words)
            .center_y(Length::Fixed(PILL_HEIGHT))
            .padding([0.0, space::S])
            .class(cosmic::theme::Container::custom(|theme| {
                widget::container::Style {
                    // Over the value's own fill as over none, a step above it.
                    background: Some(iced::Background::Color(design::chosen_fill(theme))),
                    border: iced::Border {
                        radius: (PILL_HEIGHT / 2.0).into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            })),
    )
    .padding(iced::Padding::ZERO.left(gap))
    .class(design::transparent())
    .into()
}

/// The open list, part by part, with rules between them.
fn list<'a, K>(
    offer: &Arc<Offer<K>>,
    name: Cow<'a, str>,
    chosen: Chosen<K>,
    search: Cow<'a, str>,
    footer: Option<Cow<'a, str>>,
    open: &Open<K>,
) -> Element<'a, MultiSelectAction<K>>
where
    K: Clone + Eq + Send + Sync + 'static,
{
    let found = offer.find(&open.query);
    let count = found.len();
    let highlighted = offer.highlighted(open, &found);
    let active = highlighted.map(|row| offer.row(found[row].option));
    let chosen = Arc::new(chosen);
    let row = {
        let offer = offer.clone();
        let chosen = chosen.clone();
        move |index: usize, found: &Found| {
            let place = offer.place(found.option);
            let (tick, icon, note) = match found.option {
                None => (
                    if *chosen == Chosen::All {
                        Tick::On
                    } else {
                        Tick::Off
                    },
                    offer.every.as_ref().and_then(|(_, icon)| *icon),
                    None,
                ),
                Some(option) => {
                    let option = &offer.options[option];
                    let tick = match (offer.is_chosen(option, &chosen), option.fixed) {
                        (false, _) => Tick::Off,
                        (true, false) => Tick::On,
                        (true, true) => Tick::Fixed,
                    };
                    (tick, option.icon, option.note.clone())
                }
            };
            let fixed = found
                .option
                .is_some_and(|option| offer.options[option].fixed);
            // The muted tick, for who can't see it.
            let kept = fixed.then(|| match &note {
                Some(note) => format!("{note}. Always included"),
                None => "Always included".to_owned(),
            });
            let mut row = option_row(offer.name(found.option).to_owned())
                .of_many(tick, icon)
                .note(note)
                .matching(found.matching.clone())
                .highlighted(highlighted == Some(index))
                .id(offer.row(found.option))
                .waits(offer.waiting)
                .on_press(MultiSelectAction(Act::Pick(place.clone(), offer.clone())));
            if let Some(kept) = kept {
                row = row.accessible_description(kept);
            }
            super::pointed(
                listbox::option_of(row, tick != Tick::Off, index, count),
                (highlighted != Some(index)).then_some(MultiSelectAction(Act::Point(place, index))),
            )
        }
    };

    let inset = iced::Padding {
        top: PART_INSET,
        bottom: PART_INSET,
        left: design::list::GUTTER,
        right: design::list::GUTTER,
    };
    let mut rows: Vec<Element<'a, MultiSelectAction<K>>> = Vec::new();
    let above = above(&found);
    if above > 0 {
        rows.push(
            widget::container(row(0, &found[0]))
                .padding(inset)
                .class(design::transparent())
                .into(),
        );
        if count > above {
            rows.push(
                widget::container(design::horizontal_rule())
                    .padding([0.0, design::list::GUTTER])
                    .class(design::transparent())
                    .into(),
            );
        }
    }
    if count == 0 {
        rows.push(
            widget::container(
                design::body(NO_MATCHES).class(cosmic::theme::Text::Custom(design::muted_text)),
            )
            .center_y(Length::Fixed(design::DENSE_ROW_HEIGHT + 2.0 * PART_INSET))
            .padding([0.0, design::list::icon_x()])
            .class(design::transparent())
            .into(),
        );
    } else if count > above {
        // A long list builds only the rows near its view, and the one the
        // keyboard is on, which the search names as active.
        let keys = found[above..]
            .iter()
            .map(|row| row.option.unwrap_or_default() as u64)
            .collect();
        let keep = highlighted
            .and_then(|row| found[row].option)
            .map(|option| option as u64);
        let column = culled_column(keys, move |index| row(index + above, &found[index + above]))
            .spacing(design::POPOVER_ROW_GAP)
            .estimate(design::DENSE_ROW_HEIGHT)
            .keep_built(keep);
        let corners = if footer.is_some() {
            0.0
        } else {
            design::RADIUS_M - design::BORDER_WIDTH
        };
        rows.push(
            widget::container(keep_in_place(interaction::overflow_fade_y_rounded(
                widget::scrollable(
                    widget::container(column)
                        .padding(design::list::scroll_padding(PART_INSET))
                        .class(design::transparent()),
                )
                .id(offer.scroll())
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar_in_frame(design::RADIUS_M),
                ))
                .height(Length::Shrink),
                design::floating_fill,
                iced::border::bottom(corners),
            )))
            .max_height(LIST_MAX_HEIGHT)
            .class(design::transparent())
            .into(),
        );
    }
    let rows = widget::column::with_children(rows);
    let list_id = offer.part("list");

    let mut parts: Vec<Element<'a, MultiSelectAction<K>>> = Vec::new();
    if open.searched {
        let empty = open.query.is_empty();
        let typed = offer.clone();
        let keyed = offer.clone();
        parts.push(
            widget::container(interaction::focused_key(
                field::search(search, open.query.clone())
                    .name(name.clone())
                    .style(field::frameless())
                    .id(offer.search())
                    .combobox_expanded(list_id.clone(), active, true)
                    .on_input(move |query| MultiSelectAction(Act::Search(query, typed.clone())))
                    .width(Length::Fill),
                move |event| pressed(event, &keyed, Some(empty)),
            ))
            .padding([space::XS, design::list::GUTTER])
            .class(design::transparent())
            .into(),
        );
        parts.push(design::horizontal_rule());
        parts.push(listbox::passed_by_tab(listbox::choosing_many(
            listbox::listbox(rows, list_id, name),
        )));
    } else {
        parts.push(listbox::passed_by_tab(listbox::choosing_many(
            listbox::held_listbox(rows, list_id, name, active),
        )));
    }
    let mut parts = Element::from(widget::column::with_children(parts));
    if let Some(footer) = footer {
        // In a short window it is the list that gives way.
        let footer = widget::container(design::description(footer))
            .padding([space::S, design::list::icon_x()])
            .class(design::transparent());
        parts = interaction::footed(
            parts,
            widget::column::with_children([design::horizontal_rule(), footer.into()]),
        );
    }
    let keyed = offer.clone();
    interaction::unclaimed_key(
        widget::container(parts)
            .width(Length::Fixed(POPOVER_WIDTH - 2.0 * design::BORDER_WIDTH))
            .class(design::transparent()),
        move |event| pressed(event, &keyed, None),
    )
}

#[cfg(test)]
mod tests;
