//! A line of text set on two where its row has the height for them, ending
//! in an ellipsis where even two do not hold it.

use std::cell::RefCell;
use std::ops::Range;

use cosmic::iced::advanced::text::{
    self as core_text, Ellipsize, EllipsizeHeightLimit, Paragraph as _, Renderer as _, Shaping,
    Span,
};
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::alignment;
use cosmic::iced::widget::text::{Catalog as _, LineHeight, Wrapping};
use cosmic::iced::{Color, Event, Font, Length, Pixels, Rectangle, Size, mouse};
use cosmic::{Element, Renderer, Theme};

use super::{Face, FadeText, highlighted::stretches, one_line};

type Paragraph = <Renderer as core_text::Renderer>::Paragraph;
type FontsVersion = Option<cosmic::iced::advanced::graphics::text::Version>;

const LINES: usize = 2;
const ELLIPSIS: &str = "…";

#[cfg(test)]
thread_local! {
    /// How many paragraphs of two lines were shaped.
    pub(crate) static SHAPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The version of the font system: a font loaded since a text was shaped may
/// shape it differently.
fn fonts() -> FontsVersion {
    cosmic::iced::advanced::graphics::text::font_system()
        .read()
        .map_or(None, |fonts| Some(fonts.version()))
}

/// How wide a text is on one line, measured once for as long as the text and
/// the fonts are the same.
#[derive(Default)]
pub struct MeasuredWidth {
    text: String,
    format: Option<(f32, Font, FontsVersion)>,
    width: f32,
}

impl MeasuredWidth {
    /// The width of `text` in `font` at `size`, set as a [`FadeText`]
    /// without marks sets it.
    pub fn of(&mut self, text: &str, size: f32, font: Font) -> f32 {
        let format = Some((size, font, fonts()));
        if self.format != format || self.text != text {
            self.width = Paragraph::with_text(core_text::Text {
                content: &*one_line(text.into()),
                bounds: Size::new(f32::INFINITY, f32::INFINITY),
                size: Pixels(size),
                line_height: LineHeight::default(),
                font,
                align_x: core_text::Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: Shaping::default(),
                wrapping: Wrapping::None,
                ellipsize: Ellipsize::None,
            })
            .min_bounds()
            .width;
            text.clone_into(&mut self.text);
            self.format = format;
        }
        self.width
    }
}

/// See [`FadeText::two_lines_of`].
pub(super) fn element<'a, Message: 'a>(text: FadeText<'a>, line: f32) -> Element<'a, Message> {
    let content = one_line(text.content.clone()).into_owned();
    let (size, _, font) = text.role.format();
    let font = text.font.unwrap_or(font);
    let marks = stretches(&content, &text.marks)
        .into_iter()
        .map(|(range, mark)| {
            let mark = mark.map(|mark| &text.marks[mark]);
            Stretch {
                range,
                class: mark.map(|mark| mark.class),
                font: match mark.map_or(Face::Line, |mark| mark.face) {
                    Face::Line => font,
                    Face::Bold => Font {
                        weight: cosmic::iced::font::Weight::Bold,
                        ..font
                    },
                    Face::Font(font) => font,
                },
            }
        })
        .collect();
    Element::new(TwoLines {
        content,
        stretches: marks,
        size: text.size.unwrap_or(size),
        font,
        shaping: text.shaping,
        class: text.class,
        line,
        id: Id::unique(),
        single: text.width(Length::Fill).into(),
    })
}

struct Stretch {
    range: Range<usize>,
    /// Its own colour, where it is marked.
    class: Option<cosmic::theme::Text>,
    font: Font,
}

struct TwoLines<'a, Message> {
    /// The text on one line, for a row with the height for only that.
    single: Element<'a, Message>,
    content: String,
    /// The whole content in order.
    stretches: Vec<Stretch>,
    size: f32,
    font: Font,
    shaping: Shaping,
    class: cosmic::theme::Text,
    /// The height of each of the two lines.
    line: f32,
    id: Id,
}

#[derive(Default)]
struct State {
    /// Whether the last layout had room for two lines.
    two: bool,
    /// The two lines, shaped when they are first drawn rather than laid out:
    /// their size does not depend on them, and most rows of a long list are
    /// out of view.
    shaped: RefCell<Option<Shaped>>,
}

struct Shaped {
    key: Key,
    paragraph: Paragraph,
}

/// What the shaped lines depend on.
#[derive(PartialEq)]
struct Key {
    content: String,
    /// Where each marked stretch lies, with its colour. The colour of the
    /// rest is given as the lines are drawn.
    marks: Vec<(Range<usize>, Color)>,
    font: Font,
    size: f32,
    width: f32,
    fonts: FontsVersion,
}

impl<Message> TwoLines<'_, Message> {
    fn key(&self, theme: &Theme, base: Color, width: f32) -> Key {
        Key {
            content: self.content.clone(),
            marks: self
                .stretches
                .iter()
                .filter_map(|stretch| {
                    let color = theme.style(&stretch.class?).color.unwrap_or(base);
                    Some((stretch.range.clone(), color))
                })
                .collect(),
            font: self.font,
            size: self.size,
            width,
            fonts: fonts(),
        }
    }

    fn text<C>(&self, content: C, width: f32) -> core_text::Text<C, Font> {
        core_text::Text {
            content,
            bounds: Size::new(width, f32::INFINITY),
            size: Pixels(self.size),
            line_height: LineHeight::Absolute(Pixels(self.line)),
            font: self.font,
            align_x: core_text::Alignment::Default,
            align_y: alignment::Vertical::Top,
            shaping: self.shaping,
            wrapping: Wrapping::WordOrGlyph,
            ellipsize: Ellipsize::End(EllipsizeHeightLimit::Lines(LINES)),
        }
    }

    /// The content over two lines of `width`.
    fn shape(&self, key: &Key) -> Paragraph {
        #[cfg(test)]
        SHAPED.with(|shaped| shaped.set(shaped.get() + 1));
        let mut paragraph = if key.marks.is_empty() {
            Paragraph::with_text(self.text(self.content.as_str(), key.width))
        } else {
            self.marked(key)
        };
        // The row's height is decided for the text at its widest, in bold.
        // Where only that needs a second line, the last word takes it all the
        // same, rather than leaving half of a tall row empty.
        if paragraph.buffer().layout_runs().count() < LINES
            && self.content.trim().contains(char::is_whitespace)
        {
            let natural = paragraph.min_bounds().width;
            paragraph.resize(Size::new((natural - 1.0).max(1.0), f32::INFINITY));
        }
        paragraph
    }

    /// The content with its marked stretches in their colours. The renderer
    /// does not elide text of several styles, so what two lines do not hold
    /// is cut here.
    fn marked(&self, key: &Key) -> Paragraph {
        let color = |range: &Range<usize>| {
            key.marks
                .iter()
                .find(|(marked, _)| marked == range)
                .map(|(_, color)| *color)
        };
        let mut end = self.content.len();
        loop {
            let cut = end < self.content.len();
            let kept = self.content[..end].trim_end().len();
            let spans: Vec<Span<'_, (), Font>> = self
                .stretches
                .iter()
                .filter(|stretch| stretch.range.start < kept)
                .map(|stretch| {
                    let shown = stretch.range.start..stretch.range.end.min(kept);
                    let span = Span::new(&self.content[shown]).font(stretch.font);
                    match color(&stretch.range) {
                        Some(color) => span.color(color),
                        None => span,
                    }
                })
                .chain(cut.then(|| Span::new(ELLIPSIS).font(self.font)))
                .collect();
            let paragraph = Paragraph::with_spans(self.text(spans.as_slice(), key.width));
            // Where the second line ends, while there is a third.
            let mut lines = paragraph.buffer().layout_runs().skip(LINES - 1);
            let shown = lines.next().zip(lines.next()).map(|(last, _)| {
                let ends = last.glyphs.iter().map(|glyph| glyph.end);
                ends.max().unwrap_or_default()
            });
            drop(lines);
            let Some(shown) = shown.filter(|_| kept > 0) else {
                return paragraph;
            };
            // First what the two lines hold, then a character less at a time
            // until the ellipsis fits after it.
            end = if !cut && self.content.is_char_boundary(shown) && shown < kept {
                shown
            } else {
                self.content[..kept]
                    .char_indices()
                    .next_back()
                    .map_or(0, |(start, _)| start)
            };
        }
    }
}

