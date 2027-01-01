//! Selectable rich text for the kit's rendered Markdown.
//!
//! [`rich`] draws spans as iced's `rich_text` does, links included, and keeps
//! the shaped paragraph that a selection is hit-tested and painted against.
//! [`scope`] holds one selection across every [`rich`] text inside it, so a
//! drag runs from one paragraph or list item into the next, and copies it.
//! Tab stops at each link, as it does at any other control; see [`links`].
//! The chat transcript selects its own prose (`chat_ui::selection` in the
//! application) and shares this module's glyph geometry.

use std::any::Any;
use std::cell::OnceCell;
use std::hash::Hash;
use std::ops::Range;

use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::text::{Paragraph as _, Renderer as _};
use cosmic::iced::advanced::widget::{Id, Operation, Tree, tree};
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, clipboard, layout, mouse, overlay, renderer,
};
use cosmic::iced::widget::markdown;
use cosmic::iced::widget::text::{Catalog as _, LineHeight, Shaping, Span, Wrapping};
use cosmic::iced::{self, Event, Font, Length, Pixels, Point, Rectangle, Size, Vector, keyboard};
use cosmic::{Element, Renderer, Theme};
use iced_accessibility::{
    A11yNode, A11yTree, IdEq,
    accesskit::{Action, Node, Rect, Role},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::code_fence::math::Written;
use crate::math;

pub mod document;
pub mod links;
mod structure;

use links::{LinkStop, StopFocus};
#[cfg(any(test, feature = "test-support"))]
pub use structure::copied_whole;

/// The shaped text a selection is hit-tested and painted against.
pub type Paragraph = <Renderer as iced::advanced::text::Renderer>::Paragraph;

/// How far a press may move and still count as a click on a link rather
/// than the start of a selection.
const CLICK_SLOP: f32 = 3.0;
const CARET_WIDTH: f32 = 1.5;

#[cfg(test)]
std::thread_local! {
    /// How many paragraphs [`rich`] texts have shaped on this thread.
    pub(crate) static SHAPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Lays `text` out afresh, which costs far more than keeping a paragraph.
fn shaped<Link>(text: iced::advanced::Text<&[Span<'_, Link>], Font>) -> Paragraph {
    #[cfg(test)]
    SHAPED.set(SHAPED.get() + 1);
    Paragraph::with_spans(text)
}

/// Rich text a surrounding [`scope`] can select.
pub struct Rich<'a, Link, Message> {
    spans: Box<dyn AsRef<[Span<'a, Link>]> + 'a>,
    size: Option<Pixels>,
    font: Option<Font>,
    wrapping: Wrapping,
    on_link_click: Option<Box<dyn Fn(Link) -> Message + 'a>>,
    marks: Option<Marks<'a>>,
    line_height: LineHeight,
    /// The document this text is a row of, and which.
    row: Option<(
        std::rc::Rc<dyn document::Document + 'a>,
        document::Side,
        usize,
    )>,
    markdown: bool,
    /// The math among the spans, each by the index of its own.
    formulas: Vec<(usize, std::sync::Arc<Written>)>,
    /// The room its display math is fitted to, when it is a [`math::block`].
    room: Option<math::Room>,
}

/// Find matches a [`rich`] text paints over its spans, as sorted,
/// non-overlapping byte ranges of the spans' text laid end to end.
#[derive(Clone, Copy, Debug)]
pub struct Marks<'a> {
    pub ranges: &'a [Range<usize>],
    /// The number, among all of a document's matches, of `ranges[0]`.
    pub first: usize,
    /// The current match, as an index into `ranges`.
    pub current: Option<usize>,
    /// The identity this text reports its [`FindTarget`] and [`FindBlock`]
    /// under, so an operation can find the matches on screen.
    pub target: &'a Id,
}

/// The current find match's bounds, in the unscrolled frame a scrollable's
/// operation reports its content in. A [`rich`] text with a current mark
/// hands this to [`Operation::custom`] under the mark's identity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FindTarget(pub Rectangle);

/// Where each of one text's find matches starts, in the frame of
/// [`FindTarget`]: `tops[index]` is the top of match `first + index`, or
/// `None` for a match with no glyphs, such as an empty one.
#[derive(Clone, Debug, PartialEq)]
pub struct FindBlock {
    pub first: usize,
    pub tops: Vec<Option<f32>>,
}

/// Rich text of `spans`, selectable inside a [`scope`].
pub fn rich<'a, Link, Message>(spans: impl AsRef<[Span<'a, Link>]> + 'a) -> Rich<'a, Link, Message>
where
    Link: Clone + Eq + Hash + 'static,
{
    Rich {
        spans: Box::new(spans),
        size: None,
        font: None,
        wrapping: Wrapping::default(),
        on_link_click: None,
        marks: None,
        line_height: LineHeight::default(),
        row: None,
        markdown: false,
        formulas: Vec::new(),
        room: None,
    }
}

impl<'a, Link, Message> Rich<'a, Link, Message> {
    pub fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.size = Some(size.into());
        self
    }

    pub fn font(mut self, font: impl Into<Font>) -> Self {
        self.font = Some(font.into());
        self
    }

    pub fn wrapping(mut self, wrapping: Wrapping) -> Self {
        self.wrapping = wrapping;
        self
    }

    pub fn line_height(mut self, line_height: impl Into<LineHeight>) -> Self {
        self.line_height = line_height.into();
        self
    }

    /// Makes this text `side` of row `row` of `document`, which says what is
    /// selected in it. A surrounding [`scope`] selects it no longer.
    pub fn row(
        mut self,
        document: std::rc::Rc<dyn document::Document + 'a>,
        side: document::Side,
        row: usize,
    ) -> Self {
        self.row = Some((document, side, row));
        self
    }

    /// Copies this as a block of a Markdown document, which a blank line
    /// parts from the next.
    pub fn markdown(mut self) -> Self {
        self.markdown = true;
        self
    }

    /// Draws `formulas` over their spans, each given by its index, in order.
    pub fn formulas(mut self, formulas: Vec<(usize, std::sync::Arc<Written>)>) -> Self {
        self.formulas = formulas;
        self
    }

    /// Lays its display math out for `room`, which a [`math::block`] around
    /// it measures.
    pub fn room(mut self, room: math::Room) -> Self {
        self.room = Some(room);
        self
    }

    /// The width its formulas are drawn to fit, given the width it is laid
    /// out in.
    fn formula_room(&self, width: f32) -> f32 {
        self.room.as_ref().map_or(width, |room| room.get())
    }

    /// Paints `marks` as find matches. Ranges outside the text are ignored.
    pub fn marks(mut self, marks: Option<Marks<'a>>) -> Self {
        self.marks = marks;
        self
    }

    /// The message a click on a link sends, or Enter while it has the
    /// keyboard. A press that moves further than a click selects instead.
    pub fn on_link_click(mut self, on_link_click: impl Fn(Link) -> Message + 'a) -> Self {
        self.on_link_click = Some(Box::new(on_link_click));
        self
    }
}

/// What a [`scope`] reads and selects in one [`rich`] text, handed to it
/// through [`Operation::custom`].
#[derive(Default)]
pub struct Selectable {
    paragraph: Paragraph,
    /// The spans' text, end to end: the bytes a selection counts in.
    plain: String,
    selection: Range<usize>,
    /// Whether `plain` has changed since the scope last read it, which
    /// moves whatever a selection's byte offsets pointed at.
    edited: bool,
    /// Which row of a [`document`](document::Document) this is, if any.
    row: Option<(document::Side, usize)>,
    /// Whether this is a block of a Markdown document, which a blank line
    /// parts from the next.
    markdown: bool,
    /// The bytes of `plain` each formula's TeX is, in order.
    formulas: Vec<(Range<usize>, std::sync::Arc<Written>)>,
}

impl Selectable {
    /// All of its text, as it is drawn.
    pub fn plain(&self) -> &str {
        &self.plain
    }

