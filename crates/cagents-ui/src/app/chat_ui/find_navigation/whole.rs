//! The matches of a search over the whole conversation: those in the loaded
//! window, which the window finds itself, and those beyond it, which the
//! daemon finds a part at a time. It says how many there are once that is
//! known, and where the next one is as soon as nothing nearer can turn up.
use super::super::scroll::ticks;
use crate::chat::find::{Author, Earlier, Found, Passage, Place, Start};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, btree_map::Entry},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

/// How soon the provider's earlier messages are looked for again, and a
/// conversation that lost items is searched again.
const EARLIER_PAUSE: Duration = Duration::from_millis(250);
/// How often what an agent adds outside the loaded window is searched.
const NEWER_PAUSE: Duration = Duration::from_secs(2);
/// When waiting for earlier messages is worth a line of its own.
const EARLIER_SAID: Duration = Duration::from_secs(1);

/// A message or step that holds the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct Hit {
    pub item: String,
    /// The words around the text where a long output leaves it out.
    pub hidden: Option<String>,
    /// What a list of the matches says of it.
    pub row: Arc<Row>,
    /// Whether the daemon found it. One only the window found goes when the
    /// window no longer finds it.
    daemon: bool,
}

impl Hit {
    /// Whether the person or the agent wrote it. What an older daemon says
    /// nothing of is taken for theirs, so that it is not passed over.
    pub(in crate::app::chat_ui) fn said(&self) -> bool {
        self.row.author.is_none_or(Author::said)
    }
}

/// Who wrote what a match holds, when, and the words around the text. A daemon
/// that predates the list says none of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct Row {
    pub author: Option<Author>,
    /// In Unix milliseconds.
    pub at: Option<u64>,
    pub passage: Option<Passage>,
}

/// The loaded part of the conversation, as counts of the items before it and
/// before its end.
#[derive(Debug, Clone, Default)]
pub(in crate::app::chat_ui) struct Window {
    pub items: Range<u64>,
    /// Whether nothing comes after it.
    pub newest: bool,
    /// Whether nothing comes before it.
    pub oldest: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Want {
    /// The match nearest to where the reader is.
    First,
    Next,
    Previous,
    /// The match nearest to the current one, which is gone.
    Nearest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Progress {
    /// Nothing has been asked yet.
    #[default]
    Unasked,
    /// The daemon has more to search from this place on.
    Searching(Place),
    /// The provider's earlier messages are on their way to it.
    Waiting(Place, Instant),
    /// The whole cached conversation is searched; what comes before it is
    /// [`Earlier::Failed`], [`Earlier::NeedsResume`] or nothing.
    Done(Place, Earlier),
    /// Only the loaded part is searched, for the reason given.
    Loaded(Loaded),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum Loaded {
    /// A subagent's conversation is all loaded.
    Whole,
    /// The daemon or the chat's own process predates the search.
    Older,
    /// The chat isn't connected, and nothing else reads its conversation.
    Unconnected,
    Failed,
}

/// A step that waits for the provider's earlier messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum Held {
    /// From the newest match around to the oldest.
    Next,
    /// From the oldest match known to an older one.
    Previous,
}

/// Why a search does not cover the whole conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) enum Missing {
    Reading,
    /// Since when, in Unix milliseconds, messages are searched.
    Unread(Option<u64>),
    NeedsResume,
    Older,
    Unconnected,
    Failed,
}

/// What a search that starts over goes back to once it is found again.
#[derive(Debug)]
struct Again {
    /// The current match, and where it was.
    current: Option<(String, u64)>,
    want: Option<Want>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Adrift {
    #[default]
    No,
    /// The window waits for the next answer.
    Waiting,
    /// An answer has brought every known place up to date since.
    Placed,
}

/// How many rows the list of matches shows where there is room.
pub(in crate::app::chat_ui) const ROWS: usize = 8;

/// How many rows of the list there is room for, and whether its last line
/// fits under them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct Fits {
    pub rows: usize,
    pub last_line: bool,
}
impl Default for Fits {
    fn default() -> Self {
        Self {
            rows: ROWS,
            last_line: true,
        }
    }
}

/// Which match the reader is at, from one at the newest, and of how many.
pub(in crate::app::chat_ui) type Count = (Option<usize>, usize);

/// What to ask the daemon next, and how long to wait before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask {
    pub from: Start,
    pub retry: bool,
    pub after: Duration,
}

/// Which kinds of authors appear among the listed matches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::app::chat_ui) struct Authors(u8);

impl Authors {
    const ALL: [Author; 4] = [Author::Person, Author::Agent, Author::Step, Author::Output];

    const fn bit(author: Author) -> u8 {
        1 << match author {
            Author::Person => 0,
            Author::Agent => 1,
            Author::Step => 2,
            Author::Output => 3,
        }
    }

    fn insert(&mut self, author: Author) {
        self.0 |= Self::bit(author);
    }

    fn contains(self, author: Author) -> bool {
        self.0 & Self::bit(author) != 0
    }

    pub(in crate::app::chat_ui) fn iter(self) -> impl Iterator<Item = Author> {
        Self::ALL
            .into_iter()
            .filter(move |author| self.contains(*author))
    }
}

