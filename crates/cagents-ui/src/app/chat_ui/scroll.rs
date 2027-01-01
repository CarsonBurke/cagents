//! Layout-time anchoring around iced's native scrollable. Its own state remains
//! authoritative for wheel, thumb, keyboard and touch input.
mod block;
mod spot;
pub(super) mod ticks;
mod viewport;
pub(super) use block::{block, block_source};
pub(in crate::app) use spot::Spot;
pub(super) use viewport::{minimum_width, viewport};

use super::view::Scroll;
use super::*;
use crate::input_trace::Press;
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Id, Operation, Tree, operation, tree},
};
use iced::{Event, Rectangle, Size, Vector};
use std::{cell::Cell, rc::Rc};

/// `anchors` names direct children of the transcript column. Only their bounds
/// and stable identities are retained; the transcript's layout tree is not.
#[cfg(test)]
pub(super) fn transcript<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<&'a str>,
    anchors: Vec<(usize, &'a str)>,
    follow_end: bool,
    items: Vec<(Id, &'a str)>,
) -> Element<'a, Message> {
    transcript_impl(
        content.into(),
        target,
        subagent.map(Cow::Borrowed),
        anchors
            .into_iter()
            .map(|(index, id)| (index, Cow::Borrowed(id)))
            .collect(),
        follow_end,
        Rc::new(Aliases::new(items)),
        None,
        Memory::default(),
        false,
        HashSet::new(),
        None,
        History::default(),
    )
}

pub(super) type Observations = Rc<std::cell::RefCell<HashMap<Option<String>, Scroll>>>;

/// Persist only reader geometry and stable row IDs across native tree eviction.
/// No source text, widgets, fonts or shaped paragraphs are retained here.
#[derive(Clone, Default)]
pub(super) struct Memory(
    Rc<std::cell::RefCell<Anchor>>,
    Rc<std::cell::RefCell<block::Positions>>,
    Rc<std::cell::RefCell<ticks::Ticks>>,
    Rc<std::cell::RefCell<Option<spot::Watch>>>,
);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edge {
    Start,
    End,
    Latest,
}

// One accepted main-history fetch may outlive the reader intent that asked
// for it. Keep its source epoch, never its old source or native widgets.
#[derive(Clone, Copy)]
struct PreserveRefresh {
    request: u64,
    generation: u64,
    source: u64,
    arrived: bool,
    latest: bool,
}

#[cfg(test)]
thread_local! {
    static ANCHORED_BOUNDS_SCANS: Cell<usize> = const { Cell::new(0) };
    static ANCHORED_LAYOUTS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(super) fn anchored_bounds_scans() -> usize {
    ANCHORED_BOUNDS_SCANS.with(Cell::get)
}

#[cfg(test)]
pub(super) fn anchored_layouts() -> usize {
    ANCHORED_LAYOUTS.with(Cell::get)
}

struct SteadyLayout {
    aliases: std::rc::Weak<Aliases>,
    subagent: Option<String>,
    content_bounds: Rectangle,
    top: Option<f32>,
    restoration_pending: bool,
}

struct ReaderState {
    memory: Memory,
    restore: bool,
    revealing: bool,
    needs_layout: bool,
    /// The page whose space was last said to be on screen, and of which
    /// window.
    unfilled: Option<(view::HistoryLayout, view::Page)>,
    steady: Option<SteadyLayout>,
    /// When a frame first drew nothing in the transcript's place, and whether
    /// it has waited [`LOADING_LABEL_DELAY`] since and says it is loading.
    waiting: Option<iced::time::Instant>,
    says_loading: bool,
    a11y_id: Id,
    ticks: std::cell::RefCell<ticks::Drawn>,
    has_horizontal: bool,
    last_viewport_size: Option<Size>,
}

/// How long a conversation being prepared stays blank before it says so. It
/// is usually ready well within this, and a label replaced by the
/// conversation a few frames later reads as a flicker.
pub(super) const LOADING_LABEL_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// What a conversation says in its place until the messages the reader will
/// see first can be drawn together.
pub(super) const LOADING_LABEL: &str = "Loading chat…";

impl Memory {
    /// Monotonic revision bumped whenever external model code mutates scroll
    /// intent (`request_edge`, `land`, `preserve_refresh`, `latest_source`,
    /// `clear`, `move_child`, etc.), so a retained transcript subtree knows to
    /// re-run `Anchored::layout`.
    pub(super) fn revision(&self) -> u64 {
        self.0.borrow().revision
    }
    pub(super) fn edge(&self, subagent: Option<&str>) -> Option<Edge> {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|context| context.subagent.as_deref() == subagent)
            .and_then(|context| context.edge)
    }
    pub(super) fn request_edge(&self, subagent: Option<&str>, edge: Edge) {
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        anchor.returning = None;
        let index = anchor.context_index(subagent);
        anchor.clock += 1;
        anchor.contexts[index].used = anchor.clock;
        anchor.contexts[index].edge = Some(edge);
        anchor.contexts[index].pending_wheel = None;
        anchor.contexts[index].catches_up = false;
    }
    /// Clear a deferred Main wheel before a different reader action owns it.
    pub(super) fn cancel_history_wheel(&self) {
        let mut anchor = self.0.borrow_mut();
        if let Some(main) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none())
            && main.pending_wheel.take().is_some()
        {
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    /// Have the conversation's item at `index` start `at` below the
    /// viewport's top once a window holding it is laid out. Moving to history
    /// that is not loaded replaces every row, so no row survives to anchor the
    /// reader: this is the place they asked for instead.
    pub(super) fn land(&self, index: u64, at: f32) {
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        anchor.landing = Some(Landing { index, at });
        if let Some(main) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none())
        {
            main.catches_up = false;
        }
        // Only a window asked for to bring them back does so.
        anchor.returning = anchor.returning.take().filter(|reading| {
            reading
                .item
                .as_ref()
                .is_some_and(|item| item.index == index)
        });
    }
    /// Forget where the reader asked to land: they are back in loaded rows.
    pub(super) fn cancel_landing(&self) {
        let mut anchor = self.0.borrow_mut();
        if anchor.landing.take().is_some() {
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    /// The conversation index the reader is waiting to land on.
    pub(super) fn landing(&self) -> Option<u64> {
        self.0.borrow().landing.map(|landing| landing.index)
    }
    /// Where the reader is in `subagent`'s transcript, once it was laid out,
    /// or the place in it they are on the way to.
    pub(super) fn reading(&self, subagent: Option<&str>) -> Option<Reading> {
        let anchor = self.0.borrow();
        let bound = anchor.returning.as_ref();
        if let Some(bound) = bound.filter(|bound| bound.subagent() == subagent) {
            return Some(bound.clone());
        }
        let context = anchor
            .contexts
            .iter()
            .find(|context| context.subagent.as_deref() == subagent)?;
        let (geometry, top) = context.geometry.zip(context.top)?;
        let at_end = context.at_end(geometry, top);
        // Space for unloaded history, or rows not measured since they moved,
        // say nothing of where they are. What was nearest does.
        let mut rows: Vec<_> = context.shown_rows().cloned().collect();
        if !rows.iter().any(Row::names_item) {
            rows.extend(context.nearest_row().cloned());
        }
        Some(Reading {
            subagent: context.subagent.clone(),
            geometry,
            top,
            rows,
            spaced: context.spaced && !context.rows.is_empty(),
            covered: context.covered,
            at_end,
            item: None,
            awaits: None,
        })
    }
    /// Bring the reader back to where `reading` was, once the rows they saw
    /// are laid out.
    pub(super) fn go_back(&self, reading: Reading) {
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        anchor.landing = None;
        if let Some(context) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent == reading.subagent)
        {
            context.goes_elsewhere();
            context.pending_wheel = None;
        }
        anchor.returning = Some(reading);
    }
    /// Bring the main transcript's reader to its loaded row `id`, `at` below
    /// the viewport's top.
    pub(super) fn go_to(&self, id: &str, at: f32) {
        let Some(mut reading) = self.reading(None) else {
            return;
        };
        // One near the end may never come to its place, unlike one that was
        // read there, so nothing is said to come after it.
        let top = reading.geometry.travel();
        reading.top = top;
        reading.at_end = false;
        reading.item = None;
        reading.awaits = None;
        reading.rows = vec![Row {
            id: id.to_owned(),
            bounds: Rectangle::new(iced::Point::new(0.0, top + at), Size::new(1.0, 1.0)),
            placeholder: false,
        }];
        self.go_back(reading);
    }
    /// How far below the viewport's top the rows are that the main
    /// transcript's reader is on the way to, if they are.
    pub(super) fn bound_for(&self) -> Option<HashMap<String, f32>> {
        let anchor = self.0.borrow();
        let bound = anchor.returning.as_ref();
        let bound = bound.filter(|bound| bound.subagent().is_none())?;
        Some(bound.rows().map(|(id, at)| (id.to_owned(), at)).collect())
    }
    /// Takes that the loaded window has `before` items ahead of it, and
    /// whether another is on its way. The reader is let go at the place they
    /// were brought back to once none can take them from it.
    pub(super) fn window_came(&self, before: u64, moves: bool) {
        let mut anchor = self.0.borrow_mut();
        let Some(bound) = &mut anchor.returning else {
            return;
        };
        let Some(awaited) = &mut bound.awaits else {
            return;
        };
        awaited.came |= awaited.before != before;
        if awaited.came && !moves {
            bound.awaits = None;
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    /// Whether a window asked for before the reader was to go back is still to
    /// arrive, or the one that brings them back after it.
    pub(super) fn awaits_window(&self) -> bool {
        (self.0.borrow().returning.as_ref()).is_some_and(|bound| bound.awaits.is_some())
    }
    /// The transcript is out of sight, where it doesn't hear the primary
    /// button go up.
    pub(super) fn let_go(&self) {
        self.0.borrow_mut().held = None;
    }
    /// The transcript is on screen again, so what is there is to be told anew:
    /// nothing went on with it while it wasn't, and its widgets may have been
    /// kept.
    pub(super) fn shown_again(&self) {
        self.0.borrow_mut().untold = true;
    }
    /// The window asked for before the reader was to go back doesn't come.
    pub(super) fn no_window_comes(&self) {
        let mut anchor = self.0.borrow_mut();
        let awaited = (anchor.returning.as_mut()).and_then(|bound| bound.awaits.take());
        if awaited.is_some() {
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    /// The window that was to bring the reader back doesn't come.
    pub(super) fn give_up_return(&self) {
        let mut anchor = self.0.borrow_mut();
        anchor.returning.take_if(|bound| bound.item.is_some());
    }
    /// Whether the main transcript's reader is as far as it goes toward
    /// `edge`, and on the way to nowhere else.
    pub(super) fn at_edge(&self, edge: Edge) -> bool {
        self.bound_for().is_none()
            && self.reading(None).is_some_and(|reading| match edge {
                Edge::Start => reading.top <= 1.0,
                // Not whether they follow it: more can come after what is loaded.
                Edge::End | Edge::Latest => reading.geometry.travel() - reading.top <= 1.0,
            })
    }
    /// How far below the viewport's top each row of the main transcript was
    /// last laid out.
    pub(super) fn offsets(&self) -> HashMap<String, f32> {
        let anchor = self.0.borrow();
        anchor
            .contexts
            .iter()
            .find(|context| context.subagent.is_none())
            .and_then(|context| Some((context, context.top?)))
            .map(|(context, top)| {
                context
                    .rows
                    .iter()
                    .map(|row| (row.id.clone(), row.bounds.y - top))
                    .collect()
            })
            .unwrap_or_default()
    }
    /// The conversation's item the reader is on the way back to, and how far
    /// below the viewport's top it was.
    pub(super) fn returning(&self) -> Option<(u64, f32)> {
        let anchor = self.0.borrow();
        let item = anchor.returning.as_ref()?.item.as_ref()?;
        Some((item.index, item.at))
    }
    /// Moves the item the reader is on the way back to by as many as arrived
    /// before it, which the loaded items' `places` tell.
    pub(super) fn place_returning(&self, places: &HashMap<String, u64>) {
        let mut anchor = self.0.borrow_mut();
        let Some(item) = (anchor.returning.as_mut()).and_then(|reading| reading.item.as_mut())
        else {
            return;
        };
        item.move_along(places);
    }
    /// Let the main transcript's reader go from `edge`, if they are held
    /// there.
    pub(super) fn release(&self, edge: Edge) {
        let mut anchor = self.0.borrow_mut();
        if let Some(context) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none() && context.edge == Some(edge))
        {
            context.edge = None;
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    pub(super) fn preserve_refresh(&self, request: u64, generation: u64) {
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        let index = anchor.context_index(None);
        anchor.contexts[index].preserve = Some(PreserveRefresh {
            request,
            generation,
            source: generation,
            arrived: false,
            latest: false,
        });
    }
    pub(super) fn latest_source(
        &self,
        expected: Option<u64>,
        generation: u64,
        has_later: bool,
        loading: bool,
    ) {
        let mut anchor = self.0.borrow_mut();
        if let Some(context) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none())
            && let Some(preserve) = &mut context.preserve
            && expected.is_none_or(|expected| expected == preserve.generation)
            && generation > preserve.source
        {
            preserve.source = generation;
            preserve.arrived = true;
            preserve.latest = !has_later && !loading;
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    pub(super) fn cancel_preserve(&self, request: u64) {
        let mut anchor = self.0.borrow_mut();
        if let Some(context) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none())
            && context
                .preserve
                .is_some_and(|preserve| preserve.request == request)
        {
            context.preserve = None;
            context.catches_up = false;
            anchor.revision = anchor.revision.wrapping_add(1);
        }
    }
    /// Whether where the reader comes to be depends on which of the rows are
    /// still being prepared.
    pub(super) fn awaits_rows(&self, subagent: Option<&str>) -> bool {
        let anchor = self.0.borrow();
        let bound = anchor.returning.as_ref();
        bound.is_some_and(|bound| bound.subagent() == subagent) || self.preserve_arrived(subagent)
    }
    pub(super) fn preserve_arrived(&self, subagent: Option<&str>) -> bool {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|context| context.subagent.as_deref() == subagent)
            .is_some_and(|context| context.preserve.is_some_and(|preserve| preserve.arrived))
    }
    pub fn clear(&self) {
        let next = self.0.borrow().revision.wrapping_add(1);
        *self.0.borrow_mut() = Anchor {
            revision: next,
            ..Anchor::default()
        };
        *self.1.borrow_mut() = block::Positions::default();
    }
    pub(super) fn move_child(&self, from: &str, into: &str) {
        let mut state = self.0.borrow_mut();
        state.revision = state.revision.wrapping_add(1);
        let active = state
            .active
            .and_then(|index| state.contexts.get(index))
            .map(|context| context.subagent.clone());
        state.contexts.retain_mut(|context| {
            if context.subagent.as_deref() == Some(into) {
                return false;
            }
            if context.subagent.as_deref() == Some(from) {
                context.subagent = Some(into.to_owned());
            }
            true
        });
        // Layout must restore the renamed anchor before accepting geometry
        // from the native scrollable under its new scope.
        let moved = |id: Option<&str>| id == Some(from) || id == Some(into);
        state.active = active.filter(|id| !moved(id.as_deref())).and_then(|id| {
            state
                .contexts
                .iter()
                .position(|context| context.subagent == id)
        });
        if state
            .reported
            .as_ref()
            .is_some_and(|report| moved(report.subagent.as_deref()))
        {
            state.reported = None;
        }
        let mut positions = self.1.borrow_mut();
        positions
            .entries
            .retain(|(id, _), _| id.as_deref() != Some(into));
        let moved: Vec<_> = positions
            .entries
            .extract_if(|(id, _), _| id.as_deref() == Some(from))
            .map(|((_, block), saved)| ((Some(into.to_owned()), block), saved))
            .collect();
        positions.entries.extend(moved);
    }
    pub fn retain_children(&self, children: &[chat::Subagent]) {
        let mut state = self.0.borrow_mut();
        let active = state
            .active
            .and_then(|index| state.contexts.get(index))
            .map(|context| context.subagent.clone());
        state.contexts.retain(|context| {
            context
                .subagent
                .as_ref()
                .is_none_or(|id| children.iter().any(|child| &child.id == id))
        });
        state.active = active.and_then(|active| {
            state
                .contexts
                .iter()
                .position(|context| context.subagent == active)
        });
        self.1.borrow_mut().entries.retain(|(context, _), _| {
            context
                .as_ref()
                .is_none_or(|id| children.iter().any(|child| &child.id == id))
        });
        if state.reported.as_ref().is_some_and(|report| {
            report
                .subagent
                .as_ref()
                .is_some_and(|id| !children.iter().any(|child| &child.id == id))
        }) {
            state.reported = None;
        }
    }
    pub fn reader_width_for(
        &self,
        context: Option<&str>,
        identity: u64,
        source: &super::reader_source::Source,
    ) -> f32 {
        self.1
            .borrow()
            .entries
            .get(&(context.map(str::to_owned), identity))
            .filter(|saved| {
                saved
                    .source
                    .is_some_and(|proof| source.accepts(proof.digest))
            })
            .map_or(0.0, |saved| saved.content_width)
            .max(0.0)
    }
    pub(super) fn reader_proofs(
        &self,
        context: Option<&str>,
    ) -> Arc<HashMap<u64, reader_source::Proof>> {
        Arc::new(
            self.1
                .borrow()
                .entries
                .iter()
                .filter(|((saved_context, _), _)| saved_context.as_deref() == context)
                .filter_map(|((_, identity), saved)| saved.source.map(|proof| (*identity, proof)))
                .collect(),
        )
    }
    /// Advance only the exact bookmark that the worker verified. This changes
    /// no geometry, retains no bodies, and cannot bless another logical reader.
    pub(super) fn verified_readers(
        &self,
        context: Option<&str>,
        proofs: HashMap<u64, (reader_source::Proof, reader_source::Proof)>,
    ) {
        let mut positions = self.1.borrow_mut();
        for (identity, (current, previous)) in proofs {
            if let Some(saved) = positions
                .entries
                .get_mut(&(context.map(str::to_owned), identity))
                && saved.source == Some(previous)
            {
                saved.source = Some(current);
            }
        }
    }
    /// Whether no message of `context` was ever laid out for the reader, so
    /// what they see first is still to be decided.
    pub(super) fn unread(&self, context: Option<&str>) -> bool {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|saved| saved.subagent.as_deref() == context)
            .is_none_or(|saved| !saved.read)
    }

    /// Only cold sources intersecting the saved reading window can delay its
    /// restoration. An unrelated newly preparing tail must not hold it hostage.
    pub(super) fn restoration_pending(
        &self,
        context: Option<&str>,
        evicted: bool,
        mut pending: impl FnMut(&str) -> bool,
    ) -> bool {
        let anchor = self.0.borrow();
        let Some(saved) = anchor
            .contexts
            .iter()
            .find(|saved| saved.subagent.as_deref() == context)
        else {
            return false;
        };
        if evicted && (saved.geometry.is_some() || saved.edge.is_some()) {
            return true;
        }
        saved.shown_rows().any(|row| pending(&row.id))
    }

    /// Whether the reader is at the end of the main transcript, which they
    /// then follow as it grows, or has yet to be shown it.
    pub(super) fn follows_end(&self) -> bool {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|context| context.subagent.is_none())
            .and_then(|context| Some(context.at_end(context.geometry?, context.top?)))
            .unwrap_or(true)
    }

    /// Where [`Context::rest`] left the reader of the main transcript, while
    /// they haven't moved from there.
    pub(super) fn resting(&self) -> Option<Rested> {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|context| context.subagent.is_none())
            .and_then(Context::resting)
            .cloned()
    }
    /// The conversation goes out of the reader's sight as `seen` says it is,
    /// or with `None` they see it as it is now. One that goes again before it
    /// could show them anything is still as they saw it last.
    pub(super) fn look_away(&self, seen: Option<Seen>) {
        let away = &mut self.0.borrow_mut().away;
        if seen.is_none() || away.is_none() {
            *away = seen;
        }
    }

    /// How far the conversation had come when the reader last saw it, until
    /// they see it as it is.
    pub(super) fn away(&self) -> Option<Seen> {
        self.0.borrow().away.clone()
    }

    /// Take a reader who rests, and was away while the agent went on, along
    /// to its newest message once the window holds it.
    pub(super) fn catch_up(&self) {
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        if let Some(main) = anchor
            .contexts
            .iter_mut()
            .find(|context| context.subagent.is_none())
        {
            main.rested = None;
            main.catches_up = true;
        }
    }

    /// Whether the reader is still to be taken along by [`Self::catch_up`]:
    /// going anywhere themselves ends it.
    pub(super) fn catching_up(&self) -> bool {
        self.0
            .borrow()
            .contexts
            .iter()
            .any(|context| context.subagent.is_none() && context.catches_up)
    }

    /// The rows in `context`'s viewport as it was last laid out: those the
    /// reader sees, or that a returning reader sees first. There are none
    /// before a first layout.
    pub(super) fn reading_rows(&self, context: Option<&str>) -> std::collections::HashSet<String> {
        self.0
            .borrow()
            .contexts
            .iter()
            .find(|saved| saved.subagent.as_deref() == context)
            .map(|saved| saved.shown_rows().map(|row| row.id.clone()).collect())
            .unwrap_or_default()
    }

    /// Whether the main transcript's reader is on the way to row `id` alone.
    #[cfg(test)]
    pub(super) fn goes_to(&self, id: &str) -> bool {
        (self.0.borrow().returning.as_ref())
            .is_some_and(|reading| reading.rows.len() == 1 && reading.rows[0].id == id)
    }

    /// A reader left `context` with `rows` stacked in its viewport.
    #[cfg(test)]
    pub(super) fn save_window(&self, context: Option<&str>, rows: &[&str]) {
        self.save_window_down(context, rows, 0.0);
    }

    /// The same, `top` down the transcript.
    #[cfg(test)]
    pub(super) fn save_window_down(&self, context: Option<&str>, rows: &[&str], top: f32) {
        const HEIGHT: f32 = 100.0;
        let mut anchor = self.0.borrow_mut();
        anchor.revision = anchor.revision.wrapping_add(1);
        let index = anchor.context_index(context);
        let saved = &mut anchor.contexts[index];
        saved.geometry = Some(Geometry {
            viewport: Size::new(720.0, HEIGHT * rows.len() as f32),
            content: Size::new(720.0, HEIGHT * (rows.len() + 10) as f32),
        });
        saved.top = Some(top);
        saved.read = true;
        saved.rows = rows
            .iter()
            .enumerate()
            .map(|(index, id)| Row {
                id: (*id).to_owned(),
                bounds: Rectangle::new(
                    iced::Point::new(0.0, top + HEIGHT * index as f32),
                    Size::new(720.0, HEIGHT),
                ),
                placeholder: false,
            })
            .collect();
    }

    /// The main transcript's reader moves `by` while its rows are prepared.
    #[cfg(test)]
    pub(super) fn pass_unprepared(&self, by: f32) {
        let mut anchor = self.0.borrow_mut();
        let index = anchor.context_index(None);
        let context = &mut anchor.contexts[index];
        let (geometry, top) = context.geometry.zip(context.top).unwrap();
        context.pass_unprepared(geometry, top + by, by);
    }

    /// Where each item the reader sees in `context` is, from the viewport's
    /// top, and how tall its row is.
    #[cfg(test)]
    pub(super) fn places(&self, context: Option<&str>) -> Vec<(String, f32, f32)> {
        let anchor = self.0.borrow();
        let Some(saved) = anchor
            .contexts
            .iter()
            .find(|saved| saved.subagent.as_deref() == context)
        else {
            return Vec::new();
        };
        let top = saved.top.unwrap_or_default();
        saved
            .shown_rows()
            .filter(|row| !row.placeholder && !row.id.starts_with("virtual-chunk-"))
            .map(|row| (row.id.clone(), row.bounds.y - top, row.bounds.height))
            .collect()
    }

    #[cfg(test)]
    pub fn retained_rows(&self) -> usize {
        self.0
            .borrow()
            .contexts
            .iter()
            .map(|context| context.rows.len())
            .sum()
    }
}

#[cfg(test)]
pub(super) fn transcript_observed<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<&'a str>,
    anchors: Vec<(usize, &'a str)>,
    follow_end: bool,
    items: Vec<(Id, &'a str)>,
    observations: Observations,
    memory: Memory,
    restoration_pending: bool,
    preparing: HashSet<&'a str>,
    find_intent: Option<find_navigation::Intent>,
    history: History<'a>,
) -> Element<'a, Message> {
    transcript_observed_with_aliases(
        content,
        target,
        subagent.map(Cow::Borrowed),
        anchors
            .into_iter()
            .map(|(index, id)| (index, Cow::Borrowed(id)))
            .collect(),
        follow_end,
        Rc::new(Aliases::new(items)),
        observations,
        memory,
        restoration_pending,
        preparing.into_iter().map(Cow::Borrowed).collect(),
        find_intent,
        history,
    )
}

pub(super) fn transcript_observed_with_aliases<'a>(
    content: impl Into<Element<'a, Message>>,
    target: Target,
    subagent: Option<Cow<'a, str>>,
    anchors: Vec<(usize, Cow<'a, str>)>,
    follow_end: bool,
    items: Rc<Aliases>,
    observations: Observations,
    memory: Memory,
    restoration_pending: bool,
    preparing: HashSet<Cow<'a, str>>,
    find_intent: Option<find_navigation::Intent>,
    history: History<'a>,
) -> Element<'a, Message> {
    transcript_impl(
        content.into(),
        target,
        subagent,
        anchors,
        follow_end,
        items,
        Some(observations),
        memory,
        restoration_pending,
        preparing,
        find_intent,
        history,
    )
}

/// The history around the loaded window that the transcript stands in for.
#[derive(Clone, Default)]
pub(super) struct History<'a> {
    /// Whether there is history before and after the loaded window.
    pub pages: Pages,
    /// The item a page slides the window around.
    pub pivot: Option<Pivot>,
    /// The space standing for history before and after the window.
    pub unloaded: view::Unloaded,
    /// The loaded item the reader asked to land on, see [`Memory::land`].
    pub landing: Option<Cow<'a, str>>,
    /// The message the agent has said last, where nothing follows it: a
    /// reader following the end stops at its first line once it is taller
    /// than the pane, see [`Context::rest`].
    pub answer: Option<Cow<'a, str>>,
    /// The main history window this viewport presents.
    pub window_layout: Option<view::HistoryLayout>,
    /// A reader's request to hold history can now resume on a new layout.
    pub awaiting_navigation: bool,
    /// How much of the pane's top a list over the transcript takes. The rows
    /// under it stay where they are on screen as it comes, grows and goes.
    pub covered: f32,
}

