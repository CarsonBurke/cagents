//! Owned selectable rich text: selection uses the same shaped paragraph as prose.
use super::*;
use crate::text_selection::links::{self, StopFocus, enclosing, shaped_lines};
use crate::text_selection::{hit, keyboard_owner, paint_find_marks, paint_ranges};
use iced::advanced::Renderer as _;
use iced::advanced::text::{Paragraph, Renderer as TextRenderer};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
    widget::{Id, Tree, tree},
};
use iced::widget::text::{Span, Wrapping};
use iced::{Event, Point, Rectangle, Size};

type ParagraphBuffer = <cosmic::Renderer as TextRenderer>::Paragraph;

pub(super) struct State {
    pub(super) identity: u64,
    pub(super) logical: Option<Logical>,
    pub(super) logical_active: bool,
    a11y_id: iced::advanced::widget::Id,
    pub(super) plain: Arc<str>,
    /// What parts of `plain` copy as instead; see [`markdown::Inlines`].
    pub(super) inlines: Option<Arc<markdown::Inlines>>,
    pub(super) target: Option<Target>,
    pub(super) managed: bool,
    pub(super) dirty: bool,
    pub(super) spans: Option<Arc<[Span<'static, markdown::Uri>]>>,
    /// How the spans were last laid out, which is what they are shaped as
    /// when something asks where a point falls among them.
    shape: Option<Shape>,
    /// One shaped paragraph shared by painting, links and selection hits.
    /// Selection/find backgrounds are painted from glyph positions and never
    /// change the paragraph's spans or trigger reshaping.
    paragraph: std::cell::OnceCell<ParagraphBuffer>,
    flow: Option<flow_layout::Handle>,
    flow_ready: Option<Arc<flow_layout::Prepared>>,
    /// When the reader first saw this text without its layout, the column
    /// redraw frame it was last seen on while waiting, and whether it has
    /// waited [`FLOW_PLACEHOLDER_DELAY`] continuously since and says it is
    /// loading.
    flow_waiting: Option<iced::time::Instant>,
    flow_seen_frame: Option<u64>,
    flow_placeholder: bool,
    /// The column redraw frame on which this widget was last seen in the
    /// viewport (short or long prose), used to split nearby rows into above
    /// and below the viewport.
    last_visible_frame: Option<u64>,
    /// The previous layout for this logical block (UI-thread paragraph or
    /// prior Flow snapshot), drawn in its place until the new Flow layout
    /// arrives across growth, non-prefix streamed edits, or resize.
    stand_in: Option<StandIn>,
    /// Mirrors the active Flow `Prepared` snapshot so dropping this `State`
    /// mid-relayout (e.g. `scroll::Anchor::layout` pass 1 -> pass 2 on resize)
    /// can hand it to the re-mounted widget without implementing `Drop` on
    /// `State` itself.
    relayout_stand_in: RelayoutStandIn,
    flow_projection: std::cell::RefCell<
        Option<(
            std::sync::Weak<flow_layout::Prepared>,
            [u32; 4],
            flow_layout::Projection,
        )>,
    >,
    #[cfg(test)]
    paragraph_builds: std::cell::Cell<usize>,
    pub(super) anchor: usize,
    pub(super) end: usize,
    dragging: bool,
    pub(super) focused: bool,
    /// The pull request link the pointer rests on, and its hover card.
    link: Option<LinkCard>,
    /// Whether a button is held, wherever it was pressed: a selection dragged
    /// here from other text opens no card, which would take the release that
    /// ends it.
    pressed: bool,
    /// The links, each a stop of the keyboard's, in reading order. While long
    /// text waits for its layout they are those it was last shown with.
    stops: Vec<LinkStop>,
    /// The spans `stops` were read from.
    stops_from: Option<Arc<[Span<'static, markdown::Uri>]>>,
    /// The bounds of each of `stops` on every line it is on, in the text's
    /// frame, read only when something asks and kept while the text, its
    /// layout and its links stay as they are.
    stop_lines: std::cell::OnceCell<Vec<Vec<Rectangle>>>,
    /// The layout `stop_lines` is read from.
    lines_of: LinesOf,
    /// Which of `stops` has the keyboard. `focused` is the selection's.
    focused_link: Option<usize>,
}

/// Which layout the lines of a text's links were read from.
enum LinesOf {
    Nothing,
    /// The paragraph shaped on the UI thread, in this room. Where it is shaped
    /// from other text the lines are dropped with it.
    Paragraph(Shape),
    Flow(std::sync::Weak<flow_layout::Prepared>),
}

impl LinesOf {
    fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Nothing, Self::Nothing) => true,
            (Self::Paragraph(shape), Self::Paragraph(other)) => shape == other,
            (Self::Flow(ready), Self::Flow(other)) => ready.ptr_eq(other),
            _ => false,
        }
    }
}

/// One link among the text, and what a pull request link's card says.
type LinkStop = links::LinkStop<markdown::Uri, Option<Arc<pull_request_links::LinkTip>>>;

