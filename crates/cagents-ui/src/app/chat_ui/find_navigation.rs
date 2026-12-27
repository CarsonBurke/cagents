//! One bounded Find intent, from rendered source matching to mounted geometry.
use super::*;
use std::{
    ops::Range,
    sync::{PoisonError, Weak},
};

pub(super) use cagents_ui_transcript::chat_ui::find_whole as whole;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IntentEpoch(u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentEpoch(u64);
#[derive(Clone)]
pub struct Intent {
    clock: Arc<AtomicU64>,
    epoch: IntentEpoch,
    document: Arc<AtomicU64>,
    moved: Arc<AtomicBool>,
    moves: Arc<AtomicU64>,
    trips: Arc<AtomicU64>,
    trip: u64,
}
impl Intent {
    pub(super) fn current(&self) -> bool {
        self.clock.load(Ordering::Acquire) == self.epoch.0
    }
    pub(super) fn document_current(&self, epoch: DocumentEpoch) -> bool {
        self.current() && self.document.load(Ordering::Acquire) == epoch.0
    }
    /// The reader has moved on from where Find brought them.
    pub(super) fn cancel(&self) {
        self.moves.fetch_add(1, Ordering::AcqRel);
        self.moved.store(true, Ordering::Release);
        // Apart from the clock, which a resize may have moved on already.
        let _ = self.trips.compare_exchange(
            self.trip,
            self.trip.wrapping_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.outdate();
    }
    /// What was measured for this no longer holds, and the reader is still
    /// where Find is.
    pub(super) fn outdate(&self) {
        let _ = self.clock.compare_exchange(
            self.epoch.0,
            self.epoch.0.wrapping_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}
/// How long the transcript keeps its size before the match is brought in view
/// in it, so that a window being dragged asks for that once.
const ROOM_SETTLES: Duration = Duration::from_millis(100);
/// How long Find waits after a keystroke before starting a new search and
/// rebuilding highlight state, keeping rapid typing in long chats responsive.
const FIND_DEBOUNCE: Duration = Duration::from_millis(120);
#[derive(Default)]
pub(super) struct State {
    clock: Arc<AtomicU64>,
    document: Arc<AtomicU64>,
    search: Arc<AtomicU64>,
    pending: Option<Pending>,
    raw: RawState,
    marked: Arc<Marked>,
    pub(super) whole: whole::Whole,
    /// The item whose row the reader came to, and which match of it they are
    /// at or come to first.
    row: String,
    within: Within,
    /// Where they come into the row they step to, until it is known which
    /// that is.
    entry: Option<Within>,
    /// How many matches on from there they have pressed since, or back where
    /// it is negative. It waits until the row is searched, however often what
    /// is written meanwhile has that begin again.
    steps: isize,
    /// The group and the item this search has opened folds for.
    pub(super) revealed: Option<(String, String)>,
    /// Where the reader was before the search first moved them.
    left: Option<scroll::Reading>,
    /// What was searched for when Find was last closed.
    last: String,
    list: List,
    /// How much of the transcript's height the list of matches took when it
    /// was last seen to it that the match the reader is at is clear of it.
    covers: f32,
    /// Whether the reader has moved on by themselves since they last asked for
    /// a match. Find brings them nowhere until they ask again.
    moved: Arc<AtomicBool>,
    /// See [`State::moves`].
    moves: Arc<AtomicU64>,
    /// How many of those were only that the chat went out of sight.
    leaves: u64,
    /// See [`State::trip`].
    trips: Arc<AtomicU64>,
    /// How large the transcript was when last drawn with Find open, and how
    /// much height the list took from it.
    room: Option<(iced::Size, f32)>,
    /// The wait for it to stop changing.
    settling: Option<iced::task::Handle>,
    /// How far the wheel turned over the list towards its next row.
    wheel: f32,
    /// What was last said of the search.
    pub(super) spoken: std::cell::RefCell<Option<Spoken>>,
    /// Keystrokes typed in the Find bar waiting for [`FIND_DEBOUNCE`] to
    /// elapse before becoming the active search query.
    pub(super) draft: Option<String>,
    /// Incremented on every keystroke, flush, or close so stale debounce
    /// timers cannot commit an older prefix.
    typing_epoch: u64,
    /// Pending debounce sleep, aborted automatically on the next keystroke.
    typing: Option<iced::task::Handle>,
}
/// What a search came to, as it is said to someone who can't see the bar.
pub(super) struct Spoken {
    pub(super) query: String,
    pub(super) at: Place,
    pub(super) words: String,
}
/// What has a search said again once it changes. More matches that arrive
/// while the reader stays at theirs do not.
pub(super) struct Place {
    /// The message or step the reader is at.
    pub(super) item: Option<String>,
    /// Which of its matches they are at, once that is known of one that holds
    /// several.
    pub(super) here: Option<usize>,
    pub(super) found: bool,
    pub(super) note: Option<String>,
}
impl Place {
    /// Whether `now` is to be said after this. That a message they were told
    /// of holds several matches is found out later, and is no other place.
    pub(super) fn left_for(&self, now: &Self) -> bool {
        self.item != now.item
            || self.found != now.found
            || self.note != now.note
            || self.here.zip(now.here).is_some_and(|(from, to)| from != to)
    }
}
/// The list of matches under the field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum List {
    /// Find is closed.
    #[default]
    Away,
    Open,
    /// The reader took a match from it. It opens again as they type.
    Taken,
}
impl State {
    /// Whether Find is open with the list of its matches.
    pub(super) fn lists_matches(&self) -> bool {
        self.list == List::Open
    }
    #[cfg(test)]
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }
    #[cfg(test)]
    pub(super) fn correction_count(&self) -> Option<u8> {
        self.pending.as_ref().map(|pending| pending.passes)
    }
    #[cfg(test)]
    pub(super) fn current_hit(&self) -> Option<(&str, u64, usize)> {
        let pending = self.pending.as_ref()?;
        if pending.document != Some(self.document_epoch()) {
            return None;
        }
        pending
            .hit
            .as_ref()
            .map(|hit| (hit.item.as_str(), hit.identity, hit.byte))
    }
    #[cfg(test)]
    pub(super) fn diagnostic(&self) -> String {
        self.pending.as_ref().map_or_else(
            || "complete".into(),
            |pending| {
                format!(
                    "key={:?}, hit={:?}, in_flight={}, wait_for_shape={}, wait_for_slot={}, resume={:?}, passes={}, previous={:?}",
                    pending.key,
                    pending
                        .hit
                        .as_ref()
                        .map(|hit| (&hit.item, hit.identity, hit.byte)),
                    pending.in_flight,
                    pending.wait_for_shape,
                    pending.wait_for_slot,
                    pending.resume,
                    pending.passes,
                    pending.previous,
                )
            },
        )
    }
    /// The reader has gone on by themselves, from a match or wherever they are.
    pub(super) fn cancel(&mut self) {
        self.reader_moved();
        self.stand_down();
    }
    /// Ends the way to a match, though the reader did nothing.
    pub(super) fn stand_down(&mut self) {
        self.moved.store(true, Ordering::Release);
        self.cancel_navigation();
        self.forget_presses();
        self.whole.stay();
    }
    /// How many times the reader has moved, written, answered or sent
    /// something, searched or left here. What was to bring them somewhere
    /// later does so only while this is what it was when they asked.
    pub(super) fn moves(&self) -> u64 {
        self.moves.load(Ordering::Acquire)
    }
    /// Counts one more of [`Self::moves`].
    pub(super) fn reader_moved(&self) {
        self.moves.fetch_add(1, Ordering::AcqRel);
    }
    /// The reader asks for a match, from wherever they have moved to since.
    fn asked(&mut self) {
        if self.moved.swap(false, Ordering::AcqRel) {
            self.forget_presses();
            self.whole.stay();
        }
    }
    /// The transcript is no longer drawn. A reader on the way to a match is
    /// brought there once it is again.
    pub(super) fn hide(&mut self) {
        // One whose window was resized meanwhile is on the way all the same.
        if self.pending.as_ref().is_some_and(|pending| !pending.counts)
            && !self.moved.load(Ordering::Acquire)
        {
            self.whole.return_to_match();
        }
        self.cancel_all();
    }
    /// The chat goes out of the reader's sight.
    pub(super) fn reader_left(&mut self) {
        self.reader_moved();
        self.leaves += 1;
    }
    /// How many of [`Self::moves`] they made with the chat before them.
    pub(super) fn moves_in_sight(&self) -> u64 {
        self.moves() - self.leaves
    }
    /// Nothing is looked for any more. A reader who was going to no match goes
    /// on to wherever else they are going.
    fn end_search(&mut self) {
        if self.pending.is_some() {
            self.stand_down();
        }
        self.moved.store(true, Ordering::Release);
        self.whole.clear();
    }
    pub(super) fn cancel_all(&mut self) {
        self.search.fetch_add(1, Ordering::AcqRel);
        self.raw.cancel();
        self.whole.window_unsearched();
        self.cancel_navigation();
        self.forget_presses();
    }
    /// Retires in-flight Find callbacks addressed to an earlier target while
    /// preserving any open query or pending debounce draft to resume on the
    /// new target.
    pub(super) fn retarget(&mut self) {
        self.whole.retarget();
        self.cancel_all();
        self.settling = None;
        self.typing = None;
        self.typing_epoch = self.typing_epoch.wrapping_add(1);
    }
    fn cancel_navigation(&mut self) {
        self.clock.fetch_add(1, Ordering::AcqRel);
        self.trips.fetch_add(1, Ordering::AcqRel);
        self.pending = None;
    }
    /// Ends a navigation that could not bring its match on screen.
    fn fall_short(&mut self) {
        let counts = self.pending.as_ref().is_some_and(|pending| pending.counts);
        self.cancel_navigation();
        if counts {
            return;
        }
        self.whole.fell_short();
        if self.entry.is_none() {
            self.steps = 0;
            if !matches!(self.within, Within::At(_)) {
                // The next press goes on from it all the same.
                self.within = Within::At(Spot::alone(None));
            }
        }
    }
    /// Whether the reader is still on the way to a match, whose place is
    /// measured anew before they come to it.
    fn under_way(&self) -> bool {
        (self.pending.as_ref()).is_some_and(|pending| !pending.counts && pending.intent.current())
    }
    /// How much height the transcript and the list had between them when last
    /// drawn, whatever else the pane holds. Nothing where the rest of the pane
    /// left the transcript none, as it may have been squeezed itself.
    pub(super) fn height_left(&self) -> Option<f32> {
        let (transcript, list) = self.room?;
        Some(if transcript.height < 1.0 {
            0.0
        } else {
            transcript.height + list
        })
    }
    /// Has the match the reader is at brought in view again, unless they moved
    /// on from it or are still on the way.
    fn uncover(&mut self) {
        if !self.moved.load(Ordering::Acquire) && !self.under_way() {
            self.whole.uncover();
        }
    }
    /// The match on the way has come in view.
    #[cfg(test)]
    pub(super) fn land_for_test(&mut self) {
        self.pending = None;
    }
    #[cfg(test)]
    pub(super) fn settling(&self) -> bool {
        self.settling.is_some()
    }
    fn forget_presses(&mut self) {
        self.entry = None;
        self.steps = 0;
    }
    /// Whether the row the reader came to, and is still at, is `item`'s.
    fn is_at(&self, item: &str) -> bool {
        self.row == item && self.whole.current().is_some_and(|hit| hit.item == item)
    }
    /// The reader has come to the row of the current match.
    fn arrive_at_row(&mut self) {
        let Some(item) = self.whole.current().map(|hit| hit.item.clone()) else {
            return;
        };
        if let Some(entry) = self.entry.take() {
            self.within = entry;
        } else if self.row != item {
            self.within = Within::Quoted;
        }
        self.row = item;
    }
    /// How far the reader's match in their row is from the one they came to.
    /// While they step on to another row it is the one they leave from, and
    /// what they press counts from where they come in there.
    fn steps_here(&self) -> isize {
        match (&self.entry, &self.within) {
            (None, _) => self.steps,
            (Some(Within::First), Within::At(spot)) => spot.to_last(),
            (Some(Within::Last), Within::At(spot)) => -spot.index.cast_signed(),
            (Some(_), _) => 0,
        }
    }
    /// The step to another row is taken back.
    fn stay_in_row(&mut self) {
        self.steps = self.steps_here();
        self.entry = None;
        self.whole.stay_at_row();
    }
    /// Counts a press on to the next match, or `back`. How many presses go
    /// past the row, where it is known to end before them.
    fn press(&mut self, back: bool) -> isize {
        let press = if back { -1 } else { 1 };
        if self.whole.awaits() {
            let undoes = self.steps == 0
                && match self.entry {
                    Some(Within::First) => back,
                    Some(Within::Last) => !back,
                    _ => false,
                };
            if undoes {
                self.stay_in_row();
            } else {
                self.steps += press;
            }
            return 0;
        }
        if !self.whole.at_row() {
            return press;
        }
        let steps = self.steps + press;
        if let Within::At(spot) = &self.within {
            let past = spot.past(spot.index.cast_signed() + steps);
            // Only a search tells whether what was added holds another.
            if past < 0 || (past > 0 && !spot.grown) {
                return past;
            }
        }
        self.steps = steps;
        self.whole.stay_at_row();
        0
    }
    /// Takes what a search of the reader's row came to: the match they come
    /// to, or none that is drawn, which counts as one. How many of their
    /// presses go past the row.
    fn row_searched(
        &mut self,
        hit: Option<&Hit>,
        source: Option<Weak<chat::Item>>,
        counts: bool,
    ) -> isize {
        let past = hit.map_or(self.steps, |hit| hit.past);
        self.within = Within::At(hit.map_or_else(
            || Spot::alone(source.clone()),
            |hit| Spot {
                identity: hit.identity,
                byte: hit.byte,
                index: hit.index,
                of: hit.of,
                truncated: hit.truncated,
                grown: false,
                source: source.clone(),
            },
        ));
        if counts || self.entry.is_some() {
            return 0;
        }
        self.steps = 0;
        past
    }
    /// Has the match the reader is at painted apart from the others.
    fn mark(&self) {
        let current = self.whole.current().map_or(0, |hit| owner(&hit.item));
        self.marked.go_to(current);
    }
    /// Resumes the pending navigation in a frame's time, once however many
    /// ask for it.
    fn resume_later(&mut self, target: Target, geometry_changed: bool) -> Task<Message> {
        let Some(pending) = &mut self.pending else {
            return Task::none();
        };
        let asked = pending.resume.is_some();
        *pending.resume.get_or_insert_default() |= geometry_changed;
        if asked {
            Task::none()
        } else {
            later(target, pending.intent.clone())
        }
    }
    /// Whether a freed worker slot has something to do here.
    fn waits_for_slot(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.wait_for_slot)
            || !(self.raw.complete || self.raw.running() || self.raw.failed.is_some())
    }
    pub(super) fn document_epoch(&self) -> DocumentEpoch {
        DocumentEpoch(self.document.load(Ordering::Acquire))
    }
    pub(super) fn intent_epoch(&self) -> u64 {
        self.clock.load(Ordering::Acquire)
    }
    /// Which way somewhere the reader is on. Another begins wherever the
    /// [`Self::intent_epoch`] moves on, except where only what was measured
    /// is outdated, as by a resize: that takes nobody off their way.
    pub(super) fn trip(&self) -> u64 {
        self.trips.load(Ordering::Acquire)
    }
    pub(super) fn changed_document(&self) {
        self.document.fetch_add(1, Ordering::AcqRel);
    }
    pub(super) fn guard(&self) -> Intent {
        Intent {
            clock: self.clock.clone(),
            document: self.document.clone(),
            moved: self.moved.clone(),
            moves: self.moves.clone(),
            trips: self.trips.clone(),
            trip: self.trip(),
            epoch: IntentEpoch(self.clock.load(Ordering::Acquire)),
        }
    }
}
/// The match the reader is at, as text is painted.
#[derive(Default)]
struct Marked {
    /// Its [`owner`], or zero.
    owner: AtomicU64,
    /// Which words of it its row quotes, once the reader is brought to them.
    words: Mutex<Words>,
}
/// Places in the texts an item is drawn in, by the identity of each text.
type Words = Arc<[(u64, Range<usize>)]>;
impl Marked {
    fn go_to(&self, owner: u64) {
        if self.owner.swap(owner, Ordering::AcqRel) != owner {
            self.land(&Arc::default());
        }
    }
    fn land(&self, words: &Words) {
        *self.words.lock().unwrap_or_else(PoisonError::into_inner) = words.clone();
    }
}
/// The indexes of those among `matches` that the row the reader is at quotes.
/// They are in a text drawn from byte `start` of what `identity` names, and of
/// the item Find is at.
pub(super) fn quoted(
    target: Target,
    (identity, start): (u64, usize),
    matches: &[Range<usize>],
) -> Range<usize> {
    let Some(context) = highlight_context(target) else {
        return 0..0;
    };
    let words = context
        .marked
        .words
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut places = (words.iter())
        .filter(|(text, _)| *text == identity)
        .map(|(_, place)| place);
    let Some(first) = places.next() else {
        return 0..0;
    };
    let last = places.next_back().unwrap_or(first);
    let from = matches.partition_point(|found| start + found.end <= first.start);
    let to = matches.partition_point(|found| start + found.start < last.end);
    from..to.max(from)
}
impl Drop for State {
    fn drop(&mut self) {
        self.cancel_all();
    }
}
struct Pending {
    intent: Intent,
    context: Option<String>,
    query: String,
    /// The group and the item of the match.
    key: String,
    item: String,
    sources: Vec<(String, Weak<chat::Item>)>,
    document: Option<DocumentEpoch>,
    hit: Option<Hit>,
    in_flight: bool,
    worker_alive: Option<Arc<AtomicBool>>,
    wait_for_shape: bool,
    /// Whether the match waits for another Find's worker to finish.
    wait_for_slot: bool,
    /// The resume on its way, and whether geometry changed since it was asked
    /// for. Whatever else asks meanwhile joins it.
    resume: Option<bool>,
    passes: u8,
    /// How many items came before the window at the last pass. Earlier
    /// messages that arrive move the match, and don't count against it.
    before: u64,
    previous: Option<(u8, f32)>,
    realized_pending: Option<(flow_layout::PendingGeometry, Hit)>,
    /// Whether this only counts the matches in the reader's row again, and
    /// brings them nowhere.
    counts: bool,
    _deadline: iced::task::Handle,
}
/// Which of the matches in one row the reader is at or goes to.
#[derive(Clone, Default)]
enum Within {
    /// What the row quotes in the list of matches.
    #[default]
    Quoted,
    /// The first one, for a reader who steps on from another row.
    First,
    /// The last one, for a reader who steps back to it.
    Last,
    At(Spot),
}
/// A match the reader came to, among those of its row.
#[derive(Clone)]
struct Spot {
    identity: u64,
    byte: usize,
    /// Its number in the row, from zero, of how many.
    index: usize,
    of: usize,
    /// Whether the row held more than are looked for.
    truncated: bool,
    /// Whether the row has gained text since.
    grown: bool,
    /// The end of the text they were found in. What is added replaces it.
    source: Option<Weak<chat::Item>>,
}
impl Spot {
    /// The one place there is in a row where no match is drawn.
    fn alone(source: Option<Weak<chat::Item>>) -> Self {
        Self {
            identity: 0,
            byte: 0,
            index: 0,
            of: 1,
            truncated: false,
            grown: false,
            source,
        }
    }
    fn to_last(&self) -> isize {
        (self.of - 1).cast_signed() - self.index.cast_signed()
    }
    fn past(&self, to: isize) -> isize {
        past(to, self.of)
    }
}
/// How many matches the one numbered `to` is before the first of a row, as a
/// negative number, or after the last of the `of` it holds.
fn past(to: isize, of: usize) -> isize {
    if to < 0 {
        to
    } else {
        (to - (of.cast_signed() - 1)).max(0)
    }
}
#[derive(Clone, PartialEq, Eq)]
pub struct Hit {
    item: String,
    identity: u64,
    byte: usize,
    /// What is marked as the match, the first of which is at `byte`: all the
    /// row quotes, where several words are looked for and the reader has just
    /// come to it.
    words: Words,
    /// See [`Spot`].
    index: usize,
    of: usize,
    truncated: bool,
    /// How many of the reader's presses go [`past`] the row, whose match
    /// nearest to there this is.
    past: isize,
}
/// Where the reader comes to in a row, and how many `steps` they go on from
/// there.
struct Goal {
    within: Within,
    steps: isize,
    /// The row an agent's report is folded into, and the items that draw it.
    launch: Option<(String, HashSet<String>)>,
}
/// Where the reader goes in the row whose text the items `ids` draw. `None`
/// when no longer wanted.
fn row_hit(
    query: &find::Query,
    passage: Option<&find::Passage>,
    goal: &Goal,
    catalog: &selection::Catalog,
    ids: &HashSet<String>,
    current: &impl Fn() -> bool,
) -> Option<Option<Hit>> {
    let at = (&goal.within, goal.steps);
    let hit = quoted_hit(query, passage, at, catalog.search_blocks_for(ids), current)?;
    let Some((launch, ids)) = &goal.launch else {
        return Some(hit);
    };
    if let Some(hit) = hit {
        // The report is drawn in the launch's row.
        let item = launch.clone();
        return Some(Some(Hit { item, ..hit }));
    }
    // The launch says itself what came back. Which of the matches there are
    // the report's is not known, so that they count as one.
    let blocks = catalog.search_blocks_for(ids);
    let hit = quoted_hit(query, passage, (&Within::Quoted, 0), blocks, current)?;
    Some(hit.map(|hit| Hit {
        index: 0,
        of: 1,
        truncated: false,
        past: goal.steps,
        ..hit
    }))
}
/// Where the reader goes in a row, in the `blocks` its item is drawn in: to
/// the `passage` it quotes, or to the match `within` names, and `steps` on
/// from there. Where the row quotes nothing, or nothing that is drawn, that is
/// what it would quote of the blocks. `None` when no longer wanted.
fn quoted_hit<'a>(
    query: &find::Query,
    passage: Option<&find::Passage>,
    (within, steps): (&Within, isize),
    blocks: impl Iterator<Item = (&'a str, u64, &'a str)>,
    current: &impl Fn() -> bool,
) -> Option<Option<Hit>> {
    let mut sources = Vec::new();
    let mut texts = Vec::new();
    let mut truncated = false;
    for (item, identity, text) in blocks {
        let found = query.highlights(text, find::HIGHLIGHT_LIMIT, current)?;
        truncated |= found.truncated;
        sources.push((item, identity));
        texts.push((text, found.ranges));
    }
    // How many matches come before the block `end`.
    let before = |end: usize| -> usize { texts[..end].iter().map(|(_, found)| found.len()).sum() };
    let of = before(texts.len());
    let last = of.saturating_sub(1);
    let mut places = Vec::new();
    let from = match within {
        Within::Quoted => {
            if let Some(passage) = passage {
                places = passage.places(&texts, current)?;
            }
            if places.is_empty() {
                let mut excerpt = find::Excerpt::new(query);
                for (text, _) in &texts {
                    let (written, author) = (find::Reading::Written, find::Author::Agent);
                    excerpt.read(text, written, author, (false, false), current)?;
                }
                if let Some((_, passage)) = excerpt.found() {
                    places = passage.places(&texts, current)?;
                }
            }
            if query.everything().count_ones() == 1 {
                // A passage that holds the text again holds another match.
                places.truncate(1);
            }
            places.first().map_or(0, |(block, first)| {
                let found = &texts[*block].1;
                before(*block) + found.partition_point(|place| place.start < first.start)
            })
        }
        Within::First => 0,
        Within::Last => last,
        // Text can have come before the match since.
        Within::At(spot) => (sources.iter())
            .position(|(_, identity)| *identity == spot.identity)
            .and_then(|block| {
                let found = &texts[block].1;
                let at = found.binary_search_by_key(&spot.byte, |place| place.start);
                Some(before(block) + at.ok()?)
            })
            .unwrap_or(spot.index),
    };
    let to = from.cast_signed() + steps;
    let index = usize::try_from(to).unwrap_or(0).min(last);
    if steps != 0 || places.is_empty() {
        places = (texts.iter().enumerate())
            .flat_map(|(block, (_, found))| found.iter().map(move |place| (block, place.clone())))
            .skip(index)
            .take(1)
            .collect();
    }
    Some(places.first().map(|(block, place)| {
        let (item, identity) = sources[*block];
        Hit {
            item: item.to_owned(),
            identity,
            byte: place.start,
            words: (places.iter())
                .map(|(block, place)| (sources[*block].1, place.clone()))
                .collect(),
            index,
            of,
            truncated,
            past: past(to, of),
        }
    }))
}
/// The items of the groups under `key`: two, where a provider gave the first
/// item of each the same ID.
fn items<'a>(runtime: &'a Runtime, key: &str) -> Vec<&'a Arc<chat::Item>> {
    if runtime.selected_subagent.is_some() {
        return raw_items(runtime)
            .iter()
            .filter(|item| item.id == key)
            .collect();
    }
    runtime
        .turns
        .iter()
        .filter(|turn| turn.key == key)
        .flat_map(|turn| {
            turn.prompt.iter().copied().chain(
                turn.steps
                    .iter()
                    .chain(&turn.prose)
                    .map(|placed| placed.index),
            )
        })
        .filter_map(|index| runtime.snapshot.items.get(index))
        .collect()
}
/// The parts of the agent's report `item`, where a launch's row holds it.
fn folded_report_items<'a>(runtime: &'a Runtime, item: &str) -> Vec<&'a Arc<chat::Item>> {
    if report_holder(runtime, item).is_none() {
        return Vec::new();
    }
    let items = raw_items(runtime).iter();
    items.filter(|held| canonical(&held.id) == item).collect()
}
/// Whether the row that shows `report` is still to have its text.
fn awaits_report(runtime: &Runtime, report: &Arc<chat::Item>) -> bool {
    runtime.shows_folded_report(report)
        && (runtime.presentation_cache())
            .get(runtime.cache_key(report))
            .is_none_or(|cached| {
                cached.placeholder
                    || cached.document.is_none()
                    || (cached.item.as_ref()).is_none_or(|shown| !Arc::ptr_eq(shown, report))
            })
}
/// The items a match's own text is in: all of its parts where it is long,
/// and the launch whose row holds it where it is an agent's report.
fn match_items<'a>(runtime: &'a Runtime, key: &str, item: &str) -> Vec<&'a Arc<chat::Item>> {
    let holder = report_holder(runtime, item);
    let item = holder.as_deref().unwrap_or(item);
    let mut items = items(runtime, key);
    items.retain(|shown| canonical(&shown.id) == item);
    items
}
/// An item's own ID, whether or not it is drawn in parts.
pub(super) fn canonical(id: &str) -> &str {
    chat::TranscriptPart::parse(id).map_or(id, |part| part.item)
}
/// What text drawn from the item `id` is marked by where Find is at it,
/// whichever part of the item draws it. Never zero, which marks nothing.
pub(super) fn owner(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = crate::fingerprint::hasher();
    ("find-match", canonical(id)).hash(&mut hash);
    hash.finish().max(1)
}
/// How the matches in the text marked by `owner` are drawn in `target`:
/// `Some(true)` where Find is at that item, and `None` where the item holds
/// some of the words but is no match.
pub(super) fn marking(target: Target, owner: u64) -> Option<bool> {
    let Some(context) = highlight_context(target) else {
        return Some(false);
    };
    if let Some(matched) = &context.plan.matched
        && !matched.contains(&owner)
    {
        return None;
    }
    Some(context.marked.owner.load(Ordering::Acquire) == owner)
}
/// The launch whose row holds the report `item`.
fn report_holder(runtime: &Runtime, item: &str) -> Option<String> {
    if runtime.selected_subagent.is_some() {
        return None;
    }
    runtime
        .reports
        .iter()
        .find(|(_, (_, report))| {
            runtime
                .snapshot
                .items
                .get(*report)
                .is_some_and(|report| canonical(&report.id) == item)
        })
        .map(|(launch, _)| canonical(launch).to_owned())
}
fn sources_match(runtime: &Runtime, pending: &Pending) -> bool {
    pending
        .sources
        .iter()
        .all(|(_, source)| holds_source(runtime, source))
}
/// Whether the transcript shown still has the item `source`, whose ID
/// another row may share.
fn holds_source(runtime: &Runtime, source: &Weak<chat::Item>) -> bool {
    raw_items(runtime)
        .iter()
        .any(|item| source.as_ptr() == Arc::as_ptr(item))
}
fn document_epoch(runtime: &Runtime) -> DocumentEpoch {
    runtime.observe_selection_document();
    runtime.find_navigation.document_epoch()
}
fn later(target: Target, intent: Intent) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(Duration::from_millis(16)).await;
        action(Action::FindResume(target, intent))
    })
}
/// A way to the match in `item`, or a count of those there, and the wait it
/// ends after.
fn set_out(
    runtime: &Runtime,
    (key, item): (String, String),
    counts: bool,
) -> (Pending, Task<Message>) {
    let target = runtime.target;
    let intent = runtime.find_navigation.guard();
    let expiry = intent.clone();
    let (deadline, handle) = cosmic::task::future(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        action(Action::FindExpired(target, expiry))
    })
    .abortable();
    let pending = Pending {
        intent,
        context: runtime.selected_subagent.clone(),
        query: runtime.find.clone().unwrap_or_default(),
        key,
        item,
        sources: Vec::new(),
        document: None,
        hit: None,
        in_flight: false,
        worker_alive: None,
        wait_for_shape: false,
        wait_for_slot: false,
        resume: None,
        passes: 1,
        before: runtime.snapshot.history.before,
        previous: None,
        realized_pending: None,
        counts,
        _deadline: handle.abort_on_drop(),
    };
    (pending, deadline)
}
impl Cagents {
    pub(super) fn begin_find_navigation(
        &mut self,
        target: Target,
        key: String,
        item: String,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.scroll_memory.cancel_history_wheel();
        runtime.find_navigation.cancel_navigation();
        runtime.find_navigation.reader_moved();
        let anchor = runtime.find_plan_anchor(&key, &item);
        let (mut pending, deadline) = set_out(runtime, (key, item), false);
        pending.resume = Some(false);
        let intent = pending.intent.clone();
        runtime.find_navigation.pending = Some(pending);
        Task::batch([
            scroll::find_anchor(target, anchor, intent.clone()).map(cosmic::Action::App),
            later(target, intent),
            deadline,
        ])
    }
    /// The resume that was on its way has come.
    pub(super) fn resume_due(&mut self, target: Target, intent: Intent) -> Task<Message> {
        let due = self
            .chat_runtime_mut(target)
            .and_then(|runtime| runtime.find_navigation.pending.as_mut())
            .filter(|pending| pending.intent.epoch == intent.epoch)
            .and_then(|pending| pending.resume.take());
        due.map_or_else(Task::none, |geometry_changed| {
            self.resume_find_navigation(target, intent, geometry_changed)
        })
    }
    /// A worker slot is free again: whichever Find on screen waits takes it.
    pub(super) fn find_available(&mut self) -> Task<Message> {
        let waiting: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime)
                    if runtime.visible.load(Ordering::Relaxed)
                        && runtime.find.is_some()
                        && runtime.find_navigation.waits_for_slot() =>
                {
                    Some(runtime.target)
                }
                _ => None,
            })
            .collect();
        Task::batch(
            waiting
                .into_iter()
                .map(|target| self.resume_current_find(target, true)),
        )
    }
    pub(super) fn resume_find_navigation(
        &mut self,
        target: Target,
        intent: Intent,
        geometry_changed: bool,
    ) -> Task<Message> {
        if let Some(task) = self.start_raw_find(target) {
            return task;
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(mut pending) = runtime.find_navigation.pending.take() else {
            return Task::none();
        };
        if pending.intent.epoch != intent.epoch {
            runtime.find_navigation.pending = Some(pending);
            return Task::none();
        }
        if !intent.current()
            || !runtime.visible.load(Ordering::Relaxed)
            || runtime.selected_subagent != pending.context
            || runtime.find.as_ref() != Some(&pending.query)
        {
            runtime.find_navigation.cancel_navigation();
            return Task::none();
        }
        let current = match_items(runtime, &pending.key, &pending.item);
        if current.is_empty() {
            if pending.counts {
                return Task::none();
            }
            // Its turn goes by another name once earlier messages join it.
            let renamed = group_of(runtime, &pending.item)
                .is_some_and(|key| !match_items(runtime, &key, &pending.item).is_empty());
            let whole = &runtime.find_navigation.whole;
            let wanted = whole.current().is_some_and(|hit| hit.item == pending.item);
            if renamed && wanted {
                runtime.find_navigation.cancel_navigation();
                runtime.find_navigation.whole.return_to_match();
                return self.go_to_match(target);
            }
            if let Some(on) = self.find_past_undrawn(target, &pending.item) {
                return on;
            }
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.find_navigation.fall_short();
            }
            return Task::none();
        }
        let report = folded_report_items(runtime, &pending.item);
        if pending.sources.is_empty() || !sources_match(runtime, &pending) {
            pending.sources = (current.iter().chain(&report))
                .map(|item| (item.id.clone(), Arc::downgrade(item)))
                .collect();
            pending.hit = None;
            pending.document = None;
            pending.in_flight = false;
            pending.wait_for_shape = false;
        }
        if pending
            .worker_alive
            .as_ref()
            .is_some_and(|alive| !alive.load(Ordering::Acquire))
        {
            // A finished worker may still own a queued Ready and the sole
            // slot. Preserve its token until consumption or new admission.
            pending.in_flight = false;
        }
        if pending.in_flight || (pending.wait_for_shape && !geometry_changed) {
            runtime.find_navigation.pending = Some(pending);
            return Task::none();
        }
        // Same-generation hydration and delayed parser completions are real
        // source changes. Wait for the exact current immutable item, not a
        // useful but older streaming prefix or a Loading caption.
        if current.iter().any(|item| {
            (item.role == chat::Role::User
                && matches!(&item.content, ItemContent::Text { .. })
                && runtime.prepared_prompt(item).is_none())
                || runtime
                    .presentation_cache()
                    .get(runtime.cache_key(item))
                    .is_none_or(|cached| {
                        cached.placeholder
                            || cached
                                .item
                                .as_ref()
                                .is_none_or(|shown| !Arc::ptr_eq(shown, item))
                    })
        }) || report.iter().any(|report| awaits_report(runtime, report))
        {
            runtime.find_navigation.pending = Some(pending);
            return Task::none();
        }
        let epoch = document_epoch(runtime);
        if pending.document != Some(epoch) {
            pending.hit = None;
            pending.document = Some(epoch);
            pending.previous = None;
        }
        pending.wait_for_shape = false;
        pending.wait_for_slot = false;
        let task = if let Some(hit) = &pending.hit {
            pending.worker_alive = None;
            pending.in_flight = true;
            let intent = intent.clone();
            scroll::locate_logical(target, hit.item.clone(), hit.identity, hit.byte).map(
                move |location| {
                    cosmic::Action::App(action(Action::FindLocated(
                        target,
                        intent.clone(),
                        epoch,
                        location,
                    )))
                },
            )
        } else {
            let Some(catalog) = runtime.ready_selection_catalog() else {
                runtime.find_navigation.pending = Some(pending);
                return runtime.start_selection_catalog();
            };
            // No waiting worker queue: rapid queries cannot accumulate
            // whole-context Arc catalogs.
            let Some(permit) = admit() else {
                pending.wait_for_slot = true;
                runtime.find_navigation.pending = Some(pending);
                return Task::none();
            };
            let ids = |items: &[&Arc<chat::Item>]| -> HashSet<String> {
                items.iter().map(|item| item.id.clone()).collect()
            };
            // What a report folded into a launch's row holds is told apart
            // from what the launch itself does.
            let (ids, launch) = if report.is_empty() {
                (ids(&current), None)
            } else {
                (ids(&report), Some((current[0].id.clone(), ids(&current))))
            };
            let row = (runtime.find_navigation.whole.current())
                .filter(|hit| hit.item == pending.item)
                .map(|hit| hit.row.clone());
            let navigation = &runtime.find_navigation;
            let (within, steps) = if navigation.is_at(&pending.item) {
                (navigation.within.clone(), navigation.steps_here())
            } else {
                (Within::default(), 0)
            };
            let goal = Goal {
                within,
                steps,
                launch,
            };
            let work = Work::new(Input::Catalog { catalog, ids }, permit);
            let attempt = work.alive();
            pending.worker_alive = Some(attempt.clone());
            let plan = runtime
                .find_navigation
                .raw
                .accepted
                .as_ref()
                .expect("accepted group plan")
                .clone();
            let proof = intent.clone();
            pending.in_flight = true;
            cosmic::task::future(async move {
                let hit = tokio::task::spawn_blocking(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let Input::Catalog { catalog, ids } = work.input() else {
                            unreachable!()
                        };
                        let passage = row.as_ref().and_then(|row| row.passage.as_ref());
                        row_hit(&plan.query, passage, &goal, catalog, ids, &|| {
                            proof.document_current(epoch)
                        })
                        .ok_or(RawFailure::Canceled)
                    }))
                    .unwrap_or(Err(RawFailure::Worker));
                    work.finish(outcome)
                })
                .await
                .ok();
                action(Action::FindIndexed(target, intent, epoch, attempt, hit))
            })
        };
        runtime.find_navigation.pending = Some(pending);
        task
    }
    pub(super) fn resume_current_find(
        &mut self,
        target: Target,
        geometry_changed: bool,
    ) -> Task<Message> {
        let window = self.start_raw_find(target);
        let whole = self.follow_whole_find(target);
        if let Some(window) = window {
            return Task::batch([window, whole]);
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return whole;
        };
        let pending = runtime.find_navigation.pending.as_ref();
        let navigation = match pending.map(|pending| pending.intent.clone()) {
            None => self.recount_find(target),
            Some(_) if geometry_changed => runtime.find_navigation.resume_later(target, true),
            Some(intent) => self.resume_find_navigation(target, intent, false),
        };
        Task::batch([navigation, whole])
    }
    /// Resumes an open Find search after the pane's runtime has been
    /// retargeted to a new connection.
    pub(super) fn resume_find_after_retarget(&mut self, target: Target) -> Task<Message> {
        if let Some(flushed) = self.flush_find_debounce(target) {
            return flushed;
        }
        if self.chat_runtime(target).is_some_and(|runtime| {
            runtime
                .find
                .as_deref()
                .is_some_and(|query| !query.is_empty())
        }) {
            return Task::batch([
                self.read_find_origin(target),
                self.resume_current_find(target, true),
            ]);
        }
        Task::none()
    }
    /// Shows `selected`'s transcript, or the conversation's own with `None`,
    /// and searches it for what Find has open. The reader stays where they are.
    pub(super) fn show_subagent(
        &mut self,
        target: Target,
        selected: Option<String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.select_subagent(selected);
        self.resume_current_find(target, true)
    }

    /// Counts the matches in the reader's row again, once all that was being
    /// added to it is there.
    fn recount_find(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find_row_owes_count())
        else {
            return Task::none();
        };
        let item = runtime.find_navigation.row.clone();
        let Some(key) = group_of(runtime, &item) else {
            return Task::none();
        };
        let (pending, deadline) = set_out(runtime, (key, item), true);
        let intent = pending.intent.clone();
        runtime.find_navigation.pending = Some(pending);
        Task::batch([self.resume_find_navigation(target, intent, false), deadline])
    }
    /// Opens Find with what was last searched for. The reader stays where they
    /// are until they type or go to a match.
    pub(super) fn open_find(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.is_none())
        else {
            return Task::none();
        };
        let last = std::mem::take(&mut runtime.find_navigation.last);
        runtime.find_navigation.list = List::Open;
        runtime.find_navigation.whole.list_steps(false);
        runtime.search_for(last);
        runtime.find_navigation.whole.stay();
        self.find_wanted(target)
    }
    /// Opens Find with `query` as another process of the window left it, with
    /// its list if that was `listed`. `None` where it is open already.
    pub(super) fn reopen_find(
        &mut self,
        target: Target,
        query: String,
        listed: bool,
    ) -> Option<Task<Message>> {
        let runtime = self.chat_runtime_mut(target)?;
        if runtime.find.is_some() {
            return None;
        }
        runtime.find_navigation.last = query;
        let opened = self.open_find(target);
        if !listed && let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.find_navigation.list = List::Taken;
        }
        Some(opened)
    }
    /// Finds `query` and goes to its first match, as opening Find, typing it
    /// and pressing Enter does. The keyboard stays where it is.
    pub(in crate::app) fn find_first(&mut self, target: Target, query: String) -> Task<Message> {
        Task::batch([
            self.open_find(target),
            self.find_typed(target, query),
            self.find_enter(target),
        ])
    }
    /// Closes Find and brings the reader back to where they were before it
    /// moved them.
    pub(super) fn leave_find(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.reader_moved();
        let mut left = runtime.find_navigation.left.take();
        // More may have arrived before it since.
        if let Some(item) = left.as_mut().and_then(|left| left.item.as_mut()) {
            let (_, places) = find_places(runtime);
            let whole = &mut runtime.find_navigation.whole;
            whole.know(&places);
            item.index = whole.left().unwrap_or(item.index);
            item.known = whole.known_place().cloned();
        }
        let moves = runtime.window_may_leave();
        runtime.close_find();
        let Some(left) =
            left.filter(|left| left.subagent() == runtime.selected_subagent.as_deref())
        else {
            return Task::none();
        };
        self.keep_at(target, left, moves)
    }
    /// Brings the reader to `place`. A window already on its way elsewhere,
    /// as `moves` says, can't be called back, so theirs is asked for after it.
    pub(super) fn keep_at(
        &mut self,
        target: Target,
        mut place: scroll::Reading,
        moves: bool,
    ) -> Task<Message> {
        if place.at_end {
            return self.handle_chat_action(Action::Latest(target));
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // The window on its way to rows kept over a reconnect is only shown
        // once it holds the reader's place, wherever among them that is.
        let moves = moves && runtime.kept_place.is_none();
        let away = place
            .item
            .as_ref()
            .filter(|item| {
                moves
                    || !raw_items(runtime)
                        .iter()
                        .any(|loaded| canonical(&loaded.id) == item.id)
            })
            .map(|item| (item.index, item.at));
        place.awaits = (moves && away.is_some())
            .then(|| scroll::Awaited::after(runtime.snapshot.history.before));
        runtime.scroll_memory.go_back(place);
        away.map_or_else(Task::none, |(index, at)| {
            self.seek_history(target, index, Some(at))
        })
    }
    /// Searches for the text just typed, from where the reader is.
    pub(super) fn find_typed(&mut self, target: Target, query: String) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.draft = None;
        runtime.find_navigation.typing = None;
        runtime.find_navigation.typing_epoch = runtime.find_navigation.typing_epoch.wrapping_add(1);
        if runtime.find_navigation.list == List::Taken {
            runtime.find_navigation.list = List::Open;
        }
        runtime.search_for(query);
        self.find_wanted(target)
    }
    /// Records a keystroke in the Find bar and debounces the search so rapid
    /// typing echoes immediately without re-indexing or rebuilding highlights.
    /// Clearing the query commits at once.
    pub(super) fn find_input(&mut self, target: Target, query: String) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.is_some())
        else {
            return Task::none();
        };
        if query.is_empty() {
            return Task::batch([
                self.find_typed(target, query),
                iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                    .map(cosmic::Action::App),
            ]);
        }
        let navigation = &mut runtime.find_navigation;
        navigation.draft = Some(query);
        navigation.typing_epoch = navigation.typing_epoch.wrapping_add(1);
        let epoch = navigation.typing_epoch;
        let (wait, handle) = cosmic::task::future(async move {
            tokio::time::sleep(FIND_DEBOUNCE).await;
            action(Action::FindDebounced(target, epoch))
        })
        .abortable();
        navigation.typing = Some(handle.abort_on_drop());
        wait
    }
    /// Commits a debounced Find draft once the timer for `epoch` fires.
    pub(super) fn find_debounced(&mut self, target: Target, epoch: u64) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.is_some())
        else {
            return Task::none();
        };
        let navigation = &mut runtime.find_navigation;
        if navigation.typing_epoch != epoch {
            return Task::none();
        }
        navigation.typing = None;
        let Some(query) = navigation.draft.take() else {
            return Task::none();
        };
        self.find_typed(target, query)
    }
    /// Immediately commits any pending debounced Find draft, returning the
    /// started search task when a draft was waiting.
    pub(super) fn flush_find_debounce(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime_mut(target)?;
        let navigation = &mut runtime.find_navigation;
        let query = navigation.draft.take()?;
        navigation.typing = None;
        navigation.typing_epoch = navigation.typing_epoch.wrapping_add(1);
        Some(self.find_typed(target, query))
    }
    /// Commits any pending debounced Find draft for Enter, closing an open
    /// match list without skipping past the first match.
    pub(super) fn flush_find_for_enter(&mut self, target: Target) -> Option<Task<Message>> {
        let flushed = self.flush_find_debounce(target)?;
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.find_navigation.list == List::Open
        {
            runtime.find_navigation.list = List::Taken;
        }
        Some(flushed)
    }
    /// Goes on to the next match, down through those of the row the reader is
    /// at and then to the next older row, or, `back`, the other way.
    pub(super) fn find_step(&mut self, target: Target, back: bool) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.asked();
        runtime.refresh_find();
        let past = runtime.find_navigation.press(back);
        if past == 0 {
            return self.find_wanted(target);
        }
        self.find_leave_row(target, past)
    }
    /// Goes on to the row after the reader's, or before it where `past` is
    /// negative. That takes one of so many presses, and the rest wait until
    /// that row is searched.
    fn find_leave_row(&mut self, target: Target, past: isize) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.steps = past - past.signum();
        let back = past < 0;
        let entry = if back { Within::Last } else { Within::First };
        self.find_step_row(target, back, entry)
    }
    /// Leaves a row where no match is drawn, if they pressed to go on since
    /// they came to it.
    fn find_past_undrawn(&mut self, target: Target, item: &str) -> Option<Task<Message>> {
        let navigation = &mut self.chat_runtime_mut(target)?.find_navigation;
        if !navigation.is_at(item) {
            return None;
        }
        let past = navigation.row_searched(None, None, false);
        (past != 0).then(|| self.find_leave_row(target, past))
    }
    /// Goes to the next newer row, or the next older one, as the list shows
    /// them where it is open, and to the match in it that `entry` names.
    fn find_step_row(&mut self, target: Target, forward: bool, entry: Within) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let navigation = &mut runtime.find_navigation;
        navigation.entry = navigation.whole.at_row().then_some(entry);
        if navigation.entry.is_none() {
            // The first one they come to is what its row quotes.
            navigation.row.clear();
        }
        // Where no list offers matches in commands and output, going on is
        // the only way to them.
        let whole = &runtime.find_navigation.whole;
        if runtime.find_list_open() || !whole.has_room() || whole.is_empty() {
            runtime.find_navigation.whole.step_in_list(forward);
        } else {
            runtime.find_navigation.whole.step(forward);
        }
        self.find_wanted(target)
    }
    /// Moves through the list a row at a time. An arrow key opens it again.
    pub(super) fn find_arrow(&mut self, target: Target, forward: bool) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.asked();
        if runtime.find_navigation.list == List::Taken {
            runtime.find_navigation.list = List::Open;
        }
        runtime.refresh_find();
        if runtime.find_navigation.whole.awaited_step() == Some(!forward) {
            runtime.find_navigation.stay_in_row();
            return self.find_wanted(target);
        }
        runtime.find_navigation.steps = 0;
        self.find_step_row(target, forward, Within::Quoted)
    }
    /// Takes the match the reader is at, or the first one when it is found, and
    /// closes the list. Goes on to the next match where it is closed.
    pub(super) fn find_enter(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.asked();
        // With no match listed, the last line is the only one there is.
        let whole = &runtime.find_navigation.whole;
        let listed = runtime.find_list_open() && !whole.is_empty();
        let awaited = runtime.find_navigation.list == List::Open && whole.awaits_first();
        if !listed && !awaited {
            return self.find_step(target, false);
        }
        runtime.refresh_find();
        runtime.find_navigation.list = List::Taken;
        runtime.find_navigation.whole.take();
        self.find_wanted(target)
    }
    /// Goes to the match in `item`, which was pressed in the list, and closes
    /// the list.
    pub(super) fn find_choose(&mut self, target: Target, item: &str) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // The clicked row belongs to the active query, so discard any newer
        // debounced keystroke rather than yanking the reader away later.
        runtime.find_navigation.draft = None;
        runtime.find_navigation.typing = None;
        runtime.find_navigation.typing_epoch = runtime.find_navigation.typing_epoch.wrapping_add(1);
        runtime.find_navigation.asked();
        runtime.refresh_find();
        runtime.find_navigation.list = List::Taken;
        runtime.find_navigation.whole.choose(item);
        runtime.find_navigation.forget_presses();
        runtime.find_navigation.row.clear();
        runtime.find_navigation.arrive_at_row();
        self.find_wanted(target)
    }
    /// Lists matches in commands and their output as well.
    pub(super) fn find_steps(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.find_navigation.whole.list_steps(true);
        self.find_wanted(target)
    }
    fn find_wanted(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.as_ref().is_some_and(|query| !query.is_empty()))
        else {
            return Task::none();
        };
        let window = if runtime.find_navigation.raw.complete {
            Task::none()
        } else {
            runtime.scroll_memory.cancel_history_wheel();
            runtime.find_navigation.cancel_navigation();
            self.search_window(target).unwrap_or_else(Task::none)
        };
        Task::batch([
            window,
            self.read_find_origin(target),
            self.follow_whole_find(target),
        ])
    }
    /// Asks for what is still to be searched beyond the loaded window, and
    /// goes to the match the reader wants once it is known.
    fn follow_whole_find(&mut self, target: Target) -> Task<Message> {
        let ask = self.ask_whole_find(target);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            // A list that has grown may cover the match they are at.
            let covers = (runtime.find_list()).map_or(0.0, |(rows, more)| {
                view::find_list_height(rows, more.is_some())
            });
            let navigation = &mut runtime.find_navigation;
            if std::mem::replace(&mut navigation.covers, covers) < covers {
                navigation.uncover();
            }
        }
        let go = self.go_to_match(target);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.find_navigation.mark();
            runtime.mark_ticks();
        }
        Task::batch([ask, go])
    }
    /// The transcript is drawn at another size, as when its window, the list
    /// or the message box is resized, which can leave the match the reader is
    /// at out of view. It is seen to once the size has held for a moment.
    pub(super) fn find_room_changed(
        &mut self,
        target: Target,
        room: iced::Size,
        list: f32,
    ) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.is_some())
        else {
            return Task::none();
        };
        let navigation = &mut runtime.find_navigation;
        // Nothing was brought in view in a transcript not drawn before.
        let was = navigation.room.replace((room, list));
        if was.is_none_or(|(was, _)| was == room) {
            return Task::none();
        }
        let (settled, handle) = cosmic::task::future(async move {
            tokio::time::sleep(ROOM_SETTLES).await;
            action(Action::FindRoomSettled(target))
        })
        .abortable();
        navigation.settling = Some(handle.abort_on_drop());
        settled
    }
    /// Has the match the reader is at brought in view at the size the
    /// transcript has come to.
    pub(super) fn find_room_settled(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.find.is_some())
        else {
            return Task::none();
        };
        let navigation = &mut runtime.find_navigation;
        navigation.settling = None;
        // One on the way keeps what it has found, and may be waiting for the
        // text to be laid out at the size it had before.
        let on = if navigation.under_way() {
            navigation.resume_later(target, true)
        } else {
            navigation.uncover();
            Task::none()
        };
        Task::batch([on, self.follow_whole_find(target)])
    }
    fn ask_whole_find(&mut self, target: Target) -> Task<Message> {
        use whole::Loaded;
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(query) = runtime.find.clone().filter(|query| !query.is_empty()) else {
            return Task::none();
        };
        if !runtime.visible.load(Ordering::Relaxed) {
            return Task::none();
        }
        let handle = runtime
            .reader()
            .filter(|handle| handle.is_connected())
            .cloned();
        let loaded = if runtime.selected_subagent.is_some() {
            Some(Loaded::Whole)
        } else if query.len() > chat::find::QUERY_LIMIT {
            Some(Loaded::Failed)
        } else {
            match &handle {
                None => Some(Loaded::Unconnected),
                Some(handle) if !handle.finds() => Some(Loaded::Older),
                Some(_) => None,
            }
        };
        let search = runtime.find_navigation.search.clone();
        let epoch = search.load(Ordering::Acquire);
        let generation = runtime.snapshot.generation;
        if loaded.is_none() && runtime.find_navigation.whole.begins(epoch) {
            let (_, places) = find_places(runtime);
            runtime.find_navigation.whole.know(&places);
        }
        let Some(ask) =
            runtime
                .find_navigation
                .whole
                .ask(epoch, generation, loaded, Instant::now())
        else {
            return Task::none();
        };
        let Some(handle) = handle else {
            return Task::none();
        };
        // One text is asked for as it is, without quotes around it, so that
        // a daemon that predates several words finds it too.
        let terms = find::terms(&query);
        let words = terms.len() > 1;
        let query = match terms[..] {
            [text] => text.to_owned(),
            _ => query,
        };
        let request = chat::find::Request {
            chat: handle.id(),
            query,
            from: ask.from,
            directory: runtime
                .session
                .launch
                .recipe
                .working_directory
                .to_string_lossy()
                .into_owned(),
            home: crate::ui_controls::home_folder().map(|home| home.to_string_lossy().into_owned()),
            retry: ask.retry,
            known: runtime.find_navigation.whole.known().map(str::to_owned),
            words,
            message: None,
        };
        cosmic::task::future(async move {
            if !ask.after.is_zero() {
                tokio::time::sleep(ask.after).await;
            }
            let found = if search.load(Ordering::Acquire) == epoch {
                Some(
                    tokio::task::spawn_blocking(move || handle.find(&request))
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()))
                        .map(|found| found.map(Box::new)),
                )
            } else {
                None
            };
            action(Action::FindWhole(target, epoch, ask, found))
        })
    }
    pub(super) fn find_whole(
        &mut self,
        target: Target,
        epoch: u64,
        ask: whole::Ask,
        found: Option<Result<Option<Box<chat::find::Found>>, String>>,
    ) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            let current = runtime.find_navigation.search.load(Ordering::Acquire);
            if let Some(Err(error)) = &found {
                tracing::warn!(%error, chat = %runtime.session.id, "a conversation could not be searched");
            }
            // One that looked for several words as one text says nothing of
            // where each of them is.
            let several = runtime
                .find
                .as_deref()
                .is_some_and(|query| find::terms(query).len() > 1);
            let found = found.map(|found| {
                found.map(|found| {
                    found
                        .map(|found| *found)
                        .filter(|found| found.words || !several)
                })
            });
            runtime
                .find_navigation
                .whole
                .answer(epoch, current, ask, found, Instant::now());
            // Where the answer started it over, the window's matches are as
            // they were.
            if runtime.find_navigation.raw.complete
                && !runtime.find_navigation.whole.window_searched()
            {
                runtime.take_window_matches();
            }
        }
        self.follow_whole_find(target)
    }
    /// Takes where the reader is as where a search starts from.
    pub(super) fn find_from(
        &mut self,
        target: Target,
        seen: Option<(String, String)>,
    ) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            let (_, places) = find_places(runtime);
            let behind = runtime.find_navigation.whole.align(&places);
            let place = |item: &str| Some(*places.get(canonical(item))? + behind);
            let seen = seen.and_then(|(first, last)| Some((place(&first)?, place(&last)?)));
            runtime.find_navigation.whole.set_origin(seen);
        }
        self.follow_whole_find(target)
    }
    /// Reads where the reader is, unless this search already knows.
    fn read_find_origin(&mut self, target: Target) -> Task<Message> {
        self.chat_runtime_mut(target)
            .filter(|runtime| runtime.find_navigation.whole.needs_origin())
            .map_or_else(Task::none, |runtime| {
                let rows = raw_items(runtime)
                    .iter()
                    .map(|item| (scroll::item_id(&item.id), item.id.clone()))
                    .collect();
                scroll::items_on_screen(target, rows)
                    .map(move |seen| cosmic::Action::App(action(Action::FindFrom(target, seen))))
            })
    }
    /// Goes to the match the reader wants, bringing the window to it first
    /// where it is not loaded. What they see stays until it is. One whose
    /// transcript isn't drawn goes once it is, and one who has moved on since
    /// they asked stays where they are.
    fn go_to_match(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self
            .chat_runtime_mut(target)
            .filter(|runtime| runtime.is_visible() && !runtime.presentation_evicted)
        else {
            return Task::none();
        };
        let navigation = &mut runtime.find_navigation;
        if navigation.moved.load(Ordering::Acquire) {
            navigation.forget_presses();
            if navigation.whole.stay_put() {
                navigation.arrive_at_row();
            }
            return Task::none();
        }
        let awaited = navigation.whole.awaits();
        let row = navigation.whole.go();
        if row.is_some() {
            navigation.arrive_at_row();
        } else if awaited && !navigation.whole.awaits() {
            // They stay at their row, as where that press listed the rest or
            // there is nothing to go to. What they pressed since goes on.
            let past = std::mem::take(&mut navigation.steps);
            if navigation.entry.is_some() {
                navigation.steps = navigation.steps_here();
                navigation.entry = None;
            }
            let others = !navigation.whole.is_empty() || navigation.whole.more().is_some();
            if past != 0 && others {
                return self.find_leave_row(target, past);
            }
        }
        let whole = &mut navigation.whole;
        let Some(at) = row.or_else(|| whole.arriving()) else {
            return Task::none();
        };
        let Some(item) = whole.hit(at).map(|hit| hit.item.clone()) else {
            whole.arrived();
            return Task::none();
        };
        let key = group_of(runtime, &item);
        if let Some(key) = &key
            && !runtime.find_navigation.raw.complete
            && !runtime.find_navigation.whole.searched_window_holds(at)
            && runtime.current_plans(key, &item).0.is_empty()
        {
            // The window has just come here, and its search says what to open.
            runtime.find_navigation.whole.await_window(at);
            return Task::none();
        }
        if let Some(key) = key {
            if runtime.find_navigation.whole.arriving() == Some(at) {
                runtime.settle_find_seek(at);
            }
            runtime.leave_place();
            runtime.find_navigation.whole.arrived();
            runtime.find_index = runtime.find_matches.get_index_of(&key).unwrap_or_default();
            // Where they stay in the row, what was opened for it stays open.
            let stays = (runtime.find_navigation.revealed.as_ref())
                .is_some_and(|(group, shown)| *group == key && *shown == item);
            if !stays {
                runtime.restore_find_disclosures();
            }
            runtime.apply_find_plan(&key, &item);
            runtime.find_navigation.revealed = Some((key.clone(), item.clone()));
            return self.begin_find_navigation(target, key, item);
        }
        if runtime.find_navigation.pending.is_some() {
            runtime.find_navigation.cancel_navigation();
        }
        runtime.find_navigation.whole.await_window(at);
        // The match is beyond the rows kept over a reconnect.
        runtime.let_go_of_kept_place();
        // A page on its way can move every place, so the window is asked for
        // once it has arrived.
        if !runtime.commands.is_idle()
            || runtime.queued.is_some()
            || !runtime.can_page()
            || runtime.snapshot.history_loading
        {
            return Task::none();
        }
        // One that has arrived since the window was last searched has moved
        // the match too, so that where it was asked for before says nothing
        // until then.
        let (window, places) = find_places(runtime);
        let whole = &mut runtime.find_navigation.whole;
        let behind = whole.align(&places);
        let Some(at) = whole.arriving() else {
            return Task::none();
        };
        if runtime.sought == Some(at)
            || at
                .checked_sub(behind)
                .is_some_and(|at| window.items.contains(&at))
        {
            return Task::none();
        }
        if !runtime.find_navigation.whole.arrive(at) {
            return (self.find_past_undrawn(target, &item)).unwrap_or_else(Task::none);
        }
        runtime.leave_place();
        runtime.scroll_memory.cancel_history_wheel();
        self.seek_history(target, at, Some(crate::interaction::OVERFLOW_FADE))
    }
    pub(super) fn find_indexed(
        &mut self,
        target: Target,
        intent: Intent,
        epoch: DocumentEpoch,
        attempt: Arc<AtomicBool>,
        hit: Option<CatalogResult>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let current = runtime
            .find_navigation
            .pending
            .as_ref()
            .is_some_and(|pending| {
                pending.intent.epoch == intent.epoch
                    && pending
                        .worker_alive
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &attempt))
            });
        if !current {
            return self.resume_current_find(target, true);
        }
        if !intent.current() || !runtime.visible.load(Ordering::Relaxed) {
            runtime.find_navigation.cancel_navigation();
            return Task::none();
        }
        let now = document_epoch(runtime);
        let Some(pending) = runtime.find_navigation.pending.as_mut() else {
            return Task::none();
        };
        pending.in_flight = false;
        pending.worker_alive = None;
        if epoch == now && intent.current() {
            match hit.and_then(Ready::take).unwrap_or(Err(RawFailure::Worker)) {
                Ok(hit) => {
                    let (item, counts) = (pending.item.clone(), pending.counts);
                    let source = pending.sources.last().map(|(_, source)| source.clone());
                    pending.hit.clone_from(&hit);
                    let navigation = &mut runtime.find_navigation;
                    // They may have gone on to a row that is still to be
                    // loaded.
                    let past = if navigation.is_at(&item) {
                        navigation.row_searched(hit.as_ref(), source, counts)
                    } else {
                        0
                    };
                    if counts {
                        navigation.pending = None;
                        return Task::none();
                    }
                    let Some(hit) = hit else {
                        // Matching metadata has no rendered plaintext byte.
                        // Keep the honest coarse anchor behavior without
                        // inventing glyph proof.
                        navigation.pending = None;
                        let window = self.start_raw_find(target).unwrap_or_else(Task::none);
                        if past == 0 {
                            return window;
                        }
                        return Task::batch([window, self.find_leave_row(target, past)]);
                    };
                    navigation.marked.land(&hit.words);
                    if past != 0 {
                        // Until the next row is known they are brought to the
                        // match nearest to it.
                        let leave = self.find_leave_row(target, past);
                        let nearest = self
                            .chat_runtime_mut(target)
                            .map_or_else(Task::none, |runtime| {
                                runtime.find_navigation.resume_later(target, true)
                            });
                        return Task::batch([leave, nearest]);
                    }
                }
                Err(RawFailure::Canceled) => {
                    pending.hit = None;
                    pending.document = None;
                    return self.resume_current_find(target, true);
                }
                Err(_) => {
                    runtime.fail_find(RawFailure::Worker);
                    return Task::none();
                }
            }
        } else {
            pending.hit = None;
            pending.document = None;
        }
        self.resume_find_navigation(target, intent, true)
    }
    pub(super) fn find_located(
        &mut self,
        target: Target,
        intent: Intent,
        epoch: DocumentEpoch,
        location: Option<scroll::LogicalLocation>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(mut pending) = runtime.find_navigation.pending.take() else {
            return Task::none();
        };
        if pending.intent.epoch != intent.epoch {
            runtime.find_navigation.pending = Some(pending);
            return Task::none();
        }
        if !intent.current()
            || !runtime.visible.load(Ordering::Relaxed)
            || runtime.selected_subagent != pending.context
            || runtime.find.as_ref() != Some(&pending.query)
        {
            runtime.find_navigation.cancel_navigation();
            return Task::none();
        }
        let now = document_epoch(runtime);
        pending.in_flight = false;
        if epoch != now || !sources_match(runtime, &pending) {
            pending.hit = None;
            pending.document = None;
            pending.wait_for_shape = false;
            runtime.find_navigation.pending = Some(pending);
            return self.resume_find_navigation(target, intent, true);
        }
        let Some(location) = location else {
            runtime.find_navigation.pending = Some(pending);
            return runtime.find_navigation.resume_later(target, false);
        };
        let same = pending.previous.is_some_and(|(stage, offset)| {
            stage == location.stage && (offset - location.offset).abs() <= 1.0
        });
        pending.previous = Some((location.stage, location.offset));
        // A single large paragraph has no logical row estimate until its
        // admitted full-context geometry arrives. Repeating that unchanged
        // coarse correction must not exhaust Find while the real source is
        // still shaping, even if unrelated/stale completions wake this card.
        if let Some(geometry) = location.shape_pending
            && pending
                .realized_pending
                .as_ref()
                .is_some_and(|(owner, hit)| {
                    // What is added can hold further matches.
                    let place = |hit: &Hit| (hit.identity, hit.byte);
                    *owner == geometry && Some(place(hit)) == pending.hit.as_ref().map(place)
                })
        {
            pending.wait_for_shape = true;
            runtime.find_navigation.pending = Some(pending);
            return Task::none();
        }
        let before = runtime.snapshot.history.before;
        if std::mem::replace(&mut pending.before, before) != before {
            pending.passes = 1;
        }
        if pending.passes >= 16 {
            runtime.find_navigation.fall_short();
            return Task::none();
        }
        pending.passes += 1;
        if let Some(geometry) = location.shape_pending {
            // Verified appends retain the body-free geometry owner. Its one
            // initial realization survives document publications while current
            // shaping is pending; rewritten sources get another owner.
            pending.realized_pending = pending.hit.clone().map(|hit| (geometry, hit));
        }
        let scroll =
            scroll::apply_find_location(target, location.clone(), intent.clone(), Some(epoch))
                .map(cosmic::Action::App);
        if location.exact {
            // What was said meanwhile is searched now that the match is reached.
            let window = self.start_raw_find(target).unwrap_or_else(Task::none);
            return Task::batch([scroll, window]);
        } // Guard remains valid until any user navigation.
        pending.wait_for_shape = location.shape_pending.is_some() || (location.stage >= 2 && same);
        let settled = pending.wait_for_shape;
        runtime.find_navigation.pending = Some(pending);
        let retry = if settled {
            Task::none()
        } else {
            runtime.find_navigation.resume_later(target, false)
        };
        Task::batch([scroll, retry])
    }
    pub(super) fn expire_find_navigation(&mut self, target: Target, intent: Intent) {
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime
                .find_navigation
                .pending
                .as_ref()
                .is_some_and(|pending| pending.intent.epoch == intent.epoch)
        {
            runtime.find_navigation.fall_short();
        }
    }
}