#[derive(Debug, Default)]
pub(in crate::app::chat_ui) struct Whole {
    hits: BTreeMap<u64, Hit>,
    /// The places of the matches that are counted and stepped through, from
    /// the newest.
    listed: Vec<u64>,
    /// Which kinds of authors appear among `listed`.
    listed_authors: Authors,
    /// Whether any match in `listed` carries a recorded time.
    listed_timed: bool,
    /// Changes whenever a match or its place in `listed` does.
    listing: u64,
    /// How many of the matches the person or the agent wrote, rather than a
    /// command or its output.
    said: usize,
    /// Whether only what they wrote is listed.
    said_only: bool,
    /// Whether going on past the oldest of those lists the rest, as the last
    /// line of the list does, rather than going around to the newest.
    into_steps: bool,
    /// How far down the rows the list shows the current match is. It stays
    /// there while others arrive above and below it.
    slot: usize,
    /// The match the list was scrolled to show first, until the reader goes
    /// to one.
    top: Option<u64>,
    /// What there was room for when the list was last drawn.
    fits: Cell<Fits>,
    /// How many rows to keep room for until a new search has an answer.
    held: usize,
    current: Option<u64>,
    want: Option<Want>,
    /// The first and last item on screen when the reader began to type, or
    /// the match they have stepped to since. `None` inside where the screen
    /// told nothing.
    origin: Option<Option<(u64, u64)>>,
    /// Where the reader was before the search first moved them.
    left: Option<u64>,
    /// Where the window is brought for a match outside it, and how often it
    /// has been asked for.
    arriving: Option<(u64, u8)>,
    /// Whether the current match could not be brought on screen.
    unreached: bool,
    /// Set while the window shares no item with what is known, so that only
    /// the daemon can tell whether earlier messages moved every place.
    adrift: Adrift,
    window: Window,
    /// An item of the window and its place, by which places given before
    /// earlier messages arrived and after are told apart.
    known: Option<(String, u64)>,
    /// The place of every item the window draws.
    places: HashMap<String, u64>,
    /// Whether the window has been searched for this query.
    window_searched: bool,
    progress: Progress,
    /// How far back the daemon has searched, as a count of the items before.
    searched: Option<u64>,
    since: Option<u64>,
    /// Where what has been added is searched from, with the count of the
    /// items before it.
    newest: Option<(Place, u64)>,
    /// What the conversation's generation was when its end was last asked for.
    newer: Option<(u64, Instant)>,
    retry: bool,
    /// Set while a conversation that lost items is searched again, with the
    /// count to show until there is a new one and how long to wait first.
    again: Option<Again>,
    last: Option<Count>,
    pause: Duration,
    /// The search in flight, by its query's epoch, and whether it is waiting
    /// rather than searching.
    asked: Option<(u64, bool)>,
}

impl Whole {
    /// Starts over for a new query, from where the reader is.
    pub(super) fn begin(&mut self) {
        *self = Self {
            want: Some(Want::First),
            origin: self.origin,
            left: self.left,
            known: self.known.take(),
            asked: self.asked,
            said_only: self.said_only,
            fits: self.fits.clone(),
            held: self.rows(),
            listing: self.listing + 1,
            ..Self::default()
        };
    }
    /// Lists what the person and the agent wrote, or commands and their
    /// output as well.
    pub(super) fn list_steps(&mut self, steps: bool) {
        self.said_only = !steps;
        self.list();
        let start = self.shown().start;
        self.show_from(start);
    }
    /// How many matches in commands and their output are left out.
    pub(in crate::app::chat_ui) fn more(&self) -> Option<usize> {
        let (_, steps) = self.apart();
        (self.said_only && steps > 0).then_some(steps)
    }