/// The links of `spans`, in reading order. A pull request's glyph and its
/// label are one link.
fn link_stops(
    spans: &[Span<'static, markdown::Uri>],
    inlines: Option<&markdown::Inlines>,
) -> Vec<LinkStop> {
    let mut stops = Vec::new();
    let mut index = 0;
    let mut offset = 0;
    while index < spans.len() {
        let Some(uri) = spans[index].link.clone() else {
            offset += spans[index].text.len();
            index += 1;
            continue;
        };
        let tip = inlines.and_then(|inlines| inlines.tip_span_range(index));
        let end = match &tip {
            Some((range, _)) => range.end.min(spans.len()),
            None => {
                index
                    + spans[index..]
                        .iter()
                        .take_while(|span| span.link.as_ref() == Some(&uri))
                        .count()
            }
        };
        let start = offset;
        offset += spans[index..end]
            .iter()
            .map(|span| span.text.len())
            .sum::<usize>();
        stops.push(LinkStop {
            id: Id::unique(),
            spans: index..end,
            bytes: start..offset,
            link: uri,
            tip: tip.map(|(_, tip)| tip.clone()),
        });
        index = end;
    }
    stops
}

#[derive(Default)]
struct RelayoutStandIn(Option<(Target, u64, usize, Arc<flow_layout::Prepared>)>);

impl Drop for RelayoutStandIn {
    fn drop(&mut self) {
        if let Some((target, identity, start, prepared)) = self.0.take() {
            flow_layout::stash_relayout_stand_in(target, identity, start, prepared);
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            a11y_id: iced::advanced::widget::Id::unique(),
            identity: keyboard_owner::identity(),
            logical: None,
            logical_active: false,
            plain: Arc::from(""),
            inlines: None,
            target: None,
            managed: false,
            dirty: false,
            spans: None,
            shape: None,
            paragraph: std::cell::OnceCell::new(),
            flow: None,
            flow_ready: None,
            flow_waiting: None,
            flow_seen_frame: None,
            flow_placeholder: false,
            last_visible_frame: None,
            stand_in: None,
            relayout_stand_in: RelayoutStandIn::default(),
            flow_projection: std::cell::RefCell::new(None),
            #[cfg(test)]
            paragraph_builds: std::cell::Cell::new(0),
            anchor: 0,
            end: 0,
            dragging: false,
            focused: false,
            link: None,
            pressed: false,
            stops: Vec::new(),
            stops_from: None,
            stop_lines: std::cell::OnceCell::new(),
            lines_of: LinesOf::Nothing,
            focused_link: None,
        }
    }
}

/// Previous layout drawn in place of a pending Flow layout until it arrives.
enum StandIn {
    /// A paragraph shaped on the UI thread, with the spans and inline content
    /// it was shaped from, which its decorations are drawn from.
    Paragraph {
        paragraph: ParagraphBuffer,
        spans: Arc<[Span<'static, markdown::Uri>]>,
        inlines: Option<Arc<markdown::Inlines>>,
    },
    /// A previously prepared Flow layout for the same logical block, kept
    /// across non-prefix streamed edits (such as closing `**bold**`) and
    /// resizes until the new Flow layout arrives.
    Flow(Arc<flow_layout::Prepared>),
}

/// How long long text the reader sees stays blank while it is shaped before
/// it says it is loading. Shaping usually finishes well within this, and a
/// label replaced by the text a few frames later reads as a flicker.
const FLOW_PLACEHOLDER_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

impl State {
    /// Keeps `relayout_stand_in` aligned with the currently active Flow
    /// snapshot (`flow_ready` or `StandIn::Flow`) without outliving it.
    fn sync_relayout_stand_in(&mut self) {
        let prepared = self.flow_ready.as_ref().or(match &self.stand_in {
            Some(StandIn::Flow(prepared)) => Some(prepared),
            _ => None,
        });
        self.relayout_stand_in.0 = match (self.target, &self.logical, prepared) {
            (Some(target), Some(logical), Some(prepared)) => {
                Some((target, logical.identity, logical.start, prepared.clone()))
            }
            _ => None,
        };
    }

    /// What long text without its layout says in its place, if anything.
    fn flow_label(&self, failed: bool) -> Option<&'static str> {
        if failed {
            Some("Text could not be displayed")
        } else {
            self.flow_placeholder.then_some("Loading…")
        }
    }
}

/// Starts shaping the long text whose widget state this is, for a row
/// mounted around the transcript's viewport but outside it, so that its
/// layout is usually ready by the time it scrolls into view.
///
/// A transcript column passes every widget state in such rows here
/// ([`virtualized::observed_column`]); the requests it queues go out after
/// those of the rows the reader sees.
pub(super) fn prepare_nearby(state: &mut dyn std::any::Any) {
    let Some(state) = state.downcast_mut::<State>() else {
        return;
    };
    let active_frame = state.target.and_then(flow_layout::active_redraw_frame);
    if active_frame.is_some() && state.last_visible_frame == active_frame {
        flow_layout::note_nearby_visible();
        return;
    }
    if let Some(flow) = &state.flow {
        flow_layout::queue_nearby_entry(flow);
    }
}

/// A pull request link the pointer rests on, or a key opened, and its card.
struct LinkCard {
    tip: Arc<pull_request_links::LinkTip>,
    /// The bounds of the part of the link under the pointer, or of its first
    /// line, in the text's frame.
    anchor: Rectangle,
    card: crate::interaction::HoverCard<Message>,
    /// What the card's content was read from, and the minute it was built
    /// in, so it is built again only when a fact or a relative time changes.
    shows: Option<(pull_request_links::Stamp, u64)>,
    /// The link whose key opened the card, which takes the keyboard back.
    from: Option<Id>,
    /// How far the window's frame was from the layout's when the card was
    /// last laid over it.
    translation: iced::Vector,
}

impl LinkCard {
    /// Builds the card's content again when what it reads, or the minute its
    /// relative times count from, changed since it was built. Returns
    /// whether it did, which changes the card's layout.
    fn refresh(&mut self, now_ms: u64) -> bool {
        let reads = (self.tip.stamp(), now_ms / 60_000);
        if self.shows == Some(reads) {
            return false;
        }
        self.card
            .show(super::pull_request_card::view(&self.tip.card(), now_ms));
        self.shows = Some(reads);
        true
    }
}

/// Now, as Unix milliseconds.
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
thread_local! {
    /// Paragraphs shaped synchronously on this thread, for frame measurements.
    pub(super) static SHAPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The room, size and font a block's spans are laid out with.
#[derive(Clone, Copy, PartialEq)]
struct Shape {
    bounds: Size,
    size: iced::Pixels,
    font: iced::Font,
}

impl Shape {
    fn text<Content>(self, content: Content) -> iced::advanced::Text<Content, iced::Font> {
        iced::advanced::Text {
            content,
            bounds: self.bounds,
            size: self.size,
            line_height: Default::default(),
            font: self.font,
            align_x: Default::default(),
            align_y: iced::alignment::Vertical::Top,
            shaping: iced::widget::text::Shaping::Advanced,
            wrapping: Wrapping::WordOrGlyph,
            ellipsize: Default::default(),
        }
    }
}

impl State {
    /// `plain[range]` as Copy gives it.
    pub(super) fn copied(&self, range: std::ops::Range<usize>) -> String {
        match &self.inlines {
            Some(inlines) => inlines.copy(&self.plain, range),
            None => self.plain[range].to_owned(),
        }
    }
    #[cfg(test)]
    pub(super) fn flow_readiness(&self) -> Option<bool> {
        self.flow.as_ref().map(|_| self.flow_ready.is_some())
    }
    #[cfg(test)]
    pub(super) fn mounted_typography(&self) -> Option<(iced::Font, iced::Pixels)> {
        self.shape.map(|shape| (shape.font, shape.size))
    }
    fn paragraph(&self) -> &ParagraphBuffer {
        debug_assert!(
            self.flow.is_none(),
            "flow text must never shape synchronously"
        );
        self.paragraph
            .get_or_init(|| match (&self.spans, self.shape) {
                (Some(spans), Some(shape)) => {
                    let _stage = chat_stage::scope(Stage::Shape);
                    #[cfg(test)]
                    self.paragraph_builds.set(self.paragraph_builds.get() + 1);
                    #[cfg(test)]
                    SHAPES.with(|shapes| shapes.set(shapes.get() + 1));
                    ParagraphBuffer::with_spans(shape.text(spans.as_ref()))
                }
                _ => ParagraphBuffer::default(),
            })
    }

    pub(super) fn empty_line_caret(&self) -> bool {
        self.logical.is_some()
            && self.flow.is_none()
            && matches!(self.plain.as_ref(), "" | "\n" | "\r\n")
    }

    /// Only the matching mounted source may make Find wait for a real Flow
    /// completion; unrelated paragraphs and offscreen estimates cannot do so.
    pub(super) fn logical_geometry_pending(
        &self,
        target: Target,
        identity: u64,
        byte: usize,
    ) -> Option<flow_layout::PendingGeometry> {
        let logical = self.logical.as_ref()?;
        if self.target != Some(target) || logical.identity != identity || byte < logical.start {
            return None;
        }
        self.flow
            .as_ref()?
            .borrow()
            .geometry_pending(byte - logical.start)
    }

    /// A mounted glyph cluster containing a logical byte. This inspects the
    /// existing bounded paragraph and never shapes an offscreen source.
    pub(super) fn logical_byte_bounds(&self, identity: u64, byte: usize) -> Option<Rectangle> {
        let logical = self.logical.as_ref()?;
        if logical.identity != identity || byte < logical.start {
            return None;
        }
        let byte = byte - logical.start;
        if byte > self.plain.len() {
            return None;
        }
        if self.flow.is_some() {
            return self
                .flow_ready
                .as_ref()?
                .byte_bounds(byte, self.plain.len());
        }
        let paragraph = self.paragraph();
        if self.empty_line_caret() {
            return Some(Rectangle::with_size(Size::new(
                1.0,
                paragraph.min_bounds().height.max(
                    iced::widget::text::LineHeight::default()
                        .to_absolute(self.shape?.size)
                        .0,
                ),
            )));
        }
        let mut prefixes = Vec::with_capacity(paragraph.buffer().lines.len());
        let mut offset = 0;
        for line in &paragraph.buffer().lines {
            prefixes.push(offset);
            offset += line.text().len() + line.ending().as_str().len();
        }
        // A formula span lays out its full width on glyph 0 and 0-width
        // trailing glyphs at the far-right edge. A Find match anywhere inside
        // the formula therefore resolves to the formula's whole box so
        // horizontal scrolling reveals the formula rather than its right edge.
        let formula_start = self.spans.as_deref().and_then(|spans| {
            formula_bytes(spans, self.inlines.as_deref())
                .into_iter()
                .find(|range| range.contains(&byte))
                .map(|range| range.start)
        });
        let target_byte = formula_start.unwrap_or(byte);
        let mut last = None;
        for run in paragraph.buffer().layout_runs() {
            for glyph in run.glyphs {
                let bounds = Rectangle::new(
                    Point::new(glyph.x.min(glyph.x + glyph.w), run.line_top),
                    Size::new(glyph.w.abs(), run.line_height),
                );
                if prefixes[run.line_i] + glyph.start <= target_byte
                    && target_byte < prefixes[run.line_i] + glyph.end
                {
                    return Some(bounds);
                }
                last = Some(bounds);
            }
        }
        (target_byte == self.plain.len()).then_some(last).flatten()
    }

    pub(super) fn hit(&self, position: Point) -> usize {
        if self.flow.is_some() {
            return self
                .flow_ready
                .as_ref()
                .map_or(0, |ready| ready.hit(position, self.plain.len()));
        }
        hit(self.paragraph(), &self.plain, position)
    }

    pub(super) fn link(&self, position: Point) -> Option<markdown::Uri> {
        self.spans
            .as_ref()?
            .get(self.span_at(position)?)?
            .link
            .clone()
    }

    /// The span whose glyph is under `position`.
    fn span_at(&self, position: Point) -> Option<usize> {
        if self.flow.is_some() {
            return self.flow_ready.as_ref()?.link(position);
        }
        // Link activation uses the glyph under the pointer, rather than a
        // caret offset: iced's hit_span rejects line.len() even with Before
        // affinity, losing the right half of the last linked glyph.
        crate::text_selection::glyph_span(self.paragraph(), position)
    }

    /// Follows the pointer onto and off a pull request link, whose card
    /// opens once the pointer rests on it. Returns whether a shown card
    /// closed.
    fn hover(&mut self, position: Option<Point>, line: f32, now: iced::time::Instant) -> bool {
        // Text without pull request links never looks up what is hovered.
        let hovered = position
            .filter(|_| {
                self.inlines
                    .as_ref()
                    .is_some_and(|inlines| !inlines.tips.is_empty())
            })
            .and_then(|position| {
                let span = self.span_at(position)?;
                let (spans, tip) = self.inlines.as_ref()?.tip_span_range(span)?;
                Some((spans, position, tip.clone()))
            });
        // The same pull request, however often its message was laid out
        // again since, as a streamed answer is.
        let same = match (&self.link, &hovered) {
            (Some(link), Some((.., tip))) => link.tip.key() == tip.key(),
            _ => false,
        };
        let anchor = hovered
            .as_ref()
            .map(|(spans, position, _)| self.anchor(spans.clone(), *position, line));
        let mut shown = false;
        if let Some(link) = &mut self.link {
            if let (true, Some((.., tip)), Some(anchor)) = (same, &hovered, anchor) {
                link.card.pointer_returned();
                link.tip = tip.clone();
                link.anchor = anchor;
            } else {
                // A shown card stays a moment for the pointer crossing to
                // it, even over another link, which opens its own card once
                // this one has closed.
                link.card.pointer_left(now);
            }
            if !link.card.closes(now) {
                return false;
            }
            // Escape closed it: it stays closed while the pointer stays on
            // its link.
            if same && link.card.is_dismissed() {
                return false;
            }
            shown = link.card.is_open(now) && !link.card.is_dismissed();
            self.link = None;
        }
        if let (Some((_, _, tip)), Some(anchor)) = (hovered, anchor) {
            self.link = Some(LinkCard {
                tip,
                anchor,
                card: crate::interaction::HoverCard::new(now),
                shows: None,
                from: None,
                translation: iced::Vector::ZERO,
            });
        }
        shown
    }

    /// Reads the links again once the text laid out has others, keeping each
    /// one's identity, and with it the keyboard, through a streamed answer's
    /// rewrites.
    fn sync_stops(&mut self) {
        let lines_of = match (&self.flow, &self.flow_ready, &self.stand_in) {
            (Some(_), Some(ready), _) | (Some(_), None, Some(StandIn::Flow(ready))) => {
                LinesOf::Flow(Arc::downgrade(ready))
            }
            (Some(_), None, None) => LinesOf::Nothing,
            (None, ..) | (Some(_), None, Some(StandIn::Paragraph { .. })) => {
                self.shape.map_or(LinesOf::Nothing, LinesOf::Paragraph)
            }
        };
        if !self.lines_of.is(&lines_of) {
            self.stop_lines.take();
            self.lines_of = lines_of;
        }
        // Long text has no spans until it is laid out.
        if self.flow.is_some() && self.flow_ready.is_none() {
            return;
        }
        let Some(spans) = self.spans.clone() else {
            return;
        };
        if self
            .stops_from
            .as_ref()
            .is_some_and(|from| Arc::ptr_eq(from, &spans))
        {
            return;
        }
        let mut stops = link_stops(&spans, self.inlines.as_deref());
        self.stops_from = Some(spans);
        let old = std::mem::take(&mut self.stops);
        let same_places = old.len() == stops.len()
            && old
                .iter()
                .zip(&stops)
                .all(|(old, stop)| old.spans == stop.spans && old.bytes == stop.bytes);
        if !same_places {
            self.stop_lines.take();
        }
        if old.is_empty() {
            self.stops = stops;
            return;
        }
        let focused = self
            .focused_link
            .take()
            .and_then(|index| old.get(index).cloned());
        let opener = self
            .link
            .as_ref()
            .and_then(|link| link.from.as_ref())
            .and_then(|from| old.iter().find(|stop| stop.id == *from).cloned());
        links::keep_ids(&old, &mut stops);
        self.stops = stops;
        if let Some(stop) = focused {
            self.focused_link = links::near(&self.stops, &stop);
        }
        if let Some(stop) = opener
            && self.stop_index(&stop.id).is_none()
        {
            self.link = None;
            self.focused_link = links::near(&self.stops, &stop);
        }
    }

    fn stop_index(&self, id: &Id) -> Option<usize> {
        links::position(&self.stops, id)
    }

    /// The bounds of each link on every line it is on, in the text's frame.
    /// A link has none while its text shows nothing.
    fn stop_lines(&self) -> &[Vec<Rectangle>] {
        self.stop_lines.get_or_init(|| {
            let flowed = |ready: &flow_layout::Prepared| {
                self.stops
                    .iter()
                    .map(|stop| ready.link_lines(stop.spans.clone(), stop.bytes.clone()))
                    .collect()
            };
            if self.stops.is_empty() {
                return Vec::new();
            }
            if self.flow.is_none() {
                return shaped_lines(self.paragraph(), &self.stops);
            }
            match (&self.flow_ready, &self.stand_in) {
                (Some(ready), _) | (None, Some(StandIn::Flow(ready))) => flowed(ready),
                (None, Some(StandIn::Paragraph { paragraph, .. })) => {
                    shaped_lines(paragraph, &self.stops)
                }
                (None, None) => vec![Vec::new(); self.stops.len()],
            }
        })
    }

    /// The link that has the keyboard, with the bounds of its first line in
    /// the text's frame.
    pub(super) fn keyed_link(&self) -> Option<(Rectangle, (Target, markdown::Uri))> {
        let index = self.focused_link?;
        let line = *self.stop_lines().get(index)?.first()?;
        Some((line, (self.target?, self.stops.get(index)?.link.clone())))
    }

    /// Whether a key opened the card that shows.
    fn card_is_keyed(&self) -> bool {
        self.link.as_ref().is_some_and(|link| link.card.is_keyed())
    }

    /// Opens the card of the pull request link `index` and gives it the
    /// keyboard. Returns whether that link has one.
    fn open_card(&mut self, index: usize, target: Target, now: iced::time::Instant) -> bool {
        let Some((tip, from)) = self
            .stops
            .get(index)
            .and_then(|stop| Some((stop.tip.clone()?, stop.id.clone())))
        else {
            return false;
        };
        let Some(anchor) = self
            .stop_lines()
            .get(index)
            .and_then(|lines| lines.first())
            .copied()
        else {
            return false;
        };
        let mut link = LinkCard {
            tip,
            anchor,
            card: crate::interaction::HoverCard::opened_by_key(now)
                .on_escape(action(Action::LinkCardClosed(target))),
            shows: None,
            from: Some(from),
            translation: iced::Vector::ZERO,
        };
        link.refresh(epoch_ms());
        self.link = Some(link);
        self.focused_link = None;
        true
    }

    /// Closes a card a key opened, and gives its link the keyboard back if
    /// `returns`.
    fn close_keyed(&mut self, returns: bool) {
        let from = self.link.take().and_then(|link| link.from);
        if returns {
            self.focused_link = from.and_then(|from| self.stop_index(&from));
        }
    }

    /// Closes a card a key opened once the keyboard has left it, or its link
    /// is gone. Returns whether it did.
    ///
    /// The card only notes that it closed. Its link takes the keyboard back
    /// here, before an operation can give that to something else: whatever
    /// takes it later takes it from the link. A row out of view hears of no key
    /// and no frame, so that is as its overlay is asked for and as an operation
    /// arrives, which reach every mounted row.
    fn settle_keyed(&mut self) -> bool {
        // One the pointer opened stays closed while the pointer is on its link.
        let Some(link) = self.link.as_ref().filter(|link| link.card.is_keyed()) else {
            return false;
        };
        if link.card.is_dismissed() {
            let returns = link.card.returns_focus();
            self.close_keyed(returns);
            return true;
        }
        if self.opener().is_none() {
            self.close_keyed(false);
            return true;
        }
        false
    }

    /// Which link's key opened the card that shows, if one did.
    fn opener(&self) -> Option<usize> {
        self.stop_index(self.link.as_ref()?.from.as_ref()?)
    }

    /// Keeps a card a key opened beside its link, wherever the text has moved
    /// it, and showing what that link does now.
    fn follow_opener(&mut self) {
        let Some(index) = self.opener() else {
            return;
        };
        let anchor = self
            .stop_lines()
            .get(index)
            .and_then(|lines| lines.first())
            .copied();
        let tip = self.stops[index].tip.clone();
        if let Some(link) = &mut self.link {
            link.anchor = anchor.unwrap_or(link.anchor);
            link.tip = tip.unwrap_or_else(|| link.tip.clone());
        }
    }

    /// Outlines the link that has the keyboard, on each line it is on.
    fn draw_link_focus(
        &self,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        origin: iced::Vector,
    ) {
        let Some(lines) = self
            .focused_link
            .and_then(|index| self.stop_lines().get(index))
        else {
            return;
        };
        links::draw_focus(renderer, theme, lines, origin);
    }

    /// The bounds of the hovered link on the visual line under `position`, in
    /// the text's frame: spans the full visual line height and every span of
    /// the link (its leading glyph and its text) on that line, so a hover
    /// card anchors cleanly outside the line without jittering or covering
    /// its text.
    fn anchor(&self, spans: std::ops::Range<usize>, position: Point, line: f32) -> Rectangle {
        let fallback = Rectangle::new(
            Point::new(position.x, (position.y - line / 2.0).max(0.0)),
            Size::new(1.0, line),
        );
        if self.flow.is_some() {
            return self
                .flow_ready
                .as_ref()
                .and_then(|ready| ready.link_bounds(spans, position))
                .unwrap_or(fallback);
        }
        let paragraph = self.paragraph();
        for run in paragraph.buffer().layout_runs() {
            if position.y < run.line_top || position.y >= run.line_top + run.line_height {
                continue;
            }
            let mut left = f32::INFINITY;
            let mut right = f32::NEG_INFINITY;
            for glyph in run.glyphs {
                if spans.contains(&glyph.metadata) {
                    left = left.min(glyph.x.min(glyph.x + glyph.w));
                    right = right.max(glyph.x.max(glyph.x + glyph.w));
                }
            }
            if left.is_finite() && right.is_finite() {
                return Rectangle::new(
                    Point::new(left, run.line_top),
                    Size::new((right - left).max(1.0), run.line_height),
                );
            }
            return Rectangle::new(
                Point::new(position.x, run.line_top),
                Size::new(1.0, run.line_height),
            );
        }
        spans
            .flat_map(|span| paragraph.span_bounds(span))
            .find(|bounds| bounds.y <= position.y && position.y < bounds.y + bounds.height)
            .unwrap_or(fallback)
    }

    fn validate_selection(&mut self, plain: &str) {
        if !plain.is_char_boundary(self.anchor) || !plain.is_char_boundary(self.end) {
            self.anchor = 0;
            self.end = 0;
            self.dragging = false;
        }
    }
}

#[derive(Clone)]
pub(super) struct Logical {
    pub identity: u64,
    pub start: usize,
    /// The whole source is already shared by the code reader. Mounted
    /// physical lines need it for word/paragraph boundaries and final carets
    /// before the selection catalog is ready.
    pub block: Option<Arc<str>>,
    /// Which message or step the text belongs to; see
    /// [`find_navigation::owner`].
    owner: Option<u64>,
}

impl Logical {
    pub(super) fn new(identity: u64, start: usize) -> Self {
        Self {
            identity,
            start,
            block: None,
            owner: None,
        }
    }
    /// Text of `item`, whose matches read as the current one while Find is
    /// at it.
    pub(super) fn of(mut self, item: &str) -> Self {
        self.owner = Some(find_navigation::owner(item));
        self
    }
}

pub(super) fn logical_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Logical,
) -> Element<'static, Message> {
    build_text(
        spans,
        None,
        size,
        font,
        target,
        find,
        Some(logical),
        None,
        None,
    )
}