// All Find phases share this one try-admitted executor. A canceled generation
// cannot release its slot while its raw final owners still await retirement.
struct Slot(Option<tokio::sync::OwnedSemaphorePermit>);
impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.0.take());
        available().send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}
fn available() -> &'static tokio::sync::watch::Sender<u64> {
    static AVAILABLE: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
        std::sync::OnceLock::new();
    AVAILABLE.get_or_init(|| tokio::sync::watch::channel(0).0)
}
pub(super) fn available_epoch() -> u64 {
    *available().borrow()
}
pub(super) fn availability() -> Subscription<Message> {
    Subscription::run(availability_stream)
}
pub(super) fn availability_stream() -> impl iced::futures::Stream<Item = Message> + Send {
    iced::futures::stream::unfold(
        (available().subscribe(), true),
        |(mut receiver, initial)| async move {
            if !initial {
                receiver.changed().await.ok()?;
            }
            receiver.borrow_and_update();
            Some((action(Action::FindAvailable), (receiver, false)))
        },
    )
}
fn admit() -> Option<Slot> {
    application_capacity!(1)
        .try_acquire_owned()
        .ok()
        .map(|permit| Slot(Some(permit)))
}
enum Input {
    Raw(RawInput),
    Catalog {
        catalog: Arc<selection::Catalog>,
        ids: HashSet<String>,
    },
    Highlight(Arc<str>),
    /// A finished result, held only so it drops here with its admission.
    Output {
        _value: Box<dyn Send + Sync>,
    },
}
pub(super) struct RetiredWork {
    input: Input,
    // Field order is authority: raw allocations die before the SAME sole slot.
    _permit: Option<Slot>,
}
struct WorkOwner(Option<RetiredWork>, Arc<AtomicBool>);
impl Drop for WorkOwner {
    fn drop(&mut self) {
        self.1.store(false, Ordering::Release);
        if let Some(work) = self.0.take() {
            preparation::retire_find(work);
        }
    }
}
struct Work(Arc<WorkOwner>);
impl Work {
    fn new(input: Input, permit: Slot) -> Self {
        Self(Arc::new(WorkOwner(
            Some(RetiredWork {
                input,
                _permit: Some(permit),
            }),
            Arc::new(AtomicBool::new(true)),
        )))
    }
    fn alive(&self) -> Arc<AtomicBool> {
        self.0.1.clone()
    }
    fn input(&self) -> &Input {
        &self.0.0.as_ref().expect("live Find input").input
    }
    fn finish<T: Send + Sync + 'static>(self, value: T) -> Ready<T> {
        let mut owner = Arc::try_unwrap(self.0).ok().expect("one Find worker owner");
        let RetiredWork { input, _permit } = owner.0.take().expect("live Find work");
        drop(input);
        Ready(Arc::new(Mutex::new(Some(Admitted {
            value: Some(value),
            _permit,
        }))))
    }
}
struct SourceProof<T: ?Sized>(Weak<T>);
impl<T: ?Sized> Clone for SourceProof<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T: ?Sized> PartialEq for SourceProof<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl<T: ?Sized> Eq for SourceProof<T> {}
#[derive(Clone, PartialEq, Eq)]
struct RawStamp {
    context: Option<String>,
    provider: Provider,
    handle: Option<SourceProof<ClientHandle>>,
    session: Option<String>,
    // New pull request labels change what a message reads as.
    labels: SourceProof<pull_request_links::Labels>,
    query: (u64, usize, usize),
    groups: Vec<(
        String,
        Vec<(SourceProof<chat::Item>, Vec<(u64, SourceProof<str>)>)>,
    )>,
}
#[derive(Default)]
struct RawState {
    clock: Arc<AtomicU64>,
    stamp: Option<RawStamp>,
    in_flight: Option<Arc<AtomicBool>>,
    failed: Option<RawFailure>,
    run: u64,
    /// How many items come before the window being searched.
    before: u64,
    complete: bool,
    deferred: Option<u64>,
    accepted: Option<RawOutput>,
    highlight_context: Option<Arc<HighlightContext>>,
}
impl RawState {
    fn running(&self) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|alive| alive.load(Ordering::Acquire))
    }
    fn cancel(&mut self) {
        self.clock.fetch_add(1, Ordering::AcqRel);
        self.in_flight = None;
        self.failed = None;
        self.complete = false;
        self.deferred = None;
        self.stamp = None;
        self.accepted = None;
        self.highlight_context = None;
    }
}
struct RawInput {
    query: String,
    groups: Vec<(String, Vec<RawItem>)>,
    provider: Provider,
    labels: Arc<pull_request_links::Labels>,
    // A command's caption names its directory relative to this one. It changes
    // only with the session, whose handle the stamp already holds.
    directory: std::path::PathBuf,
    home: Option<std::path::PathBuf>,
    // Captured on the UI thread; the scan charges it from a worker.
    metadata: MetadataCapacity,
}
struct RawItem {
    item: Arc<chat::Item>,
    raw_disclosure: bool,
    tools: Vec<(u64, Arc<str>)>,
    /// What a launch's agent reported, which its row holds.
    report: Option<Arc<chat::Item>>,
}
#[derive(Clone)]
struct ItemPlan {
    id: String,
    /// Whether the item itself holds the text, and the agent's report in its
    /// row that does.
    own: bool,
    report: Option<String>,
    /// What a list of the matches says of each of the two.
    row: Arc<whole::Row>,
    report_row: Arc<whole::Row>,
    source: Weak<chat::Item>,
    expand: bool,
    parts: Vec<String>,
}
pub struct Ready<T: Send + Sync + 'static>(Arc<Mutex<Option<Admitted<T>>>>);
struct Admitted<T: Send + Sync + 'static> {
    value: Option<T>,
    _permit: Option<Slot>,
}
impl<T: Send + Sync + 'static> Drop for Admitted<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            retire_value(value, self._permit.take());
        }
    }
}
fn retire_value<T: Send + Sync + 'static>(value: T, permit: Option<Slot>) {
    let work = RetiredWork {
        input: Input::Output {
            _value: Box::new(value),
        },
        _permit: permit,
    };
    if preparation::reclaiming_find() {
        drop(work)
    } else {
        preparation::retire_find(work)
    }
}
impl<T: Send + Sync + 'static> Clone for Ready<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T: Send + Sync + 'static> Ready<T> {
    fn take(self) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .and_then(|mut ready| ready.value.take())
    }
}
pub(super) type RawResult = Ready<Result<RawOutput, RawFailure>>;
pub(super) type CatalogResult = Ready<Result<Option<Hit>, RawFailure>>;
#[derive(Clone)]
pub struct RawOutput(Arc<RawOwner>);
struct RawOwner(Option<RawData>);
impl Drop for RawOwner {
    fn drop(&mut self) {
        if let Some(data) = self.0.take() {
            retire_value(data, None)
        }
    }
}
impl std::ops::Deref for RawOutput {
    type Target = RawData;
    fn deref(&self) -> &RawData {
        self.0.0.as_ref().expect("live Find plan")
    }
}
pub struct RawData {
    query_epoch: u64,
    query: Arc<find::Query>,
    /// The [`owner`] of each match, where a text can hold some of several
    /// words and be none.
    matched: Option<HashSet<u64>>,
    context: Option<String>,
    groups: Vec<(String, Arc<[ItemPlan]>)>,
    tools: Vec<(u64, Weak<str>, String, Weak<chat::Item>)>,
    _metadata: MetadataBudget,
}
fn matched_owners(
    groups: &[(String, Arc<[ItemPlan]>)],
    query: &find::Query,
) -> Option<HashSet<u64>> {
    (query.everything().count_ones() > 1).then(|| {
        groups
            .iter()
            .flat_map(|(_, plans)| plans.iter())
            .flat_map(|plan| {
                let own = plan.own.then_some(plan.id.as_str());
                own.into_iter().chain(plan.report.as_deref())
            })
            .map(owner)
            .collect()
    })
}
fn raw_groups(runtime: &Runtime) -> Vec<(String, Vec<(usize, bool)>)> {
    if let Some(child) = &runtime.selected_subagent {
        return runtime
            .snapshot
            .subagents
            .iter()
            .find(|agent| &agent.id == child)
            .into_iter()
            .flat_map(|agent| agent.items.iter().enumerate())
            // As in the view, a thought with nothing to read has no row.
            .filter(|(_, item)| !super::reasoning::contentless(&item.content))
            .map(|(index, item)| {
                (
                    item.id.clone(),
                    vec![(
                        index,
                        item.content.is_step()
                            || turn::slot_of(item) == turn::Slot::Thinking
                            || item.role == chat::Role::User,
                    )],
                )
            })
            .collect();
    }
    runtime
        .turns
        .iter()
        .map(|turn| {
            (
                turn.key.clone(),
                turn.prompt
                    .iter()
                    .map(|index| (*index, true))
                    .chain(turn.steps.iter().map(|placed| (placed.index, true)))
                    .chain(
                        turn.prose
                            .iter()
                            // A coordination step's row opens onto its tool
                            // call, as a thought opens onto its reasoning.
                            .map(|placed| {
                                (
                                    placed.index,
                                    matches!(placed.slot, turn::Slot::Thinking | turn::Slot::Card),
                                )
                            }),
                    )
                    .collect(),
            )
        })
        .collect()
}
fn raw_items(runtime: &Runtime) -> &[Arc<chat::Item>] {
    runtime
        .selected_subagent
        .as_ref()
        .and_then(|child| {
            runtime
                .snapshot
                .subagents
                .iter()
                .find(|agent| &agent.id == child)
        })
        .map_or(&runtime.snapshot.items, |agent| &agent.items)
}
fn tools(cached: Option<&CachedItem>) -> impl Iterator<Item = &tool_text::ToolText> {
    cached.into_iter().flat_map(|cached| {
        cached
            .tool_input
            .iter()
            .chain(cached.tool_output.iter())
            .chain(cached.patches.iter())
    })
}
fn notice_reader(cached: Option<&CachedItem>) -> Option<(u64, &markdown::Text)> {
    let cached = cached?;
    let notice = cached.literal.as_ref()?.notice()?;
    let item = cached.item.as_ref()?;
    Some((
        selection::logical_identity(&item.id, &[2]),
        &notice.body.full,
    ))
}
/// The lines a message of the reader's own quotes, each a block of its own.
fn quote_readers(cached: Option<&CachedItem>) -> impl Iterator<Item = (u64, &Arc<str>)> {
    cached
        .and_then(|cached| Some((cached.item.as_ref()?, cached.prompt.as_ref()?)))
        .into_iter()
        .flat_map(|(item, prompt)| {
            prompt.quotes.iter().enumerate().map(|(index, quote)| {
                (
                    selection::logical_identity(&item.id, &prompt::quote_path(index)),
                    quote.code(),
                )
            })
        })
}
fn reader_proofs(cached: Option<&CachedItem>) -> Vec<(u64, SourceProof<str>)> {
    let mut proofs: Vec<_> = tools(cached)
        .map(|tool| {
            (
                tool.find_identity(),
                SourceProof(Arc::downgrade(&tool.text)),
            )
        })
        .collect();
    if let Some((identity, text)) = notice_reader(cached)
        .and_then(|(id, text)| text.prepared_plain_proof().map(|source| (id, source)))
    {
        proofs.push((identity, SourceProof(text)));
    }
    proofs
        .extend(quote_readers(cached).map(|(id, lines)| (id, SourceProof(Arc::downgrade(lines)))));
    proofs
}
#[cfg(test)]
thread_local! { static RAW_STAMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
/// How many times Find has proven its sources, a pass over every searched item.
#[cfg(test)]
pub(super) fn raw_stamps() -> usize {
    RAW_STAMPS.with(std::cell::Cell::get)
}
fn raw_stamp(runtime: &Runtime) -> RawStamp {
    #[cfg(test)]
    RAW_STAMPS.with(|count| count.set(count.get() + 1));
    let items = raw_items(runtime);
    RawStamp {
        context: runtime.selected_subagent.clone(),
        provider: runtime.session.launch.provider,
        handle: runtime
            .reader()
            .map(|handle| SourceProof(Arc::downgrade(handle))),
        session: runtime.snapshot.session_id.clone(),
        labels: SourceProof(Arc::downgrade(&runtime.pull_request_labels)),
        query: runtime.find.as_ref().map_or(
            (runtime.find_navigation.search.load(Ordering::Acquire), 0, 0),
            |query| {
                (
                    runtime.find_navigation.search.load(Ordering::Acquire),
                    query.as_ptr() as usize,
                    query.len(),
                )
            },
        ),
        groups: raw_groups(runtime)
            .into_iter()
            .map(|(key, group)| {
                (
                    key,
                    group
                        .into_iter()
                        .filter_map(|(index, _)| items.get(index))
                        .map(|item| {
                            let cached = runtime
                                .presentation_cache()
                                .get(runtime.cache_key(item))
                                .filter(|cached| {
                                    cached
                                        .item
                                        .as_ref()
                                        .is_some_and(|shown| Arc::ptr_eq(shown, item))
                                });
                            (SourceProof(Arc::downgrade(item)), reader_proofs(cached))
                        })
                        .collect(),
                )
            })
            .collect(),
    }
}
impl Runtime {
    pub(super) fn refresh_find_work(&mut self) {
        if self.find.as_ref().is_none_or(|query| query.is_empty()) {
            if self.find_navigation.raw.stamp.is_some()
                || self.find_navigation.raw.accepted.is_some()
            {
                self.find_navigation.raw.cancel();
                register_highlights(self);
            }
            if !self.find_matches.is_empty() {
                self.find_matches.edit().clear();
            }
            self.find_index = 0;
            self.find_navigation.end_search();
            return;
        }
        let mut stamp = raw_stamp(self);
        if self.find_navigation.raw.stamp.as_ref() == Some(&stamp) {
            return;
        }
        self.note_find_growth();
        let same_scope = self.find_navigation.raw.stamp.as_ref().is_some_and(|old| {
            old.context == stamp.context
                && old.provider == stamp.provider
                && old.handle == stamp.handle
                && old.session == stamp.session
                && old.query == stamp.query
        });
        let previous = self.find_matches.get_index(self.find_index).cloned();
        if same_scope {
            // A source publication coalesces behind the one running query.
            // Stable item proofs remain usable while changed groups are pending.
            self.find_navigation
                .raw
                .clock
                .fetch_add(1, Ordering::AcqRel);
            self.find_navigation.raw.complete = false;
            self.find_navigation.raw.failed = None;
            self.find_navigation.raw.deferred = None;
        } else {
            self.find_navigation.search.fetch_add(1, Ordering::AcqRel);
            stamp.query.0 = self.find_navigation.search.load(Ordering::Acquire);
            self.find_navigation.raw.cancel();
            self.find_navigation.whole.restart();
        }
        self.find_navigation.raw.stamp = Some(stamp);
        self.find_matches = current_groups(self).into();
        self.find_index = previous
            .as_ref()
            .and_then(|key| self.find_matches.get_index_of(key))
            .unwrap_or_else(|| self.find_matches.len().saturating_sub(1));
        register_highlights(self);
        if small_raw_work(self) {
            let input = capture_raw(self);
            let query = self.find.as_deref().unwrap_or_default();
            if !query.is_empty()
                && let Ok((groups, tools, metadata, query)) = raw_scan(&input, query, &|| true)
            {
                let result = RawOutput(Arc::new(RawOwner(Some(RawData {
                    query_epoch: self.find_navigation.search.load(Ordering::Acquire),
                    matched: matched_owners(&groups, &query),
                    query,
                    context: self.selected_subagent.clone(),
                    groups,
                    tools,
                    _metadata: metadata,
                }))));
                self.find_matches = result
                    .groups
                    .iter()
                    .map(|(key, _)| key.clone())
                    .collect::<indexmap::IndexSet<_>>()
                    .into();
                self.find_index = previous
                    .as_ref()
                    .and_then(|key| self.find_matches.get_index_of(key))
                    .unwrap_or_else(|| {
                        self.find_index
                            .min(self.find_matches.len().saturating_sub(1))
                    });
                self.find_navigation.raw.accepted = Some(result);
                self.find_navigation.raw.complete = true;
                self.take_window_matches();
                register_highlights(self);
            }
        }
    }
    /// How many rows of matches the list shows, and how many matches in
    /// commands and their output its last line offers, where it has one.
    /// `None` while there is no list.
    pub(super) fn find_list(&self) -> Option<(usize, Option<usize>)> {
        let whole = &self.find_navigation.whole;
        let open = match self.find_navigation.list {
            List::Away => false,
            List::Open => true,
            // Nothing came of what was to be taken.
            List::Taken => whole.is_empty() && whole.settled(),
        };
        if !open || self.find.as_ref().is_none_or(String::is_empty) || !whole.has_room() {
            return None;
        }
        let (rows, more) = (whole.rows(), whole.last_line());
        (rows > 0 || more.is_some()).then_some((rows, more))
    }
    fn find_list_open(&self) -> bool {
        self.find_list().is_some()
    }
    /// Scrolls the list by `delta` of the wheel.
    pub(super) fn scroll_find_list(&mut self, delta: iced::mouse::ScrollDelta) {
        let rows = match delta {
            iced::mouse::ScrollDelta::Lines { y, .. } => 2.0 * y,
            iced::mouse::ScrollDelta::Pixels { y, .. } => y / design::ROW_HEIGHT,
        };
        let navigation = &mut self.find_navigation;
        // Turning back starts from the row in view.
        if navigation.wheel * rows < 0.0 {
            navigation.wheel = 0.0;
        }
        let turned = navigation.wheel + rows;
        navigation.wheel = turned.fract();
        navigation.whole.scroll(-(turned.trunc() as isize));
    }
    /// Has everything searched for `query` anew.
    fn search_for(&mut self, query: String) {
        self.find_navigation.reader_moved();
        self.find_navigation.asked();
        self.find_navigation.cancel_all();
        self.restore_find_disclosures();
        if query.is_empty() {
            self.cancel_find_jump();
        }
        self.find = Some(query);
        self.find_navigation.whole.begin();
        self.find_navigation.forget_presses();
        self.find_navigation.row.clear();
        self.find_navigation.wheel = 0.0;
        self.find_navigation.mark();
        self.refresh_find();
        self.mark_ticks();
    }
    /// Notes that the row the reader is at has text it was not searched with.
    fn note_find_growth(&mut self) {
        let Within::At(spot) = &self.find_navigation.within else {
            return;
        };
        let Some(source) = spot.source.as_ref().filter(|_| !spot.grown) else {
            return;
        };
        let items = raw_items(self);
        let end = (items.iter()).rposition(|item| Arc::as_ptr(item) == source.as_ptr());
        let grown = end.is_none_or(|end| {
            // A message that grew long goes on in another part.
            let next = items.get(end + 1);
            next.is_some_and(|next| canonical(&next.id) == canonical(&items[end].id))
        });
        if let Within::At(spot) = &mut self.find_navigation.within {
            spot.grown = grown;
        }
    }
    /// Whether the reader's row has gained text since its matches were
    /// counted, and is no longer being written.
    fn find_row_owes_count(&self) -> bool {
        let navigation = &self.find_navigation;
        let grown = matches!(&navigation.within, Within::At(spot) if spot.grown);
        if !grown
            || !navigation.raw.complete
            || navigation.pending.is_some()
            || navigation.whole.awaits()
            || !navigation.is_at(&navigation.row)
            || !self.visible.load(Ordering::Relaxed)
        {
            return false;
        }
        let child = (self.selected_subagent.as_ref())
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        let busy = child.map_or(self.snapshot.busy, chat::Subagent::is_running);
        let newest = raw_items(self).last();
        !busy || newest.is_none_or(|item| canonical(&item.id) != navigation.row)
    }
    /// Which match the reader is at, from one, of how many in the message or
    /// step it is in, where that holds several.
    pub(super) fn find_here(&self) -> Option<(usize, String)> {
        let navigation = &self.find_navigation;
        let Within::At(spot) = &navigation.within else {
            return None;
        };
        if spot.of < 2 || !navigation.is_at(&navigation.row) {
            return None;
        }
        let at = spot.index.cast_signed() + navigation.steps_here();
        let at = usize::try_from(at).unwrap_or(0).min(spot.of - 1) + 1;
        let more = if spot.truncated || spot.grown {
            "+"
        } else {
            ""
        };
        Some((at, format!("{}{more}", spot.of)))
    }
    /// Has the scrollbar show where the listed matches are.
    fn mark_ticks(&self) {
        let whole = &self.find_navigation.whole;
        // Until the window is searched again its places are not known.
        if !whole.is_empty() && !whole.window_searched() {
            return;
        }
        let around = if self.selected_subagent.is_some() {
            (0, 0)
        } else {
            (
                self.snapshot.history.earlier(),
                view::later_history(&self.snapshot),
            )
        };
        self.scroll_memory.mark_ticks(
            whole.tick_source(around),
            || whole.tick(around),
            || whole.ticks(around),
        );
    }
    /// Text currently displayed in the Find input: the latest debounced draft
    /// while typing, or the active search query once settled.
    pub(super) fn find_input_text(&self) -> Option<&str> {
        self.find.as_ref()?;
        self.find_navigation
            .draft
            .as_deref()
            .or(self.find.as_deref())
    }
    /// Ends the search, and keeps its text for when Find is opened again.
    pub(super) fn close_find(&mut self) {
        self.find_navigation.cancel_all();
        self.cancel_find_jump();
        self.find_navigation.left = None;
        self.find_navigation.whole.leave(None);
        self.find_navigation.whole.clear();
        self.mark_ticks();
        self.find_navigation.list = List::Away;
        self.find_navigation.covers = 0.0;
        self.find_navigation.room = None;
        self.find_navigation.settling = None;
        self.find_navigation.typing = None;
        self.find_navigation.typing_epoch = self.find_navigation.typing_epoch.wrapping_add(1);
        let drafted = self
            .find_navigation
            .draft
            .take()
            .filter(|query| !query.is_empty());
        self.restore_find_disclosures();
        let active = self.find.take().filter(|query| !query.is_empty());
        if let Some(query) = drafted.or(active) {
            self.find_navigation.last = query;
        }
        self.refresh_failure_previews();
        self.find_matches.edit().clear();
    }
    /// Remembers where the reader is as the search is about to move them,
    /// unless it already has.
    fn leave_place(&mut self) {
        let context = self.selected_subagent.as_deref();
        if (self.find_navigation.left.as_ref()).is_some_and(|left| left.subagent() == context) {
            return;
        }
        let left = self.read_place();
        let item = left.as_ref().and_then(|left| left.item.as_ref());
        let place = item.map(|item| item.index);
        self.find_navigation.left = left;
        self.find_navigation.whole.leave(place);
    }
    /// Where the reader is, or is on the way to, by an item that a window can
    /// be asked for with.
    pub(super) fn read_place(&mut self) -> Option<scroll::Reading> {
        if self.selected_subagent.is_some() {
            return self
                .scroll_memory
                .reading(self.selected_subagent.as_deref())
                .filter(scroll::Reading::is_known);
        }
        let (_, places) = find_places(self);
        self.scroll_memory.place_returning(&places);
        let mut place = self
            .scroll_memory
            .reading(None)
            .filter(scroll::Reading::is_known)?;
        if place.at_end {
            return Some(place);
        }
        let behind = self.find_navigation.whole.align(&places);
        let item = place.rows().find_map(|(row, at)| {
            let id = canonical(row);
            let index = *places.get(id)?;
            Some(scroll::ReadItem {
                id: id.to_owned(),
                index: index + behind,
                at,
                known: Some((id.to_owned(), index)),
            })
        });
        // Of a place that isn't loaded, what was known of it still holds.
        if item.is_some() {
            place.item = item;
        }
        Some(place)
    }
    /// Whether the window is to move, or may be moving, somewhere. One that
    /// reaches the conversation's end stays as it is for an item it holds.
    pub(super) fn window_on_its_way(&self) -> bool {
        let moves = |index: u64| self.snapshot.has_later || index < self.snapshot.history.before;
        self.sought.is_some_and(moves)
            || self.deferred_page == Some(HistoryNavigation::Seek)
            || (self.commands.iter())
                .any(|pending| pending.page.is_some() || pending.sought().is_some_and(moves))
    }
    /// Whether a loaded place the reader is brought to now may be taken from
    /// them. Beside [`Self::window_on_its_way`], that is where the daemon said
    /// it moved the window, and the window itself hasn't arrived.
    pub(super) fn window_may_leave(&self) -> bool {
        self.window_on_its_way() || self.scroll_memory.awaits_window()
    }
    /// The place a reader who closed Find is on the way back to, with what
    /// has arrived before it since, and how far below the top it was.
    pub(super) fn find_return(&self) -> Option<(u64, f32)> {
        self.scroll_memory.returning()?;
        let (_, places) = find_places(self);
        self.scroll_memory.place_returning(&places);
        self.scroll_memory.returning()
    }
    /// Leaves the reader where they are, though the window may already be on
    /// its way to a match.
    pub(super) fn cancel_find_jump(&mut self) {
        let Some(at) = self.find_navigation.whole.place() else {
            return;
        };
        if self.scroll_memory.landing() == Some(at) {
            self.scroll_memory.cancel_landing();
        }
        if self.sought == Some(at) {
            self.sought = None;
            self.deferred_page = None;
        }
    }

    /// The match at `at` is loaded. A window asked for before earlier
    /// messages moved it no longer says where the reader lands, nor is one
    /// still to be waited for.
    fn settle_find_seek(&mut self, at: u64) {
        if !self.commands.is_idle() {
            return;
        }
        self.sought = None;
        if self.scroll_memory.landing().is_some_and(|land| land != at) {
            self.scroll_memory
                .land(at, crate::interaction::OVERFLOW_FADE);
        }
    }

    /// Counts the matches of the last scan of the window among those of the
    /// whole conversation.
    fn take_window_matches(&mut self) {
        let Some(accepted) = self.find_navigation.raw.accepted.clone() else {
            return;
        };
        let (window, places) = find_places(self);
        let mut found: Vec<_> = accepted
            .groups
            .iter()
            .flat_map(|(_, plans)| plans.iter())
            .flat_map(|plan| {
                let own = plan.own.then(|| (canonical(&plan.id), &plan.row));
                let report = plan.report.as_deref();
                own.into_iter()
                    .chain(report.map(|report| (report, &plan.report_row)))
            })
            .filter_map(|(item, row)| Some((*places.get(item)?, item.to_owned(), row.clone())))
            .collect();
        found.sort_unstable_by(|(at, item, _), (other_at, other, _)| {
            (at, item).cmp(&(other_at, other))
        });
        found.dedup_by(|(at, item, _), (other_at, other, _)| at == other_at && item == other);
        self.find_navigation.whole.window(window, places, found);
    }

    // The raw worker has already matched these exact immutable sources. Use
    // its plans to choose the typed diagnostic's actual mounted anchor.
    fn find_plan_anchor(&mut self, key: &str, item: &str) -> [iced::advanced::widget::Id; 2] {
        let group = self.find_anchor(key);
        let (plans, _) = self.current_plans(key, item);
        for plan in plans.iter() {
            if self.find_plan_item(plan).is_none() {
                continue;
            }
            if self.selected_subagent.is_some() {
                if let Some(anchor) = self.reveal_failure_for_find(&plan.id) {
                    return [self.find_anchor(&anchor), group];
                }
            } else if let Some(incident) = self.failure_ui.item(&plan.id) {
                return [
                    self.find_anchor(&format!("failure:{}", incident.key)),
                    group,
                ];
            }
        }
        let row = match_items(self, key, item)
            .first()
            .map_or_else(|| group.clone(), |item| scroll::item_id(&item.id));
        [row, group]
    }

    /// The loaded item `id` names, or its first part.
    pub(super) fn find_item(&self, id: &str) -> Option<&Arc<chat::Item>> {
        raw_items(self)
            .iter()
            .find(|item| canonical(&item.id) == id)
    }

    fn find_plan_item(&self, plan: &ItemPlan) -> Option<&Arc<chat::Item>> {
        self.active_items()?
            .iter()
            .find(|item| plan.source.as_ptr() == Arc::as_ptr(item))
    }

    /// Whether a match among `plans` lies in the steps of the group `key`
    /// names, which its strip holds. A group this transcript no longer has
    /// opens as it did.
    fn strip_holds_match(&self, key: &str, plans: &[ItemPlan], in_group: &[bool]) -> bool {
        let Some(turn) = self.turns.iter().find(|turn| turn.key == key) else {
            return true;
        };
        let items = &self.snapshot.items;
        let steps: HashSet<&str> = turn
            .steps
            .iter()
            .filter_map(|placed| items.get(placed.index))
            .map(|item| item.id.as_str())
            .collect();
        plans
            .iter()
            .zip(in_group)
            .any(|(plan, &in_group)| in_group && steps.contains(plan.id.as_str()))
    }

    /// The fold a match among `plans` lies under, in the group `key` names,
    /// whether that fold is open now or closed.
    fn fold_over_match(
        &self,
        key: &str,
        plans: &[ItemPlan],
        in_group: &[bool],
    ) -> Option<&turn::Fold> {
        let turn = self.turns.iter().find(|turn| turn.key == key)?;
        let fold = turn.fold.as_ref()?;
        let items = &self.snapshot.items;
        let folded = worked::foldable_items(fold, turn)
            .filter_map(|index| items.get(index))
            .map(|item| item.id.as_str())
            .collect::<HashSet<_>>();
        plans
            .iter()
            .zip(in_group)
            .any(|(plan, &in_group)| in_group && folded.contains(plan.id.as_str()))
            .then_some(fold)
    }

    /// The plans of the match in `item`, and which of them lie in its group.
    fn current_plans(&self, key: &str, item: &str) -> (Vec<ItemPlan>, Vec<bool>) {
        let plans: Vec<ItemPlan> = self
            .find_navigation
            .raw
            .accepted
            .as_ref()
            .into_iter()
            .flat_map(|result| result.groups.iter())
            .filter(|(group, _)| group == key)
            .flat_map(|(_, plans)| plans.iter())
            .filter(|plan| {
                (plan.own && canonical(&plan.id) == item) || plan.report.as_deref() == Some(item)
            })
            .cloned()
            .collect();
        let in_group = plans
            .iter()
            .map(|plan| plan_in_group(self, key, plan))
            .collect();
        (plans, in_group)
    }

    /// Keeps the reader where they landed as the search ends: the strip and
    /// the fold this search opened on the current match stay open, now as
    /// the reader's own choice, so closing them neither takes the match out
    /// of view nor moves its place to the line standing for them. What the
    /// search opened elsewhere closes again, and so does what it opened
    /// within that match's own row, whose prepared body, such as a long
    /// thought's, the search held only while it ran: the row itself stays
    /// where it was.
    pub(super) fn keep_find_place(&mut self) {
        if self.selected_subagent.is_some() {
            return;
        }
        let Some(key) = self
            .find_matches
            .get_index(self.find_index)
            .filter(|&key| self.turns.iter().any(|turn| &turn.key == key))
            .cloned()
        else {
            return;
        };
        let Some(item) = self
            .find_navigation
            .whole
            .current()
            .map(|hit| hit.item.clone())
        else {
            return;
        };
        let (plans, in_group) = self.current_plans(&key, &item);
        if self.strip_holds_match(&key, &plans, &in_group) {
            self.find_disclosure.manual_turn(&key);
        }
        if let Some(fold) = self
            .fold_over_match(&key, &plans, &in_group)
            .map(|fold| fold.key.clone())
        {
            self.find_disclosure.manual_turn(&fold);
        }
    }

    /// Opens what the match in `item` lies in, for this search only.
    pub(super) fn apply_find_plan(&mut self, key: &str, item: &str) {
        let (mut plans, mut in_group) = self.current_plans(key, item);
        if plans.is_empty() {
            // The part of an output that holds it is not shown, so its row
            // opens on the part that is.
            plans = match_items(self, key, item)
                .into_iter()
                .filter(|item| item.content.is_step())
                .take(1)
                .map(|item| ItemPlan {
                    id: item.id.clone(),
                    own: true,
                    report: None,
                    row: Arc::default(),
                    report_row: Arc::default(),
                    source: Arc::downgrade(item),
                    expand: true,
                    parts: Vec::new(),
                })
                .collect();
            in_group = vec![true; plans.len()];
        }
        let child = self.selected_subagent.clone();
        // The group's strip opens on a match among its steps, not on one in
        // the prose or the agents' rows drawn outside it.
        if child.is_none() && self.strip_holds_match(key, &plans, &in_group) {
            self.find_disclosure.turn(key, &mut self.opened);
        }
        // A match under a finished exchange's closed fold opens it, for this
        // search only, as a closed strip opens.
        if child.is_none()
            && let Some(fold) = self
                .fold_over_match(key, &plans, &in_group)
                .filter(|fold| !self.fold_open(fold))
                .map(|fold| fold.key.clone())
        {
            self.find_disclosure.turn(&fold, &mut self.opened);
        }
        let mut prepare_reports = false;
        for (plan, in_group) in plans.iter().zip(in_group) {
            if !in_group {
                continue;
            }
            let Some(item) = self.find_plan_item(plan).cloned() else {
                continue;
            };
            if self.reveal_failure_for_find(&plan.id).is_some() {
                continue;
            }
            let was_expanded = self.row_expanded(&item);
            let opens_step = plan.parts.iter().any(|key| {
                key.rsplit_once('#')
                    .is_some_and(|(_, part)| coordination::is_step_open_part(part))
            });
            if requires_row_identity(&self.colliding_row_ids, &item.id) {
                let row = self.row_target(&item);
                for part in plan
                    .parts
                    .iter()
                    .filter_map(|key| key.rsplit_once('#').map(|(_, part)| part))
                {
                    if !self.row_part_unfolded(&item, part) {
                        self.find_unfolded_rows
                            .edit()
                            .insert((row.clone(), part.to_owned()));
                    }
                }
                if plan.expand && !opens_step && !was_expanded {
                    self.find_expanded_rows.edit().insert(row);
                }
            } else if let Some(child) = &child {
                let disclosure = self.child_find_disclosure.entry(child.clone()).or_default();
                for part in &plan.parts {
                    disclosure.part(part, self.child_unfolded.entry(child.clone()).or_default());
                }
                if plan.expand && !opens_step {
                    disclosure.item(
                        &plan.id,
                        self.child_expanded.entry(child.clone()).or_default(),
                    );
                }
            } else {
                for part in &plan.parts {
                    self.find_disclosure.part(part, &mut self.unfolded);
                }
                if plan.expand && !opens_step {
                    self.find_disclosure.item(&plan.id, &mut self.expanded);
                }
            }
            let changed = !was_expanded && self.row_expanded(&item);
            if changed
                && matches!(
                    &item.content,
                    ItemContent::Delivery {
                        kind: chat::DeliveryKind::Report,
                        ..
                    }
                )
            {
                prepare_reports = true;
                continue;
            }
            // Opened, a launch's row shows the report folded into it.
            prepare_reports |= changed && child.is_none() && self.reports.contains_key(&item.id);
            let cache_key = self.cache_key(&item);
            if changed
                && !self
                    .presentation_cache()
                    .get(cache_key)
                    .is_some_and(|cached| cached.preparing)
                && (CachedItem::prose(&item.content).is_none()
                    || self
                        .presentation_cache()
                        .get(cache_key)
                        .is_some_and(|cached| cached.coordination.is_some()))
            {
                let theme = self.syntax_theme;
                let cache_key = cache_key.to_owned();
                let cache = self.presentation_cache_mut();
                let previous = cache.remove(&cache_key);
                let mut cached =
                    CachedItem::updated(&item.content, theme, previous, true, false, None);
                cached.item = Some(item);
                cache.insert(cache_key, cached);
            }
        }
        if prepare_reports {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache(&snapshot);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawFailure {
    Canceled,
    TooLarge,
    Pressure(u64),
    Worker,
}
type Scan = (
    Vec<(String, Arc<[ItemPlan]>)>,
    Vec<(u64, Weak<str>, String, Weak<chat::Item>)>,
    MetadataBudget,
    Arc<find::Query>,
);
fn raw_scan(
    input: &RawInput,
    query: &str,
    current: &impl Fn() -> bool,
) -> Result<Scan, RawFailure> {
    let failure = std::cell::Cell::new(RawFailure::Canceled);
    raw_scan_inner(input, query, current, &failure).ok_or(failure.get())
}
fn raw_scan_inner(
    input: &RawInput,
    query: &str,
    current: &impl Fn() -> bool,
    failure: &std::cell::Cell<RawFailure>,
) -> Option<(
    Vec<(String, Arc<[ItemPlan]>)>,
    Vec<(u64, Weak<str>, String, Weak<chat::Item>)>,
    MetadataBudget,
    Arc<find::Query>,
)> {
    const MAX: usize = 8 * 1024 * 1024;
    let query = Arc::new(find::Query::prepare(query, current)?);
    let everything = query.everything();
    let mut cost = query.bytes().checked_mul(2)?;
    if cost > MAX {
        failure.set(RawFailure::TooLarge);
        return None;
    }
    let mut charge = |bytes: usize| {
        failure.set(RawFailure::TooLarge);
        cost = cost.checked_add(bytes.checked_mul(4)?)?;
        if cost > MAX {
            return None;
        }
        failure.set(RawFailure::Canceled);
        Some(())
    };
    let mut groups = Vec::new();
    let mut uncap = Vec::new();
    for (key, items) in &input.groups {
        charge(key.len().checked_add(128)?)?;
        let mut plans = Vec::new();
        for raw in items {
            if !current() {
                return None;
            }
            let item = &raw.item;
            // A message reads its pull request addresses as their labels.
            let labelled = |text: &str, seen| {
                pull_request_links::rendition(text, &input.labels).map_or(Some(0), |read| {
                    query.look(&read, find::Reading::Prose, seen, current)
                })
            };
            let prose = |text: &str| {
                let seen = query.look(text, find::Reading::Prose, 0, current)?;
                Some(seen | labelled(text, seen)?)
            };
            let look = |item: &chat::Item| {
                let seen = chat::find::look_in_item(
                    item,
                    &input.directory,
                    input.home.as_deref(),
                    &query,
                    current,
                )?;
                let text = match &item.content {
                    ItemContent::Text { text, .. } => text,
                    // A notice's body is drawn verbatim; other deliveries are
                    // prose with labelled links.
                    ItemContent::Delivery { kind, body, .. }
                        if *kind != chat::DeliveryKind::Notice =>
                    {
                        body
                    }
                    _ => return Some(seen),
                };
                Some(seen | labelled(text, seen)?)
            };
            let seen = look(item)?;
            let matched = seen == everything;
            let coordinated = chat::coordination::recognize(item, input.provider);
            if !current() {
                return None;
            }
            charge(item.id.len().checked_add(128)?)?;
            let mut parts = Vec::new();
            // What the item holds with everything its row draws besides, and
            // each folded part of the row that holds some of it.
            let mut whole = seen;
            let mut folds = Vec::new();
            let mut report = None;
            let mut report_row = Arc::default();
            // What the list of the matches says of an item, `folded` being
            // the texts its row draws besides its own.
            let row = |item: &chat::Item, folded: &[&str]| {
                let mut excerpt = find::Excerpt::new(&query);
                let home = input.home.as_deref();
                excerpt.read_item(item, &input.directory, home, current)?;
                let author = find::Author::of(item);
                let labelled_text = match &item.content {
                    ItemContent::Text { text, .. } => Some(text.as_str()),
                    ItemContent::Delivery { kind, body, .. }
                        if *kind != chat::DeliveryKind::Notice =>
                    {
                        Some(body.as_str())
                    }
                    _ => None,
                };
                if let Some(text) = labelled_text
                    && let Some(read) = pull_request_links::rendition(text, &input.labels)
                {
                    let prose = find::Reading::Prose;
                    excerpt.read(&read, prose, author, (false, false), current)?;
                }
                for text in folded {
                    let prose = find::Reading::Prose;
                    excerpt.read(text, prose, author, (false, false), current)?;
                }
                let (found, passage) = excerpt.found().unzip();
                Some(Arc::new(whole::Row {
                    author: Some(found.unwrap_or(author)),
                    at: item.started_at.or(item.at),
                    passage,
                }))
            };
            // What a coordinating step said and collected is drawn, folded,
            // in its open detail; a match there opens the detail and unfolds
            // the part it is in.
            // A command that took several steps keeps each one's folds apart.
            let several = coordinated.len() > 1;
            let card = coordinated
                .iter()
                .any(chat::coordination::Coordination::is_card);
            for (index, reading) in coordinated.iter().enumerate() {
                use chat::coordination::Kind;
                let place = several.then_some(index);
                let mut texts = Vec::new();
                match &reading.kind {
                    Kind::Message(message) => {
                        texts.extend(message.body.inline().map(|text| ("body".to_owned(), text)))
                    }
                    Kind::Spawn(spawn) => {
                        texts.push(("brief".into(), spawn.brief.as_str()));
                        texts.extend(spawn.agents.iter().enumerate().filter_map(
                            |(index, agent)| {
                                Some((format!("prompt-{index}"), agent.prompt.inline()?))
                            },
                        ));
                        // What its agent reported, which the row holds in
                        // place of a row of its own.
                        if let Some(ItemContent::Delivery {
                            kind: chat::DeliveryKind::Report,
                            body,
                            ..
                        }) = raw.report.as_deref().map(|report| &report.content)
                        {
                            texts.push((super::coordination::REPORT_PART.into(), body.as_str()));
                        }
                    }
                    Kind::Plan(plan) => {
                        texts.push(("plan".into(), plan.text.as_str()));
                        if let Some(chat::coordination::PlanAnswer::KeptPlanning(feedback)) =
                            &plan.answer
                        {
                            texts.push(("feedback".into(), feedback.as_str()));
                        }
                    }
                    Kind::Artifact(_) | Kind::Act(_) => {}
                }
                texts.extend(
                    reading
                        .outcome
                        .messages
                        .iter()
                        .enumerate()
                        .map(|(index, message)| (format!("answer-{index}"), message.body.as_str())),
                );
                texts.extend(
                    reading
                        .outcome
                        .run
                        .as_ref()
                        .filter(|_| super::coordination::draws_result(item, reading, card))
                        .map(|run| ("result".into(), run.result.as_str())),
                );
                for (part, text) in texts {
                    let found = prose(text)?;
                    if found == 0 {
                        continue;
                    }
                    if part == super::coordination::REPORT_PART {
                        // A report is a message of its own, so that it holds
                        // the words by itself.
                        if let Some(reported) = &raw.report
                            && look(reported)? == everything
                        {
                            report = Some(canonical(&reported.id).to_owned());
                            report_row = row(reported, &[])?;
                            folds.push((place, part, text, everything));
                        }
                    } else {
                        whole |= found;
                        folds.push((place, part, text, found));
                    }
                }
            }
            let own = whole == everything;
            // Where no one text holds every word, each that holds one of them
            // is opened.
            let entire = matched || folds.iter().any(|(.., found)| *found == everything);
            let worth = |found: find::Seen| found == everything || (own && !entire && found != 0);
            let mut opened = HashSet::new();
            for (place, part, ..) in folds.iter().filter(|(.., found)| worth(*found)) {
                let part = super::coordination::step_part(*place, part);
                charge(item.id.len().checked_add(part.len())?.checked_add(128)?)?;
                parts.push(format!("{}#{part}", item.id));
                // One of several steps opens on its own, under its row.
                if place.is_some() && opened.insert(*place) {
                    charge(item.id.len().checked_add(128)?)?;
                    let open =
                        super::coordination::step_part(*place, super::coordination::OPEN_PART);
                    parts.push(format!("{}#{open}", item.id));
                }
            }
            // A text drawn at a bounded height, or folded, shows all of itself
            // where it has something to show.
            let shows = |found: find::Seen| found == everything || (own && found != 0);
            for (identity, text) in &raw.tools {
                if shows(query.look(text, find::Reading::Written, 0, current)?) {
                    charge(item.id.len().checked_add(128)?)?;
                    uncap.push((
                        *identity,
                        Arc::downgrade(text),
                        item.id.clone(),
                        Arc::downgrade(item),
                    ));
                }
            }
            // A message's quotes are folded to chips beside its own words: a
            // match in the lines of one opens that one, and only a match in
            // the words opens the words. Where neither holds every word that
            // is looked for, each that holds one of them opens.
            let mut words = true;
            if let (true, chat::Role::User, ItemContent::Text { text, .. }) =
                (matched, &item.role, &item.content)
            {
                let (quotes, own) = quotes::parts(text);
                let look = |text: &str| query.look(text, find::Reading::Written, 0, current);
                let held: Vec<_> = quotes
                    .iter()
                    .map(|quote| {
                        Some(look(quote.code())? | look(quote.note().unwrap_or_default())?)
                    })
                    .collect::<Option<_>>()?;
                let own = look(own.trim())?;
                let entire = own == everything || held.contains(&everything);
                let opens = |found| found == everything || (!entire && found != 0);
                words = quotes.is_empty() || opens(own);
                for (index, _) in held.iter().enumerate().filter(|(_, held)| opens(**held)) {
                    let part = prompt::quote_part(index);
                    charge(item.id.len().checked_add(part.len())?.checked_add(128)?)?;
                    parts.push(format!("{}#{part}", item.id));
                    if entire {
                        break;
                    }
                }
            }
            let raw_disclosure = !matches!(&item.content, ItemContent::Delivery { .. })
                && raw.raw_disclosure
                && words;
            // A card folds its call beneath what its steps said, which a
            // match there opens, where it is not in what they said: as
            // its first disclosure step's detail, where it took several.
            if card && matched && raw_disclosure && parts.is_empty() {
                charge(item.id.len().checked_add(256)?)?;
                if coordinated.len() > 1
                    && let Some(first_row) = coordinated.iter().position(|step| {
                        !matches!(
                            (&step.kind, &step.outcome.artifact),
                            (chat::coordination::Kind::Artifact(_), Some(_))
                        )
                    })
                {
                    let open = super::coordination::step_part(
                        Some(first_row),
                        super::coordination::OPEN_PART,
                    );
                    parts.push(format!("{}#{open}", item.id));
                }
                parts.push(format!("{}#{}", item.id, super::coordination::CALL_PART));
            }
            // A one-row step draws its parts only in its open detail.
            let row_parts = card && !parts.is_empty();
            let delivery = match &item.content {
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    ..
                } => matched,
                // Additional summary lines live in the detail; a first-line
                // heading fades without manufacturing a duplicate body.
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Notice,
                    summary,
                    body,
                    ..
                } => shows(query.look(
                    &literal_content::notice_parts(summary, body).1,
                    find::Reading::Written,
                    0,
                    current,
                )?),
                ItemContent::Delivery { body, .. } => shows(prose(body)?),
                _ => false,
            };
            if own || report.is_some() {
                let row = if own {
                    let folded: Vec<_> = folds
                        .iter()
                        .filter(|(_, part, ..)| part != super::coordination::REPORT_PART)
                        .map(|(_, _, text, _)| *text)
                        .collect();
                    row(item, &folded)?
                } else {
                    Arc::default()
                };
                for row in [&row, &report_row] {
                    let passage = row.passage.as_ref();
                    charge(passage.map_or(0, |words| words.text.len() + words.marks.len() * 16))?;
                }
                plans.push(ItemPlan {
                    id: item.id.clone(),
                    own,
                    report,
                    row,
                    report_row,
                    source: Arc::downgrade(item),
                    expand: (raw_disclosure && matched) || delivery || row_parts,
                    parts,
                });
            }
        }
        if !plans.is_empty() {
            groups.push((key.clone(), plans.into()));
        }
    }
    let attempt = input.metadata.epoch.load(Ordering::Acquire);
    let metadata = input
        .metadata
        .permits
        .clone()
        .try_acquire_many_owned(cost.max(1) as u32)
        .ok()
        .or_else(|| {
            failure.set(RawFailure::Pressure(attempt));
            None
        })?;
    Some((
        groups,
        uncap,
        MetadataBudget {
            permit: Some(metadata),
            epoch: input.metadata.epoch,
        },
        query,
    ))
}
impl Cagents {
    fn start_raw_find(&mut self, target: Target) -> Option<Task<Message>> {
        self.chat_runtime_mut(target)?.refresh_find_work();
        self.search_window(target)
    }
    /// Searches the window its sources were last proven for.
    fn search_window(&mut self, target: Target) -> Option<Task<Message>> {
        let runtime = self.chat_runtime_mut(target)?;
        if runtime.find.as_ref().is_none_or(|query| query.is_empty())
            || !runtime.visible.load(Ordering::Relaxed)
        {
            return Some(Task::none());
        }
        let raw = &runtime.find_navigation.raw;
        if raw.complete {
            return None;
        }
        if raw.accepted.is_some()
            && !runtime.find_matches.is_empty()
            && runtime
                .find_navigation
                .pending
                .as_ref()
                .is_some_and(|pending| runtime.find_matches.contains(&pending.key))
        {
            return None;
        }
        if raw.failed.is_some() || raw.deferred == Some(metadata_epoch()) {
            return Some(Task::none());
        }
        if raw.running() {
            return if raw.accepted.is_some() {
                None
            } else {
                Some(Task::none())
            };
        }
        // Whoever has the slot says when it is free.
        let Some(permit) = admit() else {
            return Some(Task::none());
        };
        let context = runtime.selected_subagent.clone();
        let work = Work::new(Input::Raw(capture_raw(runtime)), permit);
        let clock = runtime.find_navigation.search.clone();
        let query_epoch = clock.load(Ordering::Acquire);
        let epoch = runtime.find_navigation.raw.clock.load(Ordering::Acquire);
        runtime.find_navigation.raw.run = runtime.find_navigation.raw.run.wrapping_add(1);
        runtime.find_navigation.raw.before = runtime.snapshot.history.before;
        let run = runtime.find_navigation.raw.run;
        runtime.find_navigation.raw.in_flight = Some(work.alive());
        Some(cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Input::Raw(input) = work.input() else {
                        unreachable!()
                    };
                    raw_scan(input, &input.query, &|| {
                        clock.load(Ordering::Acquire) == query_epoch
                    })
                }))
                .unwrap_or(Err(RawFailure::Worker))
                .map(|(groups, tools, metadata, query)| {
                    RawOutput(Arc::new(RawOwner(Some(RawData {
                        query_epoch,
                        matched: matched_owners(&groups, &query),
                        query,
                        context,
                        groups,
                        tools,
                        _metadata: metadata,
                    }))))
                });
                // Every outcome drops real input on this worker, then carries
                // the SAME admission through completion consumption/rejection.
                work.finish(outcome)
            })
            .await
            .ok();
            action(Action::FindGroups(target, epoch, query_epoch, run, result))
        }))
    }
    pub(super) fn find_groups(
        &mut self,
        target: Target,
        epoch: u64,
        query_epoch: u64,
        run: u64,
        result: Option<RawResult>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.refresh_find_work();
        if query_epoch != runtime.find_navigation.search.load(Ordering::Acquire)
            || run != runtime.find_navigation.raw.run
        {
            return self.resume_current_find(target, true);
        }
        runtime.find_navigation.raw.in_flight = None;
        let outcome = result
            .and_then(Ready::take)
            .unwrap_or(Err(RawFailure::Worker));
        let result = match outcome {
            Ok(result) => result,
            Err(RawFailure::Pressure(attempt)) => {
                runtime.find_navigation.raw.accepted = None;
                runtime.find_navigation.raw.highlight_context = None;
                runtime.find_navigation.raw.complete = false;
                runtime.find_navigation.whole.window_unsearched();
                if !runtime.find_matches.is_empty() {
                    runtime.find_matches.edit().clear();
                }
                runtime.find_index = 0;
                runtime.find_navigation.raw.deferred = Some(attempt);
                register_highlights(runtime);
                return self.resume_current_find(target, true);
            }
            Err(failure @ (RawFailure::TooLarge | RawFailure::Worker)) => {
                runtime.fail_find(failure);
                return Task::none();
            }
            Err(RawFailure::Canceled) => return self.resume_current_find(target, true),
        };
        if result.query_epoch != runtime.find_navigation.search.load(Ordering::Acquire)
            || runtime.selected_subagent != result.context
            || !runtime.visible.load(Ordering::Relaxed)
        {
            return Task::none();
        }
        runtime.find_navigation.raw.complete =
            epoch == runtime.find_navigation.raw.clock.load(Ordering::Acquire);
        let previous = runtime.find_matches.get_index(runtime.find_index).cloned();
        runtime.find_navigation.raw.accepted = Some(result);
        runtime.find_matches = current_groups(runtime).into();
        runtime.find_index = previous
            .and_then(|key| runtime.find_matches.get_index_of(&key))
            .unwrap_or_else(|| runtime.find_matches.len().saturating_sub(1));
        // A window that has moved since is searched next.
        if runtime.find_navigation.raw.complete
            || runtime.find_navigation.raw.before == runtime.snapshot.history.before
        {
            runtime.take_window_matches();
        }
        register_highlights(runtime);
        self.resume_current_find(target, true)
    }
    pub(super) fn retry_find(&mut self, target: Target) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.find_navigation.cancel_all();
            runtime.restore_find_disclosures();
            if !runtime.find_matches.is_empty() {
                runtime.find_matches.edit().clear();
            }
            runtime.find_index = 0;
            runtime.refresh_find_work();
        }
        self.resume_current_find(target, false)
    }
    /// Searches again for what a search left out.
    pub(super) fn try_whole_find_again(&mut self, target: Target) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            let navigation = &mut runtime.find_navigation;
            // They ask for the match they weren't brought to.
            if navigation.whole.unreached() {
                navigation.moved.store(false, Ordering::Release);
            }
            navigation.whole.try_again();
        }
        self.follow_whole_find(target)
    }
}