    /// Which of the listed matches the list shows, from the newest.
    pub(in crate::app::chat_ui) fn shown(&self) -> Range<usize> {
        let (fits, len) = (self.fits(), self.listed.len());
        let start = match (self.top, self.current) {
            (Some(top), _) => self.newer_than(top),
            // A list that was longer may have had it further down.
            (None, Some(current)) => {
                (self.newer_than(current)).saturating_sub(self.slot.min(fits.saturating_sub(1)))
            }
            (None, None) => 0,
        };
        // One that was shorter ended before the oldest did.
        let start = start.min(len.saturating_sub(fits));
        start..len.min(start + fits)
    }
    /// How many rows the list takes, some of them empty while a new search
    /// has no answer yet.
    pub(in crate::app::chat_ui) fn rows(&self) -> usize {
        let held = if self.progress == Progress::Unasked {
            self.held.min(self.fits())
        } else {
            0
        };
        self.shown().len().max(held)
    }
    /// The listed match `index` from the newest.
    pub(in crate::app::chat_ui) fn listed(&self, index: usize) -> Option<&Hit> {
        self.hits.get(self.listed.get(index)?)
    }
    /// Where the current match is in the list, from the newest.
    pub(in crate::app::chat_ui) fn index(&self) -> Option<usize> {
        let current = self.current?;
        let index = self.newer_than(current);
        (self.listed.get(index) == Some(&current)).then_some(index)
    }
    fn newer_than(&self, at: u64) -> usize {
        self.listed.partition_point(|listed| *listed > at)
    }
    fn fits(&self) -> usize {
        self.fits.get().rows
    }
    /// Takes what there is room for.
    pub(in crate::app::chat_ui) fn fit(&self, fits: Fits) {
        self.fits.set(fits);
    }
    /// The matches the list's last line offers, where that is shown: under
    /// the rows if it fits, and alone if there are none.
    pub(in crate::app::chat_ui) fn last_line(&self) -> Option<usize> {
        self.more()
            .filter(|_| self.fits.get().last_line || self.rows() == 0)
    }
    /// Whether the pane has room for a list at all.
    pub(in crate::app::chat_ui) fn has_room(&self) -> bool {
        self.fits() > 0
    }
    /// Has the list show the rows from `start` on, or as many before it as
    /// fill the list, and the current match among them where it is listed.
    fn show_from(&mut self, start: usize) {
        self.top = None;
        let Some(index) = self.index() else {
            return;
        };
        let fits = self.fits().max(1);
        let start = if (start..start + fits).contains(&index) {
            start
        } else if index + 1 == start {
            index
        } else if index == start + fits {
            start + 1
        } else {
            index.saturating_sub(fits / 2)
        };
        self.slot = index - start.min(self.listed.len().saturating_sub(fits));
    }
    /// Scrolls the list by so many rows, down where `by` is positive. The
    /// reader stays at their match.
    pub(super) fn scroll(&mut self, by: isize) {
        let last = self.listed.len().saturating_sub(self.fits());
        let start = self.shown().start.saturating_add_signed(by).min(last);
        self.top = self.listed.get(start).copied();
    }
    /// Goes to the listed match in `item`.
    pub(super) fn choose(&mut self, item: &str) {
        let at = self.listed.iter().copied().find(|at| {
            let hit = self.hits.get(at);
            hit.is_some_and(|hit| hit.item == item)
        });
        let Some(at) = at else {
            return;
        };
        let start = self.shown().start;
        self.again = None;
        self.last = None;
        self.want = None;
        self.unreached = false;
        self.origin = Some(Some((at, at)));
        self.current = Some(at);
        self.show_from(start);
        self.return_to_match();
    }
    /// Whether the reader is at a row, though it may have to be found again.
    pub(super) fn at_row(&self) -> bool {
        self.current().is_some() || self.found_before().is_some()
    }
    /// The search that started over, where it goes back to a match.
    fn found_before(&self) -> Option<&Again> {
        (self.again.as_ref()).filter(|again| again.current.is_some())
    }
    fn awaited(&self) -> Option<Want> {
        self.found_before().map_or(self.want, |again| again.want)
    }
    /// Whether the match the reader goes to is still to be found.
    pub(super) fn awaits(&self) -> bool {
        self.awaited().is_some()
    }
    /// Whether that is a newer one than theirs, where they stepped to it.
    pub(super) fn awaited_step(&self) -> Option<bool> {
        match self.awaited()? {
            Want::Next => Some(true),
            Want::Previous => Some(false),
            Want::First | Want::Nearest => None,
        }
    }
    /// Has the reader stay at their row, to go to a match in it.
    pub(super) fn stay_at_row(&mut self) {
        let start = self.shown().start;
        self.into_steps = false;
        self.unreached = false;
        if let Some(again) = self.again.as_mut().filter(|again| again.current.is_some()) {
            again.want = Some(Want::Nearest);
            return;
        }
        self.want = None;
        if let Some(at) = self.current {
            self.origin = Some(Some((at, at)));
        }
        self.show_from(start);
        self.return_to_match();
    }
    /// Takes the match the reader is at, which they may have scrolled away
    /// from, or the first one where they are at none, once it is known.
    pub(super) fn take(&mut self) {
        let again = self.again.as_ref();
        if self.want.is_some() || again.is_some_and(|again| again.current.is_some()) {
            return;
        }
        if self.current.is_some() {
            self.unreached = false;
            self.return_to_match();
        } else {
            self.step(false);
        }
    }
    /// Whether the reader is at no match yet, and may still come to one.
    pub(in crate::app::chat_ui) fn awaits_first(&self) -> bool {
        self.current.is_none() && (self.want.is_some() || !self.settled())
    }
    /// Has the current match brought in view where the list or a smaller pane
    /// has come to hide it, unless the reader left it themselves.
    pub(super) fn uncover(&mut self) {
        if self.current.is_some()
            && self.want.is_none()
            && self.arriving.is_none()
            && !self.unreached
            && !self.needs_origin()
        {
            self.return_to_match();
        }
    }
    /// Lists the matches anew.
    fn list(&mut self) {
        self.listed.clear();
        self.listed_authors = Authors::default();
        self.listed_timed = false;
        self.said = 0;
        self.list_from(None);
    }
    /// Lists the matches before `end` too, or all of them.
    fn list_from(&mut self, end: Option<u64>) {
        self.listing += 1;
        for (at, hit) in self.hits.range(..end.unwrap_or(u64::MAX)).rev() {
            let said = hit.said();
            self.said += usize::from(said);
            if said || !self.said_only {
                self.listed.push(*at);
                if let Some(author) = hit.row.author {
                    self.listed_authors.insert(author);
                }
                if hit
                    .row
                    .at
                    .and_then(crate::ui_controls::recorded_ms)
                    .is_some()
                {
                    self.listed_timed = true;
                }
            }
        }
        self.keep_row();
    }
    /// Has the current match stay in the row it is shown in. A short list
    /// shows it further down than `slot` says once newer matches arrive, and
    /// would take it back up when older ones do.
    fn keep_row(&mut self) {
        if self.top.is_none()
            && let Some(index) = self.index()
        {
            self.slot = self.slot.max(index - self.shown().start);
        }
    }
    /// The listed match at `at` or the nearest before it, and the nearest
    /// after it.
    fn listed_from(&self, at: u64) -> Option<u64> {
        self.listed.get(self.newer_than(at)).copied()
    }
    fn listed_after(&self, at: u64) -> Option<u64> {
        self.listed[..self.newer_than(at)].last().copied()
    }
    /// Searches for the same query again, keeping the reader's match and the
    /// way to it.
    pub(super) fn restart(&mut self) {
        let current = self
            .current
            .and_then(|at| Some((at, self.hits.remove(&at)?)));
        *self = Self {
            want: self.want,
            origin: self.origin,
            left: self.left,
            known: self.known.take(),
            asked: self.asked,
            current: current.as_ref().map(|(at, _)| *at),
            hits: current.into_iter().collect(),
            arriving: self.arriving.map(|(at, _)| (at, 0)),
            again: self.again.take(),
            last: self.last,
            pause: self.pause,
            said_only: self.said_only,
            slot: self.slot,
            fits: self.fits.clone(),
            held: self.rows(),
            listing: self.listing + 1,
            ..Self::default()
        };
        self.list();
    }
    /// Searches again where items went and nothing known can be placed any
    /// more. A window yet to hear of it would find the same, so one that
    /// comes to nothing waits longer.
    fn lost(&mut self) {
        let pause = if self.again.is_some() {
            NEWER_PAUSE
        } else {
            EARLIER_PAUSE
        };
        let last = self.count();
        let again = self.again.take().unwrap_or_else(|| Again {
            current: self.current().map(|hit| hit.item.clone()).zip(self.current),
            want: self.want.or(self.arriving.map(|_| Want::Nearest)),
        });
        *self = Self {
            want: self.want.filter(|_| again.current.is_none()),
            origin: self.origin,
            left: self.left,
            asked: self.asked,
            again: Some(again),
            last,
            pause,
            said_only: self.said_only,
            slot: self.slot,
            fits: self.fits.clone(),
            held: self.rows(),
            listing: self.listing + 1,
            ..Self::default()
        };
    }
    /// Goes back to the match a search that started over had come to, once
    /// it is found or known to be gone.
    fn found_again(&mut self) {
        let settled = self.settled();
        if settled {
            self.last = None;
        }
        let Some(again) = &self.again else {
            return;
        };
        if let Some((item, was)) = &again.current {
            let at = self.hits.iter().find(|(_, hit)| hit.item == *item);
            let at = at.map(|(at, _)| *at);
            if at.is_none() && !settled {
                return;
            }
            self.current = at.or(Some(*was));
            self.want = again.want.or(at.is_none().then_some(Want::Nearest));
        } else if !settled {
            return;
        }
        self.again = None;
        self.keep_row();
    }
    /// Forgets the matches. Where a reader it moved was is still kept up to
    /// date, until [`Self::leave`] forgets that as well, and what is listed is
    /// chosen for as long as Find is open.
    pub(in crate::app::chat_ui) fn clear(&mut self) {
        *self = Self {
            left: self.left,
            known: self.known.take().filter(|_| self.left.is_some()),
            asked: self.asked,
            said_only: self.said_only,
            listing: self.listing + 1,
            ..Self::default()
        };
    }
    /// Forgets an in-flight daemon search addressed to an earlier target.
    pub(super) fn retarget(&mut self) {
        self.asked = None;
    }
    #[cfg(test)]
    pub(super) fn has_asked(&self) -> bool {
        self.asked.is_some()
    }
    /// The reader moved on by themselves. A match that is gone still gives way
    /// to its neighbour.
    pub(super) fn stay(&mut self) {
        self.want = self.want.filter(|want| *want == Want::Nearest);
        self.arriving = None;
        self.unreached = false;
        self.origin = None;
        if let Some(again) = &mut self.again {
            again.want = None;
        }
    }
    /// Keeps the count and the current match up to date for a reader who moved
    /// on by themselves, and takes them nowhere. Returns whether the current
    /// match changed.
    pub(super) fn stay_put(&mut self) -> bool {
        self.stay();
        if self.go().is_some() {
            self.origin = None;
            true
        } else {
            false
        }
    }
    /// Takes the place of the item the reader was at before the search first
    /// moved them.
    pub(super) fn leave(&mut self, at: Option<u64>) {
        self.left = at;
    }
    pub(super) fn left(&self) -> Option<u64> {
        self.left
    }
    pub(super) fn needs_origin(&self) -> bool {
        self.origin.is_none()
    }
    pub(super) fn set_origin(&mut self, seen: Option<(u64, u64)>) {
        self.origin = Some(seen);
    }
    /// Goes to the next newer match, or the next older one.
    pub(super) fn step(&mut self, forward: bool) {
        self.into_steps = false;
        self.arriving = None;
        self.unreached = false;
        let next = if forward { Want::Next } else { Want::Previous };
        if let Some(again) = self.again.as_mut().filter(|again| again.current.is_some()) {
            again.want = Some(next);
            return;
        }
        if let Some(at) = self.current {
            self.origin = Some(Some((at, at)));
        }
        self.want = Some(self.current.map_or(Want::First, |_| next));
    }
    /// Goes to the next newer or older row of the list, whose last line is
    /// after the oldest match, and either way where there is no other.
    pub(super) fn step_in_list(&mut self, forward: bool) {
        self.step(forward);
        self.into_steps = !forward || self.listed.is_empty();
    }
    /// Lists the rest where the reader went on to the list's last line.
    /// Whether nothing older than their match came of it.
    fn step_into_rest(&mut self) -> bool {
        if !self.into_steps
            || !matches!(self.want, Some(Want::First | Want::Previous))
            || self.more().is_none()
        {
            return false;
        }
        let oldest = self.listed.last().copied();
        match self.current {
            Some(current) if oldest.is_some_and(|oldest| oldest < current) => return false,
            None if oldest.is_some() => return false,
            _ => {}
        }
        self.into_steps = false;
        self.list_steps(true);
        (self.current).is_some_and(|at| self.listed.last().is_some_and(|oldest| *oldest >= at))
    }

