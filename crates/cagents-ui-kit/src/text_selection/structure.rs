//! What a selection over rendered Markdown copies.
//!
//! A [`rich`](super::rich) text holds only its own words: a list's markers
//! and a table's lines are drawn beside it. So the views of Markdown say,
//! around the contents of each list item, table and cell, where they begin
//! and end, and [`Copied`] writes them back as the chat transcript does
//! (`chat_ui::selection` in the application).

use super::*;

/// What some blocks of a Markdown document stand in.
#[derive(Clone, Debug)]
enum Place {
    ListItem(ListItem),
    Table,
    /// A table's cell, in this column. They come row by row.
    Cell(usize),
}

/// A list's item, and what is drawn before it.
#[derive(Clone, Debug)]
struct ListItem {
    marker: String,
    /// How far its contents are indented: past its bullet or number. A
    /// task's box is its content.
    width: usize,
    /// Whether one of its blocks came before.
    begun: bool,
}

/// Where a [`Place`] begins or ends among the blocks, handed over through
/// [`Operation::custom`].
struct Boundary {
    place: Place,
    begins: bool,
}

/// `contents`, the blocks of `bullet`, an item of a list: the one with this
/// `number` if the list is ordered.
pub(super) fn list_item<'a, Message: 'a>(
    number: Option<u64>,
    bullet: &markdown::Bullet,
    contents: Element<'a, Message>,
) -> Element<'a, Message> {
    let mut marker = number.map_or_else(|| "-".to_owned(), |number| format!("{number}."));
    let width = marker.len() + 1;
    if let markdown::Bullet::Task { done, .. } = bullet {
        marker.push_str(if *done { " [x]" } else { " [ ]" });
    }
    placed(
        Place::ListItem(ListItem {
            marker,
            width,
            begun: false,
        }),
        contents,
    )
}

/// `contents`, a table whose cells are each a [`table_cell`].
pub(super) fn table<'a, Message: 'a>(contents: Element<'a, Message>) -> Element<'a, Message> {
    placed(Place::Table, contents)
}

/// `contents`, the blocks of a table's cell in `column`.
pub(super) fn table_cell<'a, Message: 'a>(
    column: usize,
    contents: Element<'a, Message>,
) -> Element<'a, Message> {
    placed(Place::Cell(column), contents)
}