    /// The byte of `plain` nearest `position`, in the text's own frame.
    fn hit(&self, position: Point) -> usize {
        hit(&self.paragraph, &self.plain, position)
    }

    /// The `unit` around `byte`. A formula is one box, so it is selected
    /// whole: a caret goes before or after it, and it is a word of its own.
    fn unit(&self, unit: Unit, byte: usize) -> Range<usize> {
        let inside = self
            .formulas
            .partition_point(|(formula, _)| formula.end <= byte);
        let inside = self
            .formulas
            .get(inside)
            .map(|(formula, _)| formula)
            .filter(|formula| formula.start <= byte);
        match (unit, inside) {
            (Unit::Character, Some(formula)) if byte > formula.start => formula.end..formula.end,
            (Unit::Word, Some(formula)) => formula.clone(),
            _ => unit.range(&self.plain, byte),
        }
    }

    /// The text in `bytes` as it copies: each formula they touch as it was
    /// written. `None` when they are not in the text.
    fn copied(&self, bytes: Range<usize>) -> Option<std::borrow::Cow<'_, str>> {
        let text = self.plain.get(bytes.clone())?;
        let touched = |(formula, _): &&(Range<usize>, _)| formula.start < bytes.end;
        let first = self
            .formulas
            .partition_point(|(formula, _)| formula.end <= bytes.start);
        let mut formulas = self.formulas[first..].iter().take_while(touched).peekable();
        if bytes.is_empty() || formulas.peek().is_none() {
            return Some(text.into());
        }
        let mut copied = String::with_capacity(text.len());
        let mut at = bytes.start;
        for (formula, written) in formulas {
            copied.push_str(self.plain.get(at..formula.start).unwrap_or_default());
            copied.push_str(&written.source());
            at = formula.end;
        }
        copied.push_str(self.plain.get(at..bytes.end).unwrap_or_default());
        Some(copied.into())
    }

    /// Selects `range`, clamped to the text. Returns whether that changed
    /// what is drawn.
    fn select(&mut self, range: Range<usize>) -> bool {
        let end = range.end.min(self.plain.len());
        let range = range.start.min(end)..end;
        let range = if self.plain.is_char_boundary(range.start) && self.plain.is_char_boundary(end)
        {
            range
        } else {
            0..0
        };
        let changed = self.selection != range && !(self.selection.is_empty() && range.is_empty());
        self.selection = range;
        changed
    }
}

struct State<Link> {
    /// The spans the paragraph was shaped from. Their equality compares
    /// only what shapes text, so links, highlights and decorations are read
    /// from the widget's current spans instead.
    spans: Vec<Span<'static, Link>>,
    text: Selectable,
    hovered: Option<usize>,
    /// The link a press landed on, and where.
    pressed: Option<(usize, Point)>,
    a11y_id: Id,
    /// The links Tab stops at, which are those a click opens.
    links: Vec<LinkStop<Link>>,
    /// Which of `links` has the keyboard.
    focused_link: Option<usize>,
    /// Where each of `links` is, once something has asked since the text was
    /// last shaped.
    link_lines: OnceCell<Vec<Vec<Rectangle>>>,
}

impl<Link: Clone + Eq + Hash> State<Link> {
    /// Reads the links of `spans`, keeping each one's identity, and with it
    /// the keyboard, when they have changed.
    fn sync_links(&mut self, spans: &[Span<'_, Link>]) {
        let unchanged = self
            .links
            .iter()
            .map(|stop| (stop.spans.clone(), stop.bytes.clone(), &stop.link))
            .eq(linked(spans));
        if unchanged {
            return;
        }
        let mut stops: Vec<_> = linked(spans)
            .map(|(spans, bytes, link)| LinkStop {
                id: Id::unique(),
                spans,
                bytes,
                link: link.clone(),
                tip: (),
            })
            .collect();
        links::keep_ids(&self.links, &mut stops);
        self.focused_link = self
            .focused_link
            .and_then(|index| self.links.get(index))
            .and_then(|stop| links::near(&stops, stop));
        self.links = stops;
        self.link_lines.take();
    }

    /// The bounds of each link on every line it is on, in the text's frame.
    fn link_lines(&self) -> &[Vec<Rectangle>] {
        self.link_lines
            .get_or_init(|| links::shaped_lines(&self.text.paragraph, &self.links))
    }
}

/// The links of `spans` in reading order, each as its spans, its bytes among
/// all of their text, and its address. Spans beside each other that share an
/// address are one link, as one with bold or code in it is several spans.
fn linked<'s, Link: PartialEq>(
    spans: &'s [Span<'_, Link>],
) -> impl Iterator<Item = (Range<usize>, Range<usize>, &'s Link)> {
    let (mut index, mut byte) = (0, 0);
    std::iter::from_fn(move || {
        let link = loop {
            let span = spans.get(index)?;
            if let Some(link) = &span.link {
                break link;
            }
            index += 1;
            byte += span.text.len();
        };
        let start = (index, byte);
        while let Some(span) = spans.get(index)
            && span.link.as_ref() == Some(link)
        {
            index += 1;
            byte += span.text.len();
        }
        Some((start.0..index, start.1..byte, link))
    })
}

