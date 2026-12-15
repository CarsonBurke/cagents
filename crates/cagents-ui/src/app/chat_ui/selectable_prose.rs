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
    /// When the reader first saw this text without its layout, and whether
    /// it has waited [`FLOW_PLACEHOLDER_DELAY`] since and says it is loading.
    flow_waiting: Option<iced::time::Instant>,
    flow_placeholder: bool,
    /// The text as last shaped before it grew long enough to be laid out off
    /// the UI thread, drawn in its place until that layout arrives.
    stand_in: Option<StandIn>,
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
            flow_placeholder: false,
            stand_in: None,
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

/// A paragraph shaped on the UI thread, with the spans and inline content it
/// was shaped from, which its decorations are drawn from.
struct StandIn {
    paragraph: ParagraphBuffer,
    spans: Arc<[Span<'static, markdown::Uri>]>,
    inlines: Option<Arc<markdown::Inlines>>,
}

/// How long long text the reader sees stays blank while it is shaped before
/// it says it is loading. Shaping usually finishes well within this, and a
/// label replaced by the text a few frames later reads as a flicker.
const FLOW_PLACEHOLDER_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

impl State {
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
    if let Some(state) = state.downcast_mut::<State>()
        && let Some(flow) = &state.flow
        && let Some((target, request)) = flow.borrow_mut().request_nearby()
    {
        flow_layout::queue_nearby(target, request);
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
                let tip = self.inlines.as_ref()?.tip(span)?.clone();
                Some((span, position, tip))
            });
        // The same pull request, however often its message was laid out
        // again since, as a streamed answer is.
        let same = match (&self.link, &hovered) {
            (Some(link), Some((.., tip))) => link.tip.key() == tip.key(),
            _ => false,
        };
        let anchor = hovered
            .as_ref()
            .map(|(span, position, _)| self.anchor(*span, *position, line));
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

