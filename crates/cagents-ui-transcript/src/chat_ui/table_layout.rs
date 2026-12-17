//! A Markdown table's column widths, fitted to the room the table is given.
//!
//! The widths come from the columns' [measures](prose_document::Measure),
//! taken with the document, so fitting them reads no cell's text. The
//! table's outermost widget fits them to its width when it is laid out,
//! before anything inside it, and each cell and the table's body read them
//! as they are laid out in turn. Rows that the table mounts later, as it
//! scrolls, read the same widths, so every row agrees.
use super::prose_document::{self, Measure};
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
        let widths =
            prose_document::column_widths(measures, text_size, padding, design::READABLE_MEASURE);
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
        let widths = prose_document::column_widths(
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
        let renderer = crate::tests::headless_renderer();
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
            let expected = prose_document::column_widths(&measures, 14.0, 24.0, available);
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
}