impl<'a, Link, Message> Widget<Message, Theme, Renderer> for Rich<'a, Link, Message>
where
    Link: Clone + Eq + Hash + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<Link>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::<Link> {
            spans: Vec::new(),
            text: Selectable::default(),
            hovered: None,
            pressed: None,
            a11y_id: Id::unique(),
            links: Vec::new(),
            focused_link: None,
            link_lines: OnceCell::new(),
        })
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State<Link>>();
        let spans = self.spans.as_ref().as_ref();
        let size = self.size.unwrap_or_else(|| renderer.default_size());
        // Display math shrinks a little to fit its column before it scrolls.
        let fitted = self.room.as_ref().and_then(|room| {
            let (index, written) = self.formulas.first()?;
            let span = spans.get(*index)?.clone().to_static();
            let fitted = written.formula.fitted(&span, room.get(), size)?;
            let mut spans: Vec<_> = spans.iter().cloned().map(Span::to_static).collect();
            spans[*index] = fitted;
            Some(spans)
        });
        let spans = fitted.as_deref().unwrap_or(spans);
        let font = self.font.unwrap_or_else(|| renderer.default_font());
        let wrapping = self.wrapping;
        let line_height = self.line_height;
        state.text.row = self.row.as_ref().map(|(_, side, row)| (*side, *row));
        state.text.markdown = self.markdown;
        let node = layout::sized(limits, Length::Shrink, Length::Shrink, |limits| {
            let bounds = limits.max();
            if state.spans.as_slice() != spans {
                state.text.paragraph =
                    shaped(text(spans, bounds, size, font, wrapping, line_height));
                state.link_lines.take();
                state.spans = spans.iter().cloned().map(Span::to_static).collect();
                let plain: String = spans.iter().map(|span| span.text.as_ref()).collect();
                // Highlighting that arrives late recolors the spans but
                // leaves the text, and the selection, where they were.
                if plain != state.text.plain {
                    state.text.plain = plain;
                    state.text.edited = true;
                }
                let selection = state.text.selection.clone();
                state.text.select(selection);
            } else {
                match state.text.paragraph.compare(text(
                    (),
                    bounds,
                    size,
                    font,
                    wrapping,
                    line_height,
                )) {
                    iced::advanced::text::Difference::None => {}
                    iced::advanced::text::Difference::Bounds => {
                        state.text.paragraph.resize(bounds);
                        state.link_lines.take();
                    }
                    iced::advanced::text::Difference::Shape => {
                        state.text.paragraph =
                            shaped(text(spans, bounds, size, font, wrapping, line_height));
                        state.link_lines.take();
                    }
                }
            }
            state.text.paragraph.min_bounds()
        });
        state.text.formulas.clear();
        if !self.formulas.is_empty() {
            let mut formulas = self.formulas.iter().peekable();
            let mut byte = 0;
            for (index, span) in spans.iter().enumerate() {
                let end = byte + span.text.len();
                if let Some((_, written)) = formulas.next_if(|(formula, _)| *formula == index) {
                    state.text.formulas.push((byte..end, written.clone()));
                }
                byte = end;
            }
        }
        state.sync_links(if self.on_link_click.is_some() {
            spans
        } else {
            &[]
        });
        node
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if !bounds.intersects(viewport) {
            return;
        }
        let state = tree.state.downcast_ref::<State<Link>>();
        let paragraph = &state.text.paragraph;
        let spans = self.spans.as_ref().as_ref();
        let translation = bounds.position() - Point::ORIGIN;
        let style = theme.style(&<Theme as iced::widget::text::Catalog>::default());
        let ink = style.color.unwrap_or(defaults.text_color);
        let mark = self
            .row
            .as_ref()
            .map(|(document, side, row)| document.mark(*side, *row));
        let selection = mark
            .as_ref()
            .map_or(&state.text.selection, |mark| &mark.selected);
        let selected = !selection.is_empty();
        let washed_chips = selected && mark.is_none();
        let mut chips = Vec::new();
        for (index, span) in spans.iter().enumerate() {
            let Some(highlight) = span.highlight else {
                continue;
            };
            for region in paragraph.span_bounds(index) {
                let bounds = Rectangle::new(
                    region.position() - Vector::new(span.padding.left, span.padding.top),
                    region.size() + Size::new(span.padding.x(), span.padding.y()),
                ) + translation;
                renderer.fill_quad(
                    renderer::Quad {
                        bounds,
                        border: highlight.border,
                        ..Default::default()
                    },
                    highlight.background,
                );
                if washed_chips {
                    chips.push(Chip {
                        bounds,
                        radius: highlight.border.radius,
                    });
                }
            }
        }
        // Only the rows on screen: a whole file drawn as one text would
        // otherwise be walked glyph by glyph on every frame.
        let rows = (
            viewport.y - bounds.y,
            viewport.y + viewport.height - bounds.y,
        );
        if let Some(marks) = self.marks {
            paint_marks(renderer, theme, paragraph, marks, translation, rows);
        }
        if selected {
            // The kit's Markdown highlights only inline code, so a selected
            // highlight is a chip taken from the wash.
            let mut runs = Vec::new();
            visit_range_bounds(paragraph, std::slice::from_ref(selection), |run| {
                runs.push(run + translation)
            });
            let wash = crate::design::selection_wash(theme);
            paint_wash(
                renderer,
                &runs,
                wash,
                &chips,
                crate::design::code_chip_over(wash, theme),
            );
        }
        // Stepping selects the match it lands on, whose wash would hide this.
        if let Some(marks) = self.marks {
            paint_current_mark(renderer, theme, paragraph, marks, translation, rows);
        }
        if let Some(mark) = &mark {
            let length = state.text.plain.len();
            let place = |byte| {
                caret_bounds(paragraph, &state.text.plain, byte, bounds.height) + translation
            };
            if mark.line_end {
                let size = self.size.unwrap_or_else(|| renderer.default_size());
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            width: size.0 / 2.0,
                            ..place(length)
                        },
                        ..Default::default()
                    },
                    crate::design::selection_wash(theme),
                );
            }
            if let Some(caret) = mark.caret {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            width: CARET_WIDTH,
                            ..place(caret)
                        },
                        ..Default::default()
                    },
                    ink,
                );
            }
        }
        // Decorations stay visible over the selection's wash.
        for (index, span) in spans.iter().enumerate() {
            let hovered = self.on_link_click.is_some() && state.hovered == Some(index);
            if !(span.underline || span.strikethrough || hovered) {
                continue;
            }
            let size = span
                .size
                .or(self.size)
                .unwrap_or_else(|| renderer.default_size());
            let line_height = span.line_height.unwrap_or_default().to_absolute(size);
            let baseline = translation + Vector::new(0.0, size.0 + (line_height.0 - size.0) / 2.0);
            let color = match span.inline_box {
                Some(_) => math::ink(span.color, ink),
                None => span.color.unwrap_or(ink),
            };
            for region in paragraph.span_bounds(index) {
                for (draw, rise) in [
                    (span.underline || hovered, size.0 * 0.08),
                    (span.strikethrough, size.0 / 2.0),
                ] {
                    if draw {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: Rectangle::new(
                                    region.position() + baseline - Vector::new(0.0, rise),
                                    Size::new(region.width, 1.0),
                                ),
                                ..Default::default()
                            },
                            color,
                        );
                    }
                }
            }
        }
        if let Some(lines) = state
            .focused_link
            .and_then(|index| state.link_lines().get(index))
        {
            links::draw_focus(renderer, theme, lines, translation);
        }
        if !self.formulas.is_empty() {
            let formulas: Vec<_> = self
                .formulas
                .iter()
                .map(|(span, written)| (*span, written.formula.clone()))
                .collect();
            math::draw_all(
                renderer,
                paragraph.buffer(),
                spans,
                &formulas,
                translation,
                self.formula_room(bounds.width),
                self.size.unwrap_or_else(|| renderer.default_size()),
                ink,
                *viewport,
                defaults.scale_factor,
            );
        }
        renderer.fill_paragraph(paragraph, bounds.position(), ink, *viewport);
    }

    /// The text as one paragraph, with each of its links in it.
    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, _cursor: mouse::Cursor) -> A11yTree {
        let state = tree.state.downcast_ref::<State<Link>>();
        if state.text.plain.trim().is_empty() {
            return A11yTree::default();
        }
        let rect = |bounds: Rectangle| {
            Rect::new(
                f64::from(bounds.x),
                f64::from(bounds.y),
                f64::from(bounds.x + bounds.width),
                f64::from(bounds.y + bounds.height),
            )
        };
        let bounds = layout.bounds() - layout.virtual_offset();
        let origin = bounds.position() - Point::ORIGIN;
        let mut node = Node::new(Role::Paragraph);
        node.set_label(state.text.plain.as_str());
        node.set_bounds(rect(bounds));
        if state.links.is_empty() {
            return A11yTree::leaf(node, state.a11y_id.clone());
        }
        let links = state.links.iter().zip(state.link_lines());
        let links = A11yTree::join(links.map(|(stop, lines)| {
            let mut link = Node::new(Role::Link);
            link.set_label(state.text.plain.get(stop.bytes.clone()).unwrap_or_default());
            if let Some(uri) = (&stop.link as &dyn Any).downcast_ref::<markdown::Uri>() {
                link.set_url(uri.as_str());
            }
            link.add_action(Action::Focus);
            link.add_action(Action::Click);
            if let Some(shown) = links::enclosing(lines) {
                link.set_bounds(rect(shown + origin));
            }
            A11yTree::leaf(link, stop.id.clone())
        }));
        A11yTree::node_with_child_tree(A11yNode::new(node, state.a11y_id.clone()), links)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(iced::window::Event::RedrawRequested(now)) = event
            && !self.formulas.is_empty()
            && layout.bounds().intersects(viewport)
        {
            math::frame(*now);
        }
        let Some(on_link_click) = &self.on_link_click else {
            return;
        };
        let state = tree.state.downcast_mut::<State<Link>>();
        let spans = self.spans.as_ref().as_ref();
        match event {
            // An assistive technology acts on a link through its accessible
            // node, which shares the stop's id.
            Event::A11y(target, request) => {
                let link = state
                    .links
                    .iter()
                    .position(|stop| IdEq::eq(&stop.id, target));
                match (link, request.action) {
                    (Some(index), Action::Focus) => {
                        state.focused_link = Some(index);
                        shell.request_redraw();
                    }
                    (Some(index), Action::Click) => {
                        shell.publish(on_link_click(state.links[index].link.clone()));
                        shell.capture_event();
                    }
                    _ => {}
                }
                return;
            }
            // A press moves the keyboard to what it lands on.
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(iced::touch::Event::FingerPressed { .. })
                if state.focused_link.is_some() =>
            {
                state.focused_link = None;
                shell.request_redraw();
            }
            // Space is left to the window, which has it press whatever has the
            // keyboard as Enter does. Enter is taken while it is held down
            // too, when it does nothing more.
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modifiers,
                repeat,
                ..
            }) if !shell.is_event_captured()
                && !(modifiers.control()
                    || modifiers.alt()
                    || modifiers.logo()
                    || modifiers.shift()) =>
            {
                if let Some(stop) = state.focused_link.and_then(|index| state.links.get(index)) {
                    shell.capture_event();
                    if !repeat {
                        shell.publish(on_link_click(stop.link.clone()));
                    }
                }
            }
            _ => {}
        }
        let hovered = cursor
            .position_in(layout.bounds())
            .filter(|_| cursor.is_over(*viewport))
            .and_then(|position| glyph_span(&state.text.paragraph, position))
            .filter(|&index| spans.get(index).is_some_and(|span| span.link.is_some()));
        if hovered != state.hovered {
            state.hovered = hovered;
            shell.request_redraw();
        }
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.pressed = hovered.zip(cursor.position());
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if let Some((index, at)) = state.pressed.take()
                    && hovered == Some(index)
                    && cursor
                        .position()
                        .is_some_and(|position| position.distance(at) <= CLICK_SLOP)
                    && let Some(link) = spans.get(index).and_then(|span| span.link.clone())
                {
                    shell.publish(on_link_click(link));
                    shell.capture_event();
                }
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if !cursor.is_over(*viewport) || !cursor.is_over(layout.bounds()) {
            mouse::Interaction::None
        } else if self.on_link_click.is_some()
            && tree.state.downcast_ref::<State<Link>>().hovered.is_some()
        {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::Text
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State<Link>>();
        if let Some(marks) = self.marks {
            let origin = layout.bounds().position() - Point::ORIGIN;
            let mut tops = vec![None; marks.ranges.len()];
            let mut current: Option<Rectangle> = None;
            visit_ranges(&state.text.paragraph, marks.ranges, None, |index, run| {
                let run = run + origin;
                tops[index].get_or_insert(run.y);
                if marks.current == Some(index) {
                    current = Some(current.map_or(run, |bounds| bounds.union(&run)));
                }
            });
            if let Some(bounds) = current {
                operation.custom(Some(marks.target), layout.bounds(), &mut FindTarget(bounds));
            }
            let mut block = FindBlock {
                first: marks.first,
                tops,
            };
            operation.custom(Some(marks.target), layout.bounds(), &mut block);
        }
        operation.custom(None, layout.bounds(), &mut state.text);
        if state.links.is_empty() {
            return;
        }
        state.link_lines();
        let origin = layout.bounds().position() - Point::ORIGIN;
        let State {
            links: stops,
            focused_link,
            link_lines,
            ..
        } = state;
        let lines = link_lines.get().into_iter().flatten();
        for (index, (stop, lines)) in stops.iter().zip(lines).enumerate() {
            let bounds = links::enclosing(lines).map_or(layout.bounds(), |lines| lines + origin);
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
}

impl<'a, Link, Message> From<Rich<'a, Link, Message>> for Element<'a, Message>
where
    Link: Clone + Eq + Hash + 'static,
    Message: 'a,
{
    fn from(rich: Rich<'a, Link, Message>) -> Self {
        Element::new(rich)
    }
}

fn text<Content>(
    content: Content,
    bounds: Size,
    size: Pixels,
    font: Font,
    wrapping: Wrapping,
    line_height: LineHeight,
) -> iced::advanced::Text<Content, Font> {
    iced::advanced::Text {
        content,
        bounds,
        size,
        line_height,
        font,
        align_x: Default::default(),
        align_y: iced::alignment::Vertical::Top,
        shaping: Shaping::Advanced,
        wrapping,
        ellipsize: Default::default(),
    }
}

/// One selection across every [`rich`] text in `content`.
///
/// A drag selects from where it was pressed to where the pointer is, across
/// blocks; a double press selects a word and a triple press a line, and
/// dragging on extends by those. Shift with a press extends the selection.
/// Once a press has landed inside, Ctrl+A selects all of it and Ctrl+C
/// copies the selection, a line between blocks, or as it reads where they
/// are Markdown drawn with [`markdown_blocks`]. A press elsewhere clears it.
/// Links still open on a click, or by key from Tab.
///
/// Around the scrollable that holds all of its text, a drag past the top or
/// bottom scrolls it on. From inside one it can't.
pub fn scope<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(Scope {
        content: content.into(),
    })
}