/// The item a page slides the window around, by its place among the
/// transcript's first `items` ids, which are its items in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pivot {
    pub index: usize,
    pub items: usize,
}

/// Which pages of history beyond the loaded window there are to fetch.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Pages {
    pub earlier: bool,
    pub later: bool,
}

fn transcript_impl<'a>(
    content: Element<'a, Message>,
    target: Target,
    subagent: Option<Cow<'a, str>>,
    anchors: Vec<(usize, Cow<'a, str>)>,
    follow_end: bool,
    items: Rc<Aliases>,
    observations: Option<Observations>,
    memory: Memory,
    restoration_pending: bool,
    preparing: HashSet<Cow<'a, str>>,
    find_intent: Option<find_navigation::Intent>,
    history: History<'a>,
) -> Element<'a, Message> {
    let captured = Rc::new(Cell::new(false));
    let content = widget::scrollable(Element::new(InputCapture {
        content,
        captured: captured.clone(),
    }))
    .direction(iced::widget::scrollable::Direction::Vertical(
        design::scrollbar(),
    ))
    .id(card_control_id(target.card, "chat-transcript"))
    .anchor_bottom()
    .height(Length::Fill)
    .width(Length::Fill);
    // The viewport ends in the open gap above the composer, and below the
    // title or the pane's top, so a line crossing either edge fades into the
    // pane rather than being sliced at a boundary nothing on screen draws.
    // The fade wraps the scrollable alone: the reader's anchoring sees the
    // scrollable's own layout through it.
    let content = crate::interaction::overflow_fade_y(content, design::base);
    Element::new(Anchored {
        content,
        captured: Some(captured),
        target: Some(target),
        subagent,
        anchors,
        follow_end,
        items,
        observations,
        memory,
        restoration_pending,
        preparing,
        find_intent,
        history,
    })
}

/// Tool output follows its live end while preserving an explicitly scrolled
/// reading position. It does not participate in transcript pagination.
pub(super) fn tool_output<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Anchored {
        content: content.into(),
        target: None,
        captured: None,
        subagent: None,
        anchors: Vec::new(),
        follow_end: true,
        items: Rc::default(),
        observations: None,
        memory: Memory::default(),
        restoration_pending: false,
        preparing: HashSet::new(),
        find_intent: None,
        history: History::default(),
    })
}

/// Measure a displayed message independently of its presentation group. A page
/// can keep an answer while evicting its prompt, changing the group's identity.
pub(super) fn item<'a>(id: &str, content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(content).id(item_id(id)).into()
}

pub(super) fn item_id(id: &str) -> Id {
    Id::new(format!("chat-scroll-item-{id}"))
}
#[derive(Clone, Copy, Hash)]
pub(super) enum ReaderAxis {
    Horizontal,
    Vertical,
}
pub(super) fn reader_key(logical: u64, axis: ReaderAxis) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut key = crate::fingerprint::hasher();
    ("reader-axis", logical, axis).hash(&mut key);
    key.finish()
}
pub(super) fn block_id(target: Target, context: Option<&str>, logical: u64) -> Id {
    use std::hash::{Hash, Hasher};
    let mut key = crate::fingerprint::hasher();
    (target.generation, context, logical).hash(&mut key);
    card_control_id(
        target.card,
        &format!("chat-block-scroll-{:016x}", key.finish()),
    )
}