    /// Brings what is known up to `places`, the window's, where earlier
    /// messages have arrived since. How far the window's are behind instead,
    /// where the daemon told of those messages first.
    pub(super) fn align(&mut self, places: &HashMap<String, u64>) -> u64 {
        let Some((known, now)) = self.shared(places) else {
            return 0;
        };
        self.shift(now.saturating_sub(known));
        known.saturating_sub(now)
    }
    /// Where an item both known and among `places` was, and where it is there.
    fn shared(&self, places: &HashMap<String, u64>) -> Option<(u64, u64)> {
        (self.known.iter().map(|(item, at)| (item, *at)))
            .chain(self.hits.iter().map(|(at, hit)| (&hit.item, *at)))
            .find_map(|(item, at)| Some((at, *places.get(item)?)))
    }

    /// Takes the window's own matches, each with its item's place in the
    /// conversation, and the place of every item it draws.
    pub(super) fn window(
        &mut self,
        mut window: Window,
        mut places: HashMap<String, u64>,
        mut found: Vec<(u64, String, Arc<Row>)>,
    ) {
        // Earlier messages may have moved what is known without a word here.
        // The next answer says by how much; until then this window would
        // take matches for gone that are only somewhere else.
        let told = matches!(
            self.progress,
            Progress::Searching(_) | Progress::Waiting(..)
        );
        if told && self.adrift != Adrift::Placed && self.shared(&places).is_none() {
            self.adrift = Adrift::Waiting;
            self.window_searched = false;
            return;
        }
        self.adrift = Adrift::No;
        let reading = self.current().map(|hit| hit.item.clone());
        let behind = if self.progress == Progress::Unasked {
            // The first answer gives the place of the item it was asked with.
            self.align(&places)
        } else {
            self.know(&places)
        };
        if behind > 0 {
            window.items = window.items.start + behind..window.items.end + behind;
            places.values_mut().for_each(|at| *at += behind);
            found.iter_mut().for_each(|(at, ..)| *at += behind);
        }
        let loaded: HashMap<u64, &str> =
            found.iter().map(|(at, id, _)| (*at, id.as_str())).collect();
        self.hits.retain(|at, hit| {
            !window.items.contains(at)
                || (places.get(hit.item.as_str()) == Some(at)
                    && (hit.daemon || loaded.get(at) == Some(&hit.item.as_str())))
        });
        for (at, item, row) in found {
            // What is loaded is as it is drawn, and as new.
            match self.hits.entry(at) {
                Entry::Occupied(mut hit) => hit.get_mut().row = row,
                Entry::Vacant(hit) => {
                    hit.insert(Hit {
                        item,
                        hidden: None,
                        row,
                        daemon: false,
                    });
                }
            }
        }
        self.list();
        self.window = window;
        self.places = places;
        self.window_searched = true;
        self.keep_reading(reading);
    }
    /// Whether the window that holds the item at `at` has been searched.
    pub(super) fn searched_window_holds(&self, at: u64) -> bool {
        self.window_searched && self.window.items.contains(&at)
    }
    pub(super) fn window_unsearched(&mut self) {
        self.window_searched = false;
    }