struct Scope<'a, Message> {
    content: Element<'a, Message>,
}

/// A place in the scope's text: a byte of its `block`th [`rich`] text, in
/// the order the widget tree lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Endpoint {
    block: usize,
    byte: usize,
}

impl Endpoint {
    /// Past the end of the last block, whatever the scope holds.
    const END: Self = Self {
        block: usize::MAX,
        byte: usize::MAX,
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Unit {
    #[default]
    Character,
    Word,
    Line,
}

impl Unit {
    fn range(self, text: &str, byte: usize) -> Range<usize> {
        let byte = text.floor_char_boundary(byte);
        match self {
            Self::Character => byte..byte,
            // The end of a block, where a drag past it lands, reads only its
            // last word rather than scanning the whole block.
            Self::Word if byte == text.len() => text
                .split_word_bound_indices()
                .next_back()
                .map_or(byte..byte, |(start, word)| start..start + word.len()),
            Self::Word => text
                .split_word_bound_indices()
                .find(|(start, word)| *start <= byte && byte < start + word.len())
                .map_or(byte..byte, |(start, word)| start..start + word.len()),
            Self::Line => {
                let start = text[..byte].rfind('\n').map_or(0, |newline| newline + 1);
                let end = text[byte..]
                    .find('\n')
                    .map_or(text.len(), |newline| byte + newline + 1);
                start..end
            }
        }
    }
}

struct ScopeState {
    /// Who this scope is to [`keyboard`].
    identity: u64,
    /// How many blocks the scope held when the selection began. A
    /// selection's endpoints count blocks, so a change in the count moves
    /// them onto other text.
    blocks: usize,
    anchor: Option<Endpoint>,
    end: Option<Endpoint>,
    /// The word or line a double or triple press selected, which a drag
    /// keeps whole as it extends.
    initial: Option<(Endpoint, Endpoint)>,
    unit: Unit,
    dragging: bool,
    /// Where a drag was last seen, for frames that come without a pointer.
    pointer: Option<Point>,
    edge: document::EdgeScroll,
    /// Whether the last press landed in this scope, which makes Ctrl+A and
    /// Ctrl+C its own.
    focused: bool,
    click: Option<mouse::Click>,
    modifiers: keyboard::Modifiers,
}

impl Default for ScopeState {
    fn default() -> Self {
        Self {
            identity: keyboard_owner::identity(),
            blocks: 0,
            anchor: None,
            end: None,
            initial: None,
            unit: Unit::default(),
            dragging: false,
            pointer: None,
            edge: document::EdgeScroll::default(),
            focused: false,
            click: None,
            modifiers: keyboard::Modifiers::empty(),
        }
    }
}

/// Focus moved to another widget, by keyboard or by the application, takes
/// Ctrl+A and Ctrl+C with it, as it does from the chat transcript.
impl iced::advanced::widget::operation::Focusable for ScopeState {
    fn is_focused(&self) -> bool {
        self.focused
    }

    /// A click focuses the text, never Tab: nothing would show it.
    fn is_focus_stop(&self) -> bool {
        false
    }

    fn focus(&mut self) {
        self.focused = true;
        keyboard_owner::claim(self.identity);
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl ScopeState {
    /// The selection, start first, when it selects anything.
    fn range(&self) -> Option<(Endpoint, Endpoint)> {
        let (anchor, end) = (self.anchor?, self.end?);
        (anchor != end).then(|| (anchor.min(end), anchor.max(end)))
    }

    fn clear(&mut self) {
        self.anchor = None;
        self.end = None;
        self.initial = None;
        self.dragging = false;
    }

    /// Moves the selection's free end to `hit`, by the unit it began with.
    fn extend(&mut self, hit: &Hit) {
        let low = Endpoint {
            block: hit.block,
            byte: hit.unit.start,
        };
        let high = Endpoint {
            block: hit.block,
            byte: hit.unit.end,
        };
        match self.initial {
            Some((start, end)) if low < start => {
                self.anchor = Some(end);
                self.end = Some(low);
            }
            Some((start, _)) => {
                self.anchor = Some(start);
                self.end = Some(high);
            }
            None => self.end = Some(low),
        }
    }
}

impl<'a, Message: 'a> Scope<'a, Message> {
    /// Finds the text under `point`, in the scope's frame, with `unit`
    /// around it.
    fn locate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        point: Point,
        unit: Unit,
    ) -> Option<Hit> {
        let mut locate = Locate {
            frame: Frame::default(),
            point,
            unit,
            block: 0,
            found: None,
            below: None,
            last: None,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut locate);
        tree.state.downcast_mut::<ScopeState>().blocks = locate.block;
        locate
            .found
            .map(|(_, hit)| hit)
            .or(locate.below)
            .or(locate.last)
    }

    /// Extends a drag's selection to the text under `point`.
    fn follow(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, point: Point) {
        let unit = tree.state.downcast_ref::<ScopeState>().unit;
        if let Some(hit) = self.locate(tree, layout, renderer, point, unit) {
            tree.state.downcast_mut::<ScopeState>().extend(&hit);
        }
    }

    /// How many blocks the scope holds, and whether any was edited since
    /// the last read. Marks every block read.
    fn read(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> (usize, bool) {
        let mut read = Visit {
            block: 0,
            visit: |_: usize, text: &mut Selectable| std::mem::take(&mut text.edited),
            changed: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut read);
        (read.block, read.changed)
    }

    /// Whether the text a selection was made in is still there: the same
    /// blocks, none edited since.
    fn unedited(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) -> bool {
        let (blocks, edited) = self.read(tree, layout, renderer);
        !edited && blocks == tree.state.downcast_ref::<ScopeState>().blocks
    }

    /// Takes the blocks as they are now as the ones a selection is made in.
    fn settle(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer) {
        let (blocks, _) = self.read(tree, layout, renderer);
        tree.state.downcast_mut::<ScopeState>().blocks = blocks;
    }

    /// Paints the selection on every block. Returns whether any changed.
    fn apply(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        range: Option<(Endpoint, Endpoint)>,
    ) -> bool {
        let mut apply = Visit {
            block: 0,
            visit: |block: usize, text: &mut Selectable| {
                text.select(range.map_or(0..0, |range| bytes(range, block, text.plain.len())))
            },
            changed: false,
        };
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut apply);
        apply.changed
    }

    /// The selected text, as [`Copied`](structure::Copied) writes it.
    fn copy(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        range: (Endpoint, Endpoint),
    ) -> String {
        let mut copied = structure::Copied::new(range);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut copied);
        copied.text()
    }
}

/// The bytes of block `block`, `length` long, that `range` covers.
fn bytes(range: (Endpoint, Endpoint), block: usize, length: usize) -> Range<usize> {
    let (start, end) = range;
    if block < start.block || block > end.block {
        return 0..0;
    }
    let from = if block == start.block { start.byte } else { 0 };
    let to = if block == end.block { end.byte } else { length };
    from.min(length)..to.min(length)
}

impl<'a, Message: 'a> Widget<Message, Theme, Renderer> for Scope<'a, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<ScopeState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(ScopeState::default())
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
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        // Text reflowed by a resize keeps the selection's place in it. Text
        // that changed under it, as a file reloaded from disk or a refreshed
        // hover does, would leave its offsets on other words, so it ends.
        if let Some(range) = tree.state.downcast_ref::<ScopeState>().range() {
            let layout = Layout::new(&node);
            if self.unedited(tree, layout, renderer) {
                self.apply(tree, layout, renderer, Some(range));
            } else {
                tree.state.downcast_mut::<ScopeState>().clear();
                self.apply(tree, layout, renderer, None);
            }
        }
        node
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        operation.focusable(
            None,
            layout.bounds(),
            tree.state.downcast_mut::<ScopeState>(),
        );
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        // Controls inside, such as a fence's scrollbar or a task's
        // checkbox, take their presses first.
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
        let visible = layout.bounds().intersection(viewport).unwrap_or_default();
        let state = tree.state.downcast_mut::<ScopeState>();
        let before = state.range();
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
                return;
            }
            Event::Window(iced::window::Event::Unfocused) => {
                // A release outside the window may never arrive.
                state.dragging = false;
                return;
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                // A press over a layer above, or a scrollbar, is not one on
                // the text, and leaves the selection alone.
                let Some(point) = cursor.position() else {
                    return;
                };
                if !layout.bounds().contains(point) || !viewport.contains(point) {
                    state.focused = false;
                    state.clear();
                } else if shell.is_event_captured() {
                    // A control inside, such as a fence's scrollbar, took
                    // the press: the selection stays as it was.
                    return;
                } else {
                    let click = mouse::Click::new(point, mouse::Button::Left, state.click.take());
                    state.click = Some(click);
                    let extend = state.modifiers.shift() && state.anchor.is_some();
                    let unit = if extend {
                        Unit::Character
                    } else {
                        match click.kind() {
                            mouse::click::Kind::Single => Unit::Character,
                            mouse::click::Kind::Double => Unit::Word,
                            mouse::click::Kind::Triple => Unit::Line,
                        }
                    };
                    let hit = self.locate(tree, layout, renderer, point, unit);
                    let state = tree.state.downcast_mut::<ScopeState>();
                    state.focused = hit.is_some();
                    if state.focused {
                        keyboard_owner::claim(state.identity);
                    }
                    match hit {
                        None => state.clear(),
                        Some(hit) => {
                            state.unit = unit;
                            state.dragging = true;
                            state.pointer = Some(point);
                            if extend {
                                state.initial = None;
                                state.extend(&hit);
                            } else {
                                let start = Endpoint {
                                    block: hit.block,
                                    byte: hit.unit.start,
                                };
                                let end = Endpoint {
                                    block: hit.block,
                                    byte: hit.unit.end,
                                };
                                state.anchor = Some(start);
                                state.end = Some(end);
                                state.initial = (unit != Unit::Character).then_some((start, end));
                            }
                        }
                    }
                }
            }
            Event::Mouse(
                mouse::Event::CursorMoved { .. }
                | mouse::Event::ButtonReleased(mouse::Button::Left),
            ) if state.dragging => {
                if matches!(event, Event::Mouse(mouse::Event::ButtonReleased(_))) {
                    state.dragging = false;
                }
                // Past the edge of a scrolled preview the pointer still
                // selects up to where it is.
                state.pointer = cursor.land().position();
                if let Some(point) = state.pointer {
                    if state.dragging && document::edge_delta(point, visible) != 0.0 {
                        shell.request_redraw();
                    }
                    self.follow(tree, layout, renderer, point);
                }
                let state = tree.state.downcast_mut::<ScopeState>();
                if !state.dragging
                    && let Some(range) = state.range()
                {
                    let text = self.copy(tree, layout, renderer, range);
                    if !text.is_empty() {
                        clipboard.write(clipboard::Kind::Primary, text);
                    }
                }
            }
            // The wheel, or a drag past the edge, moves the text under a
            // pointer that stays where it is.
            Event::Window(iced::window::Event::RedrawRequested(now)) if state.dragging => {
                let Some(point) = cursor.land().position().or(state.pointer) else {
                    return;
                };
                if let Some(by) = state.edge.step(*now, Some(point), visible) {
                    // The scrollable that holds all of the text, never one
                    // in it, such as a fence's.
                    let whole = layout.bounds().size();
                    let own = |shown: Rectangle| {
                        Vector::new(0.0, if shown.size() == whole { by } else { 0.0 })
                    };
                    let content = &mut tree.children[0];
                    // At the end there is nothing to go on for.
                    if by == 0.0
                        || document::scroll(&mut self.content, content, layout, renderer, own)
                    {
                        shell.request_redraw();
                    }
                }
                self.follow(tree, layout, renderer, point);
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            }) if state.focused
                && keyboard_owner::owns(state.identity)
                && modifiers.command()
                && !shell.is_event_captured() =>
            {
                match crate::interaction::latin_key(key, *physical_key) {
                    Some('a') => {
                        self.settle(tree, layout, renderer);
                        let state = tree.state.downcast_mut::<ScopeState>();
                        state.anchor = Some(Endpoint { block: 0, byte: 0 });
                        state.end = Some(Endpoint::END);
                        state.initial = None;
                        shell.capture_event();
                    }
                    Some('c') => {
                        if let Some(range) = state.range() {
                            let text = self.copy(tree, layout, renderer, range);
                            if !text.is_empty() {
                                clipboard.write(clipboard::Kind::Standard, text);
                                shell.capture_event();
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => return,
        }
        let range = tree.state.downcast_ref::<ScopeState>().range();
        if (range != before || range.is_some()) && self.apply(tree, layout, renderer, range) {
            shell.request_redraw();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.content
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        dnd_rectangles: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            layout,
            renderer,
            dnd_rectangles,
        );
    }
}

/// Where a point falls in the scope's text.
struct Hit {
    block: usize,
    /// The word, line or caret around the point in that block.
    unit: Range<usize>,
}

/// How far the scrollables an operation has entered are scrolled. Layout
/// bounds don't move with a scrollable's offset, but the pointer its
/// content sees does, so a block's bounds are compared to the pointer
/// less the offsets above it.
#[derive(Default)]
struct Frame {
    offset: Vector,
    /// The offset a scrollable reported for the content it traverses next.
    entering: Vector,
}

impl Frame {
    /// Enters the content of whatever reported last, returning the offset
    /// to restore on the way out.
    fn enter(&mut self) -> Vector {
        let saved = self.offset;
        self.offset = saved + std::mem::take(&mut self.entering);
        saved
    }

    fn bounds(&self, bounds: Rectangle) -> Rectangle {
        bounds - self.offset
    }
}

/// Finds the block under a point, or else the nearest place in reading
/// order: a point between blocks goes to the start of the next, and one
/// past the last to its end.
struct Locate {
    frame: Frame,
    point: Point,
    unit: Unit,
    block: usize,
    /// The block level with the point nearest it across, and how far: a
    /// table row's cells share their height.
    found: Option<(f32, Hit)>,
    below: Option<Hit>,
    last: Option<Hit>,
}

impl Operation for Locate {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let saved = self.frame.enter();
        operate(self);
        self.frame.offset = saved;
    }

    fn container(&mut self, _id: Option<&Id>, _bounds: Rectangle) {
        self.frame.entering = Vector::ZERO;
    }

    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn iced::advanced::widget::operation::Scrollable,
    ) {
        self.frame.entering = translation;
    }

    fn custom(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn std::any::Any) {
        let Some(text) = state
            .downcast_mut::<Selectable>()
            .filter(|text| text.row.is_none())
        else {
            return;
        };
        let block = self.block;
        self.block += 1;
        // A selection starts from what the blocks hold now.
        text.edited = false;
        if self
            .found
            .as_ref()
            .is_some_and(|(across, _)| *across == 0.0)
        {
            return;
        }
        let bounds = self.frame.bounds(bounds);
        let unit = self.unit;
        let hit = |byte: usize| Hit {
            block,
            unit: text.unit(unit, byte),
        };
        if self.point.y >= bounds.y && self.point.y < bounds.y + bounds.height {
            let across = (bounds.x - self.point.x)
                .max(self.point.x - (bounds.x + bounds.width))
                .max(0.0);
            if self
                .found
                .as_ref()
                .is_none_or(|(nearest, _)| across < *nearest)
            {
                self.found = Some((
                    across,
                    hit(text.hit(self.point - (bounds.position() - Point::ORIGIN))),
                ));
            }
        } else if self.point.y < bounds.y {
            if self.below.is_none() {
                self.below = Some(hit(0));
            }
        } else {
            self.last = Some(hit(text.plain.len()));
        }
    }
}

