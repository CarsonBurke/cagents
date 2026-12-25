//! A Markdown table's column widths, fitted to the room the table is given.
//!
//! The widths come from the columns' [measures](Measure), taken with the
//! document, so fitting them reads no cell's text. The
//! table's outermost widget fits them to its width when it is laid out,
//! before anything inside it, and each cell and the table's body read them
//! as they are laid out in turn. Rows that the table mounts later, as it
//! scrolls, read the same widths, so every row agrees.
use crate::design;
use cosmic::Element;
use cosmic::iced::{self, Length};
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
    widget::{Operation, Tree},
};
use iced::{Event, Rectangle, Size, Vector};
use std::cell::RefCell;
use std::rc::Rc;

/// How much room a table column's text wants, in terminal columns (a CJK
/// character counts two): its widest line set unwrapped, and its widest run
/// that cannot wrap, such as a long word, path or URL.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Measure {
    pub line: usize,
    pub word: usize,
}
impl Measure {
    pub fn of_text(text: &str) -> Self {
        use unicode_width::UnicodeWidthStr;
        let line = text.lines().map(str::width).max().unwrap_or(0);
        let mut word = 0;
        let mut start = 0;
        for (end, _) in unicode_linebreak::linebreaks(text) {
            word = word.max(text[start..end].trim_end().width());
            start = end;
        }
        Self { line, word }
    }
    pub fn max(self, other: Self) -> Self {
        Self {
            line: self.line.max(other.line),
            word: self.word.max(other.word),
        }
    }
}

/// The width of each of a table's columns, `measures`, set at `text_size`
/// in cells that add `padding` to their text.
///
/// Like a browser's automatic table layout, the columns take the width
/// their text wants when the table fits in `available`. Otherwise each
/// keeps the width of its longest unbreakable run, which a cell can't
/// wrap, and shares the room left with the others that want more. A run too
/// long to insist on, such as a path, first gets its whole width out of that
/// room where the other columns keep readable lines. Only when even the least
/// widths do not fit does the table grow wider than `available`, to scroll.
pub fn column_widths(
    measures: &[Measure],
    text_size: f32,
    padding: f32,
    available: f32,
) -> Vec<f32> {
    // A terminal column of prose averages about half an em, and of inline
    // code, which the measures don't tell apart, six tenths.
    let advance = text_size * 0.6;
    // Fonts set some glyphs wider than the average a terminal column
    // stands for; one more keeps a short cell from wrapping its last word.
    let text = |columns: usize| advance * (columns.max(1) + 1) as f32;
    // A path or URL wraps by glyph past this, rather than making its
    // column, and so the table, wider than most of its text needs.
    let longest_word = advance * 24.0;
    // One longer than this is broken wherever it stands: a whole line for it
    // would leave the other columns' text in slivers.
    let longest_whole = advance * 48.0;
    let natural: Vec<f32> = measures
        .iter()
        .map(|measure| padding + text(measure.line))
        .collect();
    let least: Vec<f32> = measures
        .iter()
        .zip(&natural)
        .map(|(measure, natural)| (padding + text(measure.word).min(longest_word)).min(*natural))
        .collect();
    let wanted: f32 = natural.iter().sum();
    let needed: f32 = least.iter().sum();
    if wanted <= available {
        return natural;
    }
    if needed >= available {
        return least;
    }
    // The room left first makes whole each name that would be broken in the
    // middle, the nearest to it first, where that leaves the other columns
    // lines worth reading. One that can't be made whole takes no more than
    // its share, since the text beside it would lose lines for nothing.
    let lines = padding + text(16);
    let mut widths = least.clone();
    let mut spare = available - needed;
    let readable: Vec<f32> = natural
        .iter()
        .zip(&least)
        .map(|(natural, least)| lines.min(*natural).max(*least))
        .collect();
    let kept = readable.iter().sum::<f32>() - needed;
    let mut broken: Vec<(f32, usize)> = measures
        .iter()
        .enumerate()
        .filter_map(|(column, measure)| {
            let word = text(measure.word);
            let short = (padding + word).min(natural[column]) - least[column];
            (word <= longest_whole && short > 0.0).then_some((short, column))
        })
        .collect();
    broken.sort_by(|a, b| a.0.total_cmp(&b.0));
    broken.retain(|&(short, column)| {
        let fits = short + kept <= spare;
        if fits {
            widths[column] += short;
            spare -= short;
        }
        fits
    });
    if !broken.is_empty() {
        for (width, readable) in widths.iter_mut().zip(readable) {
            let given = (readable - *width).max(0.0);
            *width += given;
            spare -= given;
        }
    }
    // Then every column still wanting more takes an equal share, and no more
    // than it wants, so a short column such as a PR or a date gets all of its
    // text on one line before the longest text takes the rest.
    let mut open: Vec<usize> = (0..widths.len())
        .filter(|&column| natural[column] > widths[column])
        .collect();
    while spare >= 1.0 && !open.is_empty() {
        let share = spare / open.len() as f32;
        open.retain(|&column| {
            let wants = natural[column] - widths[column];
            let given = wants.min(share);
            widths[column] += given;
            spare -= given;
            wants > share
        });
    }
    least
        .iter()
        .zip(widths)
        .map(|(least, width)| least + (width - least).floor())
        .collect()
}

