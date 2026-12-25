//! The screen's grid: references to its cells and rows, and what they hold.

use std::marker::PhantomData;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row(pub(crate) ffi::Row);

impl Row {
    fn flag(self, data: ffi::RowData::Type) -> Result<bool> {
        let mut value = false;
        // SAFETY: a row is a plain value, and the flag queries write a bool.
        from_result(unsafe { ffi::ghostty_row_get(self.0, data, (&raw mut value).cast()) })?;
        Ok(value)
    }

    /// Whether the row's text continues on the next row.
    pub fn is_wrapped(self) -> Result<bool> {
        self.flag(ffi::RowData::WRAP)
    }

    /// Whether any cell of the row has a hyperlink.
    pub fn has_hyperlink(self) -> Result<bool> {
        self.flag(ffi::RowData::HYPERLINK)
    }
}

/// A cell's contents, copied out of the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell(pub(crate) ffi::Cell);

impl Cell {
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
