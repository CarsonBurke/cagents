//! The screen's grid: references to its cells and rows, and what they hold.

use std::{cell::Cell as StdCell, marker::PhantomData};

use crate::{
    error::{Error, Result, from_result, from_result_with_len},
    ffi,
    style::Style,
};

/// Which of the terminal's screens is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Screen {
    /// The normal screen, with scrollback.
    #[default]
    Primary,
    /// The alternate screen full-screen programs draw on.
    Alternate,
}

impl Screen {
    pub(crate) fn from_raw(value: ffi::TerminalScreen::Type) -> Self {
        if value == ffi::TerminalScreen::ALTERNATE {
            Self::Alternate
        } else {
            Self::Primary
        }
    }
}

/// A cell of the grid, valid until the terminal next changes, which the
/// borrow of the terminal it came from enforces.
#[derive(Clone, Debug)]
pub struct GridRef<'t> {
    pub(crate) inner: ffi::GridRef,
    _terminal: PhantomData<&'t ffi::TerminalImpl>,
}

impl GridRef<'_> {
    /// The row's index within its storage page.
    pub fn page_row(&self) -> u16 {
        self.inner.y
    }

    /// The cell's column within its storage page.
    pub fn page_col(&self) -> u16 {
        self.inner.x
    }

    /// Whether `self` and `other` lie on the same storage page.
    pub fn same_page(&self, other: &Self) -> bool {
        self.inner.node == other.inner.node
    }

    /// # Safety
    ///
    /// `inner` must be a reference the terminal borrowed for `'t` produced.
    pub(crate) unsafe fn from_raw(inner: ffi::GridRef) -> Self {
        Self {
            inner,
            _terminal: PhantomData,
        }
    }

    /// The cell at `column` of the same row, without finding the row again,
    /// which walks the history from its start. Only a column up to this one is
    /// known to be within the row's page, so a later one is an invalid value.
    pub fn at_column(&self, column: u16) -> Result<Self> {
        if column > self.inner.x {
            return Err(Error::InvalidValue);
        }
        Ok(Self {
            inner: ffi::GridRef {
                x: column,
                ..self.inner
            },
            _terminal: PhantomData,
        })
    }

    /// The cell at `row` of the same storage page, without walking the page
    /// list again. Only a row up to this one (`0..=self.page_row()`) is known
    /// to lie within the page, so a later one is an invalid value.
    pub fn at_page_row(&self, row: u16) -> Result<Self> {
        if row > self.inner.y {
            return Err(Error::InvalidValue);
        }
        Ok(Self {
            inner: ffi::GridRef {
                y: row,
                ..self.inner
            },
            _terminal: PhantomData,
        })
    }

    /// The row the cell is in.
    pub fn row(&self) -> Result<Row> {
        let mut row = 0;
        // SAFETY: `inner` is a live reference; see the type's documentation.
        from_result(unsafe { ffi::ghostty_grid_ref_row(&raw const self.inner, &raw mut row) })?;
        Ok(Row(row))
    }

    /// The cell's contents.
    pub fn cell(&self) -> Result<Cell> {
        let mut cell = 0;
        // SAFETY: as in `row`.
        from_result(unsafe { ffi::ghostty_grid_ref_cell(&raw const self.inner, &raw mut cell) })?;
        Ok(Cell(cell))
    }

    /// The cell's style.
    pub fn style(&self) -> Result<Style> {
        let mut style = ffi::Style::default();
        // SAFETY: as in `row`.
        from_result(unsafe { ffi::ghostty_grid_ref_style(&raw const self.inner, &raw mut style) })?;
        Ok(style.into())
    }

    /// Writes the cell's grapheme cluster into `buf` and returns its length,
    /// zero for an empty cell. A short `buf` fails with the length it needs.
    pub fn graphemes(&self, buf: &mut [char]) -> Result<usize> {
        let mut len = 0;
        // SAFETY: `char` and `u32` share a layout, and the grid holds only
        // Unicode scalar values: Ghostty's UTF-8 decoder replaces anything
        // else before it is printed.
        let result = unsafe {
            ffi::ghostty_grid_ref_graphemes(
                &raw const self.inner,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut len,
            )
        };
        from_result_with_len(result, len)
    }

    /// Writes the URI of the cell's OSC 8 hyperlink into `buf` and returns its
    /// length, zero without one. A short `buf` fails with the length it needs.
    pub fn hyperlink_uri(&self, buf: &mut [u8]) -> Result<usize> {
        let mut len = 0;
        // SAFETY: as in `row`; `buf` is writable for its length.
        let result = unsafe {
            ffi::ghostty_grid_ref_hyperlink_uri(
                &raw const self.inner,
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut len,
            )
        };
        from_result_with_len(result, len)
    }
}