/// Calls `visit` with each block and its place in reading order.
struct Visit<F> {
    block: usize,
    visit: F,
    changed: bool,
}

impl<F: FnMut(usize, &mut Selectable) -> bool + Send> Operation for Visit<F> {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(text) = state
            .downcast_mut::<Selectable>()
            .filter(|text| text.row.is_none())
        {
            self.changed |= (self.visit)(self.block, text);
            self.block += 1;
        }
    }
}

/// The byte of `plain` nearest `position` in `paragraph`, shaped from it.
pub fn hit(paragraph: &Paragraph, plain: &str, position: Point) -> usize {
    if position.y < 0.0 {
        return 0;
    }
    if position.y >= paragraph.min_bounds().height {
        return plain.len();
    }
    let buffer = paragraph.buffer();
    let Some(cursor) = buffer.hit(position.x, position.y) else {
        return if position.x <= 0.0 { 0 } else { plain.len() };
    };
    // Iced's paragraph Hit omits the line number. Code blocks and hard
    // breaks need the cursor's full byte offset in the original source.
    let prefix: usize = buffer
        .lines
        .iter()
        .take(cursor.line)
        .map(|line| line.text().len() + line.ending().as_str().len())
        .sum();
    (prefix + cursor.index).min(plain.len())
}

/// Where the caret before `byte` stands in `paragraph`, shaped from `plain`:
/// as tall as the one line of a wrapped paragraph it is on, or, without any
/// text, as `height`.
fn caret_bounds(paragraph: &Paragraph, plain: &str, byte: usize, height: f32) -> Rectangle {
    let byte = byte.min(plain.len());
    let mut caret = None;
    if let Some(grapheme) = plain
        .get(byte..)
        .and_then(|rest| rest.graphemes(true).next())
    {
        let after = byte..byte + grapheme.len();
        visit_range_bounds(paragraph, std::slice::from_ref(&after), |bounds| {
            caret = Some((bounds.x, bounds));
        });
    }
    if caret.is_none()
        && let Some((start, _)) = plain
            .get(..byte)
            .and_then(|before| before.grapheme_indices(true).next_back())
    {
        let before = start..byte;
        visit_range_bounds(paragraph, std::slice::from_ref(&before), |bounds| {
            caret = Some((bounds.x + bounds.width, bounds));
        });
    }
    caret.map_or(
        Rectangle::new(Point::ORIGIN, Size::new(0.0, height)),
        |(x, line)| Rectangle::new(Point::new(x, line.y), Size::new(0.0, line.height)),
    )
}