pub(super) fn steps_id(id: &str) -> Id {
    Id::new(format!("chat-scroll-steps-{id}"))
}

/// One explicit Find navigation measurement. The caller accepts it only for
/// its current query/document/navigation generations, applies `offset`, waits
/// for the resulting layout, and retries until `exact` or its bounded limit.
/// Wheel/drag navigation must cancel that pending correction in the caller.
#[derive(Clone, Debug)]
pub struct LogicalLocation {
    pub offset: f32,
    pub exact: bool,
    pub stage: u8,
    /// Whether all of it is on screen already, so nothing has to move.
    in_view: bool,
    pub(super) shape_pending: Option<flow_layout::PendingGeometry>,
    horizontal: Vec<(Id, f32)>,
}

impl LogicalLocation {
    fn finite(&self) -> bool {
        self.offset.is_finite() && self.horizontal.iter().all(|(_, offset)| offset.is_finite())
    }
}
fn finite_bounds(bounds: Rectangle) -> bool {
    [bounds.x, bounds.y, bounds.width, bounds.height]
        .into_iter()
        .all(f32::is_finite)
}

/// The part of the content a transcript shows, less what fades at its edges.
fn in_sight(viewport: Rectangle, translation: Vector) -> std::ops::Range<f32> {
    let top = viewport.y + translation.y;
    top + crate::interaction::OVERFLOW_FADE
        ..top + viewport.height - crate::interaction::OVERFLOW_FADE
}

/// Widget operations visit every mounted card. Only descendants of the
/// requested transcript may supply geometry or receive reader corrections.
#[derive(Default)]
struct TranscriptScope {
    active: bool,
    enter: bool,
    authorized: bool,
}
impl TranscriptScope {
    fn authorize(&mut self, owner: Option<Target>, target: Target) {
        if !self.active {
            self.authorized = owner == Some(target);
        }
    }
    fn enter_root(&mut self) -> bool {
        if std::mem::take(&mut self.authorized) {
            self.enter = true;
            true
        } else {
            false
        }
    }
    fn begin(&mut self) -> bool {
        let before = self.active;
        self.active |= std::mem::take(&mut self.enter);
        before
    }
    fn restore(&mut self, before: bool) {
        self.active = before;
    }
}

struct LocateLogical {
    target: Target,
    scroll: Id,
    item: Id,
    identity: u64,
    byte: usize,
    content: Option<Rectangle>,
    viewport: Option<Rectangle>,
    sight: std::ops::Range<f32>,
    found: Option<(Rectangle, u8)>,
    frames: Vec<(Id, Rectangle, Rectangle)>,
    pending: Option<(Id, Rectangle, Rectangle)>,
    horizontal: Vec<(Id, f32)>,
    shape_pending: Option<flow_layout::PendingGeometry>,
    scope: TranscriptScope,
}
impl LocateLogical {
    fn candidate(&mut self, bounds: Rectangle, stage: u8) {
        if !finite_bounds(bounds) {
            return;
        }
        if self
            .found
            .as_ref()
            .is_none_or(|(_, previous)| stage >= *previous)
        {
            self.found = Some((bounds, stage));
            self.horizontal = self
                .frames
                .iter()
                .filter_map(|(id, viewport, content)| {
                    let travel = (content.width - viewport.width).max(0.0);
                    (travel > 0.5).then(|| {
                        (
                            id.clone(),
                            (bounds.x
                                - content.x
                                - (viewport.width - bounds.width.min(viewport.width)) / 2.0)
                                .clamp(0.0, travel),
                        )
                    })
                })
                .collect();
        }
    }
}
impl Operation<Option<LogicalLocation>> for LocateLogical {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Option<LogicalLocation>>)) {
        let before = self.scope.begin();
        let pushed = if let Some(frame) = self.pending.take() {
            self.frames.push(frame);
            true
        } else {
            false
        };
        visit(self);
        if pushed {
            self.frames.pop();
        }
        self.scope.restore(before);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        viewport: Rectangle,
        content: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        if id == Some(&self.scroll) && self.scope.enter_root() {
            self.content = Some(content);
            self.viewport = Some(viewport);
            self.sight = in_sight(viewport, translation);
        } else if self.scope.active
            && let Some(id) = id
        {
            self.pending = Some((id.clone(), viewport, content));
        }
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if self.scope.active && id == Some(&self.item) {
            self.candidate(bounds, 0);
        }
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(marker) = state.downcast_ref::<FindCorrection>() {
            self.scope.authorize(marker.target, self.target);
            return;
        }
        if !self.scope.active {
            return;
        }
        if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
            policy.wanted = Some(self.item.clone());
            return;
        }
        if let Some((bounds, stage)) =
            virtualized::logical_bounds(state, bounds, self.identity, self.byte)
        {
            self.candidate(bounds, stage);
        }
        if let Some(prose) = state.downcast_ref::<selectable_prose::State>() {
            self.shape_pending = prose
                .logical_geometry_pending(self.target, self.identity, self.byte)
                .or(self.shape_pending);
            if let Some(local) = prose.logical_byte_bounds(self.identity, self.byte) {
                self.candidate(
                    Rectangle {
                        x: bounds.x + local.x,
                        y: bounds.y + local.y,
                        ..local
                    },
                    3,
                );
            }
        }
    }
    fn finish(&self) -> operation::Outcome<Option<LogicalLocation>> {
        operation::Outcome::Some(self.content.zip(self.viewport).zip(self.found).and_then(
            |((content, viewport), (found, stage))| {
                if !finite_bounds(content) || !finite_bounds(viewport) {
                    return None;
                }
                let travel = (content.height - viewport.height).max(0.0);
                let from_top = (found.y - content.y - (viewport.height - found.height) / 2.0)
                    .clamp(0.0, travel);
                let location = LogicalLocation {
                    offset: travel - from_top,
                    exact: stage == 3 && self.shape_pending.is_none(),
                    stage,
                    in_view: found.y >= self.sight.start
                        && found.y + found.height <= self.sight.end,
                    shape_pending: self.shape_pending,
                    horizontal: self.horizontal.clone(),
                };
                location.finite().then_some(location)
            },
        ))
    }
}

pub(super) fn locate_logical(
    target: Target,
    item: String,
    identity: u64,
    byte: usize,
) -> iced::Task<Option<LogicalLocation>> {
    iced::advanced::widget::operate(LocateLogical {
        target,
        scroll: card_control_id(target.card, "chat-transcript"),
        item: item_id(&item),
        identity,
        byte,
        content: None,
        viewport: None,
        sight: 0.0..0.0,
        found: None,
        frames: Vec::new(),
        pending: None,
        horizontal: Vec::new(),
        shape_pending: None,
        scope: TranscriptScope::default(),
    })
}

/// Exact-target marker for typed transcript operations. Only Find marks a
/// correction, so ordinary keyboard/history operations keep input semantics.
struct FindCorrection {
    target: Option<Target>,
    corrected: bool,
}
struct ApplyEdge {
    target: Target,
    scope: TranscriptScope,
    edge: Edge,
    intent: find_navigation::Intent,
    document: find_navigation::DocumentEpoch,
}
impl ApplyEdge {
    fn current(&self) -> bool {
        self.intent.document_current(self.document)
    }
}
impl<T: 'static> Operation<T> for ApplyEdge {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
        if self.current() {
            let before = self.scope.begin();
            visit(self);
            self.scope.restore(before);
        }
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if self.current()
            && let Some(marker) = state.downcast_ref::<FindCorrection>()
        {
            self.scope.authorize(marker.target, self.target);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if self.current()
            && id == Some(&card_control_id(self.target.card, "chat-transcript"))
            && self.scope.enter_root()
        {
            state.snap_to(iced::widget::scrollable::RelativeOffset {
                x: None,
                y: Some(if self.edge == Edge::Start { 1.0 } else { 0.0 }),
            });
        }
    }
}
pub(super) fn snap_to_edge(
    target: Target,
    edge: Edge,
    intent: find_navigation::Intent,
    document: find_navigation::DocumentEpoch,
) -> iced::Task<Message> {
    iced::advanced::widget::operate(ApplyEdge {
        target,
        scope: TranscriptScope::default(),
        edge,
        intent,
        document,
    })
}

struct ApplyFind {
    target: Target,
    scope: TranscriptScope,
    scroll: Id,
    location: LogicalLocation,
    intent: find_navigation::Intent,
    document: Option<find_navigation::DocumentEpoch>,
}
impl ApplyFind {
    fn current(&self) -> bool {
        self.location.finite()
            && self.document.map_or_else(
                || self.intent.current(),
                |epoch| self.intent.document_current(epoch),
            )
    }
}
impl<T: 'static> Operation<T> for ApplyFind {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
        if self.current() {
            let before = self.scope.begin();
            visit(self);
            self.scope.restore(before);
        }
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if self.current()
            && let Some(marker) = state.downcast_mut::<FindCorrection>()
        {
            self.scope.authorize(marker.target, self.target);
            if marker.target == Some(self.target) {
                marker.corrected = true;
            }
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        if !self.current() {
            return;
        }
        if id == Some(&self.scroll) && self.scope.enter_root() {
            if !self.location.in_view {
                state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(self.location.offset),
                });
            }
        } else if self.scope.active
            && let Some((_, x)) = self
                .location
                .horizontal
                .iter()
                .find(|(wanted, _)| Some(wanted) == id)
        {
            state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
                x: Some(*x),
                y: None,
            });
        }
    }
}
pub(super) fn apply_find_location(
    target: Target,
    location: LogicalLocation,
    intent: find_navigation::Intent,
    document: Option<find_navigation::DocumentEpoch>,
) -> iced::Task<Message> {
    iced::advanced::widget::operate(ApplyFind {
        target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(target.card, "chat-transcript"),
        location,
        intent,
        document,
    })
}
/// Brings the row `anchor` names on screen, or the one `otherwise` names
/// where no row is `anchor`'s own.
pub(super) fn find_anchor(
    target: Target,
    [anchor, otherwise]: [Id; 2],
    intent: find_navigation::Intent,
) -> iced::Task<Message> {
    struct Anchor {
        target: Target,
        scope: TranscriptScope,
        scroll: Id,
        anchor: Id,
        otherwise: Id,
        intent: find_navigation::Intent,
        content: Option<Rectangle>,
        found: Option<Rectangle>,
        settled_for: Option<Rectangle>,
        viewport: Option<Rectangle>,
        sight: std::ops::Range<f32>,
    }
    impl<T: 'static> Operation<T> for Anchor {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<T>)) {
            if self.intent.current() {
                let before = self.scope.begin();
                visit(self);
                self.scope.restore(before);
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            viewport: Rectangle,
            content: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.scroll) && self.scope.enter_root() {
                self.content = Some(content);
                self.viewport = Some(viewport);
                self.sight = in_sight(viewport, translation);
            }
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(marker) = state.downcast_ref::<FindCorrection>() {
                self.scope.authorize(marker.target, self.target);
            } else if self.scope.active
                && let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>()
            {
                policy.wanted = Some(self.anchor.clone());
                policy.otherwise = Some(self.otherwise.clone());
            }
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if !self.scope.active {
                return;
            }
            if id == Some(&self.anchor) {
                self.found = Some(bounds);
            } else if id == Some(&self.otherwise) {
                self.settled_for = Some(bounds);
            }
        }
        fn finish(&self) -> operation::Outcome<T> {
            if !self.intent.current() {
                return operation::Outcome::None;
            }
            let Some(((content, viewport), found)) = self
                .content
                .zip(self.viewport)
                .zip(self.found.or(self.settled_for))
            else {
                return operation::Outcome::None;
            };
            if !finite_bounds(content) || !finite_bounds(viewport) || !finite_bounds(found) {
                return operation::Outcome::None;
            }
            // A row on screen is where the reader is looking: only its text
            // is brought in, where that is not.
            if self.found.is_some()
                && found.y < self.sight.end
                && found.y + found.height > self.sight.start
            {
                return operation::Outcome::None;
            }
            let travel = (content.height - viewport.height).max(0.0);
            operation::Outcome::Chain(Box::new(ApplyFind {
                target: self.target,
                scope: TranscriptScope::default(),
                scroll: self.scroll.clone(),
                intent: self.intent.clone(),
                document: None,
                location: LogicalLocation {
                    // The anchor lands a fade's depth below the top, so the
                    // line jumped to is not the one dissolving into the edge.
                    offset: travel
                        - (found.y - content.y - crate::interaction::OVERFLOW_FADE)
                            .clamp(0.0, travel),
                    exact: false,
                    stage: 0,
                    in_view: false,
                    shape_pending: None,
                    horizontal: Vec::new(),
                },
            }))
        }
    }
    iced::advanced::widget::operate(Anchor {
        target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(target.card, "chat-transcript"),
        anchor,
        otherwise,
        intent,
        content: None,
        found: None,
        settled_for: None,
        viewport: None,
        sight: 0.0..0.0,
    })
}

/// The first and last of `rows` on screen, which are in the transcript's order.
pub(super) fn items_on_screen(
    target: Target,
    rows: Vec<(Id, String)>,
) -> iced::Task<Option<(String, String)>> {
    struct Shown {
        target: Target,
        scope: TranscriptScope,
        scroll: Id,
        rows: HashMap<Id, usize>,
        items: Vec<String>,
        sight: std::ops::Range<f32>,
        shown: Option<(usize, usize)>,
    }
    impl Operation<Option<(String, String)>> for Shown {
        fn traverse(
            &mut self,
            visit: &mut dyn FnMut(&mut dyn Operation<Option<(String, String)>>),
        ) {
            let before = self.scope.begin();
            visit(self);
            self.scope.restore(before);
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            viewport: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.scroll) && self.scope.enter_root() {
                self.sight = in_sight(viewport, translation);
            }
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(marker) = state.downcast_ref::<FindCorrection>() {
                self.scope.authorize(marker.target, self.target);
            } else if self.scope.active
                && let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>()
            {
                policy.visit = true;
            }
        }
        fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
            if self.scope.active
                && bounds.y < self.sight.end
                && bounds.y + bounds.height > self.sight.start
                && let Some(&row) = id.and_then(|id| self.rows.get(id))
            {
                let (first, last) = self.shown.unwrap_or((row, row));
                self.shown = Some((first.min(row), last.max(row)));
            }
        }
        fn finish(&self) -> operation::Outcome<Option<(String, String)>> {
            operation::Outcome::Some(
                self.shown
                    .map(|(first, last)| (self.items[first].clone(), self.items[last].clone())),
            )
        }
    }
    let (ids, items): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    iced::advanced::widget::operate(Shown {
        target,
        scope: TranscriptScope::default(),
        scroll: card_control_id(target.card, "chat-transcript"),
        rows: ids.into_iter().zip(0..).collect(),
        items,
        sight: 0.0..0.0,
        shown: None,
    })
}