struct HighlightContext {
    clock: Arc<AtomicU64>,
    epoch: u64,
    /// [`State::marked`], read as text is painted.
    marked: Arc<Marked>,
    render_revision: u64,
    plan: RawOutput,
    tools: Vec<(u64, Weak<str>)>,
}
impl HighlightContext {
    fn current(&self) -> bool {
        self.clock.load(Ordering::Acquire) == self.epoch
    }
}
thread_local! {
    static HIGHLIGHTS: std::cell::RefCell<HashMap<Target,std::sync::Weak<HighlightContext>>> = std::cell::RefCell::new(HashMap::new());
}
fn register_highlights(runtime: &mut Runtime) {
    static NEXT_RENDER_REVISION: AtomicU64 = AtomicU64::new(1);
    let raw = &runtime.find_navigation.raw;
    let context = raw
        .accepted
        .as_ref()
        .map(|result| {
            let clock = runtime.find_navigation.search.clone();
            let epoch = clock.load(Ordering::Acquire);
            let tools: Vec<_> = result
                .tools
                .iter()
                .filter(|(_, _, _, source)| holds_source(runtime, source))
                .map(|(id, source, _, _)| (*id, source.clone()))
                .collect();
            let render_revision = raw
                .highlight_context
                .as_ref()
                .filter(|previous| {
                    Arc::ptr_eq(&previous.clock, &clock)
                        && previous.epoch == epoch
                        && previous.tools.len() == tools.len()
                        && previous.tools.iter().zip(&tools).all(
                            |((id, source), (next_id, next_source))| {
                                id == next_id && source.ptr_eq(next_source)
                            },
                        )
                })
                .map_or_else(
                    || NEXT_RENDER_REVISION.fetch_add(1, Ordering::Relaxed),
                    |previous| previous.render_revision,
                );
            Arc::new(HighlightContext {
                clock,
                epoch,
                marked: runtime.find_navigation.marked.clone(),
                render_revision,
                plan: result.clone(),
                tools,
            })
        })
        .or_else(|| {
            raw.highlight_context
                .as_ref()
                .filter(|context| context.current())
                .cloned()
        });
    HIGHLIGHTS.with(|registry| {
        let mut registry = registry.borrow_mut();
        registry.retain(|_, context| context.strong_count() != 0);
        if let Some(context) = &context {
            registry.insert(runtime.target, Arc::downgrade(context));
        } else {
            registry.remove(&runtime.target);
        }
    });
    runtime.find_navigation.raw.highlight_context = context;
}
fn highlight_context(target: Target) -> Option<Arc<HighlightContext>> {
    HIGHLIGHTS
        .with(|contexts| contexts.borrow().get(&target).and_then(Weak::upgrade))
        .filter(|context| context.current())
}
pub(super) fn tool_uncapped(target: Target, identity: u64, text: &Arc<str>) -> bool {
    highlight_context(target).is_some_and(|context| {
        context.tools.iter().any(|(key, source)| {
            *key == identity && std::ptr::eq(source.as_ptr(), Arc::as_ptr(text))
        })
    })
}
pub struct Highlight {
    clock: Arc<AtomicU64>,
    epoch: u64,
    source: Weak<str>,
    pub(super) marks: Marks,
}
impl Highlight {
    pub(super) fn current(&self, target: Target, source: &Arc<str>) -> bool {
        self.clock.load(Ordering::Acquire) == self.epoch
            && highlight_context(target).is_some_and(|shown| {
                shown.epoch == self.epoch && Arc::ptr_eq(&shown.clock, &self.clock)
            })
            && std::ptr::eq(self.source.as_ptr(), Arc::as_ptr(source))
    }
}
pub(super) type HighlightResult = Ready<Result<Highlight, RawFailure>>;
impl Cagents {
    /// Escape on a chat pane with Find open closes Find once nothing drawn
    /// over the transcript, such as a menu or an open image, answers it first.
    /// A control that took the key, such as the Find field or the composer,
    /// answers it itself.
    pub(in crate::app) fn pane_find_key(
        &mut self,
        event: &iced::keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        if captured
            || !is_escape_press(event)
            || self.input_focus.input_trace.escaped_outside_panes()
        {
            return None;
        }
        let card = self.workspace.focused()?;
        if !self.card_holds_keyboard(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        runtime.find.as_ref()?;
        if runtime.pressed_again() {
            crate::interaction::spend_answer_key();
            return Some((Task::none(), Projection::Unchanged));
        }
        let target = runtime.target;
        Some((
            self.handle_chat_ui(Action::CloseFind(target)),
            Projection::Full,
        ))
    }

    pub(super) fn find_highlight(&mut self, target: Target, id: u64) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.visible.load(Ordering::Relaxed) || runtime.find_navigation.raw.failed.is_some()
        {
            return Task::none();
        }
        let Some(context) = highlight_context(target) else {
            return Task::none();
        };
        let Some(entry) = flow_layout::find_id(target, id) else {
            return Task::none();
        };
        if !entry.borrow_mut().needs_find_highlights(target) {
            return Task::none();
        }
        let budget = application_capacity!(16 * 1024 * 1024);
        let bytes = entry
            .borrow()
            .prepared()
            .map_or(0, |ready| ready.plain.len());
        let charge =
            (bytes.min(find::HIGHLIGHT_LIMIT) * std::mem::size_of::<std::ops::Range<usize>>() * 2
                + 512) as u32;
        let budget_attempt = available_epoch();
        let output = budget
            .clone()
            .try_acquire_many_owned(charge)
            .ok()
            .or_else(|| {
                flow_layout::evict_find_highlights(id);
                budget.try_acquire_many_owned(charge).ok()
            });
        let Some(output) = output else {
            entry.borrow_mut().defer_find_highlights_at(budget_attempt);
            return Task::none();
        };
        let worker_attempt = available_epoch();
        let Some(permit) = admit() else {
            entry.borrow_mut().defer_find_highlights_at(worker_attempt);
            return Task::none();
        };
        // Capture the exact PAINTED ready prefix only after both admissions.
        let Some(source) = entry.borrow().prepared().map(|ready| ready.plain.clone()) else {
            return Task::none();
        };
        let proof = Arc::downgrade(&source);
        let work = Work::new(Input::Highlight(source), permit);
        let attempt = work.alive();
        entry.borrow_mut().request_find_highlights(
            &context.clock,
            context.epoch,
            &proof,
            attempt.clone(),
        );
        cosmic::task::future(async move {
            let ready = tokio::task::spawn_blocking(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Input::Highlight(source) = work.input() else {
                        unreachable!()
                    };
                    let found = context
                        .plan
                        .query
                        .highlights(source, find::HIGHLIGHT_LIMIT, &|| context.current())
                        .ok_or(RawFailure::Canceled)?;
                    Ok(Highlight {
                        clock: context.clock.clone(),
                        epoch: context.epoch,
                        source: proof,
                        marks: Marks(Arc::new(MarkData {
                            ranges: found.ranges,
                            truncated: found.truncated,
                            _budget: Some(MarkBudget(Some(output))),
                        })),
                    })
                }))
                .unwrap_or(Err(RawFailure::Worker));
                work.finish(outcome)
            })
            .await
            .ok();
            action(Action::FindHighlighted(target, id, attempt, ready))
        })
    }
    pub(super) fn find_highlighted(
        &mut self,
        target: Target,
        id: u64,
        attempt: Arc<AtomicBool>,
        ready: Option<HighlightResult>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.visible.load(Ordering::Relaxed) {
            return Task::none();
        }
        let Some(entry) = flow_layout::find_id(target, id) else {
            return Task::none();
        };
        if !entry.borrow().matches_find_request(&attempt) {
            return Task::none();
        }
        if !entry.borrow().current_find_request(target, &attempt) {
            entry
                .borrow_mut()
                .complete_find_highlights(target, &attempt, None);
            return Task::none();
        }
        let result = match ready
            .and_then(Ready::take)
            .unwrap_or(Err(RawFailure::Worker))
        {
            Ok(found) => Some(found),
            Err(RawFailure::Canceled) => None,
            Err(_) => {
                entry
                    .borrow_mut()
                    .complete_find_highlights(target, &attempt, None);
                runtime.fail_find(RawFailure::Worker);
                return Task::none();
            }
        };
        entry
            .borrow_mut()
            .complete_find_highlights(target, &attempt, result);
        Task::none()
    }
}

