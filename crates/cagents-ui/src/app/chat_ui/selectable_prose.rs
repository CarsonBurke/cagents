//! Owned selectable rich text: selection uses the same shaped paragraph as prose.
use super::*;
use crate::text_selection::{hit, keyboard_owner, paint_ranges};
use iced::advanced::Renderer as _;
use iced::advanced::text::{Paragraph, Renderer as TextRenderer};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
    widget::{Tree, tree},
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
    focused: bool,
    /// The pull request link the pointer rests on, and its hover card.
    link: Option<LinkCard>,
    /// Whether a button is held over the text, as while a selection is
    /// dragged, whoever draws the selection.
    pressed: bool,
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

/// A pull request link the pointer rests on and the card it opens.
struct LinkCard {
    tip: Arc<pull_request_links::LinkTip>,
    /// The bounds of the part of the link under the pointer, in the text's
    /// frame.
    anchor: Rectangle,
    card: crate::interaction::HoverCard<Message>,
    /// What the card's content was read from, and the minute it was built
    /// in, so it is built again only when a fact or a relative time changes.
    shows: Option<(pull_request_links::Stamp, u64)>,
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

#[cfg(test)]
thread_local! {
    /// Paragraphs shaped synchronously on this thread, for frame measurements.
    pub(super) static SHAPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The room, size and font a block's spans are laid out with.
#[derive(Clone, Copy)]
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
        let mut last = None;
        for run in paragraph.buffer().layout_runs() {
            for glyph in run.glyphs {
                let bounds = Rectangle::new(
                    Point::new(glyph.x.min(glyph.x + glyph.w), run.line_top),
                    Size::new(glyph.w.abs(), run.line_height),
                );
                if prefixes[run.line_i] + glyph.start <= byte
                    && byte < prefixes[run.line_i] + glyph.end
                {
                    return Some(bounds);
                }
                last = Some(bounds);
            }
        }
        (byte == self.plain.len()).then_some(last).flatten()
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
            });
        }
        shown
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
}

impl Logical {
    pub(super) fn new(identity: u64, start: usize) -> Self {
        Self {
            identity,
            start,
            block: None,
        }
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
    build_text(spans, None, size, font, target, find, Some(logical), None)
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
    build_text(spans, inlines, size, font, target, find, logical, None)
}

pub(super) fn text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
) -> Element<'static, Message> {
    build_text(spans, None, size, font, target, find, None, None)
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
    )
}