/// The widths one table's columns share.
#[derive(Clone)]
pub struct Columns(Rc<Shared>);

struct Shared {
    measures: Box<[Measure]>,
    text_size: f32,
    padding: f32,
    widths: RefCell<Vec<f32>>,
}

impl Columns {
    /// Columns of `measures`, set at `text_size` in cells that add `padding`
    /// to their text. Until the table is laid out they are fitted to the
    /// reading measure.
    pub fn new(measures: &[Measure], text_size: f32, padding: f32) -> Self {
        let widths = column_widths(measures, text_size, padding, design::READABLE_MEASURE);
        Self(Rc::new(Shared {
            measures: measures.into(),
            text_size,
            padding,
            widths: RefCell::new(widths),
        }))
    }

    /// The width `column` has now.
    pub fn width(&self, column: usize) -> f32 {
        self.0.widths.borrow().get(column).copied().unwrap_or(0.0)
    }

    /// The width of every column together.
    pub fn total(&self) -> f32 {
        self.0.widths.borrow().iter().sum()
    }

    fn fit(&self, available: f32) {
        let available = if available.is_finite() {
            available
        } else {
            design::READABLE_MEASURE
        };
        let widths = column_widths(
            &self.0.measures,
            self.0.text_size,
            self.0.padding,
            available,
        );
        *self.0.widths.borrow_mut() = widths;
    }

    /// `table`, whose columns are fitted to the width it is given.
    pub fn fitted<'a, Message: 'a>(
        &self,
        table: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        Element::new(Sized {
            content: table.into(),
            columns: self.clone(),
            part: Part::Table,
        })
    }

    /// `content` as wide as `column`.
    pub fn cell<'a, Message: 'a>(
        &self,
        column: usize,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        Element::new(Sized {
            content: content.into(),
            columns: self.clone(),
            part: Part::Column(column),
        })
    }

    /// `content` as wide as every column together: the table's rows.
    pub fn body<'a, Message: 'a>(
        &self,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        Element::new(Sized {
            content: content.into(),
            columns: self.clone(),
            part: Part::Body,
        })
    }
}

#[derive(Clone, Copy)]
enum Part {
    /// Fits the columns to its width, then lays out its content in it.
    Table,
    Column(usize),
    Body,
}