/// The span whose glyph is under `position`. Unlike iced's `hit_span`, this
/// reads the glyph itself, so the right half of a link's last glyph counts.
pub fn glyph_span(paragraph: &Paragraph, position: Point) -> Option<usize> {
    paragraph.buffer().layout_runs().find_map(|run| {
        (position.y >= run.line_top && position.y < run.line_top + run.line_height)
            .then(|| {
                run.glyphs
                    .iter()
                    .find(|glyph| position.x >= glyph.x && position.x < glyph.x + glyph.w)
                    .map(|glyph| glyph.metadata)
            })
            .flatten()
    })
}

/// Paints byte-range backgrounds against the paragraph's shaped glyph runs,
/// without reshaping it.
pub fn paint_ranges(
    renderer: &mut Renderer,
    paragraph: &Paragraph,
    ranges: &[Range<usize>],
    translation: Vector,
    color: iced::Color,
) {
    visit_range_bounds(paragraph, ranges, |bounds| {
        renderer.fill_quad(
            renderer::Quad {
                bounds: bounds + translation,
                ..Default::default()
            },
            color,
        );
    });
}

/// How a find match is painted: the ground under it, stronger for the
/// `current` one than for the others or a selection. Only a high-contrast
/// theme also draws an edge around the current one, in ink.
pub fn find_mark(theme: &Theme, current: bool) -> (iced::Color, iced::Border) {
    if current {
        (
            crate::design::find_current_wash(theme),
            iced::Border {
                color: crate::design::focused_edge(theme, iced::Color::TRANSPARENT),
                width: if theme.cosmic().is_high_contrast {
                    1.0
                } else {
                    0.0
                },
                radius: 2.0.into(),
            },
        )
    } else {
        (
            crate::design::find_match_wash(theme),
            iced::Border::default(),
        )
    }
}