#[derive(Clone, Default)]
pub(super) struct Marks(Arc<MarkData>);
#[derive(Default)]
struct MarkData {
    ranges: Vec<std::ops::Range<usize>>,
    truncated: bool,
    // Covers complete range allocation capacity and one result descriptor;
    // retained by every painted widget clone, not just the Flow cache.
    _budget: Option<MarkBudget>,
}
impl std::ops::Deref for Marks {
    type Target = Vec<std::ops::Range<usize>>;
    fn deref(&self) -> &Self::Target {
        &self.0.ranges
    }
}
impl From<Vec<std::ops::Range<usize>>> for Marks {
    fn from(ranges: Vec<std::ops::Range<usize>>) -> Self {
        Self(Arc::new(MarkData {
            ranges,
            ..MarkData::default()
        }))
    }
}
impl Marks {
    pub(super) fn truncated(&self) -> bool {
        self.0.truncated
    }
}
pub(super) fn has_highlight_context(target: Target) -> bool {
    highlight_context(target).is_some()
}

fn capture_raw(runtime: &Runtime) -> RawInput {
    let all = raw_items(runtime);
    let groups = raw_groups(runtime)
        .into_iter()
        .map(|(key, group)| {
            (
                key,
                group
                    .into_iter()
                    .filter_map(|(index, raw_disclosure)| {
                        let item = all.get(index)?.clone();
                        let cached = runtime
                            .presentation_cache()
                            .get(runtime.cache_key(&item))
                            .filter(|cached| {
                                cached
                                    .item
                                    .as_ref()
                                    .is_some_and(|shown| Arc::ptr_eq(shown, &item))
                            });
                        let mut tools: Vec<_> = tools(cached)
                            .map(|tool| (tool.find_identity(), tool.text.clone()))
                            .collect();
                        // Strong plaintext ownership is captured only after
                        // the same sole Find admission as every other reader.
                        if let Some((identity, text)) = notice_reader(cached) {
                            tools.push((identity, text.plain()));
                        }
                        tools.extend(quote_readers(cached).map(|(id, lines)| (id, lines.clone())));
                        let report = runtime
                            .selected_subagent
                            .is_none()
                            .then(|| runtime.reports.get(&item.id))
                            .flatten()
                            .and_then(|&(_, report)| all.get(report))
                            .cloned();
                        Some(RawItem {
                            item,
                            raw_disclosure,
                            tools,
                            report,
                        })
                    })
                    .collect(),
            )
        })
        .collect();
    RawInput {
        query: runtime.find.clone().unwrap_or_default(),
        groups,
        provider: runtime.session.launch.provider,
        labels: runtime.pull_request_labels.clone(),
        directory: runtime.session.launch.recipe.working_directory.clone(),
        home: crate::ui_controls::home_folder().map(Into::into),
        metadata: metadata_capacity(),
    }
}
/// Aggregate source AND repeated query work, decided from lengths and bounded
/// descriptors. No raw scan, JSON serialization or coordination parse chooses
/// this path. The full prepared tool source counts separately from raw input.
fn small_raw_work(runtime: &Runtime) -> bool {
    let query = runtime.find.as_ref().map_or(0, String::len);
    if query > 4096 {
        return false;
    }
    // Each word of the query passes over every text.
    let limit = 4096
        / runtime
            .find
            .as_deref()
            .map_or(1, |query| find::terms(query).len());
    let mut work = query;
    let mut count = 0usize;
    for item in raw_items(runtime) {
        count += 1;
        if count > 16 {
            return false;
        }
        let before = work;
        let mut fields = 0usize;
        let mut add = |text: &str| {
            fields += 1;
            work = work.saturating_add(text.len()).saturating_add(query)
        };
        match &item.content {
            ItemContent::Text { text, .. } => add(text),
            ItemContent::Command {
                command,
                output,
                label,
                working_directory,
                ..
            } => {
                add(command);
                add(output);
                add(label);
                add(working_directory);
            }
            ItemContent::Tool {
                name,
                input,
                output,
                ..
            } => {
                add(name);
                add(input);
                add(output);
            }
            ItemContent::Delivery {
                from,
                summary,
                body,
                ..
            } => {
                add(from);
                add(summary);
                add(body);
            }
            ItemContent::Image {
                path, description, ..
            } => {
                add(path);
                add(description);
            }
            // Variable compound descriptors require the worker. Their byte_len
            // helpers walk collections and do not constitute O(1) admission.
            ItemContent::Changes { .. } | ItemContent::WebSearch { .. } => return false,
        }
        // Coordination unquoting can expose at most the bounded input bytes;
        // include worst-case per-byte matching/descriptor/query overhead.
        if item.content.is_step() {
            work = work.saturating_add(
                work.saturating_sub(before)
                    .saturating_mul(query.max(1))
                    .saturating_mul(8),
            );
        }
        let cached = runtime.presentation_cache().get(runtime.cache_key(item));
        for tool in tools(cached) {
            work = work.saturating_add(tool.text.len()).saturating_add(query);
        }
        if let Some((_, text)) = notice_reader(cached) {
            work = work.saturating_add(text.len()).saturating_add(query);
        }
        for (_, lines) in quote_readers(cached) {
            work = work.saturating_add(lines.len()).saturating_add(query);
        }
        work = work
            .saturating_add(item.id.len())
            .saturating_add(fields * 32);
        if work > limit {
            return false;
        }
    }
    work <= limit
}