    /// The item whose place the daemon is asked for.
    pub(super) fn known(&self) -> Option<&str> {
        self.known.as_ref().map(|(item, _)| item.as_str())
    }
    /// That item and its place, by which other places can be told once more
    /// messages arrive before them.
    pub(super) fn known_place(&self) -> Option<&(String, u64)> {
        self.known.as_ref()
    }
    /// Takes the first item that has one of `places`, the window's, as known,
    /// and says how far those are behind.
    pub(super) fn know(&mut self, places: &HashMap<String, u64>) -> u64 {
        let behind = self.align(places);
        self.known = places
            .iter()
            .min_by_key(|(_, at)| **at)
            .map(|(item, at)| (item.clone(), *at + behind));
        behind
    }
    pub(super) fn window_searched(&self) -> bool {
        self.window_searched
    }

    /// Moves every place by as many items as arrived before them.
    fn shift(&mut self, by: u64) {
        if by == 0 {
            return;
        }
        self.listing += 1;
        let move_ = |at: u64| at + by;
        self.hits = std::mem::take(&mut self.hits)
            .into_iter()
            .map(|(at, hit)| (move_(at), hit))
            .collect();
        for at in &mut self.listed {
            *at = move_(*at);
        }
        self.current = self.current.map(move_);
        self.top = self.top.map(move_);
        self.left = self.left.map(move_);
        // What was asked for before is not where the match is now.
        self.arriving = self.arriving.map(|(at, _)| (move_(at), 0));
        self.searched = self.searched.map(move_);
        if let Some(Some((first, last))) = &mut self.origin {
            (*first, *last) = (move_(*first), move_(*last));
        }
        if let Some((_, count)) = &mut self.newest {
            *count = move_(*count);
        }
        if let Some((_, at)) = &mut self.known {
            *at = move_(*at);
        }
        for at in self.places.values_mut() {
            *at = move_(*at);
        }
        self.window.items = move_(self.window.items.start)..move_(self.window.items.end);
    }