fn build_text(
    spans: Arc<[Span<'static, markdown::Uri>]>,
    inlines: Option<Arc<markdown::Inlines>>,
    size: iced::Pixels,
    font: iced::Font,
    target: Target,
    find: Option<&str>,
    logical: Option<Logical>,
    flow: Option<flow_layout::Handle>,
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
                            design::accent_wash(&cosmic::theme::active())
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
                    matches,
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
    matches: &[std::ops::Range<usize>],
    selection: std::ops::Range<usize>,
    size: iced::Pixels,
    shape: Option<Shape>,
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
    paint_ranges(
        renderer,
        paragraph,
        &whole_formulas(matches, &formulas),
        translation,
        design::accent_wash(theme),
    );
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
            shape.map_or(f32::INFINITY, |shape| shape.bounds.width),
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
        _cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        use iced_accessibility::accesskit::{Node, Rect, Role};
        let mut bounds = layout.bounds();
        bounds.x -= layout.virtual_offset().x;
        bounds.y -= layout.virtual_offset().y;
        let mut node = Node::new(Role::Label);
        node.set_value(tree.state.downcast_ref::<State>().plain.to_string());
        node.set_bounds(Rect::new(
            bounds.x as f64,
            bounds.y as f64,
            (bounds.x + bounds.width) as f64,
            (bounds.y + bounds.height) as f64,
        ));
        iced_accessibility::A11yTree::leaf(node, tree.state.downcast_ref::<State>().a11y_id.clone())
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
                        crate::performance::ui_trace::sample(
                            crate::performance::ui_trace::Phase::Draw,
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
            return layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, bounds));
        }
        state.relayout_stand_in.0 = None;
        if state
            .spans
            .as_ref()
            .is_none_or(|previous| !Arc::ptr_eq(previous, &self.spans))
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
                .is_none_or(|previous| previous != &*self.spans)
            {
                state.paragraph.take();
            }
            state.spans = Some(self.spans.clone());
        }
        if let Some(paragraph) = state.paragraph.get_mut() {
            match paragraph.compare(shape.text(())) {
                iced::advanced::text::Difference::None => {}
                iced::advanced::text::Difference::Bounds => paragraph.resize(shape.bounds),
                iced::advanced::text::Difference::Shape => {
                    state.paragraph.take();
                }
            }
        }
        state.shape = Some(shape);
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
        operation.custom(None, layout.bounds(), tree.state.downcast_mut::<State>());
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
                let _stand_in = crate::performance::ui_trace::part(
                    crate::performance::ui_trace::Phase::Draw,
                    "long text stand-in",
                );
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
                        &[],
                        0..0,
                        self.size,
                        state.shape,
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
                let _waiting = crate::performance::ui_trace::part(
                    crate::performance::ui_trace::Phase::Draw,
                    trace_label,
                );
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
        paint_shaped(
            renderer,
            theme,
            defaults,
            layout.position(),
            viewport,
            paragraph,
            &self.spans,
            self.inlines.as_deref(),
            &self.matches,
            state.anchor.min(state.end)..state.anchor.max(state.end),
            self.size,
            state.shape,
        );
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
                state.pressed = matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_)))
                    && cursor.is_over(layout.bounds());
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
                if state.hover(position, line, *now) {
                    shell.request_redraw();
                }
                if let Some(link) = &mut state.link
                    && link.card.is_open(*now)
                    && !link.card.is_dismissed()
                {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |since| {
                            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                        });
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
        let link = tree.state.downcast_mut::<State>().link.as_mut()?;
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
    text.spans(design::markdown_settings(theme, design::TEXT_TRANSCRIPT).style)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_selection::visit_range_bounds;
    use unicode_segmentation::UnicodeSegmentation;

    #[test]
    fn selection_and_find_preserve_markdown_strikes_and_span_underlines() {
        use iced::advanced::renderer::{Headless, Renderer};

        let cached = CachedItem::new(
            &ItemContent::Text {
                text: "~~x       x~~".to_owned(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            crate::settings::SyntaxTheme::Auto,
        );
        let markdown::Item::Paragraph(text) = &cached.markdown.items()[0] else {
            panic!("fixture must render as an ordinary Markdown paragraph");
        };
        let authored = text.spans(markdown::Style::from(iced::Theme::Light));
        assert!(authored.iter().all(|span| span.strikethrough));
        for underline in [false, true] {
            // Integer decoration positions isolate an opaque foreground pixel
            // inside whitespace, where text glyphs cannot hide a lost stroke.
            let (size, line_height, stroke_y) = if underline {
                (25.0_f32, 31.0_f32, 26)
            } else {
                (20.0_f32, 24.0_f32, 12)
            };
            for mode in 0..3 {
                let mut renderer = crate::app::tests::headless_renderer();
                let spans: Arc<[_]> = authored
                    .iter()
                    .cloned()
                    .map(|mut span| {
                        span.color = Some(iced::Color::BLACK);
                        span.underline = underline;
                        span.strikethrough = !underline;
                        span.line_height =
                            Some(iced::widget::text::LineHeight::Absolute(line_height.into()));
                        span
                    })
                    .collect::<Vec<_>>()
                    .into();
                let plain: Arc<str> = spans
                    .iter()
                    .map(|span| span.text.as_ref())
                    .collect::<String>()
                    .into();
                let mut selectable = Selectable {
                    inlines: None,
                    find_enabled: true,
                    plain: plain.clone(),
                    spans,
                    matches: vec![].into(),
                    size: size.into(),
                    font: iced::Font::default(),
                    target: Target {
                        card: CardId::new(),
                        generation: 0,
                    },
                    logical: None,
                    flow: None,
                    _flow_ready: None,
                };
                let mut tree =
                    Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
                let node = selectable.layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
                );
                let state = tree.state.downcast_mut::<State>();
                let x = state
                    .paragraph()
                    .buffer()
                    .layout_runs()
                    .find_map(|run| {
                        run.glyphs
                            .iter()
                            .find(|glyph| run.text[glyph.start..glyph.end].trim().is_empty())
                            .map(|glyph| (glyph.x + glyph.w * 0.5) as usize)
                    })
                    .expect("fixture must contain a shaped whitespace region");
                match mode {
                    1 => {
                        state.anchor = 0;
                        state.end = plain.len();
                    }
                    2 => selectable.matches = vec![0..plain.len()].into(),
                    _ => {}
                }
                let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
                renderer.reset(viewport);
                selectable.draw(
                    &tree,
                    &mut renderer,
                    &cosmic::theme::active(),
                    &renderer::Style::default(),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &viewport,
                );
                let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
                assert_eq!(
                    &pixels[(stroke_y * 400 + x) * 4..][..4],
                    &[0, 0, 0, 255],
                    "decoration disappears over highlight: underline={underline}, mode={mode}"
                );
            }
        }
    }

    #[test]
    fn selection_paints_every_selected_glyph_across_bidirectional_visual_runs() {
        assert_bidirectional_paint(false);
    }

    #[test]
    fn find_paints_every_matching_glyph_across_bidirectional_visual_runs() {
        assert_bidirectional_paint(true);
    }

    #[test]
    fn selection_and_find_paint_only_the_hit_testable_part_of_a_ligature() {
        use iced::advanced::renderer::{Headless, Renderer};

        for (source, expected, rtl) in [("office affinity", "f", false), ("لا", "ل", true)] {
            for find in [false, true] {
                let mut renderer = crate::app::tests::headless_renderer();
                let mut selectable = Selectable {
                    inlines: None,
                    find_enabled: true,
                    plain: source.into(),
                    spans: vec![Span::new(source)].into(),
                    matches: vec![].into(),
                    size: 32.0.into(),
                    font: iced::Font::with_name("DejaVu Sans"),
                    target: Target {
                        card: CardId::new(),
                        generation: 0,
                    },
                    logical: None,
                    flow: None,
                    _flow_ready: None,
                };
                let mut tree =
                    Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
                let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
                let node = selectable.layout(&mut tree, &renderer, &limits);
                let state = tree.state.downcast_mut::<State>();
                let (start, end, x, y, width, count) = state
                    .paragraph()
                    .buffer()
                    .layout_runs()
                    .find_map(|run| {
                        run.glyphs.iter().find_map(|glyph| {
                            let cluster = &run.text[glyph.start..glyph.end];
                            let count = cluster.graphemes(true).count();
                            (count > 1).then(|| {
                                (
                                    glyph.start,
                                    glyph.start + cluster.graphemes(true).next().unwrap().len(),
                                    glyph.x,
                                    run.line_top,
                                    glyph.w / count as f32,
                                    count,
                                )
                            })
                        })
                    })
                    .expect("fixture font must shape a real multi-grapheme ligature");
                assert_eq!(
                    state.hit(Point::new(
                        x + width * if rtl { 0.25 } else { 0.75 },
                        y + 1.0
                    )),
                    end,
                    "the first ligature component must expose its own caret endpoint"
                );
                assert_eq!(&source[start..end], expected);
                if find {
                    selectable.matches = vec![start..end].into();
                } else {
                    state.anchor = start;
                    state.end = end;
                }
                let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
                renderer.reset(viewport);
                selectable.draw(
                    &tree,
                    &mut renderer,
                    &cosmic::theme::active(),
                    &renderer::Style::default(),
                    Layout::new(&node),
                    mouse::Cursor::Unavailable,
                    &viewport,
                );
                let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
                let color = if find {
                    design::accent_wash(&cosmic::theme::active())
                } else {
                    design::selection_wash(&cosmic::theme::active())
                }
                .into_rgba8();
                for part in 0..count {
                    let px = (x + width * (part as f32 + 0.5)) as usize;
                    let py = (y + 1.0) as usize;
                    let painted = pixels[(py * 400 + px) * 4..][..4]
                        .iter()
                        .zip(color)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 1);
                    assert_eq!(painted, part == 0, "ligature component {part}, find={find}");
                }
            }
        }
    }

    fn assert_bidirectional_paint(find: bool) {
        use iced::advanced::renderer::{Headless, Renderer};

        let mut renderer = crate::app::tests::headless_renderer();
        let source = "hello שלום world";
        let mut selectable = Selectable {
            inlines: None,
            find_enabled: true,
            plain: source.into(),
            spans: vec![Span::new(source)].into(),
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            logical: None,
            flow: None,
            _flow_ready: None,
        };
        let mut tree =
            Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0));
        selectable.layout(&mut tree, &renderer, &limits);
        // A logical selection cuts the RTL word and continues into LTR text.
        // Its selected glyphs are separated by an unselected visual glyph.
        let start = "hello ש".len();
        let state = tree.state.downcast_mut::<State>();
        if find {
            selectable.matches = vec![start..source.len()].into();
        } else {
            state.anchor = start;
            state.end = source.len();
        }
        let node = selectable.layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        let probes: Vec<_> = state
            .paragraph()
            .buffer()
            .layout_runs()
            .flat_map(|run| {
                run.glyphs.iter().map(move |glyph| {
                    (
                        glyph.start,
                        (glyph.x + glyph.w * 0.5) as usize,
                        (run.line_top + 1.0) as usize,
                    )
                })
            })
            .collect();
        let viewport = Rectangle::with_size(Size::new(400.0, 100.0));
        renderer.reset(viewport);
        selectable.draw(
            &tree,
            &mut renderer,
            &cosmic::theme::active(),
            &renderer::Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let pixels = renderer.screenshot(Size::new(400, 100), 1.0, iced::Color::WHITE);
        let selected = if find {
            design::accent_wash(&cosmic::theme::active())
        } else {
            design::selection_wash(&cosmic::theme::active())
        }
        .into_rgba8();
        for (byte, x, y) in probes {
            let pixel = &pixels[(y * 400 + x) * 4..][..4];
            let painted = pixel
                .iter()
                .zip(selected)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 1);
            assert_eq!(
                painted,
                byte >= start,
                "selection paint disagrees at source byte {byte}, pixel ({x}, {y}): {pixel:?}"
            );
        }
    }

    #[test]
    fn prose_exposes_full_text_and_stable_accessible_identity() {
        let mut element = text(
            vec![Span::new("α first\nβ second")].into(),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &crate::app::tests::headless_renderer(),
            &layout::Limits::new(Size::ZERO, Size::new(80.0, 40.0)),
        );
        assert!(node.size().width > 0.0 && node.size().width <= 80.0);
        assert!(node.size().height > 0.0 && node.size().height <= 40.0);
        let scrolled = Layout::with_offset(iced::Vector::new(12.0, 50.0), &node)
            .with_virtual_offset(iced::Vector::new(0.0, 37.0));
        let first = element
            .as_widget()
            .a11y_nodes(scrolled, &tree, mouse::Cursor::Unavailable);
        let second = element
            .as_widget()
            .a11y_nodes(scrolled, &tree, mouse::Cursor::Unavailable);
        assert_eq!(first.root()[0].id(), second.root()[0].id());
        let bounds = first.root()[0].node().bounds().unwrap();
        assert_eq!(
            (bounds.x0, bounds.y0, bounds.x1, bounds.y1),
            (
                12.0,
                13.0,
                12.0 + node.size().width as f64,
                13.0 + node.size().height as f64
            )
        );
        assert_eq!(first.root()[0].node().value(), Some("α first\nβ second"));
        assert_eq!(
            first.root()[0].node().role(),
            iced_accessibility::accesskit::Role::Label
        );
    }

    #[test]
    fn shaped_hit_testing_keeps_multiline_offsets_and_outside_drag_direction() {
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("α first\nβ second")].into();
        let selectable = Selectable {
            inlines: None,
            find_enabled: true,
            logical: None,
            flow: None,
            _flow_ready: None,
            plain: "α first\nβ second".into(),
            spans: spans.clone(),
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
        };
        let state = State {
            plain: selectable.plain.clone(),
            spans: Some(spans),
            shape: Some(Shape {
                bounds: Size::new(300.0, 200.0),
                size: selectable.size,
                font: selectable.font,
            }),
            ..Default::default()
        };
        let second = state
            .paragraph()
            .buffer()
            .layout_runs()
            .find(|run| run.line_i == 1)
            .unwrap();
        assert_eq!(
            selectable.hit(&state, Point::new(-20.0, second.line_top + 2.0)),
            "α first\n".len()
        );
        assert_eq!(selectable.hit(&state, Point::new(80.0, -20.0)), 0);
        assert_eq!(
            selectable.hit(&state, Point::new(0.0, 400.0)),
            selectable.plain.len()
        );
    }

    #[test]
    fn direct_paint_and_logical_navigation_use_bounded_unicode_glyph_geometry() {
        let renderer = crate::app::tests::headless_renderer();
        let source = "Latin fi e\u{301} αβ العربية text";
        let identity = 0x1234;
        let mut element = logical_text(
            vec![Span::new(source.to_owned())].into(),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            None,
            Logical::new(identity, 100),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(150.0, f32::INFINITY)),
        );
        let state = tree.state.downcast_ref::<State>();
        for (byte, ch) in source.char_indices().filter(|(_, ch)| !ch.is_whitespace()) {
            let mut painted = Vec::new();
            visit_range_bounds(state.paragraph(), &[byte..byte + ch.len_utf8()], |bounds| {
                painted.push(bounds)
            });
            assert!(
                !painted.is_empty(),
                "every selected grapheme paints its existing cluster"
            );
            for bounds in painted {
                assert!(bounds.x >= -0.5 && bounds.x + bounds.width <= 150.5);
                assert!(bounds.y >= -0.5 && bounds.y + bounds.height <= node.size().height + 0.5);
            }
            assert!(state.logical_byte_bounds(identity, 100 + byte).is_some());
        }
        assert!(state.logical_byte_bounds(identity, 99).is_none());
        assert!(state.logical_byte_bounds(identity + 1, 100).is_none());
        assert_eq!(
            state.paragraph_builds.get(),
            1,
            "paint/navigation reuse the same paragraph"
        );
    }

    #[test]
    fn a_republished_paragraph_keeps_its_shape_until_its_spans_change() {
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let linked =
            |color: Option<iced::Color>, link: &str| -> Arc<[Span<'static, markdown::Uri>]> {
                vec![
                    Span::new("A settled paragraph of a streaming answer. ".repeat(8))
                        .color_maybe(color),
                    Span::new("linked").link(markdown::Uri::from(link)),
                ]
                .into()
            };
        let spans = |color: Option<iced::Color>| linked(color, "source.rs");
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY));
        let mut element = text(
            spans(None),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            target,
            None,
        );
        let mut tree = Tree::new(&element);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 1);

        // The next publication parses the same block into a new allocation.
        let republished = spans(None);
        let mut element = text(
            republished.clone(),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            target,
            None,
        );
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(
            state.paragraph_builds.get(),
            1,
            "equal spans keep the shaped paragraph"
        );
        assert!(
            state
                .spans
                .as_ref()
                .is_some_and(|spans| Arc::ptr_eq(spans, &republished)),
            "links and highlights are read from the spans now drawn"
        );
        let wide = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .size();

        // A link is not shaped: a new destination keeps the paragraph, and
        // the link read from the spans is the new one.
        let mut element = text(
            linked(None, "moved.rs"),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            target,
            None,
        );
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert_eq!(
            state.paragraph_builds.get(),
            1,
            "a new link keeps the shape"
        );
        assert_eq!(
            state
                .spans
                .as_ref()
                .and_then(|spans| spans[1].link.as_ref())
                .map(|link| &**link),
            Some("moved.rs")
        );

        // A kept paragraph still follows the width it is laid out at.
        let mut element = text(
            spans(None),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            target,
            None,
        );
        let narrow = element
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(200.0, f32::INFINITY)),
            )
            .size();
        assert_eq!(
            tree.state.downcast_ref::<State>().paragraph_builds.get(),
            1,
            "a narrower width rewraps the kept paragraph without shaping it again"
        );
        assert!(
            narrow.height > wide.height && narrow.width <= 200.0,
            "the kept paragraph wraps to the narrower width: {wide:?} then {narrow:?}"
        );

        let mut element = text(
            spans(Some(iced::Color::from_rgb(1.0, 0.0, 0.0))),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            target,
            None,
        );
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(
            tree.state.downcast_ref::<State>().paragraph_builds.get(),
            2,
            "a span that shapes differently is shaped again"
        );
    }

    #[test]
    fn selection_reuses_the_paragraph_used_for_drawing_and_hit_testing() {
        let renderer = crate::app::tests::headless_renderer();
        let mut element = text(
            vec![Span::new("linked α prose ".repeat(100)).link(markdown::Uri::from("source.rs"))]
                .into(),
            design::TEXT_TRANSCRIPT.into(),
            iced::Font::default(),
            Target {
                card: CardId::new(),
                generation: 0,
            },
            Some("prose"),
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        let buffer = state.paragraph().buffer() as *const _ as usize;
        assert_eq!(state.paragraph_builds.get(), 1);
        assert!(
            tree.children.is_empty(),
            "no second rich-text paragraph tree"
        );
        for end in [1, 20, 100, 300] {
            let state = tree.state.downcast_mut::<State>();
            state.anchor = 0;
            state.end = end;
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            let state = tree.state.downcast_ref::<State>();
            assert_eq!(
                state.paragraph_builds.get(),
                1,
                "selection does not construct another paragraph"
            );
            assert_eq!(
                buffer,
                state.paragraph().buffer() as *const _ as usize,
                "selection changes paint bounds instead of reshaping spans"
            );
        }
    }

    #[test]
    fn long_tokens_wrap_with_accessible_glyphs_and_matching_hit_geometry() {
        let renderer = crate::app::tests::headless_renderer();
        let source = "w".repeat(3000);
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new(source.clone()).link(markdown::Uri::from("https://example.com"))].into();
        let mut selectable = Selectable {
            inlines: None,
            find_enabled: true,
            plain: source.clone().into(),
            spans,
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            logical: None,
            flow: None,
            _flow_ready: None,
        };
        let mut tree =
            Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
        let node = selectable.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(240.0, f32::INFINITY)),
        );
        let state = tree.state.downcast_ref::<State>();
        let runs: Vec<_> = state.paragraph().buffer().layout_runs().collect();
        assert!(
            runs.len() > 20,
            "a long token must wrap to many visible lines"
        );
        for run in &runs {
            for glyph in run.glyphs {
                assert!(
                    glyph.x >= -0.01 && glyph.x + glyph.w <= 240.01,
                    "a token glyph is outside the reading column"
                );
            }
        }
        let last = runs.last().unwrap();
        let last_glyph = last.glyphs.last().unwrap();
        let position = Point::new(last_glyph.x + last_glyph.w * 0.5, last.line_top + 2.0);
        assert!(
            state.hit(position) > source.len() - 32,
            "the tail remains hit-testable"
        );
        for fraction in [0.25, 0.75] {
            let point = Point::new(last_glyph.x + last_glyph.w * fraction, position.y);
            assert_eq!(state.link(point).as_deref(), Some("https://example.com"));
        }
        assert_eq!(
            state.link(Point::new(last_glyph.x + last_glyph.w + 2.0, position.y)),
            None
        );
        assert!(
            (node.size().height - state.paragraph().min_bounds().height).abs() < 0.1,
            "draw and hit-test paragraphs must have the same wrapped height"
        );
        assert_eq!(state.plain.as_ref(), source);
    }

    #[test]
    fn hover_anchor_spans_full_link_and_line_so_card_never_overlaps_hovered_line() {
        let renderer = crate::app::tests::headless_renderer();
        let url = markdown::Uri::from("https://github.com/acme/widgets/pull/17539");
        let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
            Span::new("See "),
            Span::new("\u{2007}\u{2007}").link(url.clone()),
            Span::new("#17539").link(url),
            Span::new(", the job that lists accounts."),
        ]
        .into();
        let plain = "See \u{2007}\u{2007}#17539, the job that lists accounts.";
        let mut selectable = Selectable {
            inlines: None,
            find_enabled: false,
            plain: plain.into(),
            spans,
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
            logical: None,
            flow: None,
            _flow_ready: None,
        };
        let mut tree =
            Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
        selectable.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, f32::INFINITY)),
        );
        let state = tree.state.downcast_ref::<State>();
        let run = state.paragraph().buffer().layout_runs().next().unwrap();
        let glyph_span_glyph = run.glyphs.iter().find(|g| g.metadata == 1).unwrap();
        let label_span_glyph = run.glyphs.iter().find(|g| g.metadata == 2).unwrap();

        let anchor_from_glyph = state.anchor(
            1..3,
            Point::new(glyph_span_glyph.x + 1.0, run.line_top + 2.0),
            run.line_height,
        );
        let anchor_from_label = state.anchor(
            1..3,
            Point::new(label_span_glyph.x + 1.0, run.line_top + 2.0),
            run.line_height,
        );
        assert_eq!(
            anchor_from_glyph, anchor_from_label,
            "anchor stays stable across glyph and label spans"
        );
        assert_eq!(anchor_from_glyph.y, run.line_top);
        assert_eq!(anchor_from_glyph.height, run.line_height);

        let window_anchor = Rectangle::new(
            Point::new(anchor_from_label.x + 80.0, anchor_from_label.y + 320.0),
            anchor_from_label.size(),
        );
        let card = Size::new(380.0, 180.0);
        let placed =
            crate::interaction::place_for_anchor(window_anchor, card, Size::new(1200.0, 800.0));
        let card_rect = Rectangle::new(placed, card);
        assert!(
            card_rect.intersection(&window_anchor).is_none(),
            "hover card must not overlap the hovered line: card={card_rect:?} anchor={window_anchor:?}"
        );
        assert!(card_rect.y + card_rect.height <= window_anchor.y);
    }

    #[test]
    fn link_hit_uses_glyph_metadata_across_wrapping_and_bidi_boundaries() {
        let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
            Span::new("linked ".repeat(12)).link(markdown::Uri::from("first")),
            Span::new(" plain "),
            Span::new("שלום".to_owned()).link(markdown::Uri::from("rtl")),
        ]
        .into();
        let state = State {
            plain: spans
                .iter()
                .map(|span| span.text.as_ref())
                .collect::<String>()
                .into(),
            spans: Some(spans.clone()),
            shape: Some(Shape {
                bounds: Size::new(110.0, f32::INFINITY),
                size: design::TEXT_TRANSCRIPT.into(),
                font: iced::Font::default(),
            }),
            ..Default::default()
        };
        let mut checked = [false; 3];
        let mut bottom = 0.0_f32;
        for run in state.paragraph().buffer().layout_runs() {
            bottom = bottom.max(run.line_top + run.line_height);
            for glyph in run.glyphs {
                checked[glyph.metadata] = true;
                for fraction in [0.25, 0.75] {
                    let point = Point::new(
                        glyph.x + glyph.w * fraction,
                        run.line_top + run.line_height * 0.5,
                    );
                    assert_eq!(state.link(point), spans[glyph.metadata].link);
                }
            }
            assert_eq!(state.link(Point::new(-2.0, run.line_top + 2.0)), None);
            assert_eq!(state.link(Point::new(112.0, run.line_top + 2.0)), None);
        }
        assert_eq!(checked, [true; 3]);
        assert_eq!(state.link(Point::new(10.0, bottom + 2.0)), None);
    }

    #[test]
    fn a_streamed_shrink_invalidates_selection_before_keyboard_copy() {
        let mut state = State {
            anchor: 3,
            end: 40,
            dragging: true,
            ..Default::default()
        };
        state.validate_selection("new");
        assert_eq!((state.anchor, state.end, state.dragging), (0, 0, false));
    }

    #[test]
    fn selection_preserves_links_fonts_and_unicode_across_span_boundaries() {
        let spans: Arc<[Span<'static, markdown::Uri>]> = vec![
            Span::new("before α").font(iced::Font::MONOSPACE),
            Span::new("β linked").link(markdown::Uri::from("src/app.rs:42")),
        ]
        .into();
        let selectable = Selectable {
            inlines: None,
            find_enabled: true,
            logical: None,
            flow: None,
            _flow_ready: None,
            plain: "before αβ linked".into(),
            spans,
            matches: vec![].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
        };
        let state = State {
            anchor: "before ".len(),
            end: "before αβ".len(),
            ..State::default()
        };
        let selected = selectable.selected_spans(&state);
        assert_eq!(
            selected
                .iter()
                .map(|span| span.text.as_ref())
                .collect::<String>(),
            selectable.plain.as_ref()
        );
        assert_eq!(
            selected
                .iter()
                .filter(|span| span.highlight.is_some())
                .map(|span| span.text.as_ref())
                .collect::<String>(),
            "αβ"
        );
        assert!(
            selected
                .iter()
                .any(|span| span.link.as_deref() == Some("src/app.rs:42"))
        );
        assert_eq!(selected[0].font, Some(iced::Font::MONOSPACE));
    }

    #[test]
    fn unicode_find_highlights_original_text_across_syntax_spans() {
        let selectable = Selectable {
            inlines: None,
            find_enabled: true,
            logical: None,
            flow: None,
            _flow_ready: None,
            plain: "Straße CAFÉ".into(),
            spans: vec![Span::new("Stra"), Span::new("ße"), Span::new(" CAFÉ")].into(),
            matches: super::super::find::ranges("Straße CAFÉ", "STRASSE").into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
        };
        assert_eq!(
            selectable
                .selected_spans(&State::default())
                .iter()
                .filter(|span| span.highlight.is_some())
                .map(|span| span.text.as_ref())
                .collect::<String>(),
            "Straße"
        );
    }

    #[test]
    fn find_marks_only_the_matching_text() {
        let selectable = Selectable {
            inlines: None,
            find_enabled: true,
            logical: None,
            flow: None,
            _flow_ready: None,
            plain: "one needle two".into(),
            spans: vec![Span::new("one needle two")].into(),
            matches: vec![4..10].into(),
            size: design::TEXT_TRANSCRIPT.into(),
            font: iced::Font::default(),
            target: Target {
                card: CardId::new(),
                generation: 0,
            },
        };
        let spans = selectable.selected_spans(&State::default());
        assert_eq!(
            spans
                .iter()
                .filter(|span| span.highlight.is_some())
                .map(|span| span.text.as_ref())
                .collect::<String>(),
            "needle"
        );
    }

    fn shaped(spans: Arc<[Span<'static, markdown::Uri>]>, width: f32) -> State {
        State {
            plain: spans
                .iter()
                .map(|span| span.text.as_ref())
                .collect::<String>()
                .into(),
            spans: Some(spans),
            shape: Some(Shape {
                bounds: Size::new(width, f32::INFINITY),
                size: design::TEXT_TRANSCRIPT.into(),
                font: iced::Font::default(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn inline_code_is_smaller_but_keeps_the_prose_line_pitch_and_baseline() {
        let spans = inline_code_answer_spans(&cosmic::Theme::dark());
        let size = design::TEXT_TRANSCRIPT;
        let pitch = iced::widget::text::LineHeight::default()
            .to_absolute(size.into())
            .0;
        let code = |index: usize| spans[index].highlight.is_some();
        // From one long line to a pane narrow enough that code fills lines.
        for width in [700.0, 260.0, 150.0] {
            let state = shaped(spans.clone(), width);
            let paragraph = state.paragraph();
            let mut shared_baseline = None;
            let (mut mixed, mut code_only, mut lines) = (0, 0, 0);
            for (line, run) in paragraph.buffer().layout_runs().enumerate() {
                lines += 1;
                assert_eq!(run.line_height, pitch, "line {line} at {width}");
                assert!(
                    (run.line_top - line as f32 * pitch).abs() < 0.01,
                    "line {line} at {width} starts off the prose pitch"
                );
                for glyph in run.glyphs {
                    let expected = if code(glyph.metadata) {
                        size * design::INLINE_CODE_RELATIVE_SIZE
                    } else {
                        size
                    };
                    assert_eq!(glyph.font_size, expected);
                }
                let coded = run
                    .glyphs
                    .iter()
                    .filter(|glyph| code(glyph.metadata))
                    .count();
                if coded == run.glyphs.len() {
                    code_only += 1;
                } else if coded > 0 {
                    mixed += 1;
                }
                // Prose lines, lines with code among the prose and lines of
                // nothing but the smaller code share one baseline.
                let baseline = run.line_y - run.line_top;
                let shared = *shared_baseline.get_or_insert(baseline);
                assert!(
                    (baseline - shared).abs() < 0.01,
                    "line {line} at {width}: baseline {baseline} against {shared}"
                );
            }
            // Each code span lays out room at both ends, inside its glyph
            // boxes, so the chip keeps clear of the letters beside it.
            let room = design::inline_code_inline_padding(size);
            for (index, span) in spans.iter().enumerate().filter(|(index, _)| code(*index)) {
                let glyphs = paragraph
                    .buffer()
                    .layout_runs()
                    .flat_map(|run| run.glyphs.iter())
                    .filter(|glyph| glyph.metadata == index)
                    .collect::<Vec<_>>();
                let first = glyphs.first().expect("shaped code");
                assert!((first.x_offset * first.font_size - room).abs() < 0.01);
                // Monospace letters share one advance; the edges add the room.
                // A space the span wraps at is not laid out, so count glyphs.
                let advance = glyphs[1].w;
                let span_width = glyphs.iter().map(|glyph| glyph.w).sum::<f32>();
                let letters = glyphs.len() as f32;
                assert!(
                    (span_width - (letters * advance + 2.0 * room)).abs() < 0.01,
                    "{:?} at {width}",
                    span.text
                );
            }
            assert!(mixed > 0, "{width} has lines with code beside prose");
            if width < 200.0 {
                assert!(code_only > 0, "{width} has lines of nothing but code");
            }
            assert!((paragraph.min_height() - lines as f32 * pitch).abs() < 0.01);
        }
    }

    #[test]
    fn inline_code_chip_reaches_the_frame_inside_its_line_on_both_themes() {
        use iced::advanced::renderer::{Headless, Renderer};
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let spans = inline_code_answer_spans(&theme);
            let base = design::base(&theme);
            let chip = design::code_chip(&theme);
            let distinct = |a: [u8; 4], b: [u8; 4]| {
                a.iter()
                    .zip(b)
                    .take(3)
                    .map(|(a, b)| a.abs_diff(b))
                    .max()
                    .unwrap()
            };
            assert!(
                distinct(chip.into_rgba8(), base.into_rgba8()) >= 16,
                "the chip must be visible on the surface, dark={}",
                theme.theme_type.is_dark()
            );
            let mut renderer = crate::app::tests::headless_renderer();
            let mut selectable = Selectable {
                inlines: None,
                find_enabled: false,
                plain: spans
                    .iter()
                    .map(|span| span.text.as_ref())
                    .collect::<String>()
                    .into(),
                spans: spans.clone(),
                matches: vec![].into(),
                size: design::TEXT_TRANSCRIPT.into(),
                font: iced::Font::default(),
                target: Target {
                    card: CardId::new(),
                    generation: 0,
                },
                logical: None,
                flow: None,
                _flow_ready: None,
            };
            let mut tree =
                Tree::new(&selectable as &dyn Widget<Message, cosmic::Theme, cosmic::Renderer>);
            let (width, height) = (700_u32, 80_u32);
            let node = selectable.layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width as f32, height as f32)),
            );
            // The second code span starts inside the first line, so the
            // chip's side is in the frame rather than left of it.
            let state = tree.state.downcast_ref::<State>();
            let (left, top, line_height) = state
                .paragraph()
                .buffer()
                .layout_runs()
                .find_map(|run| {
                    run.glyphs
                        .iter()
                        .find(|glyph| {
                            glyph.metadata > 0 && spans[glyph.metadata].highlight.is_some()
                        })
                        .map(|glyph| (glyph.x, run.line_top, run.line_height))
                })
                .expect("a second code span");
            let viewport = Rectangle::with_size(Size::new(width as f32, height as f32));
            renderer.reset(viewport);
            selectable.draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let pixels = renderer.screenshot(Size::new(width, height), 1.0, base);
            let at = |x: f32, y: f32| -> [u8; 4] {
                let index = (y as usize * width as usize + x as usize) * 4;
                pixels[index..index + 4].try_into().unwrap()
            };
            // In the room before the first letter, halfway down: the chip.
            let x = left + design::inline_code_inline_padding(design::TEXT_TRANSCRIPT) / 2.0;
            assert!(
                distinct(at(x, top + line_height * 0.6), chip.into_rgba8()) <= 2,
                "the chip is painted beside its code"
            );
            // The space before the code stays the surface.
            assert!(
                distinct(at(left - 1.0, top + line_height * 0.6), base.into_rgba8()) <= 2,
                "the chip stays within its code's room"
            );
            // The top of the line box stays the surface, so the chip on
            // the line above never meets this one.
            assert!(
                distinct(at(x, top + 1.0), base.into_rgba8()) <= 2,
                "the chip is inset from the top of its line"
            );
        }
    }
}

#[cfg(test)]
mod flow_tests {
    use super::*;
    #[test]
    fn huge_flow_layout_defers_shaping_and_requests_only_when_native_visible() {
        let renderer = crate::app::tests::headless_renderer();
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(210_000))].into();
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(99, spans.clone());
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let mut element = flow_text(
            spans,
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(99, 0),
            flow,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY)),
        );
        assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 0);
        assert!(tree.children.is_empty());
        let mut messages = Vec::new();
        let event = Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        ));
        let hidden = Rectangle::new(Point::new(1000.0, 0.0), Size::new(100.0, 400.0));
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &hidden,
        );
        assert!(messages.is_empty());
        let visible = Rectangle::with_size(Size::new(720.0, 400.0));
        for _ in 0..2 {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &visible,
            );
        }
        assert_eq!(
            messages.len(),
            1,
            "one pending request per source/font/width generation"
        );
        assert!(
            matches!(messages[0], Message::ChatUi(Action::FlowRequest(found, _)) if found == target)
        );
        assert_eq!(tree.state.downcast_ref::<State>().paragraph_builds.get(), 0);
    }

    /// A transcript row mounted below the viewport gets its long text shaped
    /// before the reader scrolls to it, instead of first showing a
    /// placeholder that the text replaces a few frames later (#7921).
    #[test]
    fn long_text_mounted_around_the_viewport_is_shaped_before_it_is_seen() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use virtualized::{Row, Viewport, observed_column};

        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let cache = flow_layout::Cache::default();
        // 2,500 bytes lays out about 580 px tall at 720 px, so with a 400 px
        // viewport the first row is seen, the second is mounted in the
        // column's overscan and the third is not mounted.
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(500))].into();
        let entries = Rc::new(RefCell::new(Vec::new()));
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        })));
        let column = || {
            let rows = (0..3u64)
                .map(|identity| {
                    let cache = cache.clone();
                    let spans = spans.clone();
                    let entries = entries.clone();
                    Row::new(identity, 0, 580.0, None, move || {
                        let flow = cache.entry(identity, spans.clone());
                        entries.borrow_mut().push((identity, Rc::downgrade(&flow)));
                        flow_text(
                            spans.clone(),
                            iced::Pixels(16.0),
                            iced::Font::DEFAULT,
                            target,
                            None,
                            Logical::new(identity, 0),
                            flow,
                        )
                    })
                })
                .collect();
            observed_column(
                rows,
                window.clone(),
                || {},
                Some(prepare_nearby),
                flow_layout::publish_nearby,
            )
        };
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
        let mut element = column();
        let mut tree = Tree::new(&element);
        let redraw = |element: &mut Element<'_, Message>, tree: &mut Tree| {
            let node = element.as_widget_mut().layout(tree, &renderer, &limits);
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
                .into_iter()
                .map(|message| match message {
                    Message::ChatUi(Action::FlowRequest(found, request)) => {
                        assert_eq!(found, target);
                        entries
                            .borrow()
                            .iter()
                            .find(|(_, entry)| {
                                entry
                                    .upgrade()
                                    .is_some_and(|entry| entry.borrow().accepts(&request))
                            })
                            .map(|(identity, _)| *identity)
                            .expect("a mounted row's request")
                    }
                    _ => panic!("only layout requests"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            redraw(&mut element, &mut tree),
            vec![0, 1],
            "the seen row asks first, then the one mounted below it; the unmounted one never"
        );
        assert!(
            redraw(&mut element, &mut tree).is_empty(),
            "an outstanding request is not repeated"
        );

        // Scroll far away, which evicts the rows and releases their layouts,
        // then back: the row below the viewport is again shaped before it is
        // seen.
        window.set(Some(Viewport {
            top: 100_000.0,
            height: 400.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        window.set(Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        }));
        element = column();
        tree.diff(element.as_widget_mut());
        assert_eq!(redraw(&mut element, &mut tree), vec![0, 1]);
    }

    /// Long text below the fold of a message whose top is in view is shaped
    /// before the reader reaches it too, while text farther down the same
    /// message than the column's overscan waits (#7921).
    #[test]
    fn long_text_below_the_fold_of_a_tall_message_is_shaped_before_it_is_seen() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use virtualized::{Row, Viewport, observed_column};

        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let cache = flow_layout::Cache::default();
        // Each paragraph lays out about 580 px tall at 720 px: the first is
        // seen in a 400 px viewport, the second starts within the 600 px
        // overscan below it and the third beyond it.
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(500))].into();
        let entries = Rc::new(RefCell::new(Vec::new()));
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        })));
        let message = {
            let cache = cache.clone();
            let spans = spans.clone();
            let entries = entries.clone();
            Row::new(0, 0, 1_750.0, None, move || {
                widget::column::with_children((0..3u64).map(|paragraph| {
                    let flow = cache.entry(paragraph, spans.clone());
                    entries.borrow_mut().push((paragraph, Rc::downgrade(&flow)));
                    flow_text(
                        spans.clone(),
                        iced::Pixels(16.0),
                        iced::Font::DEFAULT,
                        target,
                        None,
                        Logical::new(paragraph, 0),
                        flow,
                    )
                }))
                .into()
            })
        };
        let mut element = observed_column(
            vec![message],
            window,
            || {},
            Some(prepare_nearby),
            flow_layout::publish_nearby,
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            node.size().height > 1_600.0,
            "one message taller than the overscan"
        );
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(720.0, 400.0)),
        );
        let requested: Vec<_> = messages
            .into_iter()
            .map(|message| match message {
                Message::ChatUi(Action::FlowRequest(_, request)) => entries
                    .borrow()
                    .iter()
                    .find(|(_, entry)| {
                        entry
                            .upgrade()
                            .is_some_and(|entry| entry.borrow().accepts(&request))
                    })
                    .map(|(paragraph, _)| *paragraph)
                    .expect("a mounted paragraph's request"),
                _ => panic!("only layout requests"),
            })
            .collect();
        assert_eq!(requested, vec![0, 1]);
    }

    /// Text not yet bound to a transcript asks for nothing from the nearby
    /// pass, and stays free to ask once it is, rather than wait on a request
    /// no one sends.
    #[test]
    fn unbound_text_is_not_left_waiting_on_a_nearby_request() {
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(0, vec![Span::new("w".repeat(4096))].into());
        flow.borrow_mut()
            .configure(720.0, iced::Pixels(16.0), iced::Font::DEFAULT);
        assert!(flow.borrow_mut().request_nearby().is_none());
        flow.borrow_mut().bind_target(Target {
            card: CardId::new(),
            generation: 0,
        });
        assert!(flow.borrow_mut().request_nearby().is_some());
    }

    /// A paragraph streaming past the length laid out off the UI thread keeps
    /// its last shaped text until its new layout arrives, instead of going
    /// blank or saying it is loading for a few frames (#7921).
    #[test]
    fn text_that_grows_into_flow_layout_keeps_its_last_shape_until_ready() {
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let short: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(300))].into();
        let mut element = logical_text(
            short.clone(),
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(3, 0),
        );
        let mut tree = Tree::new(&element);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(tree.state.downcast_ref::<State>().paragraph.get().is_some());

        // As the transcript builds it: a block whose layout is pending has
        // no text at hand yet.
        let long: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(600))].into();
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(3, long.clone());
        element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(3, 0),
            flow,
        );
        tree.diff(element.as_widget_mut());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow.is_some() && state.flow_ready.is_none());
        assert!(state.paragraph.get().is_none());
        let Some(StandIn::Paragraph {
            paragraph, spans, ..
        }) = state.stand_in.as_ref()
        else {
            panic!("the text as last shaped stands in until its layout arrives");
        };
        assert!(
            Arc::ptr_eq(spans, &short),
            "with the spans its decorations are drawn from"
        );
        assert_eq!(
            node.size().height,
            paragraph.min_bounds().height,
            "in the room it is drawn in, not an estimate of the new layout"
        );

        // A narrower pane rewraps it rather than letting it overflow.
        let narrow = layout::Limits::new(Size::ZERO, Size::new(360.0, f32::INFINITY));
        let narrowed = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        let Some(StandIn::Paragraph { paragraph, .. }) =
            tree.state.downcast_ref::<State>().stand_in.as_ref()
        else {
            panic!("still standing in");
        };
        assert!(paragraph.min_bounds().width <= 360.0);
        assert!(narrowed.size().height > node.size().height);
        assert_eq!(narrowed.size().height, paragraph.min_bounds().height);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);

        assert!(cache.complete_fixture());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_some());
        assert!(state.stand_in.is_none(), "and goes once it has");

        // Another block this widget showed before never stands in.
        let mut element = logical_text(
            vec![Span::new("other ".repeat(300))].into(),
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(4, 0),
        );
        let mut tree = Tree::new(&element);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let long: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("word ".repeat(600))].into();
        element = flow_text(
            long.clone(),
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(3, 0),
            cache.entry(3, long),
        );
        tree.diff(element.as_widget_mut());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(tree.state.downcast_ref::<State>().stand_in.is_none());
    }

    /// Text too long to shape in a moment waits until it is seen, and a
    /// worker that frees up shapes a seen row's text before a nearby one's.
    #[test]
    fn nearby_shaping_is_bounded_and_waits_behind_seen_text() {
        let cache = flow_layout::Cache::default();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let entry = |identity: u64, bytes: usize| {
            let flow = cache.entry(identity, vec![Span::new("w".repeat(bytes))].into());
            {
                let mut flow = flow.borrow_mut();
                flow.configure(720.0, iced::Pixels(16.0), iced::Font::DEFAULT);
                flow.bind_target(target);
            }
            flow
        };
        let huge = entry(0, 65 * 1024);
        assert!(huge.borrow_mut().request_nearby().is_none());
        assert!(huge.borrow_mut().request().is_some());

        let nearby = entry(1, 4096);
        let seen = entry(2, 4096);
        let (_, nearby_request) = nearby.borrow_mut().request_nearby().expect("nearby");
        let seen_request = seen.borrow_mut().request().expect("seen");
        // Both found the worker busy; neither epoch is the current one.
        nearby.borrow_mut().defer(&nearby_request, u64::MAX);
        seen.borrow_mut().defer(&seen_request, u64::MAX);
        let retried = flow_layout::deferred_requests(target);
        assert_eq!(retried.len(), 2);
        assert!(seen.borrow().accepts(&retried[0]));
        assert!(nearby.borrow().accepts(&retried[1]));
    }

    /// Long text in view whose layout is still being shaped stays blank for a
    /// moment rather than flashing a label, and says it is loading only once
    /// shaping takes noticeably long.
    #[test]
    fn long_text_says_it_is_loading_only_after_a_delay() {
        let renderer = crate::app::tests::headless_renderer();
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(1_000))].into();
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(5, spans.clone());
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let mut element = flow_text(
            spans,
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(5, 0),
            flow.clone(),
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let viewport = Rectangle::with_size(Size::new(720.0, 400.0));
        let seen = iced::time::Instant::now();
        let mut redraw = |at: iced::time::Instant| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(iced::window::Event::RedrawRequested(at)),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            let request = shell.redraw_request();
            (
                tree.state.downcast_ref::<State>().flow_label(false),
                request,
                messages,
            )
        };
        let (label, due, messages) = redraw(seen);
        assert_eq!(label, None, "blank at first");
        assert_eq!(
            due,
            iced::window::RedrawRequest::At(seen + FLOW_PLACEHOLDER_DELAY),
            "with a frame due when the label would show"
        );
        let [Message::ChatUi(Action::FlowRequest(_, request))] = &messages[..] else {
            panic!("the seen text asks for its layout at once");
        };
        assert_eq!(redraw(seen + FLOW_PLACEHOLDER_DELAY).0, Some("Loading…"));
        assert_eq!(
            tree.state.downcast_ref::<State>().flow_label(true),
            Some("Text could not be displayed"),
            "a failure says so at once"
        );

        // Hand the outstanding request back so the fixture can complete it.
        flow.borrow_mut().defer(request, u64::MAX);
        assert!(cache.complete_fixture());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_some());
        assert_eq!(state.flow_label(false), None);
    }

    #[test]
    fn measured_shrink_keeps_mounted_flow_until_parent_refresh_and_offscreen_evicts() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use virtualized::{Row, Viewport, column};

        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 1,
        };
        let cache = flow_layout::Cache::default();
        let owner = Rc::new(RefCell::new(std::rc::Weak::new()));
        let spans: Arc<[iced::widget::text::Span<'static, markdown::Uri>]> =
            vec![iced::widget::text::Span::new(
                "geometry source ".repeat(256),
            )]
            .into();
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 9_600.0,
            height: 400.0,
            bottom: false,
        })));
        let reader = |height: f32| {
            let cache = cache.clone();
            let owner = owner.clone();
            let spans = spans.clone();
            column(
                vec![Row::new(
                    7,
                    u64::from(height.to_bits()),
                    10_000.0,
                    None,
                    move || {
                        let flow = cache.entry(7, spans.clone());
                        *owner.borrow_mut() = Rc::downgrade(&flow);
                        widget::container(flow_source(
                            iced::Pixels(14.0),
                            iced::Font::default(),
                            target,
                            None,
                            Logical::new(7, 0),
                            flow,
                        ))
                        .height(height)
                        .into()
                    },
                )],
                window.clone(),
            )
        };
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let mut element = reader(10_000.0);
        let mut tree = Tree::new(&element);
        let initial = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(initial.size().height, 10_000.0);
        let original = owner.borrow().clone();
        assert!(
            original.upgrade().is_some(),
            "the actual mounted Flow owns its geometry"
        );

        // Model an asynchronous measurement replacing a larger estimate while
        // the parent still observes its old end window. The real native tree
        // and weak Flow cache must keep the same owner through this layout.
        element = reader(1_000.0);
        tree.diff(element.as_widget_mut());
        let shrunk = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert_eq!(shrunk.size().height, 1_000.0);
        assert!(
            original.upgrade().is_some(),
            "own measurement must not evict ready Flow before its parent refreshes"
        );
        assert_eq!(tree.children.len(), 1);

        window.set(Some(Viewport {
            top: 600.0,
            height: 400.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            original.upgrade().is_some(),
            "the refreshed intersecting viewport reuses its existing owner"
        );

        // A later authoritative viewport really is past this whole column.
        // It must release both the native tree and the row's element, rather
        // than clamp every local viewport into its own content and pin it.
        window.set(Some(Viewport {
            top: 10_000.0,
            height: 400.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(tree.children.is_empty());
        assert!(
            original.upgrade().is_none(),
            "genuinely offscreen Flow must retire"
        );

        window.set(Some(Viewport {
            top: 0.0,
            height: 400.0,
            bottom: false,
        }));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(
            owner.borrow().upgrade().is_some(),
            "normal reentry rebuilds the evicted owner"
        );
        assert!(original.upgrade().is_none());
    }

    /// Leaving the viewport resets the 250 ms placeholder grace period, both
    /// when a tall row leaves the widget off-screen (`update` sees `!in_view`)
    /// and when an entire row scrolls into `observed_column` overscan (where
    /// `update` is skipped until the row scrolls back into view) (#7960).
    #[test]
    fn placeholder_grace_period_restarts_after_leaving_and_returning_to_view() {
        use std::cell::Cell;
        use std::rc::Rc;
        use virtualized::{Row, Viewport, observed_column};

        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let cache = flow_layout::Cache::default();
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("word ".repeat(1_000))].into();
        let flow = cache.entry(11, spans.clone());
        let mut element = flow_text(
            spans.clone(),
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(11, 0),
            flow,
        );
        let mut tree = Tree::new(&element);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let visible = Rectangle::with_size(Size::new(720.0, 400.0));
        let hidden = Rectangle::new(Point::new(0.0, 5_000.0), Size::new(720.0, 400.0));
        let t0 = iced::time::Instant::now();
        let mut tick = |at: iced::time::Instant, viewport: Rectangle| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(iced::window::Event::RedrawRequested(at)),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            (
                tree.state.downcast_ref::<State>().flow_label(false),
                shell.redraw_request(),
            )
        };
        assert_eq!(tick(t0, visible).0, None, "blank on first sight");
        // Leaves view before 250 ms elapses.
        assert_eq!(
            tick(t0 + std::time::Duration::from_millis(100), hidden).0,
            None
        );
        // Returns after the original 250 ms deadline would have passed: must
        // get a fresh 250 ms grace period rather than showing "Loading…" at once.
        let returned = t0 + std::time::Duration::from_millis(300);
        let (label, due) = tick(returned, visible);
        assert_eq!(label, None, "fresh grace period after returning to view");
        assert_eq!(
            due,
            iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
        );
        assert_eq!(
            tick(returned + FLOW_PLACEHOLDER_DELAY, visible).0,
            Some("Loading…")
        );

        // Now verify the `observed_column` path where an entire row leaves the
        // viewport while remaining mounted in the 600 px overscan (so the
        // column skips calling `Selectable::update` during off-screen frames).
        let col_target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let col_cache = flow_layout::Cache::default();
        let window = Rc::new(Cell::new(Some(Viewport {
            top: 0.0,
            height: 200.0,
            bottom: false,
        })));
        let rows = vec![
            Row::new(0, 0, 200.0, None, {
                let col_cache = col_cache.clone();
                let spans = spans.clone();
                move || {
                    flow_text(
                        spans.clone(),
                        iced::Pixels(16.0),
                        iced::Font::DEFAULT,
                        col_target,
                        None,
                        Logical::new(20, 0),
                        col_cache.entry(20, spans.clone()),
                    )
                }
            }),
            Row::new(1, 0, 400.0, None, move || {
                widget::Space::new().height(400.0).into()
            }),
        ];
        let mut column = observed_column(
            rows,
            window.clone(),
            move || flow_layout::begin_redraw(col_target),
            Some(prepare_nearby),
            flow_layout::publish_nearby,
        );
        let mut col_tree = Tree::new(&column);
        let col_node = column
            .as_widget_mut()
            .layout(&mut col_tree, &renderer, &limits);
        let row0_height = col_node.children()[0].size().height;
        let col_redraw = |column: &mut Element<'_, Message>,
                          tree: &mut Tree,
                          at: iced::time::Instant,
                          viewport: Rectangle| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            column.as_widget_mut().update(
                tree,
                &Event::Window(iced::window::Event::RedrawRequested(at)),
                Layout::new(&col_node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            (
                tree.children[0]
                    .state
                    .downcast_ref::<State>()
                    .flow_label(false),
                shell.redraw_request(),
            )
        };
        let vp_top = Rectangle::with_size(Size::new(720.0, 200.0));
        let vp_below = Rectangle::new(Point::new(0.0, row0_height + 50.0), Size::new(720.0, 200.0));
        // Frame 1: row 0 is visible.
        assert_eq!(col_redraw(&mut column, &mut col_tree, t0, vp_top).0, None);
        // Frame 2: scrolled below row 0 (row 0 stays mounted in overscan, not updated).
        let _ = col_redraw(
            &mut column,
            &mut col_tree,
            t0 + std::time::Duration::from_millis(100),
            vp_below,
        );
        // Frame 3: scrolled back after 300 ms — must restart grace window!
        let (label, due) = col_redraw(&mut column, &mut col_tree, returned, vp_top);
        assert_eq!(
            label, None,
            "returning from overscan must restart the 250 ms grace period"
        );
        assert_eq!(
            due,
            iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
        );
        // Frame 4: stays continuously in view until the new deadline.
        assert_eq!(
            col_redraw(
                &mut column,
                &mut col_tree,
                returned + FLOW_PLACEHOLDER_DELAY,
                vp_top
            )
            .0,
            Some("Loading…")
        );
    }

    /// Streamed markdown that modifies earlier bytes/styles (such as closing
    /// `**bold**`, which fails `append_proven` and replaces the Flow entry)
    /// keeps the previous Flow layout as a stand-in instead of flashing blank
    /// (#7960).
    #[test]
    fn streamed_markdown_non_prefix_edit_keeps_previous_flow_stand_in() {
        use iced::advanced::renderer::{Headless, Renderer};

        fn paragraph(content: &markdown::Content) -> markdown::Text {
            let markdown::Item::Paragraph(text) = &content.items()[0] else {
                panic!("paragraph fixture");
            };
            text.clone()
        }

        let mut renderer = crate::app::tests::headless_renderer();
        let theme = cosmic::Theme::light();
        let style = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT).style;
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let cache = flow_layout::Cache::default();
        let limits = layout::Limits::new(Size::ZERO, Size::new(500.0, f32::INFINITY));

        // 1. Streamed paragraph > 2,048 bytes with an unclosed `**bold`.
        let mut content = markdown::Content::parse(&format!("{} **bold tail", "word ".repeat(500)));
        let flow1 = cache.markdown_entry(42, paragraph(&content), style);
        let mut element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(42, 0),
            flow1.clone(),
        );
        let mut tree = Tree::new(&element);
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(cache.complete_fixture());
        let before_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let ready1 = tree
            .state
            .downcast_ref::<State>()
            .flow_ready
            .clone()
            .expect("first Flow layout ready");

        // 2. Closing `**` re-renders earlier spans (not a prefix append):
        //    cache creates a replacement Entry (`!Rc::ptr_eq`).
        content.push_str("**");
        let flow2 = cache.markdown_entry(42, paragraph(&content), style);
        assert!(
            !std::rc::Rc::ptr_eq(&flow1, &flow2),
            "closing bold must replace the Flow entry"
        );
        element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(42, 0),
            flow2.clone(),
        );
        tree.diff(element.as_widget_mut());
        let edit_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_none());
        let Some(StandIn::Flow(stand_in)) = state.stand_in.as_ref() else {
            panic!("previous Flow layout must stand in across non-prefix markdown edit");
        };
        assert!(Arc::ptr_eq(stand_in, &ready1));
        assert_eq!(edit_node.size().height, before_node.size().height);

        // Drawing while pending paints actual text pixels (never blank).
        let viewport = Rectangle::with_size(Size::new(500.0, 120.0));
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style {
                text_color: iced::Color::BLACK,
                ..renderer::Style::default()
            },
            Layout::new(&edit_node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let pixels = renderer.screenshot(Size::new(500, 120), 1.0, iced::Color::WHITE);
        assert!(
            pixels.chunks_exact(4).any(|px| px[0] < 128),
            "Flow stand-in must draw glyphs rather than flashing blank"
        );

        // 3. A second non-prefix rewrite before completion keeps the same stand-in.
        content.push_str(" and *italic*");
        let flow3 = cache.markdown_entry(42, paragraph(&content), style);
        element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(42, 0),
            flow3,
        );
        tree.diff(element.as_widget_mut());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(matches!(
            tree.state.downcast_ref::<State>().stand_in.as_ref(),
            Some(StandIn::Flow(kept)) if Arc::ptr_eq(kept, &ready1)
        ));

        // 4. Once the new Flow layout arrives, the stand-in clears.
        assert!(cache.complete_fixture());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_some());
        assert!(state.stand_in.is_none());

        // 5. Replacing with a different logical block must NOT reuse the stand-in.
        let other_flow = cache.markdown_entry(99, paragraph(&content), style);
        element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(99, 0),
            other_flow,
        );
        tree.diff(element.as_widget_mut());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        assert!(tree.state.downcast_ref::<State>().stand_in.is_none());
    }

    /// Resizing a ready Flow block keeps its previous Flow layout as a visual
    /// stand-in (clipped cleanly to the new narrower column) until the
    /// re-wrapped Flow layout arrives (#7960).
    #[test]
    fn flow_resize_keeps_previous_layout_stand_in_and_clips_to_new_width() {
        use iced::advanced::renderer::{Headless, Renderer};

        let mut renderer = crate::app::tests::headless_renderer();
        let theme = cosmic::Theme::light();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("resize stand-in prose ".repeat(200))].into();
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(55, spans.clone());
        let mut element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(55, 0),
            flow,
        );
        let mut tree = Tree::new(&element);
        let wide = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        element.as_widget_mut().layout(&mut tree, &renderer, &wide);
        assert!(cache.complete_fixture());
        let wide_node = element.as_widget_mut().layout(&mut tree, &renderer, &wide);
        let ready_wide = tree
            .state
            .downcast_ref::<State>()
            .flow_ready
            .clone()
            .expect("wide layout ready");

        // Narrow the pane to 320 px: Entry::configure clears `flow.ready`,
        // and the widget keeps `ready_wide` as a stand-in instead of blanking.
        let narrow = layout::Limits::new(Size::ZERO, Size::new(320.0, f32::INFINITY));
        let narrow_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        assert!(narrow_node.size().width <= 320.0);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_none());
        let Some(StandIn::Flow(stand_in)) = state.stand_in.as_ref() else {
            panic!("resize must keep previous Flow layout as stand-in");
        };
        assert!(Arc::ptr_eq(stand_in, &ready_wide));

        // Draw inside a 720 px viewport: ink must appear inside x < 320 and
        // must be clipped outside x >= 324 so it never bleeds over controls.
        let viewport = Rectangle::with_size(Size::new(720.0, 120.0));
        renderer.reset(viewport);
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &theme,
            &renderer::Style {
                text_color: iced::Color::BLACK,
                ..renderer::Style::default()
            },
            Layout::new(&narrow_node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let pixels = renderer.screenshot(Size::new(720, 120), 1.0, iced::Color::WHITE);
        let mut ink_inside = false;
        let mut ink_overflow = false;
        for y in 0..120usize {
            for x in 0..720usize {
                let dark = pixels[(y * 720 + x) * 4] < 128;
                if dark {
                    if x < 320 {
                        ink_inside = true;
                    } else if x >= 324 {
                        ink_overflow = true;
                    }
                }
            }
        }
        assert!(
            ink_inside,
            "stand-in must paint text inside the narrowed column"
        );
        assert!(
            !ink_overflow,
            "narrowed Flow stand-in must not paint past its column bounds"
        );

        // Further narrowing while still pending keeps the same stand-in.
        let narrower = layout::Limits::new(Size::ZERO, Size::new(260.0, f32::INFINITY));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrower);
        assert!(matches!(
            tree.state.downcast_ref::<State>().stand_in.as_ref(),
            Some(StandIn::Flow(kept)) if Arc::ptr_eq(kept, &ready_wide)
        ));

        // Completing the re-wrapped Flow layout replaces the stand-in.
        assert!(cache.complete_fixture());
        let final_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrower);
        let state = tree.state.downcast_ref::<State>();
        assert!(state.flow_ready.is_some());
        assert!(state.stand_in.is_none());
        assert!(final_node.size().height > wide_node.size().height);
    }

    /// UI trace counters distinguish blank grace frames, "Loading…" frames,
    /// stand-in frames, failed frames, and completed wait latency (#7960).
    #[test]
    fn ui_trace_splits_blank_loading_stand_in_failed_and_wait_latency() {
        use crate::performance::ui_trace::{Phase, capture_labels};
        use iced::advanced::renderer::Renderer;

        let mut renderer = crate::app::tests::headless_renderer();
        let theme = cosmic::Theme::light();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("trace split prose ".repeat(200))].into();
        let cache = flow_layout::Cache::default();
        let flow = cache.entry(66, spans.clone());
        let mut element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(66, 0),
            flow.clone(),
        );
        let mut tree = Tree::new(&element);
        let wide = layout::Limits::new(Size::ZERO, Size::new(500.0, f32::INFINITY));
        let node = element.as_widget_mut().layout(&mut tree, &renderer, &wide);
        let viewport = Rectangle::with_size(Size::new(500.0, 200.0));
        let t0 = iced::time::Instant::now();

        let count = |labels: &HashMap<
            (Phase, Box<str>),
            (u64, std::time::Duration, std::time::Duration),
        >,
                     name: &str| {
            labels
                .get(&(Phase::Draw, Box::from(name)))
                .map_or(0, |(n, _, _)| *n)
        };

        // 1. Blank grace frame (< 250 ms).
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(t0)),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let blank_labels = capture_labels(|| {
            renderer.reset(viewport);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
        });
        assert_eq!(count(&blank_labels, "long text blank"), 1);
        assert_eq!(count(&blank_labels, "long text loading"), 0);
        assert_eq!(count(&blank_labels, "long text stand-in"), 0);

        // 2. "Loading…" placeholder frame (>= 250 ms).
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(iced::window::Event::RedrawRequested(
                t0 + FLOW_PLACEHOLDER_DELAY,
            )),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        let loading_labels = capture_labels(|| {
            renderer.reset(viewport);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
        });
        assert_eq!(count(&loading_labels, "long text loading"), 1);
        assert_eq!(count(&loading_labels, "long text blank"), 0);
        assert_eq!(count(&loading_labels, "long text stand-in"), 0);

        // 3. Completing layout while waiting records "long text wait".
        let [Message::ChatUi(Action::FlowRequest(_, request))] = &messages[..] else {
            panic!("expected pending FlowRequest");
        };
        flow.borrow_mut().defer(request, u64::MAX);
        assert!(cache.complete_fixture());
        let wait_labels = capture_labels(|| {
            element.as_widget_mut().layout(&mut tree, &renderer, &wide);
        });
        assert_eq!(count(&wait_labels, "long text wait"), 1);

        // 4. Resizing triggers a Flow stand-in and counts "long text stand-in".
        let narrow = layout::Limits::new(Size::ZERO, Size::new(300.0, f32::INFINITY));
        let narrow_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        let stand_in_labels = capture_labels(|| {
            renderer.reset(viewport);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&narrow_node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
        });
        assert_eq!(count(&stand_in_labels, "long text stand-in"), 1);
        assert_eq!(count(&stand_in_labels, "long text blank"), 0);
        assert_eq!(count(&stand_in_labels, "long text loading"), 0);

        // 5. Failing the Flow entry drops the stand-in and counts "long text failed".
        let req = flow.borrow_mut().request().expect("narrow request");
        assert!(flow.borrow_mut().complete(&req, None));
        let failed_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        let failed_labels = capture_labels(|| {
            renderer.reset(viewport);
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                Layout::new(&failed_node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
        });
        assert_eq!(count(&failed_labels, "long text failed"), 1);
        assert_eq!(count(&failed_labels, "long text loading"), 0);
    }

    /// Nearby look-ahead requests are published in the direction of scroll
    /// travel, closest to the viewport first (#7960).
    #[test]
    fn nearby_requests_follow_scroll_direction_closest_to_viewport_first() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;
        use virtualized::{Row, Viewport, observed_column};

        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let spans: Arc<[Span<'static, markdown::Uri>]> = vec![Span::new("dir ".repeat(600))].into();
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));

        let run_direction = |scroll_steps: &[f32]| -> Vec<u64> {
            let cache = flow_layout::Cache::default();
            let entries = Rc::new(RefCell::new(Vec::new()));
            let window = Rc::new(Cell::new(Some(Viewport {
                top: 400.0,
                height: 200.0,
                bottom: false,
            })));
            // 5 rows of ~200 px each:
            //   row 0: y = 0..200 (above far)
            //   row 1: y = 200..400 (above near)
            //   row 2: y = 400..600 (visible)
            //   row 3: y = 600..800 (below near)
            //   row 4: y = 800..1000 (below far)
            let rows: Vec<_> = (0..5u64)
                .map(|identity| {
                    let cache = cache.clone();
                    let spans = spans.clone();
                    let entries = entries.clone();
                    Row::new(identity, 0, 200.0, None, move || {
                        let flow = cache.entry(identity, spans.clone());
                        entries.borrow_mut().push((identity, Rc::downgrade(&flow)));
                        widget::container(flow_text(
                            spans.clone(),
                            iced::Pixels(16.0),
                            iced::Font::DEFAULT,
                            target,
                            None,
                            Logical::new(identity, 0),
                            flow,
                        ))
                        .height(200.0)
                        .into()
                    })
                })
                .collect();
            let mut element = observed_column(
                rows,
                window,
                move || flow_layout::begin_redraw(target),
                Some(prepare_nearby),
                flow_layout::publish_nearby,
            );
            let mut tree = Tree::new(&element);
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            // Prime scroll direction on target before the redraw.
            for &y in scroll_steps {
                flow_layout::note_scroll(target, y);
            }
            let viewport = Rectangle::new(Point::new(0.0, 400.0), Size::new(720.0, 200.0));
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                )),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
                .into_iter()
                .map(|message| match message {
                    Message::ChatUi(Action::FlowRequest(_, request)) => entries
                        .borrow()
                        .iter()
                        .find(|(_, entry)| {
                            entry
                                .upgrade()
                                .is_some_and(|entry| entry.borrow().accepts(&request))
                        })
                        .map(|(id, _)| *id)
                        .expect("matching entry"),
                    _ => panic!("only FlowRequest expected"),
                })
                .collect()
        };

        // Scrolling down: visible row 2 first, then below (3, 4), then above closest-first (1, 0).
        assert_eq!(run_direction(&[200.0, 400.0]), vec![2, 3, 4, 1, 0]);
        // Scrolling up: visible row 2 first, then above closest-first (1, 0), then below (3, 4).
        assert_eq!(run_direction(&[600.0, 400.0]), vec![2, 1, 0, 3, 4]);
    }

    /// A multi-pass anchored relayout (as on window resize) that briefly evicts
    /// a row on pass 1 and re-mounts it on pass 2 recovers its previous Flow
    /// layout as a stand-in, while genuinely evicted rows are still released
    /// when the relayout scope exits (#7960).
    #[test]
    fn relayout_scope_recovers_flow_stand_in_and_releases_genuinely_evicted_rows() {
        let renderer = crate::app::tests::headless_renderer();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("relayout stand-in ".repeat(200))].into();
        let cache = flow_layout::Cache::default();
        let wide = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let narrow = layout::Limits::new(Size::ZERO, Size::new(360.0, f32::INFINITY));

        let build = |id: u64| {
            let flow = cache.entry(id, spans.clone());
            let mut el = flow_source(
                iced::Pixels(16.0),
                iced::Font::DEFAULT,
                target,
                None,
                Logical::new(id, 0),
                flow,
            );
            let mut tree = Tree::new(&el);
            el.as_widget_mut().layout(&mut tree, &renderer, &wide);
            (el, tree)
        };
        let (mut kept_el, mut kept_tree) = build(70);
        let (mut gone_el, mut gone_tree) = build(71);
        assert!(cache.complete_fixture());
        kept_el
            .as_widget_mut()
            .layout(&mut kept_tree, &renderer, &wide);
        gone_el
            .as_widget_mut()
            .layout(&mut gone_tree, &renderer, &wide);
        let kept_ready = kept_tree
            .state
            .downcast_ref::<State>()
            .flow_ready
            .clone()
            .unwrap();
        let gone_weak = Arc::downgrade(
            gone_tree
                .state
                .downcast_ref::<State>()
                .flow_ready
                .as_ref()
                .unwrap(),
        );

        let remounted_tree = {
            let _scope = flow_layout::hold_relayout_stand_ins();
            // Pass 1 briefly evicts both rows (dropping their Trees and Entries).
            drop((kept_el, kept_tree, gone_el, gone_tree));
            // Pass 2 re-mounts row 70 at the narrower width, but not row 71.
            let mut remounted = flow_source(
                iced::Pixels(16.0),
                iced::Font::DEFAULT,
                target,
                None,
                Logical::new(70, 0),
                cache.entry(70, spans.clone()),
            );
            let mut tree = Tree::new(&remounted);
            remounted
                .as_widget_mut()
                .layout(&mut tree, &renderer, &narrow);
            assert!(matches!(
                tree.state.downcast_ref::<State>().stand_in.as_ref(),
                Some(StandIn::Flow(recovered)) if Arc::ptr_eq(recovered, &kept_ready)
            ));
            tree
        };
        // Scope exit releases genuinely evicted row 71's Flow geometry.
        assert!(
            gone_weak.upgrade().is_none(),
            "genuinely evicted row must not retain geometry past relayout scope"
        );
        drop(remounted_tree);
    }

    /// `Runtime::observe_page_cards_shared` (PR #8020's shared-descriptor
    /// transcript column) invokes `flow_layout::begin_redraw`, so overscan
    /// grace-period reset and frame tracking stay active on the main transcript
    /// path (#7960).
    #[test]
    fn observe_page_cards_shared_drives_begin_redraw_and_restarts_grace_period() {
        use std::cell::Cell;
        use std::rc::Rc;

        let config = tempfile::tempdir().unwrap();
        let account = crate::account::Account::managed(
            Provider::Claude,
            uuid::Uuid::new_v4(),
            config.path().into(),
        );
        let session = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            config.path().into(),
            &account,
        )
        .unwrap();
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let runtime = Runtime::new(target, session, Connection::Draft, true, Default::default());

        let renderer = crate::app::tests::headless_renderer();
        let cache = flow_layout::Cache::default();
        let spans: Arc<[Span<'static, markdown::Uri>]> =
            vec![Span::new("shared column prose ".repeat(400))].into();
        let descriptors = Rc::new(vec![
            virtualized::Descriptor {
                key: 0,
                revision: 0,
                estimate: 200.0,
                aliases: Rc::from([]),
                anchor: false,
                logical: None,
                descendants: virtualized::LogicalRanges::default(),
                space: false,
            },
            virtualized::Descriptor {
                key: 1,
                revision: 0,
                estimate: 400.0,
                aliases: Rc::from([]),
                anchor: false,
                logical: None,
                descendants: virtualized::LogicalRanges::default(),
                space: true,
            },
        ]);
        let window = Rc::new(Cell::new(Some(virtualized::Viewport {
            top: 0.0,
            height: 200.0,
            bottom: false,
        })));
        let mut column = runtime.observe_page_cards_shared(
            descriptors,
            virtualized::DescriptorStamp::fresh(),
            window,
            move |index, _| match index {
                0 => flow_text(
                    spans.clone(),
                    iced::Pixels(16.0),
                    iced::Font::DEFAULT,
                    target,
                    None,
                    Logical::new(80, 0),
                    cache.entry(80, spans.clone()),
                ),
                _ => widget::Space::new().height(400.0).into(),
            },
        );
        let mut tree = Tree::new(&column);
        let limits = layout::Limits::new(Size::ZERO, Size::new(720.0, f32::INFINITY));
        let node = column.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let row0_height = node.children()[0].size().height;
        let vp_top = Rectangle::with_size(Size::new(720.0, 200.0));
        let vp_below = Rectangle::new(Point::new(0.0, row0_height + 50.0), Size::new(720.0, 200.0));

        let mut redraw = |at: iced::time::Instant, viewport: Rectangle| {
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            column.as_widget_mut().update(
                &mut tree,
                &Event::Window(iced::window::Event::RedrawRequested(at)),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut iced::advanced::clipboard::Null,
                &mut shell,
                &viewport,
            );
            (
                tree.children[0]
                    .state
                    .downcast_ref::<State>()
                    .flow_label(false),
                shell.redraw_request(),
            )
        };

        let t0 = iced::time::Instant::now();
        assert_eq!(flow_layout::current_redraw_frame(target), None);
        assert_eq!(redraw(t0, vp_top).0, None);
        assert_eq!(flow_layout::current_redraw_frame(target), Some(1));
        assert_eq!(flow_layout::active_redraw_frame(target), None);

        // Row 0 leaves the viewport (stays mounted in overscan).
        let _ = redraw(t0 + std::time::Duration::from_millis(100), vp_below);
        assert_eq!(flow_layout::current_redraw_frame(target), Some(2));

        // Row 0 returns after the original 250 ms deadline: must get a fresh
        // 250 ms grace period rather than flashing "Loading…" immediately.
        let returned = t0 + std::time::Duration::from_millis(300);
        let (label, due) = redraw(returned, vp_top);
        assert_eq!(flow_layout::current_redraw_frame(target), Some(3));
        assert_eq!(label, None);
        assert_eq!(
            due,
            iced::window::RedrawRequest::At(returned + FLOW_PLACEHOLDER_DELAY)
        );
        assert_eq!(
            redraw(returned + FLOW_PLACEHOLDER_DELAY, vp_top).0,
            Some("Loading…")
        );
    }

    /// Click, drag, hover, `mouse_interaction`, and keyboard copy/select-all
    /// behave safely while `StandIn::Flow` is active — both during resize
    /// (preserving an existing selection for copy) and across a non-prefix
    /// markdown rewrite (clearing stale selection/text) (#7960).
    #[test]
    fn pointer_and_copy_interactions_are_safe_while_flow_stand_in_is_active() {
        struct RecordingClipboard(Option<String>);
        impl Clipboard for RecordingClipboard {
            fn read_text(
                &self,
                _kind: iced::advanced::clipboard::Kind,
                callback: Box<dyn FnOnce(Option<String>) + Send + 'static>,
            ) {
                callback(self.0.clone());
            }
            fn write(&mut self, _kind: iced::advanced::clipboard::Kind, contents: String) {
                self.0 = Some(contents);
            }
        }

        fn paragraph(content: &markdown::Content) -> markdown::Text {
            let markdown::Item::Paragraph(text) = &content.items()[0] else {
                panic!("paragraph fixture");
            };
            text.clone()
        }

        let renderer = crate::app::tests::headless_renderer();
        let theme = cosmic::Theme::light();
        let style = design::markdown_settings(&theme, design::TEXT_TRANSCRIPT).style;
        let target = Target {
            card: CardId::new(),
            generation: 0,
        };
        let cache = flow_layout::Cache::default();
        let wide = layout::Limits::new(Size::ZERO, Size::new(600.0, f32::INFINITY));
        let narrow = layout::Limits::new(Size::ZERO, Size::new(320.0, f32::INFINITY));
        let viewport = Rectangle::with_size(Size::new(600.0, 200.0));

        // 1. Ready Flow block with a markdown link and an unclosed `**bold`.
        let mut content = markdown::Content::parse(&format!(
            "[linked](https://example.test) {} **bold tail",
            "word ".repeat(500)
        ));
        let flow1 = cache.markdown_entry(88, paragraph(&content), style);
        let mut element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(88, 0),
            flow1,
        );
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(&mut tree, &renderer, &wide);
        assert!(cache.complete_fixture());
        element.as_widget_mut().layout(&mut tree, &renderer, &wide);

        // Select "linked word " and claim keyboard focus before resizing.
        {
            let state = tree.state.downcast_mut::<State>();
            state.focused = true;
            state.anchor = 0;
            state.end = 12;
            keyboard_owner::claim(state.identity);
        }

        // Resize into StandIn::Flow: existing selection stays valid and copies cleanly.
        let narrow_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        assert!(matches!(
            tree.state.downcast_ref::<State>().stand_in,
            Some(StandIn::Flow(_))
        ));
        let mut clipboard = RecordingClipboard(None);
        let copy_event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Character("c".into()),
            modified_key: keyboard::Key::Character("c".into()),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyC),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::COMMAND,
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &copy_event,
            Layout::new(&narrow_node),
            mouse::Cursor::Available(Point::new(10.0, 8.0)),
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(clipboard.0.as_deref(), Some("linked word "));

        // Hover, mouse_interaction, click, drag, and release during resize stand-in:
        // no panic and no stale link activation.
        let hover_cursor = mouse::Cursor::Available(Point::new(10.0, 8.0));
        let interaction = element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&narrow_node),
            hover_cursor,
            &viewport,
            &renderer,
        );
        assert_eq!(interaction, mouse::Interaction::Text);
        for (event, cursor) in [
            (
                Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(10.0, 8.0),
                }),
                hover_cursor,
            ),
            (
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                hover_cursor,
            ),
            (
                Event::Mouse(mouse::Event::CursorMoved {
                    position: Point::new(80.0, 12.0),
                }),
                mouse::Cursor::Available(Point::new(80.0, 12.0)),
            ),
            (
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                mouse::Cursor::Available(Point::new(80.0, 12.0)),
            ),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&narrow_node),
                cursor,
                &renderer,
                &mut clipboard,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        assert!(
            messages.is_empty(),
            "click during StandIn::Flow must not fire stale link actions"
        );

        // 2. Non-prefix markdown rewrite (`**bold**` closes): selection clears
        //    and copy/hover/drag remain safe while StandIn::Flow is active.
        assert!(cache.complete_fixture());
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        {
            let state = tree.state.downcast_mut::<State>();
            state.focused = true;
            state.anchor = 0;
            state.end = 12;
            keyboard_owner::claim(state.identity);
        }
        content.push_str("**");
        let flow2 = cache.markdown_entry(88, paragraph(&content), style);
        element = flow_source(
            iced::Pixels(16.0),
            iced::Font::DEFAULT,
            target,
            None,
            Logical::new(88, 0),
            flow2,
        );
        tree.diff(element.as_widget_mut());
        let rewrite_node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        let state = tree.state.downcast_ref::<State>();
        assert!(matches!(state.stand_in, Some(StandIn::Flow(_))));
        assert_eq!((state.anchor, state.end), (0, 0));
        assert!(state.plain.is_empty());

        clipboard.0 = None;
        element.as_widget_mut().update(
            &mut tree,
            &copy_event,
            Layout::new(&rewrite_node),
            hover_cursor,
            &renderer,
            &mut clipboard,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(
            clipboard.0, None,
            "copy across non-prefix rewrite stand-in must not copy stale text"
        );
        assert_eq!(
            element.as_widget().mouse_interaction(
                &tree,
                Layout::new(&rewrite_node),
                hover_cursor,
                &viewport,
                &renderer,
            ),
            mouse::Interaction::Text
        );
    }
}