impl<Message> Widget<Message, Theme, Renderer> for TwoLines<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.single)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.single));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let height = self.line * LINES as f32;
        let two = limits.max().height >= height;
        tree.state.downcast_mut::<State>().two = two;
        if two {
            layout::Node::new(limits.resolve(Length::Fill, Length::Shrink, Size::new(0.0, height)))
        } else {
            self.single
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, limits)
        }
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
        let state = tree.state.downcast_ref::<State>();
        if !state.two {
            self.single.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout,
                cursor,
                viewport,
            );
            return;
        }
        let bounds = layout.bounds();
        if bounds.width < 1.0 || bounds.intersection(viewport).is_none() {
            return;
        }
        let base = theme.style(&self.class).color.unwrap_or(style.text_color);
        let key = self.key(theme, base, bounds.width);
        let mut shaped = state.shaped.borrow_mut();
        if shaped.as_ref().is_none_or(|shaped| shaped.key != key) {
            let paragraph = self.shape(&key);
            *shaped = Some(Shaped { key, paragraph });
        }
        let Some(shaped) = &*shaped else { return };
        renderer.fill_paragraph(&shaped.paragraph, bounds.position(), base, *viewport);
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if tree.state.downcast_ref::<State>().two {
            operation.text(Some(&self.id), layout.bounds(), &self.content);
        } else {
            self.single
                .as_widget_mut()
                .operate(&mut tree.children[0], layout, renderer, operation);
        }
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
        if !tree.state.downcast_ref::<State>().two {
            self.single.as_widget_mut().update(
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
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        if tree.state.downcast_ref::<State>().two {
            super::paragraph_node(layout.bounds(), &self.content, self.id.clone())
        } else {
            self.single
                .as_widget()
                .a11y_nodes(layout, &tree.children[0], cursor)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::fade_text;

    /// What each line of `text` shows in `width`, searched for `query`.
    fn lines(text: &str, width: f32, query: &str) -> Vec<String> {
        let marks: Vec<_> = text
            .match_indices(query)
            .filter(|_| !query.is_empty())
            .map(|(start, found)| start..start + found.len())
            .collect();
        let label = fade_text(text.to_owned()).highlight(&marks, cosmic::theme::Text::Accent);
        let widget = two_lines(label);
        let key = widget.key(&Theme::dark(), Color::WHITE, width);
        let paragraph = widget.shape(&key);
        assert!(paragraph.min_bounds().width <= width + 0.5);
        paragraph
            .buffer()
            .layout_runs()
            .map(|run| {
                run.glyphs
                    .iter()
                    // The shaper's own ellipsis covers all it stands for.
                    .map(|glyph| match &run.text[glyph.start..glyph.end] {
                        elided if elided.chars().count() > 3 => ELLIPSIS,
                        shown => shown,
                    })
                    .collect()
            })
            .collect()
    }

    fn two_lines(text: FadeText<'static>) -> TwoLines<'static, ()> {
        let content = text.content.clone().into_owned();
        let stretches = stretches(&content, &text.marks)
            .into_iter()
            .map(|(range, mark)| Stretch {
                range,
                class: mark.map(|mark| text.marks[mark].class),
                font: cosmic::font::default(),
            })
            .collect();
        TwoLines {
            content,
            stretches,
            size: 13.0,
            font: cosmic::font::default(),
            shaping: text.shaping,
            class: text.class,
            line: 18.0,
            id: Id::unique(),
            single: text.into(),
        }
    }

    #[test]
    fn a_title_two_lines_hold_wraps_at_a_word() {
        let _renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for query in ["", "file"] {
            let shown = lines("Export keeps the old file name", 130.0, query);
            assert_eq!(shown.len(), 2, "{shown:?}");
            assert_eq!(
                shown.concat().split_whitespace().collect::<Vec<_>>(),
                ["Export", "keeps", "the", "old", "file", "name"],
                "{shown:?}"
            );
        }
    }

    #[test]
    fn more_than_two_lines_hold_ends_in_an_ellipsis() {
        let _renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let title = "Find why the export keeps the old file name after a rename on disk";
        for query in ["", "export", "disk", "e"] {
            let shown = lines(title, 130.0, query);
            assert_eq!(shown.len(), 2, "{query:?}: {shown:?}");
            assert!(shown[1].ends_with(ELLIPSIS), "{query:?}: {shown:?}");
        }
        // Neither does a word too long for a line.
        let shown = lines(&"m".repeat(200), 130.0, "mm");
        assert_eq!(shown.len(), 2);
        assert!(shown[1].ends_with(ELLIPSIS), "{shown:?}");
    }

    /// A row is tall enough for its title in bold; where the title at rest
    /// would fit on one line, its last word still takes the second.
    #[test]
    fn two_lines_are_used_where_the_row_has_them() {
        let _renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for query in ["", "file"] {
            let shown = lines("Rename the file", 400.0, query);
            assert_eq!(shown.len(), 2, "{shown:?}");
            assert_eq!(shown[1].trim(), "file");
        }
        assert_eq!(lines("Unbreakable", 400.0, "").len(), 1);
    }
}