    /// A current match the search no longer finds gives way to its neighbour.
    fn keep_reading(&mut self, item: Option<String>) {
        if item.is_some()
            && item.as_ref() != self.current().map(|hit| &hit.item)
            && self.want.is_none()
        {
            self.want = Some(Want::Nearest);
            self.arriving = None;
        }
    }

    /// Whether an answer is still to come before another can be asked for.
    fn busy(&self, epoch: u64) -> bool {
        self.asked
            .is_some_and(|(asked, waits)| asked == epoch || !waits)
    }
    /// Whether the search for `epoch` is about to begin.
    pub(super) fn begins(&self, epoch: u64) -> bool {
        self.progress == Progress::Unasked && !self.busy(epoch)
    }
    /// What to ask the daemon for next. `loaded` says why it isn't asked.
    pub(super) fn ask(
        &mut self,
        epoch: u64,
        generation: u64,
        loaded: Option<Loaded>,
        now: Instant,
    ) -> Option<Ask> {
        if let Some(loaded) = loaded {
            if !matches!(self.progress, Progress::Done(..)) {
                self.progress = Progress::Loaded(loaded);
            }
            self.retry = false;
            return None;
        }
        if self.busy(epoch) {
            return None;
        }
        let retry = self.retry;
        let ask = |from, after| Ask { from, retry, after };
        let ask = match self.progress {
            Progress::Unasked => ask(Start::Newest, std::mem::take(&mut self.pause)),
            Progress::Searching(place) => ask(Start::Before(place), Duration::ZERO),
            Progress::Waiting(place, _) => ask(Start::Before(place), EARLIER_PAUSE),
            Progress::Done(place, _) if retry => {
                self.progress = Progress::Waiting(place, now);
                ask(Start::Before(place), Duration::ZERO)
            }
            // The window finds what is added at its own end.
            Progress::Done(..) if !self.window.newest => {
                let (place, _) = self.newest?;
                let (seen, at) = self.newer.unwrap_or((generation.wrapping_add(1), now));
                if seen == generation {
                    return None;
                }
                let wait = self
                    .newer
                    .map_or(Duration::ZERO, |_| (at + NEWER_PAUSE).duration_since(now));
                self.newer = Some((generation, now + wait));
                ask(Start::After(place), wait)
            }
            Progress::Done(..) | Progress::Loaded(_) => return None,
        };
        self.asked = Some((epoch, !ask.after.is_zero()));
        self.retry = false;
        Some(ask)
    }

    /// Takes an answer to what was asked for `epoch`, the current query's
    /// being `current`.
    pub(super) fn answer(
        &mut self,
        epoch: u64,
        current: u64,
        ask: Ask,
        found: Option<Result<Option<Found>, String>>,
        now: Instant,
    ) {
        if self.asked.is_some_and(|(asked, _)| asked == epoch) {
            self.asked = None;
        }
        // One that a newer query overtook before it searched has no answer.
        let Some(found) = found.filter(|_| epoch == current) else {
            return;
        };
        let newer = matches!(ask.from, Start::After(_));
        let found = match found {
            Ok(Some(found)) => found,
            // What is known stays known; the next change asks again.
            Ok(None) | Err(_) if newer => return,
            Ok(None) => {
                self.progress = Progress::Loaded(Loaded::Older);
                return;
            }
            Err(_) => {
                self.progress = Progress::Loaded(Loaded::Failed);
                return;
            }
        };
        // Where something known was, and where it is now.
        let placed = match ask.from {
            Start::Newest => (self.known.as_ref().map(|(_, at)| *at)).zip(found.known),
            Start::Before(_) => self.searched.map(|at| (at, found.start)),
            Start::After(place) => self
                .newest
                .filter(|(known, _)| *known == place)
                .map(|(_, at)| (at, found.start)),
        };
        if let Some((was, now)) = placed {
            if now < was {
                self.lost();
                return;
            }
            self.shift(now - was);
            if self.adrift == Adrift::Waiting {
                self.adrift = Adrift::Placed;
            }
        }
        if ask.from == Start::Newest && self.again.is_some() {
            // A window that had not heard of the lost items found these where
            // nothing is now.
            let window = &self.window.items;
            self.hits.retain(|at, _| window.contains(at));
            self.list();
        }
        let reading = self.current().map(|hit| hit.item.clone());
        // An answer mostly goes on before everything known, and then only
        // what it brings is listed.
        let known = self.hits.first_key_value().map(|(at, _)| *at);
        let older = known.is_none_or(|known| found.matches.iter().all(|found| found.index < known));
        for found in found.matches {
            // What the window holds without drawing it is nowhere to go to.
            if self.searched_window_holds(found.index) && !self.places.contains_key(&found.item) {
                continue;
            }
            let row = self
                .hits
                .get(&found.index)
                .filter(|hit| hit.item == found.item && self.searched_window_holds(found.index))
                .map(|hit| hit.row.clone())
                .unwrap_or_else(|| {
                    Arc::new(Row {
                        author: found.author,
                        at: found.at,
                        passage: found.passage.map(Passage::checked),
                    })
                });
            let hit = Hit {
                item: found.item,
                hidden: found.hidden,
                row,
                daemon: true,
            };
            self.hits.insert(found.index, hit);
        }
        if older {
            self.list_from(known);
        } else {
            self.list();
        }
        if newer && !found.done {
            // The rest of what was added is searched at once.
            self.newest = Some((found.next, found.end));
            self.newer = None;
        } else if let Some(place) = found.newest
            && (newer || self.newest.is_none())
        {
            let after = if newer { found.end } else { found.start };
            self.newest = Some((place, after.saturating_sub(1)));
        }
        if !newer {
            self.searched = Some(found.end);
            self.since = match (self.since, found.since) {
                (Some(known), Some(since)) => Some(known.min(since)),
                (known, since) => known.or(since),
            };
            self.progress = match (found.done, found.earlier) {
                (false, _) => Progress::Searching(found.next),
                (true, Earlier::Loading) => Progress::Waiting(
                    found.next,
                    match self.progress {
                        Progress::Waiting(_, since) => since,
                        _ => now,
                    },
                ),
                (true, earlier) => Progress::Done(found.next, earlier),
            };
        }
        self.keep_reading(reading);
    }