/// Paints find matches against the paragraph's shaped glyph runs, as
/// [`find_mark`] says for `current`, without reshaping it.
pub fn paint_find_marks(
    renderer: &mut Renderer,
    theme: &Theme,
    paragraph: &Paragraph,
    ranges: &[Range<usize>],
    translation: Vector,
    current: bool,
) {
    let (fill, border) = find_mark(theme, current);
    visit_range_bounds(paragraph, ranges, |bounds| {
        renderer.fill_quad(
            renderer::Quad {
                bounds: bounds + translation,
                border,
                ..Default::default()
            },
            fill,
        );
    });
}

/// The rounded surface a span's highlight paints, such as inline code's
/// chip, in the frame its washes are painted in.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Chip {
    bounds: Rectangle,
    radius: iced::border::Radius,
}

impl Chip {
    /// The part of the chip inside `run`. Its corners stay round where they
    /// are the chip's own, and square where `run`'s edge cuts across it.
    fn within(self, run: Rectangle) -> Option<Self> {
        let bounds = self.bounds.intersection(&run)?;
        let (outer, inner) = (self.bounds, bounds);
        let same = |a: f32, b: f32| (a - b).abs() < 0.01;
        let left = same(inner.x, outer.x);
        let top = same(inner.y, outer.y);
        let right = same(inner.x + inner.width, outer.x + outer.width);
        let bottom = same(inner.y + inner.height, outer.y + outer.height);
        let keep = |kept: bool, radius: f32| if kept { radius } else { 0.0 };
        Some(Self {
            bounds,
            radius: iced::border::Radius {
                top_left: keep(left && top, self.radius.top_left),
                top_right: keep(right && top, self.radius.top_right),
                bottom_right: keep(right && bottom, self.radius.bottom_right),
                bottom_left: keep(left && bottom, self.radius.bottom_left),
            },
        })
    }
}

/// Paints `wash` over `runs`, then over it again the part of each of
/// `chips` a run covers, in `chip`. Runs are in visual line order, so each
/// chip only needs to check the lines it touches.
fn paint_wash(
    renderer: &mut Renderer,
    runs: &[Rectangle],
    wash: iced::Color,
    chips: &[Chip],
    chip: iced::Color,
) {
    for &run in runs {
        renderer.fill_quad(
            renderer::Quad {
                bounds: run,
                ..Default::default()
            },
            wash,
        );
    }
    for part in chips.iter().flat_map(|&chip| {
        let top = chip.bounds.y;
        let bottom = top + chip.bounds.height;
        let first = runs.partition_point(|run| run.y + run.height <= top);
        runs[first..]
            .iter()
            .take_while(move |run| run.y < bottom)
            .filter_map(move |&run| chip.within(run))
    }) {
        renderer.fill_quad(
            renderer::Quad {
                bounds: part.bounds,
                border: iced::Border {
                    radius: part.radius,
                    ..Default::default()
                },
                ..Default::default()
            },
            chip,
        );
    }
}

/// Calls `paint` with the bounds, in the paragraph's frame, of each run of
/// glyphs `ranges` (sorted, disjoint bytes) cover.
pub fn visit_range_bounds(
    paragraph: &Paragraph,
    ranges: &[Range<usize>],
    mut paint: impl FnMut(Rectangle),
) {
    visit_ranges(paragraph, ranges, None, |_, bounds| paint(bounds));
}

/// Calls `visit` with the index of each of `ranges` (sorted, not
/// overlapping) and the bounds of its glyphs on each row it covers, in the
/// paragraph's frame. With `rows`, only rows between those two heights are
/// visited. Rows of lines no range touches are skipped without reading
/// their glyphs.
fn visit_ranges(
    paragraph: &Paragraph,
    ranges: &[Range<usize>],
    rows: Option<(f32, f32)>,
    mut visit: impl FnMut(usize, Rectangle),
) {
    if ranges.is_empty() {
        return;
    }
    let lines = &paragraph.buffer().lines;
    // The byte at which line `line` starts, advanced with the runs, which
    // come in line order.
    let (mut line, mut prefix) = (0, 0);
    for run in paragraph.buffer().layout_runs() {
        if let Some((top, bottom)) = rows {
            if run.line_top > bottom {
                break;
            }
            if run.line_top + run.line_height < top {
                continue;
            }
        }
        while line < run.line_i {
            prefix += lines[line].text().len() + lines[line].ending().as_str().len();
            line += 1;
        }
        let first = ranges.partition_point(|range| range.end <= prefix);
        if !ranges
            .get(first)
            .is_some_and(|range| range.start < prefix + lines[line].text().len())
        {
            continue;
        }
        let mut open: Option<(usize, f32, f32)> = None;
        let mut flush = |open: &mut Option<(usize, f32, f32)>| {
            if let Some((index, left, right)) = open.take() {
                visit(
                    index,
                    Rectangle::new(
                        Point::new(left, run.line_top),
                        Size::new(right - left, run.line_height),
                    ),
                );
            }
        };
        for glyph in run.glyphs {
            // Buffer::hit divides a shaped cluster into equal-width grapheme
            // regions. Paint those same regions so a partial ligature copies
            // and highlights the same text, without reshaping the paragraph.
            let cluster = &run.text[glyph.start..glyph.end];
            let width = glyph.w / cluster.graphemes(true).count().max(1) as f32;
            for (index, (byte, grapheme)) in cluster.grapheme_indices(true).enumerate() {
                let start = prefix + glyph.start + byte;
                let end = start + grapheme.len();
                let found = ranges.partition_point(|range| range.end <= start);
                let left = glyph.x + index as f32 * width;
                let right = left + width;
                match open.as_mut() {
                    _ if !ranges.get(found).is_some_and(|range| range.start < end) => {
                        flush(&mut open);
                    }
                    Some((at, lo, hi)) if *at == found => {
                        *lo = lo.min(left);
                        *hi = hi.max(right);
                    }
                    _ => {
                        flush(&mut open);
                        open = Some((found, left, right));
                    }
                }
            }
        }
        flush(&mut open);
    }
}

/// Paints the find matches in `marks` with the accent's wash, but for the
/// current one, which [`paint_current_mark`] draws over a selection.
fn paint_marks(
    renderer: &mut Renderer,
    theme: &Theme,
    paragraph: &Paragraph,
    marks: Marks<'_>,
    translation: Vector,
    rows: (f32, f32),
) {
    let wash = crate::design::find_match_wash(theme);
    visit_ranges(paragraph, marks.ranges, Some(rows), |index, run| {
        if marks.current != Some(index) {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: run + translation,
                    ..Default::default()
                },
                wash,
            );
        }
    });
}