/// Rich text whose pull request links draw their state glyphs, from a
/// paragraph's [`markdown::Text::inlines`].
pub(super) fn labelled_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    inlines: Option<Arc<markdown::Inlines>>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<Logical>,
) -> Element<'static, Message> {
    build_text(
        spans, inlines, size, font, target, find, logical, None, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn display_math_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    inlines: Option<Arc<markdown::Inlines>>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<Logical>,
    display_room: std::rc::Rc<std::cell::Cell<f32>>,
) -> Element<'static, Message> {
    build_text(
        spans,
        inlines,
        size,
        font,
        target,
        find,
        logical,
        None,
        Some(display_room),
    )
}

pub(super) fn text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
) -> Element<'static, Message> {
    build_text(spans, None, size, font, target, find, None, None, None)
}
pub(super) fn flow_source(
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Logical,
    flow: flow_layout::Handle,
) -> Element<'static, Message> {
    flow_source_optional(size, font, target, find, Some(logical), flow)
}
pub(super) fn flow_source_optional(
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<Logical>,
    flow: flow_layout::Handle,
) -> Element<'static, Message> {
    let ready = flow.borrow().prepared();
    let spans = ready
        .as_ref()
        .map_or_else(|| Arc::from([]), |ready| ready.spans.clone());
    let plain: Arc<str> = ready
        .as_ref()
        .map_or_else(|| Arc::from(""), |ready| ready.plain.clone());
    let highlights = if find.is_some() {
        flow.borrow_mut().find_highlights(target)
    } else {
        super::find_navigation::Marks::default()
    };
    let body = Element::new(Selectable {
        find_enabled: find.is_some(),
        inlines: None,
        display_room: None,
        logical,
        flow: Some(flow),
        _flow_ready: ready,
        matches: highlights,
        spans,
        plain,
        size,
        font,
        target,
    });
    if find.is_some() {
        Element::new(FlowFindNotice {
            body,
            caption: design::caption(
                "Find highlights limited to the first 4096 matches in this block.",
            )
            .into(),
        })
    } else {
        body
    }
}