struct MarkBudget(Option<tokio::sync::OwnedSemaphorePermit>);
impl Drop for MarkBudget {
    fn drop(&mut self) {
        drop(self.0.take());
        available().send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

/// Inline transcript leaves are intrinsically at most2048 bytes; larger
/// prepared sources use Flow. The query was folded once by admitted Find work.
pub(super) fn inline_highlights(target: Target, text: &str) -> Marks {
    if text.len() > 2048 {
        return Marks::default();
    }
    highlight_context(target)
        .and_then(|context| {
            context
                .plan
                .query
                .highlights(text, find::HIGHLIGHT_LIMIT, &|| context.current())
        })
        .map_or_else(Marks::default, |found| found.ranges.into())
}

/// The loaded window as places in the conversation, and the place of each
/// item it draws.
fn find_places(runtime: &Runtime) -> (whole::Window, HashMap<String, u64>) {
    let items = raw_items(runtime);
    let (before, starts, window) = if runtime.selected_subagent.is_some() {
        (0, (0..items.len()).collect::<Vec<_>>(), None)
    } else {
        let history = runtime.snapshot.history;
        (
            history.before,
            runtime.window_items().collect(),
            Some(history),
        )
    };
    let mut places = HashMap::with_capacity(items.len());
    for (offset, row) in starts.iter().enumerate() {
        places
            .entry(canonical(&items[*row].id))
            .or_insert(before + offset as u64);
    }
    // What no row draws is no match either.
    let mut drawn: HashSet<&str> = raw_groups(runtime)
        .iter()
        .flat_map(|(_, group)| group)
        .filter_map(|(index, _)| items.get(*index))
        .map(|item| canonical(&item.id))
        .collect();
    if runtime.selected_subagent.is_none() {
        drawn.extend(
            runtime
                .reports
                .values()
                .filter_map(|(_, report)| items.get(*report))
                .map(|item| canonical(&item.id)),
        );
    }
    let places = places
        .into_iter()
        .filter(|(item, _)| drawn.contains(item))
        .map(|(item, at)| (item.to_owned(), at))
        .collect();
    let window = whole::Window {
        items: before..before + starts.len() as u64,
        newest: window.is_none_or(|history| history.after == 0),
        oldest: window.is_none_or(|history| history.earlier() == 0)
            && (runtime.selected_subagent.is_some() || !runtime.snapshot.has_earlier),
    };
    (window, places)
}

/// The place in the conversation of every loaded item that is drawn.
pub(super) fn loaded_places(runtime: &Runtime) -> HashMap<String, u64> {
    find_places(runtime).1
}

/// The group that draws `item`, if the window holds it: of several rows that
/// share its ID, the one the search found something in.
fn group_of(runtime: &Runtime, item: &str) -> Option<String> {
    let holder = report_holder(runtime, item);
    let shown_in = holder.as_deref().unwrap_or(item);
    let items = raw_items(runtime);
    let mut keys: Vec<String> = raw_groups(runtime)
        .into_iter()
        .filter(|(_, group)| {
            group.iter().any(|(index, _)| {
                items
                    .get(*index)
                    .is_some_and(|shown| canonical(&shown.id) == shown_in)
            })
        })
        .map(|(key, _)| key)
        .collect();
    let found = keys
        .iter()
        .position(|key| !runtime.current_plans(key, item).0.is_empty())
        .unwrap_or(0);
    (found < keys.len()).then(|| keys.swap_remove(found))
}

fn current_groups(runtime: &Runtime) -> indexmap::IndexSet<String> {
    let Some(accepted) = &runtime.find_navigation.raw.accepted else {
        return indexmap::IndexSet::new();
    };
    let Some(stamp) = &runtime.find_navigation.raw.stamp else {
        return indexmap::IndexSet::new();
    };
    // Keyed once, so matching every stamped group stays linear. The first
    // group under a key wins, as a search from the front would find it.
    let mut accepted_groups = HashMap::with_capacity(accepted.groups.len());
    for (group, plans) in &accepted.groups {
        accepted_groups.entry(group.as_str()).or_insert(plans);
    }
    stamp
        .groups
        .iter()
        .filter(|(key, sources)| {
            accepted_groups.get(key.as_str()).is_some_and(|plans| {
                plans.iter().any(|plan| {
                    sources
                        .iter()
                        .any(|(source, _)| source.0.ptr_eq(&plan.source))
                })
            })
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Whether the current stamp holds the source of `plan` in a group under
/// `key`.
fn plan_in_group(runtime: &Runtime, key: &str, plan: &ItemPlan) -> bool {
    let stamp = runtime.find_navigation.raw.stamp.as_ref();
    stamp
        .into_iter()
        .flat_map(|stamp| stamp.groups.iter())
        .filter(|(group, _)| group == key)
        .flat_map(|(_, sources)| sources.iter())
        .any(|(source, _)| source.0.ptr_eq(&plan.source))
}

struct MetadataBudget {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    // The release count of the permit's own capacity, wherever this drops.
    epoch: &'static AtomicU64,
}
impl Drop for MetadataBudget {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.epoch.fetch_add(1, Ordering::AcqRel);
        available().send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests;

/// Drive catalog preparation and keep the worker's Find reply for the test
/// to deliver through the same handler (possibly after another publication).
#[cfg(test)]
pub(super) fn finish_indexing_for_test(app: &mut Cagents, mut task: Task<Message>) -> Action {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for _ in 0..64 {
        let reply = executor.block_on(async {
            let mut stream =
                iced::runtime::task::into_stream(task).expect("actual admitted completion task");
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                        reply @ (Action::SelectionPrepared(..)
                        | Action::FindResume(..)
                        | Action::FindIndexed(..)
                        | Action::FindHighlighted(..)),
                    ))) = effect
                    {
                        return reply;
                    }
                }
                panic!("admitted Catalog/Highlight returns its typed completion");
            })
            .await
            .unwrap()
        });
        match reply {
            Action::SelectionPrepared(target, _) => {
                // The test may have dropped the resume that was on its way.
                if let Some(pending) = app
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.find_navigation.pending.as_mut())
                {
                    pending.resume = None;
                }
                task = app.handle_chat_ui(reply)
            }
            Action::FindResume(..) => task = app.handle_chat_ui(reply),
            reply => return reply,
        }
    }
    panic!("catalog and Find workers did not settle");
}