struct Sized<'a, Message> {
    content: Element<'a, Message>,
    columns: Columns,
    part: Part,
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for Sized<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.content));
    }

    fn size(&self) -> Size<Length> {
        match self.part {
            Part::Table => self.content.as_widget().size(),
            Part::Column(_) | Part::Body => Size::new(Length::Shrink, Length::Shrink),
        }
    }

    fn size_hint(&self) -> Size<Length> {
        match self.part {
            Part::Table => self.content.as_widget().size_hint(),
            Part::Column(_) | Part::Body => self.size(),
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let content = self.content.as_widget_mut();
        let width = match self.part {
            Part::Table => {
                self.columns.fit(limits.max().width);
                return content.layout(&mut tree.children[0], renderer, limits);
            }
            Part::Column(column) => self.columns.width(column),
            Part::Body => self.columns.total(),
        };
        let limits = layout::Limits::with_compression(
            Size::new(width, limits.min().height),
            Size::new(width, limits.max().height),
            Size::new(false, limits.compression().height),
        );
        let node = content.layout(&mut tree.children[0], renderer, &limits);
        let height = node.size().height;
        layout::Node::with_children(Size::new(width, height), vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        operation: &mut dyn Operation,
    ) {
        let child = self.child_layout(layout);
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], child, renderer, operation);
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
        let child = self.child_layout(layout);
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            child,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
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
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            self.child_layout(layout),
            cursor,
            viewport,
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
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            self.child_layout(layout),
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &cosmic::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, cosmic::Theme, cosmic::Renderer>> {
        let child = self.child_layout(layout);
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            child,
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
            .a11y_nodes(self.child_layout(layout), &tree.children[0], cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &cosmic::Renderer,
        destinations: &mut iced::advanced::clipboard::DndDestinationRectangles,
    ) {
        self.content.as_widget().drag_destinations(
            &tree.children[0],
            self.child_layout(layout),
            renderer,
            destinations,
        );
    }
}

impl<Message> Sized<'_, Message> {
    /// The content's layout: the table passes its own through, as it adds
    /// no node of its own.
    fn child_layout<'b>(&self, layout: Layout<'b>) -> Layout<'b> {
        match self.part {
            Part::Table => layout,
            Part::Column(_) | Part::Body => layout
                .children()
                .next()
                .expect("a sized part lays out its content")
                .with_virtual_offset(layout.virtual_offset()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::widget;

    #[test]
    fn cells_take_the_widths_fitted_to_the_room_the_table_is_given() {
        let measures = [
            Measure { line: 2, word: 2 },
            Measure {
                line: 300,
                word: 12,
            },
        ];
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for available in [720.0, 360.0] {
            let columns = Columns::new(&measures, 14.0, 24.0);
            let row = widget::row::with_children([
                columns.cell(0, widget::text("1")),
                columns.cell(1, widget::text("A description too long for one line")),
            ]);
            let mut table: Element<'static, ()> =
                columns.fitted(iced::widget::scrollable(columns.body(row)).direction(
                    iced::widget::scrollable::Direction::Horizontal(Default::default()),
                ));
            let mut tree = Tree::new(table.as_widget());
            let node = table.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(available, 4_000.0)),
            );
            let expected = column_widths(&measures, 14.0, 24.0, available);
            let total: f32 = expected.iter().sum();
            assert!(
                available - total < 1.0,
                "the long column fills {available}: {expected:?}"
            );
            let body = &node.children()[0];
            assert_eq!(body.size().width, total);
            let cells: Vec<f32> = body.children()[0]
                .children()
                .iter()
                .map(|cell| cell.size().width)
                .collect();
            assert_eq!(cells, expected, "in {available}");
        }
    }

    #[test]
    fn columns_take_what_their_text_wants_and_share_what_is_left_when_it_does_not_fit() {
        let measure = |line, word| Measure { line, word };
        let short = [measure(2, 2), measure(10, 10), measure(8, 8)];
        let wide = column_widths(&short, 10.0, 20.0, 720.0);
        let text = |columns: f32| 20.0 + 6.0 * (columns + 1.0);
        assert_eq!(
            wide,
            [text(2.0), text(10.0), text(8.0)],
            "a short table hugs its text"
        );

        // The screenshot's table: a description wider than the reading measure.
        let long = [
            measure(2, 2),
            measure(18, 6),
            measure(10, 10),
            measure(300, 12),
        ];
        for available in [720.0, 420.0] {
            let widths = column_widths(&long, 10.0, 20.0, available);
            assert!(
                widths.iter().sum::<f32>() <= available,
                "{widths:?} fit {available}"
            );
            assert_eq!(
                widths[0],
                text(2.0),
                "{available}: a column without slack keeps its width"
            );
            assert_eq!(
                widths[2],
                text(10.0),
                "{available}: an identifier never wraps"
            );
            assert!(
                widths[3] > widths[1],
                "{available}: the long text takes the room"
            );
        }
        let widths = column_widths(&long, 10.0, 20.0, 720.0);
        assert_eq!(widths[1], text(18.0), "a short column gets its line first");

        // Narrower than the columns' longest words, the table scrolls.
        let narrow = column_widths(&long, 10.0, 20.0, 100.0);
        assert_eq!(narrow, [text(2.0), text(6.0), text(10.0), text(12.0)]);
        // A URL past two dozen columns wraps by glyph instead.
        assert_eq!(
            column_widths(&[measure(90, 90)], 10.0, 20.0, 100.0),
            [20.0 + 6.0 * 24.0]
        );
    }

    #[test]
    fn a_long_name_stays_whole_while_there_is_room_for_it() {
        let measure = |line, word| Measure { line, word };
        let text = |columns: f32| 20.0 + 6.0 * (columns + 1.0);
        // An index's name of 28 columns beside two columns of prose.
        let index = [measure(28, 28), measure(80, 10), measure(80, 10)];
        let widths = column_widths(&index, 10.0, 20.0, 480.0);
        assert_eq!(widths[0], text(28.0), "{widths:?}");
        assert_eq!(widths[1], widths[2]);
        assert!(widths.iter().sum::<f32>() <= 480.0);
        // Where it can't be whole, it takes no more than its share.
        let widths = column_widths(&index, 10.0, 20.0, 350.0);
        assert_eq!(widths, [168.0, 90.0, 90.0]);
        // Nor does it leave text that could be broken anywhere, as Chinese
        // can, in a sliver beside it.
        let beside = [measure(40, 40), measure(80, 4)];
        assert_eq!(column_widths(&beside, 10.0, 20.0, 340.0), [227.0, 113.0]);
        assert_eq!(
            column_widths(&beside, 10.0, 20.0, 400.0),
            [text(40.0), 134.0]
        );
        // The narrowest gets its lines before the rest is shared.
        let both = [measure(40, 40), measure(200, 4), measure(200, 16)];
        assert_eq!(
            column_widths(&both, 10.0, 20.0, 520.0),
            [text(40.0), 127.0, 127.0]
        );
        // A URL, broken anyway, gets no more of the room than the text beside
        // it.
        let url = [measure(90, 90), measure(80, 10)];
        let widths = column_widths(&url, 10.0, 20.0, 480.0);
        assert_eq!(widths[0] - (20.0 + 6.0 * 24.0), widths[1] - text(10.0));
    }
}