/// The text element is retained while asynchronous Find completes. The notice
/// therefore follows the exact ready prefix held by its native tree too.
struct FlowFindNotice {
    body: Element<'static, Message>,
    caption: Element<'static, Message>,
}
impl FlowFindNotice {
    fn truncated(&self, tree: &Tree) -> bool {
        let state = tree.children[0].state.downcast_ref::<State>();
        state
            .flow
            .as_ref()
            .zip(state.flow_ready.as_ref())
            .is_some_and(|(flow, ready)| {
                state.target.is_some_and(|target| {
                    flow.borrow_mut()
                        .find_highlights_for(target, &ready.plain)
                        .truncated()
                })
            })
    }
}
impl Widget<Message, cosmic::Theme, cosmic::Renderer> for FlowFindNotice {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        let mut children = layout.children();
        let body = self.body.as_widget().a11y_nodes(
            children
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            &tree.children[0],
            cursor,
        );
        if *tree.state.downcast_ref::<bool>() && self.truncated(tree) {
            iced_accessibility::A11yTree::join(
                [
                    body,
                    self.caption.as_widget().a11y_nodes(
                        children
                            .next()
                            .unwrap()
                            .with_virtual_offset(layout.virtual_offset()),
                        &tree.children[1],
                        cursor,
                    ),
                ]
                .into_iter(),
            )
        } else {
            body
        }
    }
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<bool>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(false)
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.body), Tree::new(&self.caption)]
    }
    fn diff(&mut self, tree: &mut Tree) {
        tree.children[0].diff(&mut self.body);
        tree.children[1].diff(&mut self.caption);
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let body = self
            .body
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let shown = self.truncated(tree);
        *tree.state.downcast_mut::<bool>() = shown;
        let caption = if shown {
            self.caption.as_widget_mut().layout(
                &mut tree.children[1],
                renderer,
                &layout::Limits::new(
                    Size::ZERO,
                    Size::new(
                        limits.max().width,
                        (limits.max().height - body.size().height).max(0.0),
                    ),
                ),
            )
        } else {
            layout::Node::new(Size::ZERO)
        };
        let height = caption.size().height;
        let body_height = body.size().height;
        let size = limits.resolve(
            Length::Shrink,
            Length::Shrink,
            Size::new(
                body.size().width.max(caption.size().width),
                body_height + height,
            ),
        );
        layout::Node::with_children(
            size,
            vec![body, caption.move_to(Point::new(0.0, body_height))],
        )
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let mut children = layout.children();
        self.body.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            defaults,
            children
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            cursor,
            viewport,
        );
        if *tree.state.downcast_ref::<bool>() && self.truncated(tree) {
            self.caption.as_widget().draw(
                &tree.children[1],
                renderer,
                theme,
                defaults,
                children
                    .next()
                    .unwrap()
                    .with_virtual_offset(layout.virtual_offset()),
                cursor,
                viewport,
            );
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
        self.body.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if self.truncated(tree) != *tree.state.downcast_ref::<bool>() {
            shell.invalidate_layout();
        }
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.body.as_widget_mut().operate(
            &mut tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
            renderer,
            operation,
        );
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        self.body.as_widget().mouse_interaction(
            &tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(layout.virtual_offset()),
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
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>>
    {
        let offset = layout.virtual_offset();
        self.body.as_widget_mut().overlay(
            &mut tree.children[0],
            layout
                .children()
                .next()
                .unwrap()
                .with_virtual_offset(offset),
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
pub(super) fn flow_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Logical,
    flow: flow_layout::Handle,
) -> Element<'static, Message> {
    build_text(
        spans,
        None,
        size,
        font,
        target,
        find,
        Some(logical),
        Some(flow),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    inlines: Option<Arc<markdown::Inlines>>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<Logical>,
    flow: Option<flow_layout::Handle>,
    display_room: Option<std::rc::Rc<std::cell::Cell<f32>>>,
) -> Element<'static, Message> {
    let plain: Arc<str> = spans
        .iter()
        .map(|span| span.text.as_ref())
        .collect::<String>()
        .into();
    let highlights = if find.is_some() {
        super::find_navigation::inline_highlights(target, &plain)
    } else {
        super::find_navigation::Marks::default()
    };
    let truncated = highlights.truncated();
    let flow_ready = flow.as_ref().and_then(|flow| flow.borrow().prepared());
    let body = Element::new(Selectable {
        find_enabled: find.is_some(),
        _flow_ready: flow_ready,
        inlines,
        display_room,
        spans,
        plain,
        size,
        font,
        target,
        logical,
        flow,
        matches: highlights,
    });
    if truncated {
        widget::column::with_children(vec![
            design::caption("Find highlights limited to the first 4096 matches in this block.")
                .into(),
            body,
        ])
        .width(iced::Length::Fill)
        .into()
    } else {
        body
    }
}

pub(super) fn plain(
    text: impl Into<String>,
    size: f32,
    font: iced::Font,
    target: Target,
) -> Element<'static, Message> {
    self::text(
        vec![Span::new(text.into())].into(),
        size.into(),
        font,
        target,
        None,
    )
}

struct Selectable {
    find_enabled: bool,
    /// The paragraph's pull request link glyphs; a flow layout carries its
    /// own with the spans it shaped.
    inlines: Option<Arc<markdown::Inlines>>,
    /// The enclosing column width recorded outside a display-math horizontal
    /// scrollable so layout and drawing agree on [`math::Formula::fit_scale`].
    display_room: Option<std::rc::Rc<std::cell::Cell<f32>>>,
    flow: Option<flow_layout::Handle>,
    /// Never read: it keeps the geometry the widget was built from, and that
    /// geometry's admission, alive for as long as the widget is.
    _flow_ready: Option<Arc<flow_layout::Prepared>>,
    logical: Option<Logical>,
    matches: super::find_navigation::Marks,
    spans: Arc<[Span<'static, markdown::Uri>]>,
    plain: Arc<str>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
}

impl Selectable {
    #[cfg(test)]
    fn selected_spans(&self, state: &State) -> Arc<[Span<'static, markdown::Uri>]> {
        let start = state.anchor.min(state.end);
        let end = state.anchor.max(state.end);
        if start == end && self.matches.is_empty() {
            return self.spans.clone();
        }
        let mut offset = 0;
        let mut result = Vec::new();
        for span in self.spans.iter() {
            let next = offset + span.text.len();
            let lo = start.clamp(offset, next) - offset;
            let hi = end.clamp(offset, next) - offset;
            let mut boundaries = vec![0, lo, hi, span.text.len()];
            let first = self.matches.partition_point(|found| found.end <= offset);
            let last = self.matches.partition_point(|found| found.start < next);
            let matching = &self.matches[first..last];
            for found in matching {
                boundaries.push(found.start.clamp(offset, next) - offset);
                boundaries.push(found.end.clamp(offset, next) - offset);
            }
            boundaries.sort_unstable();
            boundaries.dedup();
            for pair in boundaries.windows(2) {
                let range = pair[0]..pair[1];
                let selected = range.start >= lo && range.end <= hi && lo != hi;
                let position = offset + range.start;
                let candidate = matching.partition_point(|found| found.end <= position);
                let found = matching
                    .get(candidate)
                    .is_some_and(|found| found.contains(&position));
                if range.is_empty() {
                    continue;
                }
                let mut part = span.clone();
                part.text = span.text[range].to_owned().into();
                if selected || found {
                    part.highlight = Some(iced::advanced::text::Highlight {
                        background: if selected {
                            design::selection_wash(&cosmic::theme::active())
                        } else {
                            design::find_match_wash(&cosmic::theme::active())
                        }
                        .into(),
                        border: iced::Border::default(),
                    });
                }
                result.push(part);
            }
            offset = next;
        }
        result.into()
    }

    fn hit(&self, state: &State, position: Point) -> usize {
        state.hit(position)
    }

    /// Opens the link `index`, as a click on it does.
    fn open_link(&self, state: &State, index: usize, shell: &mut Shell<'_, Message>) {
        if let Some(stop) = state.stops.get(index) {
            shell.publish(action(Action::OpenSharedDocument(
                self.target,
                stop.link.clone(),
            )));
        }
    }

    /// What `key` does on the link `index`, which has the keyboard: Enter
    /// opens it, and Space opens a pull request's card. Space on any other
    /// link is left to the window, which has it press whatever has the
    /// keyboard as Enter does, and a menu key to the menu over the text.
    fn press_link(
        &self,
        state: &mut State,
        index: usize,
        key: &keyboard::Key,
        modifiers: keyboard::Modifiers,
        repeat: bool,
        shell: &mut Shell<'_, Message>,
    ) {
        use keyboard::key::Named;
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return;
        }
        let shift = modifiers.shift();
        let has_card = state
            .stops
            .get(index)
            .is_some_and(|stop| stop.tip.is_some());
        let enter = !shift && *key == keyboard::Key::Named(Named::Enter);
        let space = !shift && matches!(key.as_ref(), keyboard::Key::Character(" "));
        if !(enter || (has_card && space)) {
            return;
        }
        // Taken while it is held down too, when it does nothing more.
        shell.capture_event();
        if repeat {
            return;
        }
        if enter {
            self.open_link(state, index, shell);
        } else if state.open_card(index, self.target, iced::time::Instant::now()) {
            shell.invalidate_layout();
            shell.request_redraw();
        }
    }

    /// Those of `matches` to draw, and which of them Find is at. Read as they
    /// are painted, so stepping to another match rebuilds nothing.
    fn marks<'a>(&self, matches: &'a [std::ops::Range<usize>]) -> Matches<'a> {
        let all = Matches {
            ranges: matches,
            current: 0..0,
        };
        let logical = self.logical.as_ref();
        let Some((logical, owner)) = logical
            .and_then(|logical| Some((logical, logical.owner?)))
            .filter(|_| self.find_enabled && !matches.is_empty())
        else {
            return all;
        };
        match find_navigation::marking(self.target, owner) {
            None => Matches::default(),
            Some(false) => all,
            Some(true) => Matches {
                current: find_navigation::quoted(
                    self.target,
                    (logical.identity, logical.start),
                    matches,
                ),
                ..all
            },
        }
    }

    /// Draws the text, or what stands in for it.
    fn draw_text(
        &self,
        state: &State,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        viewport: &Rectangle,
    ) {
        if let Some(flow) = &state.flow {
            if let Some(ready) = &state.flow_ready {
                let matches = if self.find_enabled {
                    flow.borrow_mut()
                        .find_highlights_for(self.target, &ready.plain)
                } else {
                    super::find_navigation::Marks::default()
                };
                self.draw_prepared(
                    state,
                    ready,
                    renderer,
                    theme,
                    defaults,
                    layout,
                    viewport,
                    &matches,
                    state.anchor.min(state.end)..state.anchor.max(state.end),
                    false,
                );
            } else if let Some(stand_in) = &state.stand_in {
                let _stand_in =
                    crate::ui_trace::part(crate::ui_trace::Phase::Draw, "long text stand-in");
                // Keep showing the previous layout (UI-thread paragraph or
                // prior Flow snapshot) until the new Flow layout arrives.
                match stand_in {
                    StandIn::Paragraph {
                        paragraph,
                        spans,
                        inlines,
                    } => paint_shaped(
                        renderer,
                        theme,
                        defaults,
                        layout.position(),
                        viewport,
                        paragraph,
                        spans,
                        inlines.as_deref(),
                        &Matches::default(),
                        0..0,
                        self.size,
                        state
                            .shape
                            .map_or(f32::INFINITY, |shape| shape.bounds.width),
                    ),
                    StandIn::Flow(prepared) => {
                        let selection = if Arc::ptr_eq(&state.plain, &prepared.plain) {
                            state.anchor.min(state.end)..state.anchor.max(state.end)
                        } else {
                            0..0
                        };
                        self.draw_prepared(
                            state,
                            prepared,
                            renderer,
                            theme,
                            defaults,
                            layout,
                            viewport,
                            &[],
                            selection,
                            true,
                        );
                    }
                }
            } else if let Some(shape) = state.shape {
                let failed = flow.borrow().failed();
                let label = state.flow_label(failed);
                // Counts, under `CAGENTS_UI_TRACE`, blank grace-period frames
                // separately from "Loading…" placeholder and failure frames.
                let trace_label = if failed {
                    "long text failed"
                } else if label.is_some() {
                    "long text loading"
                } else {
                    "long text blank"
                };
                let _waiting = crate::ui_trace::part(crate::ui_trace::Phase::Draw, trace_label);
                let Some(label) = label else {
                    return;
                };
                renderer.fill_text(
                    shape.text(label.to_owned()),
                    layout.position(),
                    defaults.text_color,
                    *viewport,
                );
            }
            return;
        }
        let paragraph = state.paragraph();
        let matches = self.marks(&self.matches);
        let spans = state.spans.as_deref().unwrap_or(&self.spans);
        let formula_room = self.display_room.as_ref().map_or_else(
            || {
                state
                    .shape
                    .map_or(f32::INFINITY, |shape| shape.bounds.width)
            },
            |room| room.get(),
        );
        paint_shaped(
            renderer,
            theme,
            defaults,
            layout.position(),
            viewport,
            paragraph,
            spans,
            self.inlines.as_deref(),
            &matches,
            state.anchor.min(state.end)..state.anchor.max(state.end),
            self.size,
            formula_room,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_prepared(
        &self,
        state: &State,
        prepared: &Arc<flow_layout::Prepared>,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        viewport: &Rectangle,
        matches: &[std::ops::Range<usize>],
        selection: std::ops::Range<usize>,
        clip_to_bounds: bool,
    ) {
        let matches = self.marks(matches);
        let clip = if clip_to_bounds
            && (prepared.bounds.width > layout.bounds().width + 0.5
                || prepared.bounds.height > layout.bounds().height + 0.5)
        {
            layout.bounds().intersection(viewport).unwrap_or(*viewport)
        } else {
            *viewport
        };
        let top = (clip.y - layout.bounds().y).max(0.0);
        // LayoutGlyph exposes placed advances rather than exact ink
        // outlines. Keep four ems of raster overscan on either edge;
        // native font/edge fixtures qualify the supported fonts.
        let overscan = self.size.0 * 4.0;
        let left = clip.x - layout.bounds().x - overscan;
        let right = clip.x + clip.width - layout.bounds().x + overscan;
        let bottom = top + clip.height + self.size.0 * 1.3;
        let key = (
            Arc::downgrade(prepared),
            [
                top.to_bits(),
                bottom.to_bits(),
                left.to_bits(),
                right.to_bits(),
            ],
        );
        let mut cached = state.flow_projection.borrow_mut();
        if cached
            .as_ref()
            .is_none_or(|(owner, bounds, _)| !owner.ptr_eq(&key.0) || *bounds != key.1)
        {
            *cached = prepared
                .projection_rect(top, bottom, left, right)
                .map(|projection| (key.0, key.1, projection));
        }
        if let Some((_, _, projection)) = cached.as_ref() {
            let paint = |renderer: &mut cosmic::Renderer| {
                flow_layout::paint(
                    renderer,
                    projection,
                    &prepared.spans,
                    prepared.inlines.as_deref(),
                    state
                        .shape
                        .map_or(f32::INFINITY, |shape| shape.bounds.width),
                    &matches,
                    selection,
                    self.size,
                    layout.position(),
                    theme,
                    defaults,
                    &clip,
                );
            };
            if clip != *viewport {
                renderer.with_layer(clip, paint);
            } else {
                paint(renderer);
            }
        }
    }
}

/// The matches to paint in a text, in order, and which of them Find is at.
#[derive(Clone, Default)]
pub(super) struct Matches<'a> {
    pub ranges: &'a [std::ops::Range<usize>],
    pub current: std::ops::Range<usize>,
}
impl<'a> Matches<'a> {
    /// The matches in the runs that are painted alike, and whether Find is at
    /// those.
    pub(super) fn apart(&self) -> [(&'a [std::ops::Range<usize>], bool); 3] {
        let (before, rest) = self.ranges.split_at(self.current.start);
        let (current, after) = rest.split_at(self.current.len());
        [(before, false), (current, true), (after, false)]
    }
}

/// Paint byte-range backgrounds against the existing shaped glyph runs. This
/// is independent of syntax span count and never reshapes selected text.
/// The bytes of each formula's span, in order.
pub(super) fn formula_bytes(
    spans: &[Span<'static, markdown::Uri>],
    inlines: Option<&markdown::Inlines>,
) -> Vec<std::ops::Range<usize>> {
    let Some(inlines) = inlines.filter(|inlines| !inlines.formulas.is_empty()) else {
        return Vec::new();
    };
    let mut formulas = inlines.formulas.iter().map(|(index, _)| *index).peekable();
    let mut bytes = Vec::with_capacity(inlines.formulas.len());
    let mut offset = 0;
    for (index, span) in spans.iter().enumerate() {
        let end = offset + span.text.len();
        if formulas.next_if_eq(&index).is_some() {
            bytes.push(offset..end);
        }
        offset = end;
    }
    bytes
}

/// `ranges` widened to the whole of each formula they touch: a formula is
/// one box, washed whole or not at all, as it copies whole.
pub(super) fn whole_formulas<'a>(
    ranges: &'a [std::ops::Range<usize>],
    formulas: &[std::ops::Range<usize>],
) -> std::borrow::Cow<'a, [std::ops::Range<usize>]> {
    let touched = |range: &std::ops::Range<usize>| {
        let first = formulas.partition_point(|formula| formula.end <= range.start);
        formulas[first..]
            .iter()
            .take_while(|formula| formula.start < range.end)
            .fold(None, |whole: Option<std::ops::Range<usize>>, formula| {
                Some(whole.map_or(formula.clone(), |whole| whole.start..formula.end))
            })
            .filter(|_| !range.is_empty())
    };
    if !ranges.iter().any(|range| touched(range).is_some()) {
        return std::borrow::Cow::Borrowed(ranges);
    }
    let mut widened: Vec<std::ops::Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let range = match touched(range) {
            Some(whole) => range.start.min(whole.start)..range.end.max(whole.end),
            None => range.clone(),
        };
        match widened.last_mut() {
            Some(last) if !range.is_empty() && range.start <= last.end => {
                last.end = last.end.max(range.end);
            }
            _ => widened.push(range),
        }
    }
    std::borrow::Cow::Owned(widened)
}
/// Paints a paragraph shaped on the UI thread from `spans`: its inline
/// surfaces, Find `matches` and `selection` washes, decorations, pull request
/// glyphs and formulas, then its glyphs.
#[allow(clippy::too_many_arguments)]
fn paint_shaped(
    renderer: &mut cosmic::Renderer,
    theme: &cosmic::Theme,
    defaults: &renderer::Style,
    position: Point,
    viewport: &Rectangle,
    paragraph: &ParagraphBuffer,
    spans: &[Span<'static, markdown::Uri>],
    inlines: Option<&markdown::Inlines>,
    matches: &Matches<'_>,
    selection: std::ops::Range<usize>,
    size: iced::Pixels,
    formula_room: f32,
) {
    let translation = position - Point::ORIGIN;
    // Preserve inline code surfaces, emphasis, links and strike-throughs
    // without allocating a second rich-text widget or shaped buffer.
    for (index, span) in spans.iter().enumerate() {
        if span.highlight.is_none() {
            continue;
        }
        for bounds in paragraph.span_bounds(index) {
            if let Some(highlight) = span.highlight {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle::new(
                            bounds.position()
                                - iced::Vector::new(span.padding.left, span.padding.top),
                            bounds.size() + Size::new(span.padding.x(), span.padding.y()),
                        ) + translation,
                        border: highlight.border,
                        ..Default::default()
                    },
                    highlight.background,
                );
            }
        }
    }
    let formulas = formula_bytes(spans, inlines);
    for (ranges, current) in matches.apart() {
        paint_find_marks(
            renderer,
            theme,
            paragraph,
            &whole_formulas(ranges, &formulas),
            translation,
            current,
        );
    }
    if !selection.is_empty() {
        paint_ranges(
            renderer,
            paragraph,
            &whole_formulas(&[selection], &formulas),
            translation,
            design::selection_wash(theme),
        );
    }
    // Decorations remain visible over opaque selection/Find backgrounds.
    for (index, span) in spans.iter().enumerate() {
        if !span.underline && !span.strikethrough {
            continue;
        }
        for bounds in paragraph.span_bounds(index) {
            let size = span.size.unwrap_or(size);
            let line_height = span.line_height.unwrap_or_default().to_absolute(size).0;
            let baseline = size.0 + (line_height - size.0) / 2.0;
            for (draw, shift) in [
                (span.underline, size.0 * 0.08),
                (span.strikethrough, size.0 / 2.0),
            ] {
                if draw {
                    renderer.fill_quad(
                        renderer::Quad {
                            bounds: Rectangle::new(
                                bounds.position()
                                    + translation
                                    + iced::Vector::new(0.0, baseline - shift),
                                Size::new(bounds.width, 1.0),
                            ),
                            ..Default::default()
                        },
                        span.color.unwrap_or(defaults.text_color),
                    );
                }
            }
        }
    }
    for (index, glyph) in inlines.iter().flat_map(|inlines| inlines.glyphs.iter()) {
        let Some(span) = spans.get(*index) else {
            continue;
        };
        // A label wider than the line can be split even inside its
        // glyph's room; the glyph goes once, where the label starts.
        if let Some(bounds) = paragraph.span_bounds(*index).into_iter().next() {
            pull_request_links::draw_glyph(
                renderer,
                *glyph,
                bounds + translation,
                span.size.unwrap_or(size).0,
                theme,
                *viewport,
            );
        }
    }
    if let Some(inlines) = inlines {
        draw_formulas(
            renderer,
            paragraph.buffer(),
            spans,
            inlines,
            translation,
            formula_room,
            size,
            defaults.text_color,
            *viewport,
        );
    }
    renderer.fill_paragraph(paragraph, position, defaults.text_color, *viewport);
}

