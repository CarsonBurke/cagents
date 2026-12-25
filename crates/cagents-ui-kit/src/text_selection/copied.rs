//! How selected Markdown reads once copied: a list item keeps its marker and
//! its indent, and a table's cells are apart by tabs, as a spreadsheet takes
//! them. The chat transcript copies its own prose the same way.
use super::boundary::{Enter, Exit, Kind};
use super::{Endpoint, Selectable, bytes};
use cosmic::iced::{
    Rectangle,
    advanced::widget::{Id, Operation},
};
use std::any::Any;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;

/// A list item some text is in.
#[derive(Clone)]
pub struct ListMarker {
    pub marker: String,
    pub indent: usize,
    pub content_indent: usize,
    /// Whether the text is the first in the item, which the marker precedes.
    pub first: bool,
}

/// The list items `block` is in, outermost first, of the boundaries around
/// it and the first block of each.
pub fn list_markers<'a>(
    frames: impl IntoIterator<Item = (&'a Kind, usize)>,
    block: usize,
) -> Vec<ListMarker> {
    let mut lists = Vec::new();
    let mut indent = 0;
    for (kind, first_block) in frames {
        if let Kind::ListItem(marker) = kind {
            // Checkbox text is content, not the Markdown list marker width.
            let width = marker.split_whitespace().next().unwrap_or_default().len() + 1;
            lists.push(ListMarker {
                marker: marker.clone(),
                indent,
                content_indent: indent + width,
                first: first_block == block,
            });
            indent += width;
        }
    }
    lists
}

/// Blocks of text copied one after another, a blank line between them unless
/// one is the list item after another.
#[derive(Default)]
pub struct Passage {
    text: String,
    begun: bool,
    in_list: bool,
    /// The indent of the list items around all of it.
    base_indent: usize,
}

impl Passage {
    pub fn within(base_indent: usize) -> Self {
        Self {
            base_indent,
            ..Self::default()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Adds a block that is in `lists`, copied from its `beginning` or not.
    pub fn push(&mut self, text: &str, lists: &[ListMarker], beginning: bool) {
        if self.begun {
            let next_item = beginning && self.in_list && lists.iter().any(|list| list.first);
            self.text.push_str(if next_item { "\n" } else { "\n\n" });
        }
        self.begun = true;
        self.in_list = !lists.is_empty();
        let Some(innermost) = lists.last().filter(|_| beginning) else {
            self.text.push_str(text);
            return;
        };
        let indent = " ".repeat(innermost.content_indent.saturating_sub(self.base_indent));
        let mut marked = false;
        for list in lists.iter().filter(|list| list.first) {
            if marked {
                self.text.push('\n');
            }
            let indent = list.indent.saturating_sub(self.base_indent);
            self.text.push_str(&" ".repeat(indent));
            self.text.push_str(&list.marker);
            self.text.push(' ');
            marked = true;
        }
        if !marked {
            self.text.push_str(&indent);
        }
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                self.text.push('\n');
                self.text.push_str(&indent);
            }
            self.text.push_str(line);
        }
    }
}

/// The `cells` of a table of `columns`, counted along its rows, a tab between
/// columns and a line for each row. A cell that holds either is quoted, and
/// one cell alone is only what it says.
pub fn table_text<'a>(
    columns: usize,
    cells: RangeInclusive<usize>,
    value: impl Fn(usize, usize) -> &'a str,
) -> String {
    let (first, last) = (*cells.start(), *cells.end());
    if first == last {
        return value(first / columns, first % columns).to_owned();
    }
    let mut text = String::new();
    for cell in cells {
        let (row, column) = (cell / columns, cell % columns);
        if cell != first {
            text.push(if column == 0 { '\n' } else { '\t' });
        }
        let value = value(row, column);
        if value.contains(['\t', '\n', '\r', '"']) {
            text.push('"');
            text.push_str(&value.replace('"', "\"\""));
            text.push('"');
        } else {
            text.push_str(value);
        }
    }
    text
}