/// A row's flags, copied out of the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Row(pub(crate) ffi::Row);

/// The common row metadata flags fetched in a single call.
#[expect(
    clippy::struct_excessive_bools,
    reason = "row metadata flags are independent switches"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowFlags {
    /// Whether the row's text continues on the next row.
    pub wrapped: bool,
    /// Whether any cell of the row has non-default styling (may have false positives).
    pub styled: bool,
    /// Whether any cell of the row has a multi-codepoint grapheme cluster.
    pub grapheme: bool,
    /// Whether any cell of the row has a hyperlink (may have false positives).
    pub hyperlink: bool,
}

impl Row {
    fn flag(self, data: ffi::RowData::Type) -> Result<bool> {
        let mut value = false;
        // SAFETY: a row is a plain value, and the flag queries write a bool.
        from_result(unsafe { ffi::ghostty_row_get(self.0, data, (&raw mut value).cast()) })?;
        Ok(value)
    }

    /// Reads the common row flags in a single FFI call.
    pub fn flags(self) -> Result<RowFlags> {
        const KEYS: [ffi::RowData::Type; 4] = [
            ffi::RowData::WRAP,
            ffi::RowData::STYLED,
            ffi::RowData::GRAPHEME,
            ffi::RowData::HYPERLINK,
        ];
        let mut wrapped = false;
        let mut styled = false;
        let mut grapheme = false;
        let mut hyperlink = false;
        let mut values: [*mut std::ffi::c_void; 4] = [
            (&raw mut wrapped).cast(),
            (&raw mut styled).cast(),
            (&raw mut grapheme).cast(),
            (&raw mut hyperlink).cast(),
        ];
        // SAFETY: a row is a plain value, and all four keys write a bool.
        from_result(unsafe {
            ffi::ghostty_row_get_multi(
                self.0,
                KEYS.len(),
                KEYS.as_ptr(),
                values.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        })?;
        Ok(RowFlags {
            wrapped,
            styled,
            grapheme,
            hyperlink,
        })
    }

    /// Whether the row's text continues on the next row.
    pub fn is_wrapped(self) -> Result<bool> {
        self.flag(ffi::RowData::WRAP)
    }

    /// Whether any cell of the row has non-default styling (may have false positives).
    pub fn is_styled(self) -> Result<bool> {
        self.flag(ffi::RowData::STYLED)
    }

    /// Whether any cell of the row has a multi-codepoint grapheme cluster.
    pub fn has_grapheme(self) -> Result<bool> {
        self.flag(ffi::RowData::GRAPHEME)
    }

    /// Whether any cell of the row has a hyperlink.
    pub fn has_hyperlink(self) -> Result<bool> {
        self.flag(ffi::RowData::HYPERLINK)
    }
}

/// A cell's contents, copied out of the grid.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Cell(pub(crate) ffi::Cell);

impl Cell {
    /// The cell's raw opaque bits, suitable for hashing or exact equality checks.
    pub fn raw_bits(self) -> u64 {
        self.0
    }

    /// How many columns the cell's character spans.
    pub fn wide(self) -> Result<CellWide> {
        let mut value = ffi::CellWide::NARROW;
        // SAFETY: a cell is a plain value, and WIDE writes a GhosttyCellWide.
        from_result(unsafe {
            ffi::ghostty_cell_get(self.0, ffi::CellData::WIDE, (&raw mut value).cast())
        })?;
        Ok(match value {
            ffi::CellWide::WIDE => CellWide::Wide,
            ffi::CellWide::SPACER_TAIL => CellWide::SpacerTail,
            ffi::CellWide::SPACER_HEAD => CellWide::SpacerHead,
            _ => CellWide::Narrow,
        })
    }

    /// Whether the cell has text to render.
    pub fn has_text(self) -> Result<bool> {
        let mut value = false;
        // SAFETY: a cell is a plain value, and HAS_TEXT writes a bool.
        from_result(unsafe {
            ffi::ghostty_cell_get(self.0, ffi::CellData::HAS_TEXT, (&raw mut value).cast())
        })?;
        Ok(value)
    }