/// Paints the current find match as [`find_mark`] says, so it reads apart from
/// both the others and a selection.
fn paint_current_mark(
    renderer: &mut Renderer,
    theme: &Theme,
    paragraph: &Paragraph,
    marks: Marks<'_>,
    translation: Vector,
    rows: (f32, f32),
) {
    let Some(current) = marks.current.and_then(|index| marks.ranges.get(index)) else {
        return;
    };
    let (fill, border) = find_mark(theme, true);
    visit_ranges(
        paragraph,
        std::slice::from_ref(current),
        Some(rows),
        |_, run| {
            renderer.fill_quad(
                renderer::Quad {
                    bounds: run + translation,
                    border,
                    ..Default::default()
                },
                fill,
            );
        },
    );
}

/// Which selection Ctrl+A and Ctrl+C belong to: the one a press or focus
/// last landed in, among every [`scope`] and the chat transcript, so a
/// scope that was clicked earlier can't take them from one used since.
pub mod keyboard_owner {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    // Widgets update on the UI thread alone. Each test thread keeps its
    // own owner.
    thread_local! {
        static OWNER: Cell<u64> = const { Cell::new(0) };
    }

    /// A new selection's identity, never the owner until it claims.
    pub fn identity() -> u64 {
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// Makes `identity` the selection the keys go to.
    pub fn claim(identity: u64) {
        OWNER.with(|owner| owner.set(identity));
    }

    /// Whether the keys go to `identity`.
    pub fn owns(identity: u64) -> bool {
        OWNER.with(|owner| owner.get() == identity)
    }
}

/// Markdown blocks drawn as selectable text, for a [`markdown::Viewer`] to
/// use in place of iced's defaults.
pub mod markdown_blocks {
    use super::*;
    use crate::code_fence::math::{formulas, is_display};

    /// A paragraph, as `markdown::paragraph` draws it, or display math as a
    /// block of its own.
    pub fn paragraph<'a, Message: 'a>(
        settings: markdown::Settings,
        text: &markdown::Text,
        marks: Option<Marks<'a>>,
        on_link_click: impl Fn(markdown::Uri) -> Message + 'a,
    ) -> Element<'a, Message> {
        let shown = rich(text.spans(settings.style))
            .size(settings.text_size)
            .marks(marks)
            .markdown()
            .formulas(formulas(text))
            .on_link_click(on_link_click);
        if is_display(text) {
            let room = math::Room::default();
            return math::block(shown.room(room.clone()), room);
        }
        shown.into()
    }

    /// A heading, as `markdown::heading` draws it.
    pub fn heading<'a, Message: 'a>(
        settings: markdown::Settings,
        level: &markdown::HeadingLevel,
        text: &markdown::Text,
        index: usize,
        marks: Option<Marks<'a>>,
        on_link_click: impl Fn(markdown::Uri) -> Message + 'a,
    ) -> Element<'a, Message> {
        use markdown::HeadingLevel;
        let size = match level {
            HeadingLevel::H1 => settings.h1_size,
            HeadingLevel::H2 => settings.h2_size,
            HeadingLevel::H3 => settings.h3_size,
            HeadingLevel::H4 => settings.h4_size,
            HeadingLevel::H5 => settings.h5_size,
            HeadingLevel::H6 => settings.h6_size,
        };
        cosmic::widget::container(
            rich(text.spans(settings.style))
                .size(size)
                .marks(marks)
                .markdown()
                .formulas(formulas(text))
                .on_link_click(on_link_click),
        )
        .padding(iced::Padding::ZERO.top(if index > 0 {
            settings.text_size.0 / 2.0
        } else {
            0.0
        }))
        .into()
    }

    /// An image that isn't shown: its description, as `Viewer::image` draws
    /// it.
    pub fn image<'a, Message: 'a>(
        settings: markdown::Settings,
        alt: &markdown::Text,
        on_link_click: impl Fn(markdown::Uri) -> Message + 'a,
    ) -> Element<'a, Message> {
        cosmic::widget::container(
            rich(alt.spans(settings.style))
                .markdown()
                .on_link_click(on_link_click),
        )
        .padding(settings.spacing.0)
        .class(<Theme as markdown::Catalog>::code_block())
        .into()
    }

    /// The box of a task that is done or not, set in the text's own scale.
    pub fn task<'a, Message: Clone + 'a>(
        settings: markdown::Settings,
        done: bool,
    ) -> Element<'a, Message> {
        let scale = settings.text_size.0 / crate::design::text_transcript();
        crate::ui_controls::field::checkbox(done)
            .read_only()
            .name("Task")
            .size(f32::from(crate::design::ROW_ICON_SIZE) * scale)
            .into()
    }

    /// The contents of `bullet`, copied after its marker: its `number` if
    /// its list is ordered. For `Viewer::list_item`.
    pub fn list_item<'a, Message: 'a>(
        number: Option<u64>,
        bullet: &markdown::Bullet,
        contents: Element<'a, Message>,
    ) -> Element<'a, Message> {
        structure::list_item(number, bullet, contents)
    }

    /// A table as `Viewer::table` draws it, copied row by row. Each of its
    /// cells is a [`table_cell`].
    pub fn table<'a, Message: 'a>(contents: Element<'a, Message>) -> Element<'a, Message> {
        structure::table(contents)
    }

    /// The contents of a [`table`]'s cell in `column`, the first being 0.
    pub fn table_cell<'a, Message: 'a>(
        column: usize,
        contents: Element<'a, Message>,
    ) -> Element<'a, Message> {
        structure::table_cell(column, contents)
    }
}

/// How far a modified Backspace or Delete reaches: the platform's chord
/// for the adjacent word (in logical text order), or on macOS also Command
/// for the rest of the line.
///
/// Ctrl deletes a word on Linux and Option does on macOS, as each system's
/// own text fields do.
pub(crate) fn deletion_motion_for(
    modifiers: keyboard::Modifiers,
    key: &keyboard::Key,
    macos: bool,
) -> Option<cosmic::iced::widget::text_editor::Motion> {
    use cosmic::iced::widget::text_editor::Motion;
    use keyboard::{Modifiers, key::Named};
    let forward = match key.as_ref() {
        keyboard::Key::Named(Named::Backspace) => false,
        keyboard::Key::Named(Named::Delete) => true,
        _ => return None,
    };
    let held = modifiers.difference(Modifiers::CAPS_LOCK);
    let (backward, ahead) = if macos {
        if held == Modifiers::ALT {
            (Motion::PreviousWord, Motion::NextWord)
        } else if held == Modifiers::LOGO {
            (Motion::Home, Motion::End)
        } else {
            return None;
        }
    } else if held == Modifiers::CTRL {
        (Motion::PreviousWord, Motion::NextWord)
    } else {
        return None;
    };
    Some(if forward { ahead } else { backward })
}

/// What Backspace or Delete does with the platform's word or line modifier in
/// a focused text editor; `None` for any other press.
///
/// The returned `Delete*` binding checks the editor's live selection when
/// applied, so an existing selection deletes only itself even when selection
/// changed since the last `view()`.
pub fn deletion_for<Message>(
    press: &cosmic::iced::widget::text_editor::KeyPress,
    _selected: bool,
    macos: bool,
) -> Option<cosmic::iced::widget::text_editor::Binding<Message>> {
    use cosmic::iced::widget::text_editor::{Binding, Motion, Status};
    if !matches!(press.status, Status::Focused { .. }) {
        return None;
    }
    let motion = deletion_motion_for(press.modifiers, &press.key, macos)?;
    Some(match motion {
        Motion::PreviousWord => Binding::DeleteWordBackward,
        Motion::NextWord => Binding::DeleteWordForward,
        Motion::Home => Binding::DeleteLineBackward,
        Motion::End => Binding::DeleteLineForward,
        _ => return None,
    })
}

#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod tests;