/// Item names hashed for every row on each transcript layout. They are
/// process-local, so a fast hasher serves, as in [`crate::fingerprint`].
type Names<'a> = HashSet<&'a str, foldhash::fast::RandomState>;

/// The stable mapping from native widget IDs to transcript items. The
/// native layout can measure a folded strip once for several source items.
#[derive(Default)]
pub(super) struct Aliases {
    items: Vec<(Id, Arc<str>)>,
    /// The first entry of `items` each id names.
    first: HashMap<Id, usize, foldhash::fast::RandomState>,
    /// The next entry with the same id, or `usize::MAX`.
    next: Vec<usize>,
    /// The first entry naming each entry's item: an item several ids name,
    /// such as a step in an exchange's strip, is one row of the anchor.
    slot: Vec<usize>,
}
impl Aliases {
    pub(super) fn item_names(&self) -> impl Iterator<Item = &str> {
        self.items.iter().map(|(_, name)| name.as_ref())
    }

    pub(super) fn new<'a>(items: impl IntoIterator<Item = (Id, &'a str)>) -> Self {
        let mut names = HashMap::<&str, (usize, Arc<str>), foldhash::fast::RandomState>::default();
        let mut slot = Vec::new();
        let items: Vec<_> = items
            .into_iter()
            .enumerate()
            .map(|(index, (id, item))| {
                let (first, item) = names
                    .entry(item)
                    .or_insert_with(|| (index, Arc::from(item)));
                slot.push(*first);
                (id, item.clone())
            })
            .collect();
        let mut first = HashMap::with_capacity_and_hasher(items.len(), Default::default());
        let mut next = vec![usize::MAX; items.len()];
        for (index, (id, _)) in items.iter().enumerate().rev() {
            if let Some(later) = first.insert(id.clone(), index) {
                next[index] = later;
            }
        }
        Self {
            items,
            first,
            next,
            slot,
        }
    }
}

/// Row bounds for anchoring, and which of them only a placeholder reported.
struct ItemBounds<'a> {
    aliases: &'a Aliases,
    /// Each item's bounds by its slot in [`Aliases`], and whether only a
    /// placeholder reported them: an unmounted row's estimate, or the whole
    /// virtual row for each item it aliases.
    found: Vec<Option<(Rectangle, bool)>>,
    wanted: HashSet<u64>,
    /// Each fine-grained anchor, and whether its row is mounted.
    virtual_rows: Vec<(String, Rectangle, bool)>,
    /// A virtual column reports its placeholder aliases between its
    /// [`virtualized::PlaceholderPolicy`] and its traversal of mounted rows.
    in_placeholders: bool,
}
impl Operation for ItemBounds<'_> {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        self.in_placeholders = false;
        visit(self);
        self.in_placeholders = false;
    }
    fn custom(&mut self, _: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(skip) = state.downcast_mut::<virtualized::SkipsFocusable>() {
            skip.0 = true;
            return;
        }
        if let Some(policy) = state.downcast_mut::<virtualized::PlaceholderPolicy>() {
            policy.visit = true;
            self.in_placeholders = true;
            return;
        }
        self.virtual_rows.extend(
            virtualized::anchor_points(state, bounds, &self.wanted)
                .into_iter()
                .map(|(key, bounds, mounted)| {
                    (format!("virtual-chunk-{key:016x}"), bounds, mounted)
                }),
        );
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        let Some(mut entry) = id.and_then(|id| self.aliases.first.get(id)).copied() else {
            return;
        };
        while entry != usize::MAX {
            self.found[self.aliases.slot[entry]] = Some((bounds, self.in_placeholders));
            entry = self.aliases.next[entry];
        }
    }
}

/// Times one stage of the transcript's layout when tracing (`--ui-trace`).
fn layout_part(label: &'static str) -> crate::ui_trace::Scope {
    crate::ui_trace::part(crate::ui_trace::Phase::Layout, label)
}

struct Anchored<'a> {
    captured: Option<Rc<Cell<bool>>>,
    target: Option<Target>,
    content: Element<'a, Message>,
    subagent: Option<Cow<'a, str>>,
    anchors: Vec<(usize, Cow<'a, str>)>,
    follow_end: bool,
    items: Rc<Aliases>,
    observations: Option<Observations>,
    memory: Memory,
    restoration_pending: bool,
    preparing: HashSet<Cow<'a, str>>,
    find_intent: Option<find_navigation::Intent>,
    history: History<'a>,
}

impl Anchored<'_> {
    fn subagent_str(&self) -> Option<&str> {
        self.subagent.as_deref()
    }
}