    /// Goes again to a match that was not reached, or asks again for what
    /// could not be read or searched.
    pub(super) fn try_again(&mut self) {
        if std::mem::take(&mut self.unreached) {
            self.return_to_match();
            return;
        }
        match self.progress {
            Progress::Loaded(_) => self.progress = Progress::Unasked,
            _ => self.retry = true,
        }
    }

    /// Whether every match that can be found is known.
    pub(in crate::app::chat_ui) fn settled(&self) -> bool {
        self.window_searched
            && !self.retry
            && matches!(self.progress, Progress::Done(..) | Progress::Loaded(_))
    }

    /// Whether every match from `low` to `high` is known.
    fn covers(&self, low: u64, high: u64) -> bool {
        if self.settled() {
            return true;
        }
        let window = &self.window.items;
        let end = if self.window.newest {
            u64::MAX
        } else {
            window.end
        };
        let loaded = |at| self.window_searched && at >= window.start && at < end;
        let searched = |at| self.searched.is_some_and(|from| at >= from);
        (loaded(low) || searched(low))
            && (loaded(high) || searched(high))
            && ((loaded(low) && loaded(high))
                || searched(low)
                || self.searched.is_some_and(|from| from <= window.end))
    }

    /// The match the reader goes to now, once no nearer one can turn up.
    pub(super) fn go(&mut self) -> Option<u64> {
        self.found_again();
        let want = self.want?;
        let settled = self.settled();
        if settled && self.step_into_rest() {
            // They stay at the match they are at, now with others around it.
            self.want = None;
            return None;
        }
        let first = self.listed.last().copied();
        let last = self.listed.first().copied();
        let to = match want {
            Want::First => {
                let end = self.window.items.end.saturating_sub(1);
                let (top, bottom) = self.origin?.unwrap_or((end, end));
                self.listed_from(bottom)
                    .filter(|at| self.covers(*at, bottom))
                    .or_else(|| {
                        let below = top.checked_sub(1);
                        settled
                            .then(|| below.map_or(first, |top| self.listed_after(top)))
                            .flatten()
                    })
            }
            Want::Next => {
                let current = self.current?;
                self.listed_after(current)
                    .filter(|at| self.covers(current, *at))
                    .or_else(|| first.filter(|_| settled))
            }
            Want::Previous => {
                let current = self.current?;
                (current.checked_sub(1))
                    .and_then(|before| self.listed_from(before))
                    .filter(|at| self.covers(*at, current))
                    .or_else(|| last.filter(|_| settled))
            }
            Want::Nearest => {
                let current = self.current?;
                (current.checked_sub(1))
                    .map_or(first, |before| self.listed_after(before))
                    .filter(|at| self.covers(current, *at))
                    .or_else(|| last.filter(|_| settled))
            }
        };
        if to.is_none() {
            if settled {
                self.want = None;
                self.current = None;
            }
            return None;
        }
        if want != Want::First {
            self.origin = Some(to.map(|at| (at, at)));
        }
        self.want = None;
        self.last = None;
        self.unreached = false;
        let start = self.shown().start;
        self.current = to;
        self.show_from(start);
        to
    }