/// Draws the formulas `inlines` places among the spans laid out in
/// `buffer`, whose origin is at `origin`, each over its box where it starts,
/// on its line's baseline, scaled to fit `room` when it is wider.
pub(super) fn draw_formulas(
    renderer: &mut cosmic::Renderer,
    buffer: &iced::advanced::graphics::text::cosmic_text::Buffer,
    spans: &[Span<'static, markdown::Uri>],
    inlines: &markdown::Inlines,
    origin: iced::Vector,
    room: f32,
    size: iced::Pixels,
    text_color: iced::Color,
    clip: Rectangle,
) {
    if inlines.formulas.is_empty() {
        return;
    }
    let mut drawn = vec![false; inlines.formulas.len()];
    for run in buffer.layout_runs() {
        if run.line_top + run.line_height + origin.y < clip.y
            || run.line_top + origin.y > clip.y + clip.height
        {
            continue;
        }
        for glyph in run.glyphs {
            let Ok(found) = inlines
                .formulas
                .binary_search_by_key(&glyph.metadata, |(span, _)| *span)
            else {
                continue;
            };
            // The box is the formula's first glyph; the rest take no room.
            if std::mem::replace(&mut drawn[found], true) {
                continue;
            }
            let span = spans.get(glyph.metadata);
            math::draw(
                renderer,
                &inlines.formulas[found].1,
                origin.x + glyph.x.min(glyph.x + glyph.w),
                origin.y + run.line_y,
                room,
                span.and_then(|span| span.size).unwrap_or(size).0,
                math::ink(span.and_then(|span| span.color), text_color),
                clip,
            );
        }
    }
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Selectable {
    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Action as A11yAction, HasPopup, Node, Rect, Role};
        use iced_accessibility::{A11yNode, A11yTree};
        let state = tree.state.downcast_ref::<State>();
        let mut bounds = layout.bounds();
        bounds.x -= layout.virtual_offset().x;
        bounds.y -= layout.virtual_offset().y;
        let mut node = Node::new(Role::Label);
        node.set_value(state.plain.to_string());
        node.set_bounds(Rect::new(
            bounds.x as f64,
            bounds.y as f64,
            (bounds.x + bounds.width) as f64,
            (bounds.y + bounds.height) as f64,
        ));
        if state.stops.is_empty() {
            return A11yTree::leaf(node, state.a11y_id.clone());
        }
        let spans = state.stops_from.as_deref().unwrap_or_default();
        let opener = state.link.as_ref().and_then(|link| link.from.as_ref());
        let links = state
            .stops
            .iter()
            .zip(state.stop_lines())
            .map(|(stop, lines)| {
                let mut link = Node::new(Role::Link);
                link.set_label(match &stop.tip {
                    Some(tip) => tip.text().to_owned(),
                    None => spans
                        .get(stop.spans.clone())
                        .unwrap_or_default()
                        .iter()
                        .map(|span| span.text.as_ref())
                        .collect::<String>(),
                });
                link.set_url(stop.link.to_string());
                link.add_action(A11yAction::Focus);
                link.add_action(A11yAction::Click);
                if stop.tip.is_some() {
                    link.set_has_popup(HasPopup::Dialog);
                    link.set_expanded(opener == Some(&stop.id));
                }
                let bounds = enclosing(lines)
                    .map_or(bounds, |lines| lines + (bounds.position() - Point::ORIGIN));
                link.set_bounds(Rect::new(
                    bounds.x as f64,
                    bounds.y as f64,
                    (bounds.x + bounds.width) as f64,
                    (bounds.y + bounds.height) as f64,
                ));
                A11yTree::leaf(link, stop.id.clone())
            });
        let card = state.link.as_ref().and_then(|link| {
            link.card
                .a11y_nodes(link.translation + layout.virtual_offset(), cursor)
        });
        A11yTree::node_with_child_tree(
            A11yNode::new(node, state.a11y_id.clone()),
            A11yTree::join(links.chain(card)),
        )
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![]
    }
    fn diff(&mut self, _tree: &mut Tree) {}
    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        state.dirty = false;
        let same_target = state.target == Some(self.target);
        let same_logical = state
            .logical
            .as_ref()
            .map(|logical| (logical.identity, logical.start))
            == self
                .logical
                .as_ref()
                .map(|logical| (logical.identity, logical.start));
        let same_block = same_target && state.logical.is_some() && same_logical;
        let mut flow = self.flow.clone();
        if same_target
            && same_logical
            && let (Some(previous), Some(current)) = (&state.flow, &self.flow)
            && !std::rc::Rc::ptr_eq(previous, current)
            && previous.borrow_mut().adopt(&current.borrow())
        {
            flow = Some(previous.clone());
        }
        let same_flow = state
            .flow
            .as_ref()
            .zip(flow.as_ref())
            .is_some_and(|(old, current)| std::rc::Rc::ptr_eq(old, current));
        state.target = Some(self.target);
        state.logical = self.logical.clone();
        if !(same_target && same_logical) {
            // Another text's links are not these, wherever they lead.
            state.stops.clear();
            state.stop_lines.take();
            state.stops_from = None;
            state.focused_link = None;
            if state.card_is_keyed() {
                state.link = None;
            }
        }
        if state.spans.is_some() && !same_logical {
            // Nor is what was selected in it, even where the texts begin
            // alike. The transcript's selection highlights this one's own.
            state.anchor = 0;
            state.end = 0;
            state.dragging = false;
        }
        if !same_flow {
            let previous_ready = state.flow_ready.take();
            state.flow_waiting = None;
            state.flow_seen_frame = None;
            state.flow_placeholder = false;
            // Text that grew long enough to be laid out off the UI thread, or
            // was rewritten in place (such as streamed markdown closing
            // `**bold**`), shows its previous layout until its new layout
            // arrives; text of another block or transcript never stands in.
            state.stand_in =
                if self.flow.is_some() && same_block {
                    previous_ready
                        .map(StandIn::Flow)
                        .or_else(|| {
                            state.paragraph.take().zip(state.spans.clone()).map(
                                |(paragraph, spans)| StandIn::Paragraph {
                                    paragraph,
                                    spans,
                                    inlines: state.inlines.clone(),
                                },
                            )
                        })
                        .or_else(|| state.stand_in.take())
                } else {
                    None
                };
            if !matches!(state.stand_in, Some(StandIn::Flow(_))) {
                state.flow_projection.borrow_mut().take();
            }
        }
        state.flow = flow;
        if state
            .spans
            .as_ref()
            .is_none_or(|previous| !Arc::ptr_eq(previous, &self.spans))
        {
            if if self.flow.is_some() {
                !same_flow
            } else {
                !self.plain.starts_with(state.plain.as_ref())
            } {
                state.identity = keyboard_owner::identity();
                state.anchor = 0;
                state.end = 0;
                state.dragging = false;
            }
            if state.flow.is_none() || !same_flow {
                state.plain = self.plain.clone();
                state.inlines = self.inlines.clone();
            }
        }
        // Selection bytes cannot outlive a streamed paragraph's replacement.
        if state.flow.is_none() {
            state.validate_selection(&self.plain);
        }
        let shape = Shape {
            bounds: limits.max(),
            size: self.size,
            font: self.font,
        };
        if let Some(flow) = state.flow.clone() {
            state.paragraph.take();
            state.spans = Some(self.spans.clone());
            state.shape = Some(shape);
            let mut flow = flow.borrow_mut();
            flow.configure(shape.bounds.width, self.size, self.font);
            flow.bind_target(self.target);
            let previous_ready = state.flow_ready.take();
            state.flow_ready = flow.prepared();
            if let Some(ready) = &state.flow_ready {
                if let Some(started) = state.flow_waiting.take() {
                    let still_in_view = state.flow_seen_frame.is_none_or(|seen| {
                        flow_layout::current_redraw_frame(self.target)
                            .is_none_or(|frame| seen == frame)
                    });
                    if still_in_view {
                        crate::ui_trace::sample(
                            crate::ui_trace::Phase::Draw,
                            "long text wait",
                            iced::time::Instant::now().saturating_duration_since(started),
                        );
                    }
                }
                state.stand_in = None;
                state.flow_seen_frame = None;
                state.flow_placeholder = false;
                state.plain = ready.plain.clone();
                state.inlines = ready.inlines.clone();
                state.spans = Some(ready.spans.clone());
            } else if let Some(previous) = previous_ready {
                // Width or typography changed on an already-ready Flow block:
                // keep the previous Flow layout standing in until the re-laid
                // layout arrives instead of flashing blank.
                state.stand_in = Some(StandIn::Flow(previous));
            } else if state.stand_in.is_none()
                && let Some(logical) = &state.logical
                && let Some(recovered) = flow_layout::take_relayout_stand_in(
                    self.target,
                    logical.identity,
                    logical.start,
                )
            {
                // A multi-pass anchored relayout (e.g. window resize) briefly
                // evicted this row on pass 1 and re-mounted it on pass 2: keep
                // its prior Flow layout standing in until the new width shapes.
                state.stand_in = Some(StandIn::Flow(recovered));
            }
            state.validate_selection(&state.plain.clone());
            if flow.failed() {
                state.stand_in = None;
            }
            if state.flow_ready.is_none() && !matches!(state.stand_in, Some(StandIn::Flow(_))) {
                state.flow_projection.borrow_mut().take();
            }
            // Text standing in for a pending layout rewraps to the current
            // width when it is a UI-thread paragraph, and takes the room it is
            // drawn in, so the message grows once, when the layout arrives,
            // rather than first jumping to an estimate of it.
            if let Some(StandIn::Paragraph { paragraph, .. }) = &mut state.stand_in {
                match paragraph.compare(shape.text(())) {
                    iced::advanced::text::Difference::None => {}
                    iced::advanced::text::Difference::Bounds => {
                        paragraph.resize(shape.bounds);
                    }
                    iced::advanced::text::Difference::Shape => state.stand_in = None,
                }
            }
            let bounds = match &state.stand_in {
                Some(StandIn::Paragraph { paragraph, .. }) => paragraph.min_bounds(),
                Some(StandIn::Flow(prepared)) => prepared.bounds,
                None => flow.bounds(state.plain.len()),
            };
            state.sync_relayout_stand_in();
            state.sync_stops();
            return layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, bounds));
        }
        state.relayout_stand_in.0 = None;
        let effective_spans: Arc<[Span<'static, markdown::Uri>]> = if let Some(room) =
            &self.display_room
            && let Some(inlines) = &self.inlines
            && let [(span_index, formula)] = &*inlines.formulas
            && formula.display
            && let Some(span) = self.spans.get(*span_index)
        {
            let text_size = span.size.unwrap_or(self.size).0;
            let fit = formula.fit_scale(room.get(), text_size);
            if (fit - 1.0).abs() >= f32::EPSILON {
                let line = match iced::widget::text::LineHeight::default() {
                    iced::widget::text::LineHeight::Relative(line) => line,
                    iced::widget::text::LineHeight::Absolute(_) => 1.3,
                };
                let mut scaled = self.spans.to_vec();
                scaled[*span_index] = span
                    .clone()
                    .inline_box(formula.advance() * fit)
                    .line_height(iced::widget::text::LineHeight::Relative(
                        formula.line_height_scaled(line, fit),
                    ));
                scaled.into()
            } else {
                self.spans.clone()
            }
        } else {
            self.spans.clone()
        };
        if state
            .spans
            .as_ref()
            .is_none_or(|previous| !Arc::ptr_eq(previous, &effective_spans))
        {
            // Each publication of a growing message parses into new span
            // allocations, settled blocks included. Spans that shape alike
            // keep their paragraph: `Span`'s equality compares exactly what
            // `Paragraph::with_spans` shapes (text, size, line height, font,
            // colour), and the rest (links, highlights, decorations) is read
            // from `state.spans` when drawing and hit-testing.
            if state
                .spans
                .as_deref()
                .is_none_or(|previous| previous != &*effective_spans)
            {
                state.paragraph.take();
                state.stop_lines.take();
            }
            state.spans = Some(effective_spans);
        }
        if let Some(paragraph) = state.paragraph.get_mut() {
            match paragraph.compare(shape.text(())) {
                iced::advanced::text::Difference::None => {}
                iced::advanced::text::Difference::Bounds => paragraph.resize(shape.bounds),
                iced::advanced::text::Difference::Shape => {
                    state.paragraph.take();
                    state.stop_lines.take();
                }
            }
        }
        state.shape = Some(shape);
        state.sync_stops();
        let mut natural = state.paragraph().min_bounds();
        if state.empty_line_caret() {
            natural.height = natural.height.max(
                iced::widget::text::LineHeight::default()
                    .to_absolute(self.size)
                    .0,
            );
        }
        layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, natural))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &cosmic::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();
        state.settle_keyed();
        operation.custom(None, layout.bounds(), state);
        if state.stops.is_empty() {
            return;
        }
        state.stop_lines();
        let origin = layout.position() - Point::ORIGIN;
        let State {
            stops,
            stop_lines,
            focused_link,
            ..
        } = state;
        let lines = stop_lines.get().into_iter().flatten();
        for (index, (stop, lines)) in stops.iter().zip(lines).enumerate() {
            // A link of text that shows nothing yet keeps its place.
            let bounds = enclosing(lines).map_or(layout.bounds(), |lines| lines + origin);
            links::operate(
                operation,
                &stop.id,
                bounds,
                StopFocus {
                    focused: focused_link,
                    index,
                },
            );
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        if layout.bounds().intersection(viewport).is_none() {
            return;
        }
        let state = tree.state.downcast_ref::<State>();
        state.draw_link_focus(renderer, theme, layout.position() - Point::ORIGIN);
        self.draw_text(state, renderer, theme, defaults, layout, viewport);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &cosmic::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        if std::mem::take(&mut state.dirty) {
            shell.invalidate_layout();
            shell.request_redraw();
        }
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event {
            let in_view = layout.bounds().intersection(viewport).is_some();
            let active_frame = flow_layout::active_redraw_frame(self.target);
            if in_view {
                if state
                    .inlines
                    .as_ref()
                    .is_some_and(|inlines| !inlines.formulas.is_empty())
                {
                    math::frame(*now);
                }
                state.last_visible_frame = active_frame;
                if active_frame.is_some() {
                    flow_layout::note_scroll(self.target, viewport.y);
                }
            } else if active_frame.is_none() {
                state.last_visible_frame = None;
            }
            if let Some(flow) = &state.flow {
                if in_view {
                    let failed = flow.borrow().failed();
                    if let Some(request) = flow.borrow_mut().request() {
                        shell.publish(action(Action::FlowRequest(self.target, request)));
                    }
                    if state.flow_ready.is_none() && state.stand_in.is_none() && !failed {
                        let continuous = match (state.flow_seen_frame, active_frame) {
                            (Some(prev), Some(current)) => {
                                current == prev || current == prev.wrapping_add(1)
                            }
                            (None, Some(_)) => false,
                            (_, None) => true,
                        };
                        if !continuous {
                            state.flow_waiting = None;
                            state.flow_placeholder = false;
                        }
                        state.flow_seen_frame = active_frame;
                        let due = *state.flow_waiting.get_or_insert(*now) + FLOW_PLACEHOLDER_DELAY;
                        state.flow_placeholder = *now >= due;
                        if !state.flow_placeholder {
                            shell.request_redraw_at(due);
                        }
                    } else {
                        state.flow_waiting = None;
                        state.flow_seen_frame = None;
                        state.flow_placeholder = false;
                    }
                } else {
                    state.flow_waiting = None;
                    state.flow_seen_frame = None;
                    state.flow_placeholder = false;
                }
                flow.borrow_mut()
                    .set_find_visible(self.find_enabled && in_view);
                if self.find_enabled
                    && in_view
                    && let Some(id) = flow.borrow_mut().find_request_id(self.target)
                {
                    shell.publish(action(Action::FindHighlight(self.target, id)));
                }
            }
        }
        match event {
            // A press moves the keyboard to what it lands on.
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(iced::touch::Event::FingerPressed { .. })
                if state.focused_link.is_some() =>
            {
                state.focused_link = None;
                shell.request_redraw();
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            }) if !shell.is_event_captured() => {
                // Escape may just have closed the card, with no frame since
                // to hand its link the keyboard.
                if state.settle_keyed() {
                    shell.request_redraw();
                }
                if let Some(index) = state.focused_link {
                    self.press_link(state, index, key, *modifiers, *repeat, shell);
                }
            }
            // An assistive technology acts on a link through its accessible
            // node, which shares the stop's id.
            Event::A11y(id, request) => {
                use iced_accessibility::accesskit::Action as A11yAction;
                if let Some(index) = state.stop_index(id) {
                    match request.action {
                        A11yAction::Focus => {
                            state.focused_link = Some(index);
                            shell.request_redraw();
                        }
                        A11yAction::Click => self.open_link(state, index, shell),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        match event {
            // Neither the pointer nor text moving under it closes a card a
            // key opened, or opens another over it.
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft)
                if state.card_is_keyed() => {}
            Event::Mouse(mouse::Event::WheelScrolled { .. })
            | Event::Window(iced::window::Event::Unfocused)
                if state.card_is_keyed() =>
            {
                // The card closed itself on it.
                state.pressed = false;
                if state.settle_keyed() {
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                let position = cursor
                    .position_in(layout.bounds())
                    .filter(|_| !state.pressed && cursor.is_over(*viewport));
                let line = iced::widget::text::LineHeight::default()
                    .to_absolute(self.size)
                    .0;
                let now = iced::time::Instant::now();
                if state.hover(position, line, now) {
                    shell.request_redraw();
                }
                if let Some(at) = state.link.as_ref().and_then(|link| link.card.wakes_at(now)) {
                    shell.request_redraw_at(at);
                }
            }
            Event::Mouse(
                mouse::Event::CursorLeft
                | mouse::Event::ButtonPressed(_)
                | mouse::Event::WheelScrolled { .. },
            )
            | Event::Window(iced::window::Event::Unfocused) => {
                state.pressed = matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_)));
                // The card takes what lands on it, so this landed elsewhere.
                if state.link.take().is_some() {
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(_)) => state.pressed = false,
            Event::Window(iced::window::Event::RedrawRequested(now)) if state.link.is_some() => {
                // Text that moves under a still pointer, as a streamed
                // answer scrolls, is followed as the pointer moving would be.
                let position = cursor
                    .position_in(layout.bounds())
                    .filter(|_| !state.pressed && cursor.is_over(*viewport));
                let line = iced::widget::text::LineHeight::default()
                    .to_absolute(self.size)
                    .0;
                let closed = if state.card_is_keyed() {
                    state.settle_keyed()
                } else {
                    state.hover(position, line, *now)
                };
                if closed {
                    shell.request_redraw();
                }
                if let Some(link) = &mut state.link
                    && link.card.is_open(*now)
                    && !link.card.is_dismissed()
                {
                    let now_ms = epoch_ms();
                    // Built here rather than where the card is drawn, and
                    // laid out again with the window, so the card is never
                    // drawn with another content's layout.
                    if link.refresh(now_ms) {
                        shell.invalidate_layout();
                        shell.request_redraw();
                    }
                    // Its relative times move on with the minute.
                    shell.request_redraw_at(
                        *now + std::time::Duration::from_millis(60_000 - now_ms % 60_000),
                    );
                }
                if let Some(at) = state
                    .link
                    .as_ref()
                    .and_then(|link| link.card.wakes_at(*now))
                {
                    shell.request_redraw_at(at);
                }
            }
            _ => {}
        }
        if state.managed {
            return;
        }
        if matches!(event, Event::Window(iced::window::Event::Unfocused)) {
            state.dragging = false;
        }
        let previous = state.anchor.min(state.end)..state.anchor.max(state.end);
        let current_plain = state.plain.clone();
        state.validate_selection(&current_plain);
        let position = cursor.position_in(layout.bounds());
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.focused = position.is_some() && cursor.is_over(*viewport);
                if state.focused {
                    keyboard_owner::claim(state.identity);
                    state.anchor = self.hit(state, position.unwrap());
                    state.end = state.anchor;
                    state.dragging = true;
                    shell.capture_event();
                    shell.invalidate_layout();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if state.dragging => {
                if let Some(position) = cursor.position() {
                    state.end = self.hit(
                        state,
                        position - iced::Vector::new(layout.bounds().x, layout.bounds().y),
                    );
                    shell.capture_event();
                    shell.invalidate_layout();
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if state.dragging => {
                state.dragging = false;
                if let Some(position) = cursor.position() {
                    state.end = self.hit(
                        state,
                        position - iced::Vector::new(layout.bounds().x, layout.bounds().y),
                    );
                }
                if state.anchor == state.end
                    && let Some(position) = position
                    && let Some(link) = state.link(position)
                {
                    shell.publish(action(Action::OpenSharedDocument(self.target, link)));
                }
                shell.capture_event();
                shell.invalidate_layout();
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            }) if state.focused && keyboard_owner::owns(state.identity) && modifiers.command() => {
                let letter = crate::interaction::latin_key(key, *physical_key);
                if letter == Some('c') && state.anchor != state.end {
                    super::text_copy::invalidate();
                    clipboard.write(
                        iced::advanced::clipboard::Kind::Standard,
                        state.copied(state.anchor.min(state.end)..state.anchor.max(state.end)),
                    );
                    shell.capture_event();
                } else if letter == Some('a') {
                    state.anchor = 0;
                    state.end = state.plain.len();
                    shell.capture_event();
                    shell.invalidate_layout();
                }
            }
            _ => {}
        }
        if previous != (state.anchor.min(state.end)..state.anchor.max(state.end)) {
            shell.request_redraw();
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        _renderer: &cosmic::Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(*viewport)
            && let Some(position) = cursor.position_in(layout.bounds())
        {
            let state = tree.state.downcast_ref::<State>();
            if state.link(position).is_some() {
                mouse::Interaction::Pointer
            } else {
                mouse::Interaction::Text
            }
        } else {
            mouse::Interaction::None
        }
    }
    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        _renderer: &cosmic::Renderer,
        _viewport: &Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, cosmic::Theme, cosmic::Renderer>>
    {
        let state = tree.state.downcast_mut::<State>();
        state.settle_keyed();
        state.follow_opener();
        let link = state.link.as_mut()?;
        link.translation = translation;
        link.card.overlay(
            link.anchor + (layout.position() - Point::ORIGIN) + translation,
            iced::time::Instant::now(),
        )
    }
}

/// The answer #3002 reported inline code on, styled as chat prose is in
/// `theme`: three code spans among prose, one with spaces inside it.
#[cfg(test)]
pub(super) fn inline_code_answer_spans(
    theme: &cosmic::Theme,
) -> Arc<[Span<'static, markdown::Uri>]> {
    let content = markdown::Content::parse(
        "`[features].multi_agent` is deprecated. It still controls the V1 fallback. \
         `[agents].enabled = false` disables subagent tools even when the model selects a \
         subagent version, unless `[features].multi_agent_v2` is enabled.",
    );
    let markdown::Item::Paragraph(text) = &content.items()[0] else {
        panic!("the answer is one paragraph");
    };
    text.spans(design::markdown_settings(theme, design::text_transcript()).style)
}

#[cfg(test)]
mod flow_tests;
#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod tests;