/// Where a reader was in a transcript: the rows they saw, and how far down it
/// they were.
#[derive(Clone)]
pub(super) struct Reading {
    subagent: Option<String>,
    geometry: Geometry,
    top: f32,
    rows: Vec<Row>,
    spaced: bool,
    covered: f32,
    /// They were at its end, following what is added.
    pub(super) at_end: bool,
    /// The first of the conversation's items they saw, by which the window
    /// is brought back where it moved on since.
    pub(super) item: Option<ReadItem>,
    /// A window that may not hold it was asked for before the reader was to
    /// go back, so that they are held there until it came and went.
    pub(super) awaits: Option<Awaited>,
}
/// A window that was asked for. The daemon can say that it moved the window
/// before the window itself arrives.
#[derive(Clone, Copy)]
pub(super) struct Awaited {
    /// How many items were ahead of the window there was.
    before: u64,
    /// Whether another has arrived since.
    came: bool,
}
impl Awaited {
    pub(super) fn after(before: u64) -> Self {
        Self {
            before,
            came: false,
        }
    }
}
#[derive(Clone)]
pub(super) struct ReadItem {
    pub(super) id: String,
    /// Its place in the conversation.
    pub(super) index: u64,
    /// How far below the viewport's top it was.
    pub(super) at: f32,
    /// An item loaded when `index` was given, and its place then. Earlier
    /// messages that arrive move both alike.
    pub(super) known: Option<(String, u64)>,
}
impl ReadItem {
    /// Moves it by as many items as arrived before it, which the loaded items'
    /// `places` tell.
    pub(super) fn move_along(&mut self, places: &HashMap<String, u64>) {
        if let Some((id, was)) = &mut self.known
            && let Some(now) = places.get(id)
        {
            self.index += now.saturating_sub(*was);
            *was = (*was).max(*now);
        }
    }
}
impl Reading {
    pub(super) fn subagent(&self) -> Option<&str> {
        self.subagent.as_deref()
    }
    /// The measured rows the reader saw, from the top, and how far below the
    /// viewport's top each was.
    pub(super) fn rows(&self) -> impl Iterator<Item = (&str, f32)> {
        self.rows
            .iter()
            .filter(|row| !row.placeholder)
            .map(|row| (row.id.as_str(), row.bounds.y - self.top))
    }
    /// Whether it says where the reader was: at the end, or by some row.
    pub(super) fn is_known(&self) -> bool {
        self.at_end || !self.rows.is_empty()
    }
    fn is_among(&self, rows: &[(&str, Rectangle)]) -> bool {
        rows.iter()
            .any(|(id, _)| self.rows.iter().any(|row| row.id == *id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Geometry {
    viewport: Size,
    content: Size,
}

impl Geometry {
    fn travel(self) -> f32 {
        (self.content.height - self.viewport.height).max(0.0)
    }

    fn node(self) -> layout::Node {
        layout::Node::with_children(self.viewport, vec![layout::Node::new(self.content)])
    }
}

#[derive(Clone)]
struct Row {
    id: String,
    bounds: Rectangle,
    /// Only a virtual column's placeholder reported these bounds.
    placeholder: bool,
}

impl Row {
    /// Whether it says where one of the conversation's items was.
    fn names_item(&self) -> bool {
        !self.placeholder && !self.id.starts_with("virtual-chunk-")
    }
}

/// Where one layout pass puts the reader's top.
struct Position {
    top: f32,
    /// The row this was anchored to has only placeholder bounds in the new
    /// layout, while it was measured where the reader left it. Once the
    /// viewport moves there, the row is mounted and the place can be exact.
    estimated: bool,
    /// The place is the one the reader asked to land on.
    landed: bool,
}

impl Position {
    fn exact(top: f32) -> Self {
        Self {
            top,
            estimated: false,
            landed: false,
        }
    }
}

/// What a layout pass asks of the native offset, as a distance from the end.
enum Placement {
    /// The reader's place is decided, and the offset moves only if given.
    /// The second element is `Some(delta)` for a layout-time anchor shift
    /// (preserving any in-flight wheel animation), or `None` for an explicit
    /// jump (`Edge`, `Landing`, context switch) that cancels wheel animation.
    Settled(Option<(f32, Option<f32>)>),
    /// The reader's saved place is kept, and the offset moves to an estimate
    /// of it so the rows it is anchored to are mounted for the next pass.
    Estimated(f32),
}

#[derive(Default)]
struct Context {
    subagent: Option<String>,
    geometry: Option<Geometry>,
    history_layout: Option<view::HistoryLayout>,
    pending_wheel: Option<(view::HistoryLayout, view::Page)>,
    rows: Vec<Row>,
    /// The row nearest the reader when they moved while the rows were still
    /// prepared, which cleared them, and where it would be from there.
    passed: Option<Row>,
    /// The layout pass that last put one of `rows` somewhere else.
    moved: u64,
    /// Whether messages were ever shown here. The rows don't say: moving
    /// while some are prepared clears them.
    read: bool,
    top: Option<f32>,
    used: u64,
    follow_end: bool,
    edge: Option<Edge>,
    preserve: Option<PreserveRefresh>,
    /// Space stood for unloaded history around the window where the reader
    /// was placed, so their distance from the top is a place in the whole
    /// conversation.
    spaced: bool,
    /// What [`History::covered`] was when the reader was placed.
    covered: f32,
    /// Where [`Self::rest`] left the reader.
    rested: Option<Rested>,
    /// The reader follows the end again: see [`Memory::catch_up`].
    catches_up: bool,
}

/// A reader left at the first line of `message`, which was `top` down.
#[derive(Clone)]
pub(super) struct Rested {
    pub message: String,
    top: f32,
}

/// How far a conversation had come when it was last in sight.
#[derive(Clone)]
pub(super) struct Seen {
    /// The loaded window's last item.
    pub last: String,
    /// What that item held, which may have been arriving still.
    pub token: ChangeToken,
    /// How many items came after the window.
    pub later: u64,
}

impl Context {
    /// Whether all there was fit the pane, `message` not being there yet.
    fn fit_without(&self, message: &str) -> bool {
        self.geometry
            .is_some_and(|geometry| geometry.travel() <= 0.5)
            && !self.rows.is_empty()
            && self.rows.iter().all(|row| row.id != message)
    }

    /// The reader moves themselves, so nothing takes them anywhere else.
    fn goes_elsewhere(&mut self) {
        self.edge = None;
        self.catches_up = false;
    }

    /// Where the reader was left, if they are still there.
    fn resting(&self) -> Option<&Rested> {
        self.rested
            .as_ref()
            .zip(self.top)
            .filter(|(rest, top)| (rest.top - top).abs() <= 1.0)
            .map(|(rest, _)| rest)
    }

    /// Which way a reader who moves from `from` to `to` goes on from where
    /// they were left. Like one who leaves the end, they read on their own
    /// from there, and the window has to stay with what they read.
    fn leaves_rest(&self, from: Option<f32>, to: f32) -> Option<view::Page> {
        let (rest, from) = self.rested.as_ref().zip(from)?;
        let there = |top: f32| (rest.top - top).abs() <= 1.0;
        (there(from) && !there(to)).then_some(if to < from {
            view::Page::Earlier
        } else {
            view::Page::Newer
        })
    }

    /// Has the viewport begin under the first `covered` pixels of the pane,
    /// at the rows that are there.
    fn cover(&mut self, covered: f32) {
        let by = covered - std::mem::replace(&mut self.covered, covered);
        if by != 0.0
            && let Some((geometry, top)) = self.geometry.as_mut().zip(self.top.as_mut())
        {
            geometry.viewport.height -= by;
            *top += by;
        }
    }
    /// Whether a reader `top` down `geometry` is at the end, or on their way.
    fn at_end(&self, geometry: Geometry, top: f32) -> bool {
        match self.edge {
            Some(Edge::Start) => false,
            Some(Edge::End | Edge::Latest) => true,
            None => self.follow_end && geometry.travel() - top <= 0.5,
        }
    }
    /// The measured row at the viewport's top, or else the one nearest it.
    fn nearest_row(&self) -> Option<&Row> {
        let top = self.top.unwrap_or_default();
        self.shown_rows()
            .find(|row| row.names_item())
            .or_else(|| {
                let off = |row: &Row| (row.bounds.y - top).abs();
                let named = self.rows.iter().filter(|row| row.names_item());
                named.min_by(|a, b| off(a).total_cmp(&off(b)))
            })
            .or(self.passed.as_ref())
    }
    /// Takes the reader `by` on, to `top`, among rows that are still being
    /// prepared: where those were laid out says nothing of `geometry`.
    fn pass_unprepared(&mut self, geometry: Geometry, top: f32, by: f32) {
        let was = self.top.unwrap_or(top - by);
        self.passed = self.nearest_row().cloned().map(|mut row| {
            row.bounds.y += top - was - by;
            row
        });
        self.history_layout = None;
        self.geometry = Some(geometry);
        self.top = Some(top);
        self.rows.clear();
    }
    /// The saved rows that intersected the saved viewport.
    fn shown_rows(&self) -> impl Iterator<Item = &Row> {
        // A row outside the painted viewport cannot anchor what the reader
        // sees, even when it overlaps the logical viewport.
        let window = self.geometry.zip(self.top.map(f32::round));
        self.rows.iter().filter(move |row| {
            window.is_some_and(|(geometry, top)| {
                row.bounds.y + row.bounds.height > top
                    && row.bounds.y < top + geometry.viewport.height
            })
        })
    }
}

impl Context {
    fn position(
        &self,
        next: Geometry,
        rows: &[(&str, Rectangle)],
        placeholders: &Names<'_>,
        follow_end: bool,
        landing: Option<(&str, f32)>,
    ) -> Position {
        let Some((previous, top)) = self.geometry.zip(self.top) else {
            return Position::exact(if self.subagent.is_some() {
                0.0
            } else {
                next.travel()
            });
        };
        // Fitting live content normally follows its end. But an earlier page
        // can prepend surviving rows to that same short transcript: preserve
        // the exchange the reader was looking at instead of jumping past it.
        // Only a transcript that fit had every row measured. In a longer one
        // an unmounted row reports its group's placeholder bounds, and its
        // measured position later lies below them: as the live window evicts
        // the start of a long answer, that is not new history above the
        // reader, who stays at the end.
        let prepended = previous.travel() <= 0.5
            && self.rows.first().is_some_and(|old| {
                rows.iter()
                    .any(|(id, bounds)| *id == old.id && bounds.y > old.bounds.y + 0.5)
            });
        if !prepended
            && self.follow_end
            && !self.preserve.is_some_and(|preserve| preserve.arrived)
            && follow_end
            && previous.travel() - top <= 0.5
            && (previous.travel() > 0.0 || self.subagent.is_none())
        {
            return Position::exact(next.travel());
        }
        // A recreated widget can restore authoritative native geometry from
        // the Runtime before it has any measured row anchors.
        if self.rows.is_empty() {
            return Position::exact(top.clamp(0.0, next.travel()));
        }
        // Most relayouts only refresh a timer or hover state. Avoid building
        // a lookup table when every measured row is unchanged.
        if self.rows.len() == rows.len()
            && self
                .rows
                .iter()
                .zip(rows)
                .all(|(old, (id, bounds))| old.id == *id && old.bounds == *bounds)
        {
            return Position::exact(top.clamp(0.0, next.travel()));
        }
        let next_rows: std::collections::HashMap<_, _, foldhash::fast::RandomState> =
            rows.iter().copied().collect();
        // Preserve the first visible surviving exchange, not the transcript's
        // total height: a page may arrive while the live answer also grows.
        let visible = || self.shown_rows();
        // A row measured where the reader left it, but only a placeholder
        // now, gives an estimated place.
        fn surviving<'r>(
            row: &'r Row,
            next_rows: &std::collections::HashMap<&str, Rectangle, foldhash::fast::RandomState>,
            placeholders: &Names<'_>,
        ) -> Option<(&'r Row, Rectangle, bool)> {
            let bounds = *next_rows.get(row.id.as_str())?;
            Some((
                row,
                bounds,
                !row.placeholder && placeholders.contains(row.id.as_str()),
            ))
        }
        let surviving = |row| surviving(row, &next_rows, placeholders);
        let chunk = |row: &&Row| row.id.starts_with("virtual-chunk-");
        // A placeholder's bounds are an estimate, or the whole virtual row for
        // each item it aliases, so an offset within them lands somewhere else.
        // Anchor to a row measured in both layouts when one is visible.
        let measured = |row: &&Row| !row.placeholder;
        let overlap = visible()
            .filter(chunk)
            .filter(measured)
            .filter_map(surviving)
            .find(|(.., estimated)| !estimated)
            .or_else(|| {
                visible()
                    .filter(measured)
                    .filter_map(surviving)
                    .find(|(.., estimated)| !estimated)
            })
            .or_else(|| visible().filter(chunk).filter_map(surviving).next())
            .or_else(|| visible().filter_map(surviving).next());
        // No row the reader sees survives when they moved into history that
        // was not loaded. The item they asked for places them, where the
        // window that arrived holds it.
        if overlap.is_none()
            && let Some((id, at)) = landing
            && let Some(bounds) = next_rows.get(id)
        {
            return Position {
                top: (bounds.y - at).clamp(0.0, next.travel()),
                estimated: placeholders.contains(id),
                landed: true,
            };
        }
        // A reader who saw only the space standing for unloaded history is
        // kept at their distance from the conversation's start, so that the
        // space stays still while history loads around them. What the space
        // was estimated wrong by moves the rows below them instead.
        let in_space = self.spaced && visible().next().is_none();
        let overlap = overlap.or_else(|| {
            if in_space {
                return None;
            }
            // Front eviction can remove every visible exchange. Keep the
            // nearest surviving boundary instead of jumping to live output.
            // Its row was not in view, so mounting it would not refine
            // the reader's place.
            let painted_top = top.round();
            self.rows
                .iter()
                .filter_map(surviving)
                .min_by(|(a, ..), (b, ..)| {
                    (a.bounds.y - painted_top)
                        .abs()
                        .total_cmp(&(b.bounds.y - painted_top).abs())
                })
                .map(|(row, bounds, _)| (row, bounds, false))
        });
        // With history space around the window, a distance from the top is
        // still about the same place in the conversation when no row the
        // reader saw survives, as when a track click moved them into history
        // that has now loaded. Without it, the end is the only place known.
        let fallback = if self.spaced || self.preserve.is_some_and(|preserve| preserve.arrived) {
            top.clamp(0.0, next.travel())
        } else {
            next.travel()
        };
        overlap.map_or(Position::exact(fallback), |(old, new, estimated)| {
            let within = top - old.bounds.y;
            // A disclosure or reflow may shorten the anchored exchange itself.
            // Do not carry an offset past its new end into an unrelated turn.
            let within = if within > 0.0 {
                within.min(new.height.max(0.0))
            } else {
                within
            };
            Position {
                top: (new.y + within).clamp(0.0, next.travel()),
                estimated,
                landed: false,
            }
        })
    }

    /// Where a reader who would follow the end to `followed` stops instead:
    /// at the first line of the newest message, once it no longer fits the
    /// pane with its end in view. Carried on to its last line they would have
    /// to find their way back to begin reading. `catches_up` says they follow
    /// it from another message they had been left at.
    ///
    /// Only what arrives stops them, and only while that first line is ahead
    /// of them. One who has gone past it to the end follows it from there,
    /// and a pane that narrows or shortens keeps its end in view.
    fn rest(
        &self,
        next: Geometry,
        rows: &[(&str, Rectangle)],
        placeholders: &Names<'_>,
        followed: &Position,
        catches_up: bool,
        answer: Option<&str>,
    ) -> Option<Position> {
        let answer = answer.filter(|_| self.subagent.is_none())?;
        if followed.top < next.travel() - 0.5 {
            return None;
        }
        let (_, start) = rows.iter().find(|(id, _)| *id == answer)?;
        let stop = |start: Rectangle| (start.y - crate::interaction::OVERFLOW_FADE).max(0.0);
        if let Some((previous, top)) = self.geometry.zip(self.top) {
            let ahead = match self.rows.iter().find(|row| row.id == answer) {
                Some(row) => stop(row.bounds) >= top - 0.5,
                // It arrived since, unless no row of this place is known.
                None => !self.rows.is_empty() || stop(*start) >= top - 0.5,
            };
            // The total says little: rows out of view may be estimated anew.
            let arrives = match self.rows.iter().find(|row| row.id == answer) {
                Some(row) => {
                    next.content.width == previous.content.width
                        && next.content.height - start.y
                            > previous.content.height - row.bounds.y + 0.5
                }
                None => !self.rows.is_empty() || next.content.height > previous.content.height,
            };
            // One who catches up may have had it below them for a while.
            if !ahead || !catches_up && (!arrives || previous.travel() - top > 0.5) {
                return None;
            }
        }
        let top = stop(*start);
        (top < next.travel()).then(|| Position {
            top,
            estimated: placeholders.contains(answer),
            landed: false,
        })
    }

    /// Takes where the reader and the rows are, and says whether any row is
    /// another one than before or begins elsewhere.
    fn remember(
        &mut self,
        next: Geometry,
        rows: &[(&str, Rectangle)],
        placeholders: &Names<'_>,
        top: f32,
    ) -> bool {
        let mut moved = self.rows.len() != rows.len();
        for (index, (id, bounds)) in rows.iter().enumerate() {
            let placeholder = placeholders.contains(*id);
            if let Some(row) = self.rows.get_mut(index) {
                if row.id != *id {
                    row.id = (*id).to_owned();
                    moved = true;
                }
                moved |= row.bounds.y != bounds.y;
                row.bounds = *bounds;
                row.placeholder = placeholder;
            } else {
                self.rows.push(Row {
                    id: (*id).to_owned(),
                    bounds: *bounds,
                    placeholder,
                });
            }
        }
        self.rows.truncate(rows.len());
        self.passed = None;
        self.geometry = Some(next);
        self.top = Some(top);
        moved
    }
}

#[derive(PartialEq)]
struct Report {
    subagent: Option<String>,
    top: f32,
    geometry: Geometry,
    window_layout: Option<view::HistoryLayout>,
}

#[derive(Default)]
struct Anchor {
    revision: u64,
    contexts: Vec<Context>,
    active: Option<usize>,
    clock: u64,
    reported: Option<Report>,
    /// Whether the next frame reports where the reader is whatever was
    /// reported before.
    untold: bool,
    pending_input: Option<view::Page>,
    modifiers: iced::keyboard::Modifiers,
    seed: Option<Scroll>,
    /// The page a wheel last asked for ahead of the reader, and the item
    /// the window it asked from was to slide around.
    prefetched: Option<(view::Page, String)>,
    /// The primary button held down over the transcript, as while its
    /// scrollbar thumb is dragged.
    held: Option<Press>,
    landing: Option<Landing>,
    /// Where the reader goes back to, once its rows are laid out.
    returning: Option<Reading>,
    /// How far down the last row reaches that is still being prepared.
    unprepared: Option<f32>,
    /// What there was of the conversation when it went out of the reader's
    /// sight. What the agent does from then on, nobody was reading beside.
    away: Option<Seen>,
}

/// Where the reader asked to be in history that was not loaded yet.
#[derive(Clone, Copy, Debug)]
struct Landing {
    index: u64,
    at: f32,
}

impl Anchor {
    /// Where the halves a page around `pivot` keeps end, from the rows
    /// `subagent`'s transcript last laid out. `items` is the transcript's
    /// ids, its items in order first. A row can hold several items, such as
    /// an exchange's steps, and an exchange draws its steps above its prose
    /// whatever their order, so each half ends at the nearest row holding
    /// any item of the other.
    ///
    /// Unknown while the primary button is held, as while the thumb is
    /// dragged: a page that grows the content under a dragged thumb would
    /// move the view the drag maps to, so a drag asks only at the edge.
    fn kept(
        &self,
        subagent: Option<&str>,
        items: &[(Id, impl AsRef<str>)],
        pivot: Pivot,
    ) -> Option<view::Kept> {
        if self.held.is_some() {
            return None;
        }
        let context = self
            .contexts
            .iter()
            .find(|context| context.subagent.as_deref() == subagent)?;
        let order: std::collections::HashMap<&str, usize> = items
            .iter()
            .take(pivot.items)
            .enumerate()
            .map(|(index, (_, id))| (id.as_ref(), index))
            .collect();
        let mut older_end = None::<f32>;
        let mut newer_start = None::<f32>;
        for row in &context.rows {
            let Some(&index) = order.get(row.id.as_str()) else {
                continue;
            };
            if index > pivot.index {
                older_end = Some(older_end.map_or(row.bounds.y, |end| end.min(row.bounds.y)));
            } else if index < pivot.index {
                let bottom = row.bounds.y + row.bounds.height;
                newer_start = Some(newer_start.map_or(bottom, |start| start.max(bottom)));
            }
        }
        Some(view::Kept {
            older_end: older_end?,
            newer_start: newer_start?,
        })
    }

    /// Where the rows start, on the far side, that the `page` for the space
    /// on screen leaves out, as `subagent`'s transcript last laid them out.
    /// `items` is the window's ids, in order.
    ///
    /// The window before this one leaves out the newest quarter, and the item
    /// it is asked for by. The one after starts at the item in the middle.
    fn next_drops(
        &self,
        subagent: Option<&str>,
        items: &[(Id, impl AsRef<str>)],
        middle: usize,
        page: view::Page,
    ) -> Option<f32> {
        let dropped = match page {
            view::Page::Earlier => &items[items.len().saturating_sub(items.len() / 4 + 1)..],
            view::Page::Newer | view::Page::Latest => &items[..middle.min(items.len())],
        };
        let context = self
            .contexts
            .iter()
            .find(|context| context.subagent.as_deref() == subagent)?;
        let dropped: HashSet<&str> = dropped.iter().map(|(_, id)| id.as_ref()).collect();
        let rows = context
            .rows
            .iter()
            .filter(|row| dropped.contains(row.id.as_str()));
        match page {
            view::Page::Earlier => rows.map(|row| row.bounds.y).reduce(f32::min),
            view::Page::Newer | view::Page::Latest => rows
                .map(|row| row.bounds.y + row.bounds.height)
                .reduce(f32::max),
        }
    }

    /// A wheel heading for an edge asks for its page once: further notches
    /// toward the same edge, before the page moves the window, would only
    /// cost the model an update each. A reader who turns back, one who has
    /// been at the end since, or a window around another item, asks again.
    /// In unloaded history every notch is reported, since each moves where
    /// the window has to go.
    fn ahead_once(
        &mut self,
        direction: Option<view::Page>,
        wheel: bool,
        scroll: Scroll,
        pivot: Option<&str>,
    ) -> Option<view::Page> {
        // However the reader came back to the end, the window follows the
        // newest items again, so leaving it has to be told again.
        if scroll.at_bottom() {
            self.prefetched = None;
        }
        if !wheel || scroll.at_top() || scroll.at_bottom() || scroll.unseen().is_some() {
            return direction;
        }
        let Some(page) = direction else {
            self.prefetched = None;
            return None;
        };
        let pivot = pivot.unwrap_or_default();
        if self
            .prefetched
            .as_ref()
            .is_some_and(|(asked, from)| *asked == page && from == pivot)
        {
            return None;
        }
        self.prefetched = Some((page, pivot.to_owned()));
        direction
    }

    fn context_index(&mut self, subagent: Option<&str>) -> usize {
        self.contexts
            .iter()
            .position(|context| context.subagent.as_deref() == subagent)
            .unwrap_or_else(|| {
                // Main is never evicted. Bound retained subagent positions even
                // when a long-lived session launches hundreds of workers.
                if self
                    .contexts
                    .iter()
                    .filter(|context| context.subagent.is_some())
                    .count()
                    >= 32
                {
                    let oldest = self
                        .contexts
                        .iter()
                        .enumerate()
                        .filter(|(_, context)| context.subagent.is_some())
                        .min_by_key(|(_, context)| context.used)
                        .unwrap()
                        .0;
                    self.contexts[oldest] = Context {
                        subagent: subagent.map(str::to_owned),
                        ..Context::default()
                    };
                    oldest
                } else {
                    self.contexts.push(Context {
                        subagent: subagent.map(str::to_owned),
                        ..Context::default()
                    });
                    self.contexts.len() - 1
                }
            })
    }

    fn geometry(&self) -> Option<Geometry> {
        self.active.and_then(|index| self.contexts[index].geometry)
    }

    #[cfg(test)]
    fn layout(
        &mut self,
        subagent: Option<&str>,
        rows: &[(&str, Rectangle)],
        next: Geometry,
        current_top: Option<f32>,
    ) -> Option<f32> {
        self.layout_measured(subagent, rows, next, current_top, true)
    }

    /// A pass over `rows` that were all measured.
    #[cfg(test)]
    fn layout_measured(
        &mut self,
        subagent: Option<&str>,
        rows: &[(&str, Rectangle)],
        next: Geometry,
        current_top: Option<f32>,
        follow_end: bool,
    ) -> Option<f32> {
        match self.layout_following(
            subagent,
            rows,
            &Names::default(),
            next,
            current_top,
            follow_end,
            true,
            &History::default(),
        ) {
            Placement::Settled(pair) => pair.map(|(bottom, _)| bottom),
            Placement::Estimated(_) => unreachable!("a settling pass decides"),
        }
    }

    /// `placeholders` names the `rows` only a placeholder reported. Unless
    /// `settle` is set, a pass that could anchor the reader only to such a
    /// row keeps the saved place and returns [`Placement::Estimated`].
    #[allow(clippy::too_many_arguments)]
    fn layout_following(
        &mut self,
        subagent: Option<&str>,
        rows: &[(&str, Rectangle)],
        placeholders: &Names<'_>,
        next: Geometry,
        current_top: Option<f32>,
        follow_end: bool,
        settle: bool,
        history: &History<'_>,
    ) -> Placement {
        if let Some(index) = self.active
            && let Some(top) = current_top
        {
            self.contexts[index].top = Some(top);
        }
        let previous_active = self.active;
        let index = self.context_index(subagent);
        if let Some(previous) = previous_active.filter(|previous| *previous != index) {
            self.contexts[previous].pending_wheel = None;
        }
        self.clock += 1;
        let seed = self.seed.take();
        // The saved place takes over from the one they are at, as if this
        // layout were the first since they left it.
        let returned = (self.returning.as_ref())
            .filter(|reading| reading.subagent() == subagent && reading.is_among(rows))
            .cloned();
        let goes_back = returned.is_some();
        let awaits = (returned.as_ref()).is_some_and(|reading| reading.awaits.is_some());
        let more_below = (returned.as_ref())
            .is_some_and(|reading| reading.geometry.travel() - reading.top > 0.5);
        if goes_back {
            self.landing = None;
        }
        let landing = self.landing;
        let context = &mut self.contexts[index];
        if let Some(reading) = returned {
            context.geometry = Some(reading.geometry);
            context.top = Some(reading.top);
            context.rows = reading.rows;
            context.moved = self.clock;
            context.spaced = reading.spaced;
            context.covered = reading.covered;
            context.follow_end = false;
            context.edge = None;
            context.preserve = None;
            context.rested = None;
            context.catches_up = false;
        }
        if context.geometry.is_none()
            && let Some(seed) = seed
        {
            context.geometry = Some(Geometry {
                viewport: Size::new(next.viewport.width, seed.window_height()),
                content: Size::new(next.content.width, seed.content()),
            });
            context.top = Some(seed.offset_from_top());
            context.follow_end = seed.at_bottom() && follow_end;
        }
        context.cover(history.covered);
        let switched = previous_active != Some(index) || context.geometry.is_none();
        let old_bottom = context
            .geometry
            .zip(context.top)
            .map(|(geometry, top)| (geometry.travel() - top).max(0.0));
        // Relative offsets (notably Home's Relative(1)) must become absolute
        // after reflow even when the desired bottom distance is unchanged.
        let freeze_reading = old_bottom.is_some_and(|bottom| bottom > 0.5)
            && context.geometry.is_some_and(|previous| previous != next);
        let edge = context.edge;
        let landing = history
            .landing
            .as_deref()
            .zip(landing)
            .map(|(id, landing)| (id, landing.at));
        let catches_up = context.catches_up && follow_end;
        let mut rested = context
            .resting()
            .filter(|_| edge.is_none() && !catches_up)
            .cloned();
        let position = match edge {
            Some(Edge::Start) => Position::exact(0.0),
            Some(Edge::End | Edge::Latest) => Position::exact(next.travel()),
            None => {
                let position = if catches_up {
                    Position::exact(next.travel())
                } else {
                    context.position(next, rows, placeholders, follow_end, landing)
                };
                let answer = history.answer.as_deref().filter(|_| follow_end);
                match context.rest(next, rows, placeholders, &position, catches_up, answer) {
                    Some(rest) => {
                        rested = answer.map(|answer| Rested {
                            message: answer.to_owned(),
                            top: rest.top,
                        });
                        rest
                    }
                    None => position,
                }
            }
        };
        // Once the window holds the item, the reader is placed: by it, or
        // by rows they still see.
        let landing_used = position.landed
            || landing.is_some_and(|(id, _)| rows.iter().any(|(row, _)| *row == id));
        if position.estimated && !settle {
            // Remembering this pass would replace the measured place with the
            // estimate, and the next pass would faithfully keep the estimate.
            self.active = Some(index);
            if switched {
                self.pending_input = None;
            }
            return Placement::Estimated(next.travel() - position.top);
        }
        let top = position.top;
        // What is below the place may be drawn shorter than it was until it
        // is prepared. Left at the end that makes, they would follow it.
        let cut_short = more_below
            && next.travel() - top <= 0.5
            && self.unprepared.is_some_and(|below| below > top);
        if goes_back && !awaits && !cut_short {
            self.returning = None;
        }
        context.rested = rested.map(|rested| Rested { top, ..rested });
        // Following waits for the conversation's newest window.
        context.catches_up &= rows.is_empty() || !follow_end;
        // The place is now one in this layout, and the space in it.
        context.spaced = history.unloaded != view::Unloaded::default();
        // Either explicit edge remains deliberate while a nonempty prepared
        // source fits, including a child that would otherwise start on growth.
        // A genuine empty reset consumes it. The start is not here yet while
        // space stands for history before the window: the reader waits at
        // its top as each page arrives, until moving lets them go.
        let start_pending = edge == Some(Edge::Start) && history.unloaded.before > 0.0;
        if (next.travel() > 0.0 || rows.is_empty()) && !start_pending {
            context.edge = None;
        }
        context.follow_end = follow_end && (rows.is_empty() || edge != Some(Edge::Start));
        let bottom = next.travel() - top;
        context.used = self.clock;
        context.history_layout = None;
        if context.remember(next, rows, placeholders, top) {
            context.moved = self.clock;
        }
        if let Some(preserve) = &mut context.preserve
            && preserve.arrived
        {
            if preserve.latest {
                context.preserve = None;
            } else {
                preserve.arrived = false;
            }
        }
        self.active = Some(index);
        if switched {
            self.pending_input = None;
        }
        if landing_used {
            // Where the window they were to go back to no longer draws what
            // they saw, this is as near as they come.
            self.landing = None;
            self.returning = None;
        }
        // The next layout reads the native offset back. Leaving a fractional
        // correction unapplied loses it, so repeated changes can drift by
        // whole pixels even when the total height stays unchanged.
        let explicit_jump = position.landed || edge.is_some() || switched || goes_back;
        let anchor_delta = (!explicit_jump)
            .then(|| old_bottom.map(|old| bottom - old))
            .flatten();
        Placement::Settled(
            (explicit_jump || freeze_reading || old_bottom != Some(bottom))
                .then_some((bottom, anchor_delta)),
        )
    }
}

/// Wheel direction also matters when a notch moves *away* from a nearby
/// threshold, or when it cannot move at a pinned edge after a failed request.
fn navigation_input(
    before: Option<f32>,
    top: f32,
    scroll: Scroll,
    wheel: Option<f32>,
    child_captured: bool,
    pages: Pages,
) -> Option<view::Page> {
    match wheel {
        Some(y) if !child_captured => {
            if y > 0.0 && scroll.at_top() && before.is_none_or(|old| top <= old) {
                Some(view::Page::Earlier)
            } else if y < 0.0 && scroll.at_bottom() && before.is_none_or(|old| top >= old) {
                Some(view::Page::Newer)
            } else {
                // A wheel within reach of a loaded edge is a reader heading
                // there: the page they are heading for is fetched ahead of
                // them, and past it the window moves to them. Elsewhere a
                // notch is only reading, and asks nothing of the model,
                // except the one that leaves the newest end: the window
                // there follows a turn's new items, and a reader who has
                // left it would see what they read pushed out of it.
                let unseen = scroll.unseen().is_some();
                before.and_then(|old| {
                    let leaves_end = scroll.at(old).at_bottom() && !scroll.at_bottom();
                    if top < old
                        && (unseen || leaves_end || (pages.earlier && scroll.prefetch_earlier()))
                    {
                        Some(view::Page::Earlier)
                    } else if top > old && (unseen || (pages.later && scroll.prefetch_later())) {
                        Some(view::Page::Newer)
                    } else {
                        None
                    }
                })
            }
        }
        Some(_) => None,
        None => before.and_then(|old| {
            (old != top && (!scroll.at_top() || top < old) && (!scroll.at_bottom() || top > old))
                .then_some(if top < old {
                    view::Page::Earlier
                } else {
                    view::Page::Newer
                })
        }),
    }
}

/// The native scrollable updates its content first. Record whether the
/// content consumed the event before the outer scrollable sees it, so nested
/// tool output never triggers conversation pagination.
struct InputCapture<'a> {
    content: Element<'a, Message>,
    captured: Rc<Cell<bool>>,
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for InputCapture<'_> {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content.as_widget().a11y_nodes(layout, tree, cursor)
    }

    fn tag(&self) -> tree::Tag {
        self.content.as_widget().tag()
    }
    fn state(&self) -> tree::State {
        self.content.as_widget().state()
    }
    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }
    fn diff(&mut self, tree: &mut Tree) {
        self.content.as_widget_mut().diff(tree);
    }
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }
    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        self.captured.set(shell.is_event_captured());
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