    /// Waits for the window to be brought to the match at `at`. Whether it
    /// is worth asking for once more.
    pub(super) fn arrive(&mut self, at: u64) -> bool {
        let tries = self
            .arriving
            .filter(|(known, _)| *known == at)
            .map_or(0, |(_, tries)| tries);
        self.arriving = (tries < 3).then_some((at, tries + 1));
        self.unreached = self.arriving.is_none();
        !self.unreached
    }
    /// Which way the reader stepped past the end of the matches known, while
    /// the provider's earlier messages, which can hold the next one, are read.
    /// The step is taken once they are.
    pub(in crate::app::chat_ui) fn held(&self) -> Option<Held> {
        if !self.window_searched || !matches!(self.progress, Progress::Waiting(..)) {
            return None;
        }
        let current = self.current?;
        match self.want? {
            Want::Next if self.listed.first().is_none_or(|newest| *newest <= current) => {
                Some(Held::Next)
            }
            Want::Previous if self.listed.last().is_none_or(|oldest| *oldest >= current) => {
                Some(Held::Previous)
            }
            _ => None,
        }
    }
    /// Has the reader brought to the current match once more.
    pub(super) fn return_to_match(&mut self) {
        self.arriving = self.current.map(|at| (at, 0));
    }
    /// The way to the current match ended short of it.
    pub(super) fn fell_short(&mut self) {
        self.unreached = true;
    }
    /// Whether the reader is told of a match they were not brought to.
    pub(in crate::app::chat_ui) fn unreached(&self) -> bool {
        self.unreached && self.current().is_some()
    }
    /// Waits without the window having been asked for.
    pub(super) fn await_window(&mut self, at: u64) {
        if self.arriving.is_none_or(|(known, _)| known != at) {
            self.arriving = Some((at, 0));
        }
    }
    pub(super) fn arriving(&self) -> Option<u64> {
        self.arriving.map(|(at, _)| at)
    }
    pub(super) fn arrived(&mut self) {
        self.arriving = None;
    }

    /// The match the reader is at or on the way to.
    pub(super) fn place(&self) -> Option<u64> {
        self.arriving().or(self.current)
    }
    /// What the search came to, once it is known. While a conversation that
    /// lost items is searched again, what it came to before.
    pub(in crate::app::chat_ui) fn count(&self) -> Option<Count> {
        if self.settled() {
            Some((self.rank(), self.len()))
        } else {
            self.last
        }
    }
    pub(in crate::app::chat_ui) fn hit(&self, at: u64) -> Option<&Hit> {
        self.hits.get(&at)
    }
    pub(in crate::app::chat_ui) fn current(&self) -> Option<&Hit> {
        self.hits.get(&self.current?)
    }
    /// How many matches are listed.
    pub(in crate::app::chat_ui) fn len(&self) -> usize {
        self.listed.len()
    }
    /// Which kinds of authors appear among the listed matches.
    pub(in crate::app::chat_ui) fn listed_authors(&self) -> Authors {
        self.listed_authors
    }
    /// Whether any listed match carries a recorded time.
    pub(in crate::app::chat_ui) fn listed_timed(&self) -> bool {
        self.listed_timed
    }
    /// How many matches the person or the agent wrote, and how many are in
    /// commands and their output.
    pub(in crate::app::chat_ui) fn apart(&self) -> (usize, usize) {
        (self.said, self.hits.len() - self.said)
    }
    /// Which of the listed matches the current one is, from one at the
    /// newest: its row in the list.
    pub(in crate::app::chat_ui) fn rank(&self) -> Option<usize> {
        self.index().map(|index| index + 1)
    }

    /// What the ticks beside the scrollbar are made from, with so many items
    /// before the window and after it.
    pub(super) fn tick_source(&self, around: (u64, u64)) -> ticks::Source {
        ticks::Source {
            listing: self.listing,
            current: self.index(),
            window: (self.window.items.start, self.window.items.end),
            around,
        }
    }
    /// Where the current match is in the conversation, if it is listed.
    pub(super) fn tick(&self, around: (u64, u64)) -> Option<ticks::Place> {
        self.index()?;
        self.current.map(|at| self.tick_at(at, around))
    }
    /// Where each listed match is in the conversation, from the newest.
    pub(super) fn ticks(&self, around: (u64, u64)) -> Vec<ticks::Place> {
        (self.listed.iter())
            .map(|at| self.tick_at(*at, around))
            .collect()
    }
    fn tick_at(&self, at: u64, (before, after): (u64, u64)) -> ticks::Place {
        let Range { start, end } = self.window.items;
        // What the provider hasn't handed over comes before the first place.
        let unread = before.saturating_sub(start);
        let through = |at: u64, of: u64| ((at as f32 + 0.5) / of.max(1) as f32).min(1.0);
        if at < start {
            ticks::Place::Before(through(unread + at, unread + start))
        } else if at >= end {
            ticks::Place::After(through(at - end, after))
        } else {
            let item = self.hits.get(&at).map(|hit| hit.item.clone());
            ticks::Place::Loaded(item.unwrap_or_default(), through(at - start, end - start))
        }
    }

    /// What this search leaves out, if anything.
    pub(in crate::app::chat_ui) fn missing(&self, now: Instant) -> Option<Missing> {
        let partial = !(self.window.oldest && self.window.newest);
        match self.progress {
            Progress::Waiting(_, since) => {
                (now.duration_since(since) >= EARLIER_SAID).then_some(Missing::Reading)
            }
            Progress::Done(_, Earlier::Failed) => Some(Missing::Unread(self.since)),
            Progress::Done(_, Earlier::NeedsResume) => Some(Missing::NeedsResume),
            Progress::Loaded(Loaded::Older) if partial => Some(Missing::Older),
            Progress::Loaded(Loaded::Unconnected) if partial => Some(Missing::Unconnected),
            Progress::Loaded(Loaded::Failed) if partial => Some(Missing::Failed),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