#[cfg(test)]
pub(super) fn find_for_test(app: &mut Cagents, target: Target, query: String) -> Task<Message> {
    let empty = query.is_empty();
    let task = app.handle_chat_ui(Action::Find(target, query));
    if empty {
        return task;
    }
    finish_raw_find_for_test(app, target, task)
}

/// Presses Enter once `query` is typed, before the window is searched for it.
#[cfg(test)]
pub(super) fn enter_early_for_test(app: &mut Cagents, target: Target, query: &str) {
    let typed = app.handle_chat_ui(Action::Find(target, query.to_owned()));
    let entered = app.handle_chat_ui(Action::FindEnter(target));
    drop(finish_raw_find_for_test(
        app,
        target,
        Task::batch([typed, entered]),
    ));
}

/// Opens Find with what was last searched for, and searches for it.
#[cfg(test)]
pub(super) fn open_for_test(app: &mut Cagents, target: Target) -> Task<Message> {
    let task = app.open_find(target);
    finish_raw_find_for_test(app, target, task)
}

/// Has the row the reader came to searched, as before they press again, and
/// one match in it. One that was searched stays as it is.
#[cfg(test)]
pub(super) fn row_searched_for_test(app: &mut Cagents, target: Target) {
    let navigation = &mut app.chat_runtime_mut(target).unwrap().find_navigation;
    if !matches!(navigation.within, Within::At(_)) {
        navigation.row_searched(None, None, false);
    }
}