#[cfg(test)]
#[derive(Default)]
struct ReadTop(Option<f32>);

#[cfg(test)]
impl Operation for ReadTop {
    fn traverse(&mut self, _: &mut dyn FnMut(&mut dyn Operation)) {}

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        translation: Vector,
        _: &mut dyn operation::Scrollable,
    ) {
        self.0 = Some(translation.y);
    }
}

/// The logical viewport top used to save and restore a reader's position.
/// Transcript and tool readers both anchor their native scrollables at the
/// bottom. Native drawing and hit testing round the top to a pixel.
///
/// `.0` is the current logical top, `.1` is the active wheel-animation target
/// top (equal to `.0` when idle), and `.2` is whether a wheel animation is
/// currently active.
#[derive(Default)]
struct ReadAnchorTop(Option<f32>, Option<f32>, bool);

impl Operation for ReadAnchorTop {
    fn traverse(&mut self, _: &mut dyn FnMut(&mut dyn Operation)) {}

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        let travel = (content_bounds.height - bounds.height).max(0.0);
        self.0 = Some(
            state
                .absolute_offset(bounds, content_bounds)
                .map_or(translation.y, |offset| (travel - offset.y).max(0.0)),
        );
        self.1 = Some(
            state
                .target_offset(bounds, content_bounds)
                .map_or(translation.y, |offset| (travel - offset.y).max(0.0)),
        );
        self.2 = state.is_wheel_animating();
    }
}

struct SetBottom(f32);

impl Operation for SetBottom {
    fn traverse(&mut self, _: &mut dyn FnMut(&mut dyn Operation)) {}

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        state.scroll_to(iced::widget::scrollable::AbsoluteOffset {
            x: None,
            y: Some(self.0),
        });
    }
}

/// Anchor-preserving bottom offset shift: updates the native scrollable's
/// bottom offset while shifting any in-flight wheel animation by `delta` so
/// layout-time row settling or streaming growth never cancels the user's glide.
struct AnchorBottom {
    offset: f32,
    delta: f32,
}

impl Operation for AnchorBottom {
    fn traverse(&mut self, _: &mut dyn FnMut(&mut dyn Operation)) {}

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _: Vector,
        state: &mut dyn operation::Scrollable,
    ) {
        state.anchor_to(
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(self.offset),
            },
            iced::widget::scrollable::AbsoluteOffset {
                x: 0.0,
                y: self.delta,
            },
            bounds,
            content_bounds,
        );
    }
}