fn placed<'a, Message: 'a>(place: Place, content: Element<'a, Message>) -> Element<'a, Message> {
    Element::new(Placed {
        boundary: Boundary {
            place,
            begins: true,
        },
        content,
    })
}

/// Gathers what `range` covers as text, from the blocks and the places they
/// stand in, in reading order.
///
/// Text of one block alone is copied exactly as it is selected. From several
/// blocks of Markdown, a blank line parts them, an item copied from its
/// beginning has its marker, and a table is copied as a spreadsheet takes
/// it. Any other text takes a line for each block.
pub(super) struct Copied {
    range: (Endpoint, Endpoint),
    /// The number of the next block.
    block: usize,
    /// The items the next block stands in, outermost first.
    items: Vec<ListItem>,
    table: Option<Table>,
    parts: Vec<Part>,
    /// How many blocks were copied from.
    taken: usize,
}

/// A run of the copied text: a block's, or a table's.
struct Part {
    text: String,
    markdown: bool,
    /// Whether it is copied from its beginning.
    whole: bool,
    /// The items it stands in, as they were before it.
    items: Vec<ListItem>,
}

struct Table {
    /// Whether the selection begins before it.
    whole: bool,
    items: Vec<ListItem>,
    cells: Vec<Cell>,
}

struct Cell {
    column: usize,
    text: String,
}

impl Copied {
    pub(super) fn new(range: (Endpoint, Endpoint)) -> Self {
        Self {
            range,
            block: 0,
            items: Vec::new(),
            table: None,
            parts: Vec::new(),
            taken: 0,
        }
    }

    fn block(&mut self, text: &Selectable) {
        let (start, end) = self.range;
        let block = self.block;
        self.block += 1;
        if (start.block..=end.block).contains(&block) {
            let bytes = bytes(self.range, block, text.plain.len());
            let whole = bytes.start == 0;
            // A selection that starts at the very end of a block copies none
            // of it, rather than a leading blank line.
            if let Some(part) = text.plain.get(bytes)
                && !(part.is_empty() && (text.markdown || block == start.block))
            {
                self.taken += 1;
                self.take(part, text.markdown, whole);
            }
        }
        for item in &mut self.items {
            item.begun = true;
        }
    }

    fn take(&mut self, text: &str, markdown: bool, whole: bool) {
        if let Some(cell) = self.table.as_mut().and_then(|table| table.cells.last_mut()) {
            if !cell.text.is_empty() {
                cell.text.push_str("\n\n");
            }
            cell.text.push_str(text);
        } else {
            self.parts.push(Part {
                text: text.to_owned(),
                markdown,
                whole,
                items: self.items.clone(),
            });
        }
    }

    fn cross(&mut self, boundary: &Boundary) {
        match (&boundary.place, boundary.begins) {
            (Place::ListItem(item), true) => self.items.push(item.clone()),
            (Place::ListItem(_), false) => {
                self.items.pop();
            }
            (Place::Table, true) => {
                self.table = Some(Table {
                    whole: self.range.0
                        <= Endpoint {
                            block: self.block,
                            byte: 0,
                        },
                    items: self.items.clone(),
                    cells: Vec::new(),
                });
            }
            (Place::Table, false) => {
                if let Some(table) = self.table.take() {
                    let beyond = self.range.1.block >= self.block;
                    self.parts.extend(table.copied(beyond));
                }
            }
            (Place::Cell(column), true) => {
                if let Some(table) = &mut self.table {
                    table.cells.push(Cell {
                        column: *column,
                        text: String::new(),
                    });
                }
            }
            (Place::Cell(_), false) => {}
        }
    }

    pub(super) fn text(mut self) -> String {
        // Markers and indentation tell blocks apart, so one alone needs none.
        if self.taken == 1 {
            return self.parts.pop().map_or_else(String::new, |part| part.text);
        }
        let mut copied = String::new();
        let mut previous: Option<&Part> = None;
        for part in &self.parts {
            if let Some(previous) = previous {
                let close = !(previous.markdown && part.markdown)
                    || (part.begins_item() && !previous.items.is_empty());
                copied.push_str(if close { "\n" } else { "\n\n" });
            }
            part.write(&mut copied);
            previous = Some(part);
        }
        copied
    }
}

impl Table {
    /// Its copied cells, if any: a tab between them and a line for each row.
    /// `beyond` says that the selection ends past it. Cells with nothing in
    /// them count only between others, or where the selection runs on, so
    /// that the columns stay under each other.
    fn copied(self, beyond: bool) -> Option<Part> {
        let filled = |cell: &Cell| !cell.text.is_empty();
        let first = self.cells.iter().position(filled)?;
        let last = self.cells.iter().rposition(filled)?;
        let first = if self.whole { 0 } else { first };
        let last = if beyond { self.cells.len() - 1 } else { last };
        let mut text = String::new();
        for (index, cell) in self.cells[first..=last].iter().enumerate() {
            if index > 0 {
                text.push(if cell.column == 0 { '\n' } else { '\t' });
            }
            if first != last && cell.text.contains(['\t', '\n', '\r', '"']) {
                text.push('"');
                text.push_str(&cell.text.replace('"', "\"\""));
                text.push('"');
            } else {
                text.push_str(&cell.text);
            }
        }
        Some(Part {
            text,
            markdown: true,
            whole: self.whole,
            items: self.items,
        })
    }
}

impl Part {
    /// Whether an item is copied from its beginning here, with its marker.
    fn begins_item(&self) -> bool {
        self.whole && self.items.iter().any(|item| !item.begun)
    }

    fn write(&self, copied: &mut String) {
        if !self.whole || self.items.is_empty() {
            copied.push_str(&self.text);
            return;
        }
        let mut indent = 0;
        let mut marked = false;
        for item in &self.items {
            if !item.begun {
                if marked {
                    copied.push('\n');
                }
                copied.extend(std::iter::repeat_n(' ', indent));
                copied.push_str(&item.marker);
                copied.push(' ');
                marked = true;
            }
            indent += item.width;
        }
        for (index, line) in self.text.split('\n').enumerate() {
            if index > 0 {
                copied.push('\n');
            }
            // The first line follows its marker, and a blank one needs no
            // indentation.
            if !line.is_empty() && !(index == 0 && marked) {
                copied.extend(std::iter::repeat_n(' ', indent));
            }
            copied.push_str(line);
        }
    }
}

impl Operation for Copied {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if let Some(text) = state.downcast_ref::<Selectable>() {
            if text.row.is_none() {
                self.block(text);
            }
        } else if let Some(boundary) = state.downcast_ref::<Boundary>() {
            self.cross(boundary);
        }
    }
}

/// Tells an operation where its content's blocks stand. It adds nothing to
/// the widget tree, and is its content in every other way.
struct Placed<'a, Message> {
    boundary: Boundary,
    content: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for Placed<'_, Message> {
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

    fn id(&self) -> Option<Id> {
        self.content.as_widget().id()
    }

    fn set_id(&mut self, id: Id) {
        self.content.as_widget_mut().set_id(id);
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
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.boundary.begins = true;
        operation.custom(None, layout.bounds(), &mut self.boundary);
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
        self.boundary.begins = false;
        operation.custom(None, layout.bounds(), &mut self.boundary);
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
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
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
        self.content
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }

    fn a11y_nodes(&self, layout: Layout<'_>, tree: &Tree, cursor: mouse::Cursor) -> A11yTree {
        self.content.as_widget().a11y_nodes(layout, tree, cursor)
    }

    fn drag_destinations(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        destinations: &mut clipboard::DndDestinationRectangles,
    ) {
        self.content
            .as_widget()
            .drag_destinations(tree, layout, renderer, destinations);
    }
}

/// What copying all of `view` gives, for the tests of each Markdown view.
#[cfg(any(test, feature = "test-support"))]
pub fn copied_whole<Message>(view: Element<'_, Message>) -> String {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(view, Size::new(900.0, 600.0), Cache::new(), &mut renderer);
    let mut copied = Copied::new((Endpoint { block: 0, byte: 0 }, Endpoint::END));
    ui.operate(&renderer, &mut copied);
    copied.text()
}

#[cfg(test)]
mod tests;