/// Reads what a [`scope`](super::scope) has selected.
pub(super) struct Copied {
    range: (Endpoint, Endpoint),
    block: usize,
    /// The boundaries around the text visited next, and the first block of
    /// each.
    frames: Vec<(Kind, usize)>,
    table: Option<Table>,
    passage: Passage,
}

struct Table {
    columns: usize,
    rows: usize,
    first_block: usize,
    lists: Vec<ListMarker>,
    /// The cell the text visited next is in.
    cell: Option<(usize, usize)>,
    cells: BTreeMap<(usize, usize), Passage>,
}

impl Copied {
    pub(super) fn new(range: (Endpoint, Endpoint)) -> Self {
        Self {
            range,
            block: 0,
            frames: Vec::new(),
            table: None,
            passage: Passage::default(),
        }
    }

    pub(super) fn into_text(self) -> String {
        self.passage.text
    }

    fn lists(&self) -> Vec<ListMarker> {
        list_markers(
            self.frames
                .iter()
                .map(|(kind, first_block)| (kind, *first_block)),
            self.block,
        )
    }

    fn text(&mut self, text: &str) {
        let block = self.block;
        let selected = bytes(self.range, block, text.len());
        let beginning = selected.start == 0;
        let lists = self.lists();
        self.block += 1;
        // A selection that starts at the very end of a block takes none of it.
        let Some(part) = text.get(selected).filter(|part| !part.is_empty()) else {
            return;
        };
        // Words picked out of one paragraph are only those words.
        if self.range.0.block == self.range.1.block {
            self.passage.push(part, &[], beginning);
            return;
        }
        if let Some(table) = &mut self.table
            && let Some(cell) = table.cell
        {
            let around = &table.lists;
            let indent = around.last().map_or(0, |list| list.content_indent);
            table
                .cells
                .entry(cell)
                .or_insert_with(|| Passage::within(indent))
                .push(part, &lists[around.len()..], beginning);
        } else {
            self.passage.push(part, &lists, beginning);
        }
    }

    /// Adds `table`, whose last block was the one before `self.block`: from
    /// the first cell selected to the last, or to its own corners where the
    /// selection goes on beyond them.
    fn finish(&mut self, table: Table) {
        let count = |&(row, column): &(usize, usize)| row * table.columns + column;
        let (Some(first), Some(last)) = (
            table.cells.keys().next().map(count),
            table.cells.keys().next_back().map(count),
        ) else {
            return;
        };
        let from_start = self.range.0
            <= Endpoint {
                block: table.first_block,
                byte: 0,
            };
        let first = if from_start { 0 } else { first };
        let last = if self.range.1.block >= self.block {
            (table.rows * table.columns).saturating_sub(1).max(last)
        } else {
            last
        };
        let text = table_text(table.columns, first..=last, |row, column| {
            table.cells.get(&(row, column)).map_or("", Passage::text)
        });
        self.passage.push(&text, &table.lists, from_start);
    }
}

impl Operation for Copied {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn custom(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Any) {
        if let Some(Enter { kind, .. }) = state.downcast_ref::<Enter>() {
            match kind {
                Kind::ListItem(_) => {}
                Kind::Table { columns, rows } => {
                    self.table = Some(Table {
                        columns: *columns,
                        rows: *rows,
                        first_block: self.block,
                        lists: self.lists(),
                        cell: None,
                        cells: BTreeMap::new(),
                    });
                }
                Kind::Cell { row, column } => {
                    if let Some(table) = &mut self.table {
                        table.cell = Some((*row, *column));
                    }
                }
            }
            self.frames.push((kind.clone(), self.block));
        } else if state.is::<Exit>() {
            match self.frames.pop() {
                Some((Kind::Table { .. }, _)) => {
                    if let Some(table) = self.table.take() {
                        self.finish(table);
                    }
                }
                Some((Kind::Cell { .. }, _)) => {
                    if let Some(table) = &mut self.table {
                        table.cell = None;
                    }
                }
                Some((Kind::ListItem(_), _)) | None => {}
            }
        } else if let Some(text) = state
            .downcast_ref::<Selectable>()
            .filter(|text| text.row.is_none())
        {
            self.text(&text.plain);
        }
    }
}