    /// Whether the cell has explicit (non-default) styling.
    pub fn has_styling(self) -> Result<bool> {
        let mut value = false;
        // SAFETY: a cell is a plain value, and HAS_STYLING writes a bool.
        from_result(unsafe {
            ffi::ghostty_cell_get(self.0, ffi::CellData::HAS_STYLING, (&raw mut value).cast())
        })?;
        Ok(value)
    }

    /// The cell's primary codepoint, or `None` when empty or background-only.
    pub fn codepoint(self) -> Result<Option<char>> {
        let mut value = 0u32;
        // SAFETY: a cell is a plain value, and CODEPOINT writes a u32.
        from_result(unsafe {
            ffi::ghostty_cell_get(self.0, ffi::CellData::CODEPOINT, (&raw mut value).cast())
        })?;
        if value == 0 {
            Ok(None)
        } else {
            Ok(char::from_u32(value))
        }
    }

    /// Whether the cell holds only an erased-cell background color and no text.
    pub fn is_bg_color_only(self) -> Result<bool> {
        let mut value = ffi::CellContentTag::CODEPOINT;
        // SAFETY: a cell is a plain value, and CONTENT_TAG writes a GhosttyCellContentTag.
        from_result(unsafe {
            ffi::ghostty_cell_get(self.0, ffi::CellData::CONTENT_TAG, (&raw mut value).cast())
        })?;
        Ok(matches!(
            value,
            ffi::CellContentTag::BG_COLOR_PALETTE | ffi::CellContentTag::BG_COLOR_RGB
        ))
    }

    /// Whether the cell has an OSC 8 hyperlink.
    pub fn has_hyperlink(self) -> Result<bool> {
        let mut value = false;
        // SAFETY: as in `wide`; HAS_HYPERLINK writes a bool.
        from_result(unsafe {
            ffi::ghostty_cell_get(
                self.0,
                ffi::CellData::HAS_HYPERLINK,
                (&raw mut value).cast(),
            )
        })?;
        Ok(value)
    }
}

/// Index of an active screen's storage pages for O(1)-amortized row lookup
/// without walking the page list from history's start.
#[derive(Debug)]
pub struct ScreenPages<'t> {
    pages: Vec<ScreenPage<'t>>,
    total_rows: u64,
    hint: StdCell<usize>,
}

#[derive(Clone, Debug)]
struct ScreenPage<'t> {
    start_row: u64,
    row_count: u16,
    last: GridRef<'t>,
}

impl<'t> ScreenPages<'t> {
    pub(crate) fn new(pages: Vec<(u16, GridRef<'t>)>, total_rows: u64) -> Self {
        let mut entries = Vec::with_capacity(pages.len());
        let mut start_row = 0u64;
        for (row_count, last) in pages {
            entries.push(ScreenPage {
                start_row,
                row_count,
                last,
            });
            start_row += u64::from(row_count);
        }
        Self {
            pages: entries,
            total_rows,
            hint: StdCell::new(0),
        }
    }

    /// The number of screen rows covered by this index.
    pub fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// Resolves `row` (0-indexed from the oldest scrollback row) to its
    /// [`GridRef`] without traversing the page list.
    pub fn row(&self, row: u64) -> Result<GridRef<'t>> {
        if row >= self.total_rows || self.pages.is_empty() {
            return Err(Error::InvalidValue);
        }
        let hint = self.hint.get();
        let index = if let Some(page) = self.pages.get(hint)
            && row >= page.start_row
            && row < page.start_row + u64::from(page.row_count)
        {
            hint
        } else if let Some(next) = hint.checked_add(1)
            && let Some(page) = self.pages.get(next)
            && row >= page.start_row
            && row < page.start_row + u64::from(page.row_count)
        {
            self.hint.set(next);
            next
        } else {
            let found = self
                .pages
                .partition_point(|page| page.start_row <= row)
                .saturating_sub(1);
            self.hint.set(found);
            found
        };
        let page = &self.pages[index];
        let offset = u16::try_from(row - page.start_row).map_err(|_| Error::InvalidValue)?;
        page.last.at_page_row(offset)
    }
}

/// How a cell takes part in a character's width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellWide {
    /// A one-column character.
    Narrow,
    /// The first column of a two-column character.
    Wide,
    /// The second column of a two-column character.
    SpacerTail,
    /// The last column of a row whose wide character wrapped to the next.
    SpacerHead,
}