/// Steps as the reader would, from the end where no screen says where they are.
#[cfg(test)]
pub(super) fn step_for_test(app: &mut Cagents, target: Target, forward: bool) -> Task<Message> {
    row_searched_for_test(app, target);
    let task = app.handle_chat_ui(Action::FindNext(target, forward));
    let asks = app
        .chat_runtime_mut(target)
        .is_some_and(|runtime| runtime.find_navigation.whole.needs_origin());
    if asks {
        app.handle_chat_ui(Action::FindFrom(target, None))
    } else {
        task
    }
}

#[cfg(test)]
pub(super) fn query_epoch_for_test(runtime: &Runtime) -> u64 {
    runtime.find_navigation.search.load(Ordering::Acquire)
}
/// Whether Find is going to the match in `item`.
#[cfg(test)]
pub(super) fn lands_on_for_test(runtime: &Runtime, item: &str) -> bool {
    let pending = runtime.find_navigation.pending.as_ref();
    pending.is_some_and(|pending| pending.item == item)
}

/// Settle the accepted current query after a publication/context change. Do
/// not issue another Find action: query identity and disclosure ownership stay
/// those of the real user request being refreshed.
#[cfg(test)]
pub(super) fn settle_current_find_for_test(app: &mut Cagents, target: Target) -> Task<Message> {
    let task = app.resume_current_find(target, false);
    finish_raw_find_for_test(app, target, task)
}