impl Anchored<'_> {
    fn report_scroll(
        &self,
        shell: &mut Shell<'_, Message>,
        scroll: Scroll,
        direction: Option<view::Page>,
        settled: bool,
    ) {
        let subagent = self.subagent_str().map(str::to_owned);
        if let Some(observations) = &self.observations {
            observations.borrow_mut().insert(subagent.clone(), scroll);
        }
        // Share viewport geometry directly. Notify the model when a gesture requests
        // history, a deferred hold has a new layout, or space for unloaded history
        // has come on screen.
        if let Some(target) = self.target {
            if self.observations.is_none() || direction.is_some() {
                shell.publish(action(Action::Scrolled(
                    target, subagent, scroll, direction,
                )));
            } else if settled {
                shell.publish(action(Action::HistoryViewportChanged(target)));
            }
        }
    }

    /// The item a page slides this transcript's window around.
    fn pivot_id(&self) -> Option<&str> {
        let pivot = self.history.pivot?;
        self.items
            .items
            .get(..pivot.items)?
            .get(pivot.index)
            .map(|(_, id)| id.as_ref())
    }

    /// What of the window a page keeps, see [`Anchor::kept`].
    fn with_page_geometry(&self, scroll: Scroll, anchor: &Anchor) -> Scroll {
        let scroll = scroll.with_unloaded(self.history.unloaded);
        let kept = self
            .history
            .pivot
            .filter(|_| scroll.within_prefetch_reach())
            .and_then(|pivot| anchor.kept(self.subagent_str(), &self.items.items, pivot));
        let next_drops = scroll.space_shown().and_then(|page| {
            let pivot = self.history.pivot?;
            let items = self.items.items.get(..pivot.items)?;
            anchor.next_drops(self.subagent_str(), items, pivot.index, page)
        });
        scroll
            .with_kept(kept)
            .with_next_drops(next_drops)
            .with_held(anchor.held.is_some())
    }
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Anchored<'_> {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let state = tree.state.downcast_ref::<ReaderState>();
        if state.revealing {
            if !state.says_loading {
                return iced_accessibility::A11yTree::default();
            }
            use iced_accessibility::accesskit::{Node, Rect, Role};
            let bounds = layout.bounds() - layout.virtual_offset();
            let mut node = Node::new(Role::Label);
            node.set_value(LOADING_LABEL);
            node.set_bounds(Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            ));
            return iced_accessibility::A11yTree::leaf(node, state.a11y_id.clone());
        }
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ReaderState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(ReaderState {
            memory: self.memory.clone(),
            restore: true,
            revealing: self.target.is_some(),
            needs_layout: false,
            unfilled: None,
            steady: None,
            waiting: None,
            says_loading: false,
            a11y_id: Id::unique(),
            ticks: Default::default(),
            has_horizontal: false,
            last_viewport_size: None,
        })
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        #[cfg(test)]
        ANCHORED_LAYOUTS.with(|layouts| layouts.set(layouts.get() + 1));
        let source_pending = self.restoration_pending;
        let state = tree.state.downcast_mut::<ReaderState>();
        if state.memory.edge(self.subagent_str()).is_some()
            || state.memory.preserve_arrived(self.subagent_str())
        {
            state.restore = true;
        }
        let switching = state.memory.0.borrow().active.is_none_or(|index| {
            state.memory.0.borrow().contexts[index].subagent.as_deref() != self.subagent_str()
        });
        // The messages of a conversation opened before they arrived come to a
        // tree that already showed it empty.
        let opening = self.target.is_some()
            && self.restoration_pending
            && state.memory.unread(self.subagent_str());
        state.restore |= opening;
        state.revealing |= opening || (self.target.is_some() && switching);
        state.needs_layout = false;
        if (state.restore || switching) && self.restoration_pending {
            state.restore = true;
            state.steady = None;
            // An empty hydrated-body wait or a cold source placeholder is not
            // new reader geometry. Keep only the saved IDs/offsets until that
            // exact selected source is prepared; never retain its old widgets
            // or spend layout mounting placeholder rows hidden behind the veil.
            let _defer = state.revealing.then(virtualized::defer_mounting);
            return self
                .content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits);
        }
        let mut restore = std::mem::take(&mut state.restore);
        let mut anchor = state.memory.0.borrow_mut();
        if restore {
            anchor.pending_input = None;
        }
        if !anchor
            .contexts
            .iter()
            .any(|context| context.subagent.as_deref() == self.subagent_str())
        {
            anchor.seed = self.observations.as_ref().and_then(|observations| {
                observations
                    .borrow()
                    .get(&self.subagent_str().map(str::to_owned))
                    .copied()
            });
        }
        let child = &mut tree.children[0];
        let mut top = ReadAnchorTop::default();
        let read_part = layout_part("anchored read");
        // The shown tree's offset is the left context's only while both share
        // one tree. A context shown again gets its own tree back, whose offset
        // is its own (#7496), and the left context's top was saved by its
        // last update and layout.
        if let Some(previous) = anchor.geometry().filter(|_| !restore && !switching) {
            self.content.as_widget_mut().operate(
                child,
                Layout::new(&previous.node()),
                renderer,
                &mut top,
            );
        }
        drop(read_part);
        let _relayout_stand_ins = flow_layout::hold_relayout_stand_ins();
        let _viewport_height = limits
            .max()
            .height
            .is_finite()
            .then(|| virtualized::with_viewport_height(limits.max().height));
        let content_part = layout_part("anchored content");
        let layouts_before = virtualized::column_layouts();
        let changes_before = virtualized::layout_change_epoch();
        let mut node = self.content.as_widget_mut().layout(child, renderer, limits);
        let content_steady = virtualized::column_layouts() > layouts_before
            && virtualized::layout_change_epoch() == changes_before;
        drop(content_part);
        let content_bounds = node.children()[0].bounds();
        let next = Geometry {
            viewport: node.size(),
            content: content_bounds.size(),
        };
        let spaced = self.history.unloaded != view::Unloaded::default();
        if content_steady
            && !restore
            && !switching
            && !state.revealing
            && self.anchors.is_empty()
            && self.preparing.is_empty()
            && anchor.landing.is_none()
            && anchor.returning.is_none()
            && let Some(steady) = &state.steady
            && steady.aliases.as_ptr() == Rc::as_ptr(&self.items)
            && steady.subagent.as_deref() == self.subagent_str()
            && steady.content_bounds == content_bounds
            && steady.top == top.0
            && steady.restoration_pending == self.restoration_pending
            && let Some(active) = anchor.active
            && {
                let context = &anchor.contexts[active];
                context.subagent.as_deref() == self.subagent_str()
                    && context.edge.is_none()
                    && context.preserve.is_none()
                    && context.geometry == Some(next)
                    && context.top == top.0
                    && !context.rows.is_empty()
                    && context.follow_end == self.follow_end
                    && context.spaced == spaced
            }
        {
            anchor.clock += 1;
            let clock = anchor.clock;
            let context = &mut anchor.contexts[active];
            context.used = clock;
            if !self.restoration_pending {
                context.history_layout = self.history.window_layout;
            }
            state.needs_layout = false;
            return node;
        }
        state.steady = None;
        let aliases = &self.items;
        // One who asked for the end is taken there however many passes it
        // takes to measure what is on the way. The end of a transcript that
        // fit was in view when they asked, as on sending a message: an answer
        // since then arrives to them like any other.
        if let Some(answer) = &self.history.answer
            && let Some(context) = anchor.contexts.iter_mut().find(|context| {
                context.subagent.as_deref() == self.subagent.as_deref()
                    && matches!(context.edge, Some(Edge::End | Edge::Latest))
            })
        {
            if context.fit_without(answer) {
                context.edge = None;
            } else {
                self.history.answer = None;
            }
        }
        const PASSES: usize = 4;
        let mut settle = false;
        for pass in 0..PASSES {
            let next = Geometry {
                viewport: node.size(),
                content: node.children()[0].size(),
            };
            let bounds_part = layout_part("anchored bounds");
            #[cfg(test)]
            ANCHORED_BOUNDS_SCANS.with(|scans| scans.set(scans.get() + 1));
            let mut rows: Vec<_> = self
                .anchors
                .iter()
                .filter_map(|(index, id)| {
                    node.children()[0]
                        .children()
                        .get(*index)
                        .map(|child| (id.as_ref(), child.bounds()))
                })
                .collect();
            // Only a row the reader saw can anchor their place (see
            // `Context::position`), so only those are asked for when they
            // are no longer mounted. Asking for every remembered row kept
            // each one remembered, and a long answer the reader followed
            // grew the set, and this pass, by every block it ever mounted.
            let wanted = anchor
                .active
                .into_iter()
                .flat_map(|index| anchor.contexts[index].shown_rows())
                .chain(anchor.returning.iter().flat_map(|reading| &reading.rows))
                .filter_map(|row| {
                    row.id
                        .strip_prefix("virtual-chunk-")
                        .and_then(|key| u64::from_str_radix(key, 16).ok())
                })
                .collect();
            let mut measured = ItemBounds {
                aliases,
                found: vec![None; aliases.items.len()],
                wanted,
                virtual_rows: vec![],
                in_placeholders: false,
            };
            self.content.as_widget_mut().operate(
                child,
                Layout::new(&node),
                renderer,
                &mut measured,
            );
            let mut placeholders = Names::default();
            for (slot, found) in measured.found.iter().enumerate() {
                if let Some((bounds, placeholder)) = found {
                    let item = aliases.items[slot].1.as_ref();
                    rows.push((item, *bounds));
                    if *placeholder {
                        placeholders.insert(item);
                    }
                }
            }
            rows.extend(
                measured
                    .virtual_rows
                    .iter()
                    .map(|(key, bounds, _)| (key.as_str(), *bounds)),
            );
            placeholders.extend(
                measured
                    .virtual_rows
                    .iter()
                    .filter(|(.., mounted)| !mounted)
                    .map(|(key, ..)| key.as_str()),
            );
            rows.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
            drop(bounds_part);
            // A superseded Latest fetch may replace every old row. Wait for
            // only cold aliases touching the desired replacement viewport;
            // unrelated history preparation cannot hold the reader here.
            let pending_window_top = anchor
                .contexts
                .iter()
                .find(|context| context.subagent.as_deref() == self.subagent_str())
                .filter(|context| {
                    context.edge.is_none()
                        && context.preserve.is_some_and(|preserve| preserve.arrived)
                })
                .map(|context| {
                    context
                        .position(next, &rows, &placeholders, self.follow_end, None)
                        .top
                })
                .filter(|top| {
                    let top = top.round();
                    rows.iter().any(|(id, bounds)| {
                        self.preparing.contains(*id)
                            && bounds.y + bounds.height > top
                            && bounds.y < top + next.viewport.height
                    })
                });
            if let Some(top) = pending_window_top {
                self.restoration_pending = true;
                state.restore = true;
                state.needs_layout = false;
                self.content.as_widget_mut().operate(
                    child,
                    Layout::new(&node),
                    renderer,
                    &mut SetBottom(next.travel() - top),
                );
                let mut viewport = virtualized::UpdateViewport::default();
                self.content.as_widget_mut().operate(
                    child,
                    Layout::new(&node),
                    renderer,
                    &mut viewport,
                );
                state.has_horizontal = viewport.has_horizontal;
                state.last_viewport_size = Some(node.size());
                if !viewport.changed {
                    break;
                }
                let _relayout_part = layout_part("anchored relayout");
                node = self.content.as_widget_mut().layout(child, renderer, limits);
                continue;
            }
            self.restoration_pending = source_pending;
            state.restore = false;
            anchor.unprepared = rows
                .iter()
                .filter(|(id, _)| self.preparing.contains(*id))
                .map(|(_, bounds)| bounds.y + bounds.height)
                .max_by(f32::total_cmp);
            // A returning tree mounts only rows near the end, so the rows the
            // reader left are placeholders in its first pass. That pass only
            // moves the native offset toward them; the next one, with them
            // mounted, places the reader from the saved measurements.
            let placement = anchor.layout_following(
                self.subagent_str(),
                &rows,
                &placeholders,
                next,
                top.0,
                self.follow_end,
                settle || pass + 1 == PASSES,
                &self.history,
            );
            let estimated = matches!(placement, Placement::Estimated(_));
            let offset = match placement {
                Placement::Estimated(bottom) => Some((bottom, None)),
                Placement::Settled(pair) => pair.or_else(|| {
                    restore.then(|| {
                        (
                            next.travel()
                                - anchor
                                    .active
                                    .and_then(|index| anchor.contexts[index].top)
                                    .unwrap_or_default(),
                            None,
                        )
                    })
                }),
            };
            if let Some((offset, anchor_delta)) = offset {
                if let Some(delta) = anchor_delta.filter(|_| !restore && !estimated) {
                    self.content.as_widget_mut().operate(
                        child,
                        Layout::new(&node),
                        renderer,
                        &mut AnchorBottom { offset, delta },
                    );
                } else {
                    self.content.as_widget_mut().operate(
                        child,
                        Layout::new(&node),
                        renderer,
                        &mut SetBottom(offset),
                    );
                }
                // An estimate is not where the reader is: the next pass starts
                // from the saved place, and must apply whatever it settles on.
                top.0 = (!estimated).then(|| (next.travel() - offset).max(0.0));
            } else if top.0.is_some() {
                // The native offset kept its distance from the end, which is
                // where this pass decided the reader is. A later pass in this
                // layout must start there, not at the top read before growth:
                // otherwise a measurement that corrects this pass's estimate
                // makes a reader following the end look scrolled away.
                top.0 = anchor.active.and_then(|index| anchor.contexts[index].top);
            }
            restore = estimated;
            let viewport_part = layout_part("anchored viewport");
            let mut virtual_viewport = virtualized::UpdateViewport::default();
            self.content.as_widget_mut().operate(
                child,
                Layout::new(&node),
                renderer,
                &mut virtual_viewport,
            );
            state.has_horizontal = virtual_viewport.has_horizontal;
            state.last_viewport_size = Some(node.size());
            drop(viewport_part);
            if !virtual_viewport.changed {
                if estimated {
                    // Moving there mounts nothing more, so these rows are as
                    // measured as this layout gets: settle on them.
                    settle = true;
                    continue;
                }
                state.revealing &= self.restoration_pending;
                state.needs_layout = false;
                if !self.restoration_pending
                    && let Some(index) = anchor.active
                {
                    anchor.contexts[index].history_layout = self.history.window_layout;
                }
                if !state.revealing && self.anchors.is_empty() && self.preparing.is_empty() {
                    state.steady = Some(SteadyLayout {
                        aliases: Rc::downgrade(&self.items),
                        subagent: self.subagent_str().map(str::to_owned),
                        content_bounds: node.children()[0].bounds(),
                        top: anchor.active.and_then(|index| anchor.contexts[index].top),
                        restoration_pending: self.restoration_pending,
                    });
                }
                break;
            }
            // A cold reader is not presentable while its native virtual
            // windows still disagree with the restored scroll position. Keep
            // the four-pass bound and continue in the next native update.
            state.needs_layout = state.revealing && !self.restoration_pending;
            let _relayout_part = layout_part("anchored relayout");
            node = self.content.as_widget_mut().layout(child, renderer, limits);
        }
        if !state.revealing
            && let Some(index) = anchor.active
        {
            let context = &mut anchor.contexts[index];
            context.read |= !context.rows.is_empty();
        }
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let mut before = ReadAnchorTop::default();
        if self.target.is_some() {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut before,
            );
        }
        let mut correction = FindCorrection {
            target: self.target,
            corrected: false,
        };
        operation.custom(None, layout.bounds(), &mut correction);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        if self.target.is_some() {
            let mut after = ReadAnchorTop::default();
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut after,
            );
            let mut invalidate_virtual = false;
            {
                let state = tree.state.downcast_mut::<ReaderState>();
                let mut anchor = state.memory.0.borrow_mut();
                if let Some(top) = after.0 {
                    let changed = before.0.is_some_and(|before| before != top);
                    let retain_edge = self.restoration_pending
                        && !correction.corrected
                        && anchor.contexts.iter().any(|context| {
                            context.subagent.as_deref() == self.subagent_str()
                                && context.edge.is_some()
                        });
                    if (changed || correction.corrected) && !retain_edge {
                        invalidate_virtual = true;
                        state.restore = false;
                        state.steady = None;
                        anchor.returning = None;
                        if let Some(index) = anchor
                            .contexts
                            .iter()
                            .position(|context| context.subagent.as_deref() == self.subagent_str())
                        {
                            anchor.active = Some(index);
                            let context = &mut anchor.contexts[index];
                            context.goes_elsewhere();
                            context.pending_wheel = None;
                            if self.restoration_pending {
                                let geometry = Geometry {
                                    viewport: layout.bounds().size(),
                                    content: layout
                                        .children()
                                        .next()
                                        .expect("transcript content")
                                        .bounds()
                                        .size(),
                                };
                                let by = before.0.map_or(0.0, |before| top - before);
                                context.pass_unprepared(geometry, top, by);
                            } else {
                                context.top = Some(top);
                            }
                        }
                    }
                }
                if !correction.corrected
                    && let Some((top, geometry)) = after.0.zip(anchor.geometry())
                {
                    anchor.pending_input = navigation_input(
                        before.0,
                        top,
                        Scroll::new(top, geometry.content.height, geometry.viewport.height)
                            .with_unloaded(self.history.unloaded),
                        None,
                        false,
                        self.history.pages,
                    )
                    .or(anchor.pending_input);
                }
            }
            if invalidate_virtual {
                let mut virtual_viewport = virtualized::UpdateViewport::default();
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut virtual_viewport,
                );
                if virtual_viewport.changed {
                    tree.state.downcast_mut::<ReaderState>().needs_layout = true;
                    operation::invalidate_layout();
                }
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let revealing = tree.state.downcast_ref::<ReaderState>().revealing;
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event {
            let state = tree.state.downcast_mut::<ReaderState>();
            if revealing {
                let due = *state.waiting.get_or_insert(*now) + LOADING_LABEL_DELAY;
                state.says_loading = *now >= due;
                if !state.says_loading {
                    shell.request_redraw_at(due);
                }
            } else {
                state.waiting = None;
                state.says_loading = false;
            }
        }
        if let Event::Keyboard(iced::keyboard::Event::ModifiersChanged(modifiers)) = event {
            tree.state
                .downcast_ref::<ReaderState>()
                .memory
                .0
                .borrow_mut()
                .modifiers = *modifiers;
        }
        let mut let_go = false;
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                if cursor.is_over(layout.bounds()) =>
            {
                tree.state
                    .downcast_ref::<ReaderState>()
                    .memory
                    .0
                    .borrow_mut()
                    .held = Some(Press::begin(mouse::Button::Left));
            }
            // The release can happen where this doesn't hear of it. The pointer
            // stays with the window while a button is down, so one that comes
            // back holds none.
            Event::Mouse(
                mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorEntered,
            )
            | Event::Window(iced::window::Event::Unfocused) => {
                let state = tree.state.downcast_ref::<ReaderState>();
                let_go = state.memory.0.borrow_mut().held.take().is_some();
            }
            // Nor of one that a menu took.
            Event::Window(iced::window::Event::RedrawRequested(_)) => {
                let state = tree.state.downcast_mut::<ReaderState>();
                let mut memory = state.memory.0.borrow_mut();
                let_go = memory.held.take_if(|press| press.has_ended()).is_some();
                // Only a frame does: what a pane says to the events it is
                // given as it comes back is dropped.
                if std::mem::take(&mut memory.untold) {
                    memory.reported = None;
                    state.unfilled = None;
                }
            }
            _ => {}
        }
        if let Some(intent) = &self.find_intent
            && (!revealing
                || matches!(
                    event,
                    Event::Mouse(mouse::Event::WheelScrolled { .. })
                        | Event::Window(iced::window::Event::Resized(_))
                ))
            && layout.bounds().intersection(viewport).is_some()
            && matches!(
                event,
                Event::Mouse(mouse::Event::WheelScrolled { .. })
                    | Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                    | Event::Touch(_)
                    | Event::Window(iced::window::Event::Resized(_))
            )
            && (matches!(
                event,
                Event::Touch(_) | Event::Window(iced::window::Event::Resized(_))
            ) || cursor.is_over(layout.bounds().intersection(viewport).unwrap()))
        {
            // A resize leaves the reader at their match, as does a touch
            // elsewhere.
            if !matches!(event, Event::Window(_)) && cursor.is_over(layout.bounds()) {
                intent.cancel();
            } else {
                intent.outdate();
            }
        }
        // A returning native tree can still be at its default end. Apply a
        // wheel relative to the saved reader, never that provisional offset.
        let provisional_wheel = (revealing
            && matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }))
            && cursor.is_over(layout.bounds())
            && cursor.is_over(*viewport))
        .then(|| {
            let state = tree.state.downcast_ref::<ReaderState>();
            let anchor = state.memory.0.borrow();
            let context = anchor
                .contexts
                .iter()
                .find(|context| context.subagent.as_deref() == self.subagent_str())?;
            Some((context.top?, context.geometry?))
        })
        .flatten();
        if let Some((top, _)) = provisional_wheel {
            let travel = (layout
                .children()
                .next()
                .expect("transcript content")
                .bounds()
                .height
                - layout.bounds().height)
                .max(0.0);
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut SetBottom(travel - top.clamp(0.0, travel)),
            );
        }
        let mut before = ReadAnchorTop::default();
        if self.target.is_some() {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut before,
            );
        }
        if let Some(captured) = &self.captured {
            captured.set(false);
        }
        // Explicit Find/Home/End widget operations still traverse this reader,
        // and wheel intent may supersede its saved position. Provisional text
        // cannot receive clicks, touch, typing or queued accessibility actions.
        if !revealing
            || matches!(
                event,
                Event::Window(_)
                    | Event::Mouse(mouse::Event::WheelScrolled { .. })
                    | Event::Keyboard(iced::keyboard::Event::ModifiersChanged(_))
            )
        {
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                layout,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        let mut after = ReadAnchorTop::default();
        if self.target.is_some() {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut after,
            );
        }
        if !(revealing && self.restoration_pending) {
            let (has_horizontal, last_viewport_size) = {
                let state = tree.state.downcast_ref::<ReaderState>();
                (state.has_horizontal, state.last_viewport_size)
            };
            let outer_moved = self.target.is_none()
                || revealing
                || before.0 != after.0
                || before.2
                || after.2
                || last_viewport_size != Some(layout.bounds().size());
            let inner_could_scroll = has_horizontal
                && matches!(
                    event,
                    Event::Mouse(
                        mouse::Event::WheelScrolled { .. }
                            | mouse::Event::CursorMoved { .. }
                            | mouse::Event::ButtonPressed(_)
                            | mouse::Event::ButtonReleased(_)
                    ) | Event::Touch(_)
                        | Event::Keyboard(_)
                        | Event::Window(
                            iced::window::Event::RedrawRequested(_)
                                | iced::window::Event::Resized(_)
                        )
                );
            if outer_moved || inner_could_scroll {
                let mut virtual_viewport = virtualized::UpdateViewport::default();
                self.content.as_widget_mut().operate(
                    &mut tree.children[0],
                    layout,
                    renderer,
                    &mut virtual_viewport,
                );
                let state = tree.state.downcast_mut::<ReaderState>();
                state.has_horizontal = virtual_viewport.has_horizontal;
                state.last_viewport_size = Some(layout.bounds().size());
                if virtual_viewport.changed {
                    shell.invalidate_layout();
                }
            }
        }
        if tree.state.downcast_ref::<ReaderState>().needs_layout {
            shell.invalidate_layout();
            shell.request_redraw();
        }
        if self.target.is_none() {
            return;
        }
        if let Some(top) = after.0 {
            let geometry = Geometry {
                viewport: layout.bounds().size(),
                content: layout
                    .children()
                    .next()
                    .expect("transcript content")
                    .bounds()
                    .size(),
            };
            let state = tree.state.downcast_mut::<ReaderState>();
            let mut anchor = state.memory.0.borrow_mut();
            if let Some((saved_top, saved_geometry)) = provisional_wheel {
                if !self
                    .captured
                    .as_ref()
                    .is_some_and(|captured| captured.get())
                    && let Some(index) = anchor
                        .contexts
                        .iter()
                        .position(|context| context.subagent.as_deref() == self.subagent_str())
                {
                    anchor.returning = None;
                    let context = &mut anchor.contexts[index];
                    context.goes_elsewhere();
                    let movement = if after.2 && before.0 == Some(top) {
                        after.1.unwrap_or(top) - before.1.unwrap_or(top)
                    } else {
                        top - before.0.unwrap_or(top)
                    };
                    let top = (saved_top + movement).clamp(0.0, saved_geometry.travel());
                    context.top = Some(top);
                    let scroll = self.with_page_geometry(
                        Scroll::new(
                            top,
                            saved_geometry.content.height,
                            saved_geometry.viewport.height,
                        ),
                        &anchor,
                    );
                    let wheel = match event {
                        Event::Mouse(mouse::Event::WheelScrolled { delta }) => Some(match *delta {
                            mouse::ScrollDelta::Lines { x, y } => {
                                if anchor.modifiers.shift() && !cfg!(target_os = "macos") {
                                    x
                                } else {
                                    y
                                }
                            }
                            mouse::ScrollDelta::Pixels { y, .. } => y,
                        }),
                        _ => None,
                    };
                    let direction = navigation_input(
                        Some(saved_top),
                        top,
                        scroll,
                        wheel,
                        false,
                        self.history.pages,
                    )
                    .or_else(|| anchor.contexts[index].leaves_rest(Some(saved_top), top));
                    // Keep the direction for the same window's measured
                    // viewport. The saved pixels can place the reader but
                    // cannot decide which page to request.
                    let context = &mut anchor.contexts[index];
                    context.pending_wheel = context.history_layout.zip(direction);
                    let direction = direction.or(anchor.pending_input);
                    anchor.pending_input = None;
                    anchor.reported = Some(Report {
                        subagent: self.subagent_str().map(str::to_owned),
                        top,
                        geometry: saved_geometry,
                        window_layout: None,
                    });
                    self.report_scroll(shell, scroll, direction, false);
                }
                // Cancel any wheel animation started on the provisional
                // scrollable so subsequent RedrawRequested frames while still
                // cold-revealing cannot advance the provisional offset and
                // clobber `context.top` or `state.restore`.
                if after.2 {
                    self.content.as_widget_mut().operate(
                        &mut tree.children[0],
                        layout,
                        renderer,
                        &mut SetBottom((geometry.travel() - top).max(0.0)),
                    );
                }
                // Preserve row-relative restoration across the remaining cold
                // measurements, including a fitting placeholder's zero delta.
                state.restore = true;
                return;
            }
            let moved = before.0.is_some_and(|before| before != top);
            let wheel_intent = matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }))
                && cursor.is_over(layout.bounds())
                && cursor.is_over(*viewport)
                && !self
                    .captured
                    .as_ref()
                    .is_some_and(|captured| captured.get());
            if moved || wheel_intent {
                // The reader moved on from where they asked to land; a
                // window still on its way is placed by what they see now.
                if self.subagent.is_none() {
                    anchor.landing = None;
                }
                anchor.returning = None;
                if let Some(context) = anchor
                    .contexts
                    .iter_mut()
                    .find(|context| context.subagent.as_deref() == self.subagent_str())
                {
                    context.goes_elsewhere();
                }
            }
            if state.restore && self.restoration_pending && !moved {
                return;
            }
            if moved {
                state.restore = false;
                if let Some(index) = anchor
                    .contexts
                    .iter()
                    .position(|context| context.subagent.as_deref() == self.subagent_str())
                {
                    anchor.active = Some(index);
                    let context = &mut anchor.contexts[index];
                    if self.restoration_pending {
                        let by = before.0.map_or(0.0, |before| top - before);
                        context.pass_unprepared(geometry, top, by);
                    } else {
                        context.top = Some(top);
                    }
                }
            }
            let window_layout = (!self.restoration_pending && !state.needs_layout)
                .then_some(self.history.window_layout)
                .flatten();
            let window_changed = anchor
                .reported
                .as_ref()
                .is_none_or(|previous| previous.window_layout != window_layout);
            let changed = window_changed
                || let_go
                || anchor.reported.as_ref().is_none_or(|previous| {
                    previous.subagent.as_deref() != self.subagent_str()
                        || previous.top != top
                        || previous.geometry != geometry
                });
            // Only navigation toward an edge can request its page. Content
            // scrollables own their gestures, including retries at their ends.
            let wheel = match event {
                Event::Mouse(mouse::Event::WheelScrolled { delta })
                    if cursor.is_over(layout.bounds()) && cursor.is_over(*viewport) =>
                {
                    Some(match *delta {
                        mouse::ScrollDelta::Lines { x, y } => {
                            if anchor.modifiers.shift() && !cfg!(target_os = "macos") {
                                x
                            } else {
                                y
                            }
                        }
                        mouse::ScrollDelta::Pixels { y, .. } => y,
                    })
                }
                // Wheel-notch animation frames move on RedrawRequested, not
                // WheelScrolled; treat their movement with the same wheel
                // prefetch rules so routine mid-transcript animation never
                // publishes per-frame Action::Scrolled view rebuilds.
                Event::Window(iced::window::Event::RedrawRequested(_))
                    if moved && (before.2 || after.2) =>
                {
                    before.0.map(|old| if top < old { 1.0 } else { -1.0 })
                }
                _ => None,
            };
            let child_captured = self
                .captured
                .as_ref()
                .is_some_and(|captured| captured.get());
            let deferred_wheel = window_layout.and_then(|current| {
                let active = anchor.active?;
                let context = anchor.contexts.get_mut(active)?;
                context
                    .pending_wheel
                    .take()
                    .filter(|(source, _)| source.same_window(current) && !moved && wheel.is_none())
                    .map(|(_, direction)| direction)
            });
            // Hover and other input without scroll intent or a geometry
            // change neither request a page nor report a new observation.
            if !changed
                && !moved
                && wheel.is_none()
                && anchor.pending_input.is_none()
                && deferred_wheel.is_none()
            {
                return;
            }
            let scroll = self.with_page_geometry(
                Scroll::new(top, geometry.content.height, geometry.viewport.height)
                    .with_history_layout(window_layout),
                &anchor,
            );
            let direction = navigation_input(
                before.0,
                top,
                scroll,
                wheel,
                child_captured,
                self.history.pages,
            );
            let leaves_rest = anchor
                .contexts
                .iter()
                .find(|context| context.subagent.as_deref() == self.subagent_str())
                .and_then(|context| context.leaves_rest(before.0, top));
            let direction = anchor
                .ahead_once(direction, wheel.is_some(), scroll, self.pivot_id())
                .or(leaves_rest)
                .or(anchor.pending_input)
                .or(deferred_wheel);
            if changed || direction.is_some() {
                anchor.pending_input = None;
                anchor.reported = Some(Report {
                    subagent: self.subagent_str().map(str::to_owned),
                    top,
                    geometry,
                    window_layout,
                });
                let settled_navigation =
                    self.history.awaiting_navigation && window_changed && window_layout.is_some();
                // Told once for each window. The model goes on from there.
                let unfilled = window_layout.zip(scroll.unfilled());
                let shows_space = unfilled.is_some_and(|(window, page)| {
                    !state
                        .unfilled
                        .is_some_and(|(told, side)| side == page && told.same_window(window))
                });
                state.unfilled = unfilled;
                self.report_scroll(shell, scroll, direction, settled_navigation || shows_space);
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<ReaderState>();
        if state.revealing {
            if state.says_loading {
                use iced::advanced::text::{self, Renderer as _};
                let bounds = layout.bounds();
                renderer.fill_text(
                    text::Text {
                        content: LOADING_LABEL.to_owned(),
                        bounds: bounds.size(),
                        size: design::text_caption().into(),
                        line_height: text::LineHeight::Absolute(design::line_caption().into()),
                        font: design::interface_font(),
                        align_x: text::Alignment::Center,
                        align_y: iced::alignment::Vertical::Center,
                        shaping: text::Shaping::Advanced,
                        wrapping: text::Wrapping::Word,
                        ellipsize: text::Ellipsize::None,
                    },
                    bounds.center(),
                    design::muted_color(theme),
                    *viewport,
                );
            }
            return;
        }
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        ticks::draw(
            &state.memory,
            &state.ticks,
            self.subagent_str(),
            self.history.unloaded,
            renderer,
            theme,
            layout.bounds(),
        );
        state.memory.drawn();
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        if tree.state.downcast_ref::<ReaderState>().revealing {
            return mouse::Interaction::None;
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>> {
        if tree.state.downcast_ref::<ReaderState>().revealing {
            return None;
        }
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests;