    /// The bounds of the part of a link at `position` in `span`, in the
    /// text's frame: the run of its line under the pointer.
    fn anchor(&self, span: usize, position: Point, line: f32) -> Rectangle {
        let line = Rectangle::new(
            Point::new(position.x, position.y - line / 2.0),
            Size::new(1.0, line),
        );
        if self.flow.is_some() {
            return line;
        }
        self.paragraph()
            .span_bounds(span)
            .into_iter()
            .find(|bounds| bounds.y <= position.y && position.y < bounds.y + bounds.height)
            .unwrap_or(line)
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
            state.flow_ready = None;
            state.flow_waiting = None;
            state.flow_placeholder = false;
            state.flow_projection.borrow_mut().take();
            // Text that grew long enough to be laid out off the UI thread
            // shows as it was last shaped until its layout arrives; text of
            // another block or transcript this widget last showed must not
            // stand in for it. The block's new text is not at hand to compare
            // (a pending Markdown layout has not materialized it), and only
            // stands in until that block's own layout arrives.
            let grew = self.flow.is_some() && same_target && same_logical;
            state.stand_in = if grew {
                // Text that was already long keeps standing in as it grows.
                state
                    .paragraph
                    .take()
                    .zip(state.spans.clone())
                    .map(|(paragraph, spans)| StandIn {
                        paragraph,
                        spans,
                        inlines: state.inlines.clone(),
                    })
                    .or(state.stand_in.take())
            } else {
                None
            };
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
            state.flow_ready = flow.prepared();
            if let Some(ready) = &state.flow_ready {
                state.stand_in = None;
                state.flow_waiting = None;
                state.flow_placeholder = false;
                state.plain = ready.plain.clone();
                state.inlines = ready.inlines.clone();
                state.spans = Some(ready.spans.clone());
            }
            state.validate_selection(&state.plain.clone());
            if flow.failed() {
                state.stand_in = None;
            }
            // Text standing in for a pending layout rewraps to the current
            // width, and takes the room it is drawn in, so the message grows
            // once, when the layout arrives, rather than first jumping to an
            // estimate of it.
            if let Some(stand_in) = &mut state.stand_in {
                match stand_in.paragraph.compare(shape.text(())) {
                    iced::advanced::text::Difference::None => {}
                    iced::advanced::text::Difference::Bounds => {
                        stand_in.paragraph.resize(shape.bounds);
                    }
                    iced::advanced::text::Difference::Shape => state.stand_in = None,
                }
            }
            let bounds = state.stand_in.as_ref().map_or_else(
                || flow.bounds(state.plain.len()),
                |stand_in| stand_in.paragraph.min_bounds(),
            );
            return layout::Node::new(limits.resolve(Length::Shrink, Length::Shrink, bounds));
        }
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
                let top = (viewport.y - layout.bounds().y).max(0.0);
                // LayoutGlyph exposes placed advances rather than exact ink
                // outlines. Keep four ems of raster overscan on either edge;
                // native font/edge fixtures qualify the supported fonts.
                let overscan = self.size.0 * 4.0;
                let left = viewport.x - layout.bounds().x - overscan;
                let right = viewport.x + viewport.width - layout.bounds().x + overscan;
                let bottom = top + viewport.height + self.size.0 * 1.3;
                let key = (
                    Arc::downgrade(ready),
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
                    *cached = ready
                        .projection_rect(top, bottom, left, right)
                        .map(|projection| (key.0, key.1, projection));
                }
                if let Some((_, _, projection)) = cached.as_ref() {
                    flow_layout::paint(
                        renderer,
                        projection,
                        &ready.spans,
                        ready.inlines.as_deref(),
                        state
                            .shape
                            .map_or(f32::INFINITY, |shape| shape.bounds.width),
                        &if self.find_enabled {
                            flow.borrow_mut()
                                .find_highlights_for(self.target, &ready.plain)
                        } else {
                            super::find_navigation::Marks::default()
                        },
                        state.anchor.min(state.end)..state.anchor.max(state.end),
                        self.size,
                        layout.position(),
                        theme,
                        defaults,
                        viewport,
                    );
                }
            } else if let Some(stand_in) = &state.stand_in {
                // A streamed paragraph that just grew past the length laid
                // out off the UI thread keeps showing its last shaped text,
                // rather than blanking until its new layout arrives.
                paint_shaped(
                    renderer,
                    theme,
                    defaults,
                    layout.position(),
                    viewport,
                    &stand_in.paragraph,
                    &stand_in.spans,
                    stand_in.inlines.as_deref(),
                    &[],
                    0..0,
                    self.size,
                    state.shape,
                );
            } else if let Some(shape) = state.shape {
                // Counts, under `CAGENTS_UI_TRACE`, the frames that show long
                // text in view without its layout, blank or labeled.
                let _waiting = crate::performance::ui_trace::part(
                    crate::performance::ui_trace::Phase::Draw,
                    "long text without layout",
                );
                let Some(label) = state.flow_label(flow.borrow().failed()) else {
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
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event
            && layout.bounds().intersection(viewport).is_some()
            && let Some(flow) = &state.flow
        {
            if let Some(request) = flow.borrow_mut().request() {
                shell.publish(action(Action::FlowRequest(self.target, request)));
            }
            if state.flow_ready.is_none() {
                let due = *state.flow_waiting.get_or_insert(*now) + FLOW_PLACEHOLDER_DELAY;
                state.flow_placeholder = *now >= due;
                if !state.flow_placeholder {
                    shell.request_redraw_at(due);
                }
            }
        }
        if matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        ) && let Some(flow) = &state.flow
        {
            flow.borrow_mut().set_find_visible(
                self.find_enabled && layout.bounds().intersection(viewport).is_some(),
            );
        }
        if self.find_enabled
            && matches!(
                event,
                Event::Window(iced::window::Event::RedrawRequested(_))
            )
            && layout.bounds().intersection(viewport).is_some()
            && let Some(flow) = &state.flow
            && let Some(id) = flow.borrow_mut().find_request_id(self.target)
        {
            shell.publish(action(Action::FindHighlight(self.target, id)));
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
            crate::settings::EditorSyntaxTheme::Auto,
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
        let stand_in = state
            .stand_in
            .as_ref()
            .expect("the text as last shaped stands in until its layout arrives");
        assert!(
            Arc::ptr_eq(&stand_in.spans, &short),
            "with the spans its decorations are drawn from"
        );
        assert_eq!(
            node.size().height,
            stand_in.paragraph.min_bounds().height,
            "in the room it is drawn in, not an estimate of the new layout"
        );

        // A narrower pane rewraps it rather than letting it overflow.
        let narrow = layout::Limits::new(Size::ZERO, Size::new(360.0, f32::INFINITY));
        let narrowed = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &narrow);
        let stand_in = tree.state.downcast_ref::<State>().stand_in.as_ref();
        let stand_in = stand_in.expect("still standing in");
        assert!(stand_in.paragraph.min_bounds().width <= 360.0);
        assert!(narrowed.size().height > node.size().height);
        assert_eq!(
            narrowed.size().height,
            stand_in.paragraph.min_bounds().height
        );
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
}