#[cfg(test)]
fn finish_raw_find_for_test(
    app: &mut Cagents,
    target: Target,
    mut task: Task<Message>,
) -> Task<Message> {
    use iced::futures::StreamExt;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for _ in 0..64 {
        if app
            .chat_runtime_mut(target)
            .is_some_and(|runtime| runtime.find_navigation.raw.complete)
        {
            // No screen says where the reader is, so they are at the end.
            if app
                .chat_runtime_mut(target)
                .is_some_and(|runtime| runtime.find_navigation.whole.needs_origin())
            {
                return app.handle_chat_ui(Action::FindFrom(target, None));
            }
            return task;
        }
        let next = executor
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut stream = iced::runtime::task::into_stream(task)?;
                    while let Some(effect) = stream.next().await {
                        if let iced::runtime::Action::Output(cosmic::Action::App(
                            Message::ChatUi(
                                action @ (Action::FindResume(..) | Action::FindGroups(..)),
                            ),
                        )) = effect
                        {
                            return Some(action);
                        }
                    }
                    None
                })
                .await
                .expect("real bounded Find group worker completes")
            })
            // One refused the slot goes on once it is free.
            .unwrap_or_else(|| {
                preparation::retirement_barrier();
                Action::FindAvailable
            });
        task = app.handle_chat_ui(next);
    }
    panic!("Find group preparation did not settle")
}

// Find's metadata allowance, and how many times any of it has been released:
// a search deferred for pressure retries only after a release.
#[derive(Clone)]
struct MetadataCapacity {
    permits: Arc<tokio::sync::Semaphore>,
    epoch: &'static AtomicU64,
}
application_atomic!(fn metadata_releases() -> AtomicU64);
fn metadata_epoch() -> u64 {
    metadata_releases().load(Ordering::Acquire)
}
fn metadata_capacity() -> MetadataCapacity {
    MetadataCapacity {
        permits: application_capacity!(32 * 1024 * 1024),
        epoch: metadata_releases(),
    }
}
impl Runtime {
    fn fail_find(&mut self, failure: RawFailure) {
        self.find_navigation.raw.failed = Some(failure);
        self.find_navigation.raw.complete = false;
        self.find_navigation.raw.accepted = None;
        self.find_navigation.raw.highlight_context = None;
        HIGHLIGHTS.with(|contexts| {
            contexts.borrow_mut().remove(&self.target);
        });
        self.find_navigation.cancel_navigation();
        self.find_navigation.whole.window_unsearched();
    }
    pub(super) fn find_error(&self) -> Option<&'static str> {
        match self.find_navigation.raw.failed {
            Some(RawFailure::TooLarge) => {
                Some("Search is too large to finish. Try a shorter query or a smaller chat.")
            }
            Some(RawFailure::Worker) => Some("Search could not finish. Retry search."),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn find_searching(&self) -> bool {
        self.find.as_ref().is_some_and(|query| !query.is_empty())
            && !self.find_navigation.raw.complete
            && self.find_error().is_none()
    }
}

/// Rendering transports only a body-free accepted-context revision. Actual query text and
/// matching authority stay in the admitted shared Pattern context.
pub(super) fn render_revision(target: Target) -> u64 {
    highlight_context(target).map_or(0, |context| context.render_revision)
}
impl State {
    pub(super) fn search_epoch(&self) -> u64 {
        self.search.load(Ordering::Acquire)
    }
}
