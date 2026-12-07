//! What a renderer needs to draw the viewport, and what changed since the
//! last frame.
//!
//! A [`RenderState`] copies the viewport out of a terminal on each update. Its
//! rows and their cells are read through a [`RowIterator`] and a
//! [`CellIterator`], which are allocated once and refilled per frame.

use std::{marker::PhantomData, mem::MaybeUninit, ptr::NonNull};

use crate::{
    error::{Error, Result, from_optional_result, from_result},
    ffi,
    screen::{Cell, Row},
    style::{RgbColor, Style},
    terminal::Terminal,
};

/// The viewport as of the last update.
#[derive(Debug)]
pub struct RenderState(NonNull<ffi::RenderStateImpl>);

/// A render state just updated, whose contents can be read until the next
/// update.
#[derive(Debug)]
pub struct Snapshot<'s>(&'s mut RenderState);

/// Reusable storage for walking a snapshot's rows.
#[derive(Debug)]
pub struct RowIterator(NonNull<ffi::RenderStateRowIteratorImpl>);

/// A walk over a snapshot's rows, from the top.
#[derive(Debug)]
pub struct RowIteration<'s> {
    iter: &'s mut RowIterator,
    _snapshot: PhantomData<&'s Snapshot<'s>>,
}

/// Reusable storage for walking a row's cells.
#[derive(Debug)]
pub struct CellIterator(NonNull<ffi::RenderStateRowCellsImpl>);

/// A walk over a row's cells, from the left.
#[derive(Debug)]
pub struct CellIteration<'s> {
    iter: &'s mut CellIterator,
    _row: PhantomData<&'s RowIteration<'s>>,
}

fn allocate<T>(
    new: unsafe extern "C" fn(*const ffi::Allocator, *mut *mut T) -> ffi::Result::Type,
) -> Result<NonNull<T>> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: a null allocator selects the library's default.
    from_result(unsafe { new(std::ptr::null(), &raw mut raw) })?;
    NonNull::new(raw).ok_or(Error::OutOfMemory)
}

/// Reads a value a query writes in full.
///
/// # Safety
///
/// `T` must be the type the query documents.
unsafe fn read<T>(get: impl FnOnce(*mut std::ffi::c_void) -> ffi::Result::Type) -> Result<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    from_result(get(value.as_mut_ptr().cast()))?;
    // SAFETY: a successful query initialized the value.
    Ok(unsafe { value.assume_init() })
}

impl RenderState {
    /// An empty render state.
    pub fn new() -> Result<Self> {
        allocate(ffi::ghostty_render_state_new).map(Self)
    }

    /// Copies the terminal's viewport and its damage into this state.
    pub fn update(&mut self, terminal: &Terminal<'_>) -> Result<Snapshot<'_>> {
        // SAFETY: both handles are live.
        from_result(unsafe {
            ffi::ghostty_render_state_update(self.0.as_ptr(), terminal.as_raw())
        })?;
        Ok(Snapshot(self))
    }
}

impl Drop for RenderState {
    fn drop(&mut self) {
        // SAFETY: the state is live and dropped once.
        unsafe { ffi::ghostty_render_state_free(self.0.as_ptr()) }
    }
}

impl Snapshot<'_> {
    fn get<T>(&self, data: ffi::RenderStateData::Type) -> Result<T> {
        // SAFETY: each caller names the type its query writes.
        unsafe { read(|out| ffi::ghostty_render_state_get(self.0.0.as_ptr(), data, out)) }
    }

    /// How much of the viewport changed since the damage was last cleared.
    pub fn dirty(&self) -> Result<Dirty> {
        Ok(
            match self.get::<ffi::RenderStateDirty::Type>(ffi::RenderStateData::DIRTY)? {
                ffi::RenderStateDirty::FALSE => Dirty::Clean,
                ffi::RenderStateDirty::PARTIAL => Dirty::Partial,
                _ => Dirty::Full,
            },
        )
    }

    /// Records how much of the viewport is still to be redrawn.
    pub fn set_dirty(&self, dirty: Dirty) -> Result<()> {
        let value = match dirty {
            Dirty::Clean => ffi::RenderStateDirty::FALSE,
            Dirty::Partial => ffi::RenderStateDirty::PARTIAL,
            Dirty::Full => ffi::RenderStateDirty::FULL,
        };
        // SAFETY: DIRTY takes a GhosttyRenderStateDirty.
        from_result(unsafe {
            ffi::ghostty_render_state_set(
                self.0.0.as_ptr(),
                ffi::RenderStateOption::DIRTY,
                (&raw const value).cast(),
            )
        })
    }

    /// The viewport's width in cells.
    pub fn cols(&self) -> Result<u16> {
        self.get(ffi::RenderStateData::COLS)
    }

    /// The viewport's height in cells.
    pub fn rows(&self) -> Result<u16> {
        self.get(ffi::RenderStateData::ROWS)
    }

    /// The colors the viewport is drawn with.
    pub fn colors(&self) -> Result<Colors> {
        let mut colors = ffi::sized!(ffi::RenderStateColors);
        // SAFETY: COLORS writes a sized GhosttyRenderStateColors.
        from_result(unsafe {
            ffi::ghostty_render_state_get(
                self.0.0.as_ptr(),
                ffi::RenderStateData::COLORS,
                (&raw mut colors).cast(),
            )
        })?;
        Ok(Colors {
            background: colors.background.into(),
            foreground: colors.foreground.into(),
            cursor: colors.cursor_has_value.then(|| colors.cursor.into()),
            palette: colors.palette.map(Into::into),
        })
    }

    fn cursor(&self) -> Result<ffi::RenderStateCursor> {
        let mut cursor = ffi::sized!(ffi::RenderStateCursor);
        // SAFETY: CURSOR writes a sized GhosttyRenderStateCursor.
        from_result(unsafe {
            ffi::ghostty_render_state_get(
                self.0.0.as_ptr(),
                ffi::RenderStateData::CURSOR,
                (&raw mut cursor).cast(),
            )
        })?;
        Ok(cursor)
    }

    /// The cursor's color, when the terminal sets one.
    pub fn cursor_color(&self) -> Result<Option<RgbColor>> {
        if self.get(ffi::RenderStateData::COLOR_CURSOR_HAS_VALUE)? {
            self.get::<ffi::ColorRgb>(ffi::RenderStateData::COLOR_CURSOR)
                .map(|color| Some(color.into()))
        } else {
            Ok(None)
        }
    }

    /// Whether the cursor is shown.
    pub fn cursor_visible(&self) -> Result<bool> {
        Ok(self.cursor()?.visible)
    }

    /// Whether the cursor blinks.
    pub fn cursor_blinking(&self) -> Result<bool> {
        Ok(self.cursor()?.blinking)
    }

    /// The cursor's shape.
    pub fn cursor_visual_style(&self) -> Result<CursorVisualStyle> {
        Ok(match self.cursor()?.visual_style {
            ffi::CursorStyle::BAR => CursorVisualStyle::Bar,
            ffi::CursorStyle::UNDERLINE => CursorVisualStyle::Underline,
            ffi::CursorStyle::BLOCK_HOLLOW => CursorVisualStyle::BlockHollow,
            _ => CursorVisualStyle::Block,
        })
    }

    /// Where the cursor is in the viewport, when it is in it.
    pub fn cursor_viewport(&self) -> Result<Option<CursorViewport>> {
        let cursor = self.cursor()?;
        Ok(cursor.viewport_has_value.then_some(CursorViewport {
            x: cursor.viewport_x,
            y: cursor.viewport_y,
            at_wide_tail: cursor.wide_tail,
        }))
    }
}

impl RowIterator {
    /// Storage for a walk over rows.
    pub fn new() -> Result<Self> {
        allocate(ffi::ghostty_render_state_row_iterator_new).map(Self)
    }

    /// Starts a walk over the snapshot's rows.
    pub fn update<'s>(&'s mut self, snapshot: &'s Snapshot<'_>) -> Result<RowIteration<'s>> {
        let mut raw = self.0.as_ptr();
        // SAFETY: ROW_ITERATOR refills the iterator a pointer to it names.
        from_result(unsafe {
            ffi::ghostty_render_state_get(
                snapshot.0.0.as_ptr(),
                ffi::RenderStateData::ROW_ITERATOR,
                (&raw mut raw).cast(),
            )
        })?;
        Ok(RowIteration {
            iter: self,
            _snapshot: PhantomData,
        })
    }
}

impl Drop for RowIterator {
    fn drop(&mut self) {
        // SAFETY: the iterator is live and dropped once.
        unsafe { ffi::ghostty_render_state_row_iterator_free(self.0.as_ptr()) }
    }
}

impl RowIteration<'_> {
    /// Moves to the next row.
    #[expect(clippy::should_implement_trait, reason = "the row borrows the walk")]
    pub fn next(&mut self) -> Option<&Self> {
        // SAFETY: the iterator is live.
        unsafe { ffi::ghostty_render_state_row_iterator_next(self.iter.0.as_ptr()) }.then_some(self)
    }

    fn get<T>(&self, data: ffi::RenderStateRowData::Type) -> Result<T> {
        // SAFETY: each caller names the type its query writes.
        unsafe { read(|out| ffi::ghostty_render_state_row_get(self.iter.0.as_ptr(), data, out)) }
    }

    /// Whether the row changed since its damage was last cleared.
    pub fn dirty(&self) -> Result<bool> {
        self.get(ffi::RenderStateRowData::DIRTY)
    }

    /// Records whether the row is still to be redrawn.
    pub fn set_dirty(&self, dirty: bool) -> Result<()> {
        // SAFETY: DIRTY takes a bool.
        from_result(unsafe {
            ffi::ghostty_render_state_row_set(
                self.iter.0.as_ptr(),
                ffi::RenderStateRowOption::DIRTY,
                (&raw const dirty).cast(),
            )
        })
    }

    /// The row's flags.
    pub fn raw_row(&self) -> Result<Row> {
        self.get(ffi::RenderStateRowData::RAW).map(Row)
    }
}

impl CellIterator {
    /// Storage for a walk over cells.
    pub fn new() -> Result<Self> {
        allocate(ffi::ghostty_render_state_row_cells_new).map(Self)
    }

    /// Starts a walk over the row's cells.
    pub fn update<'s>(&'s mut self, row: &'s RowIteration<'_>) -> Result<CellIteration<'s>> {
        let mut raw = self.0.as_ptr();
        // SAFETY: CELLS refills the cells a pointer to them names.
        from_result(unsafe {
            ffi::ghostty_render_state_row_get(
                row.iter.0.as_ptr(),
                ffi::RenderStateRowData::CELLS,
                (&raw mut raw).cast(),
            )
        })?;
        Ok(CellIteration {
            iter: self,
            _row: PhantomData,
        })
    }
}

impl Drop for CellIterator {
    fn drop(&mut self) {
        // SAFETY: the cells are live and dropped once.
        unsafe { ffi::ghostty_render_state_row_cells_free(self.0.as_ptr()) }
    }
}

impl CellIteration<'_> {
    /// Moves to the next cell.
    #[expect(clippy::should_implement_trait, reason = "the cell borrows the walk")]
    pub fn next(&mut self) -> Option<&Self> {
        // SAFETY: the cells are live.
        unsafe { ffi::ghostty_render_state_row_cells_next(self.iter.0.as_ptr()) }.then_some(self)
    }

    fn query(
        &self,
        data: ffi::RenderStateRowCellsData::Type,
        out: *mut std::ffi::c_void,
    ) -> ffi::Result::Type {
        // SAFETY: the cells are live; callers pass the type `data` writes.
        unsafe { ffi::ghostty_render_state_row_cells_get(self.iter.0.as_ptr(), data, out) }
    }

    fn get<T>(&self, data: ffi::RenderStateRowCellsData::Type) -> Result<T> {
        // SAFETY: each caller names the type its query writes.
        unsafe { read(|out| self.query(data, out)) }
    }

    /// The cell's contents.
    pub fn raw_cell(&self) -> Result<Cell> {
        self.get(ffi::RenderStateRowCellsData::RAW).map(Cell)
    }

    /// The cell's style.
    pub fn style(&self) -> Result<Style> {
        self.get::<ffi::Style>(ffi::RenderStateRowCellsData::STYLE)
            .map(Into::into)
    }

    fn color(&self, data: ffi::RenderStateRowCellsData::Type) -> Result<Option<RgbColor>> {
        let mut color = ffi::ColorRgb::default();
        let result = self.query(data, (&raw mut color).cast());
        Ok(from_optional_result(result, color)?.map(Into::into))
    }

    /// The cell's text color, when it has its own.
    pub fn fg_color(&self) -> Result<Option<RgbColor>> {
        self.color(ffi::RenderStateRowCellsData::FG_COLOR)
    }

    /// The cell's background color, when it has its own.
    pub fn bg_color(&self) -> Result<Option<RgbColor>> {
        self.color(ffi::RenderStateRowCellsData::BG_COLOR)
    }

    /// Appends the cell's grapheme cluster to `out`.
    pub fn graphemes_utf8(&self, out: &mut String) -> Result<()> {
        // SAFETY: only bytes the library encoded from Unicode scalar values,
        // which are UTF-8, are added to the string.
        let bytes = unsafe { out.as_mut_vec() };
        loop {
            let spare = bytes.spare_capacity_mut();
            let mut buffer = ffi::Buffer {
                ptr: spare.as_mut_ptr().cast(),
                cap: spare.len(),
                len: 0,
            };
            match self.query(
                ffi::RenderStateRowCellsData::GRAPHEMES_UTF8,
                (&raw mut buffer).cast(),
            ) {
                ffi::Result::SUCCESS => {
                    // SAFETY: the library wrote `len` bytes of the spare capacity.
                    unsafe { bytes.set_len(bytes.len() + buffer.len) };
                    return Ok(());
                }
                ffi::Result::OUT_OF_SPACE if buffer.len > spare.len() => bytes.reserve(buffer.len),
                code => return from_result(code),
            }
        }
    }

    /// Whether the cell is in the terminal's selection.
    pub fn is_selected(&self) -> Result<bool> {
        self.get(ffi::RenderStateRowCellsData::SELECTED)
    }
}

/// Where the cursor is in the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorViewport {
    /// The column.
    pub x: u16,
    /// The row.
    pub y: u16,
    /// Whether it is on the second column of a wide character.
    pub at_wide_tail: bool,
}

/// The colors a viewport is drawn with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Colors {
    /// The background.
    pub background: RgbColor,
    /// The text color.
    pub foreground: RgbColor,
    /// The cursor's color, when the terminal sets one.
    pub cursor: Option<RgbColor>,
    /// The 256-color palette.
    pub palette: [RgbColor; 256],
}

/// How much of the viewport is to be redrawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dirty {
    /// Nothing.
    Clean,
    /// The rows marked dirty.
    Partial,
    /// Everything.
    Full,
}

/// The cursor's shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[expect(missing_docs, reason = "the DECSCUSR shapes")]
pub enum CursorVisualStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{Options, Terminal};

    fn terminal() -> Terminal<'static> {
        Terminal::new(Options {
            cols: 8,
            rows: 3,
            max_scrollback: 0,
        })
        .unwrap()
    }

    #[test]
    fn damage_clears_and_returns() {
        let mut terminal = terminal();
        let mut state = RenderState::new().unwrap();
        state
            .update(&terminal)
            .unwrap()
            .set_dirty(Dirty::Clean)
            .unwrap();
        assert_eq!(
            state.update(&terminal).unwrap().dirty().unwrap(),
            Dirty::Clean
        );
        terminal.vt_write(b"x");
        assert_ne!(
            state.update(&terminal).unwrap().dirty().unwrap(),
            Dirty::Clean
        );
    }

    #[test]
    fn cells_read_text_style_and_colors() {
        let mut terminal = terminal();
        terminal.vt_write("\x1b[1;31m\u{e9}\u{301}\x1b[0m\u{4e16}".as_bytes());
        let mut state = RenderState::new().unwrap();
        let mut rows = RowIterator::new().unwrap();
        let mut cells = CellIterator::new().unwrap();
        let snapshot = state.update(&terminal).unwrap();
        assert_eq!((snapshot.cols().unwrap(), snapshot.rows().unwrap()), (8, 3));
        let mut walk = rows.update(&snapshot).unwrap();
        let row = walk.next().unwrap();
        let mut walk = cells.update(row).unwrap();
        // An empty string grows to hold a multi-byte cluster.
        let mut text = String::new();
        let first = walk.next().unwrap();
        first.graphemes_utf8(&mut text).unwrap();
        assert_eq!(text, "\u{e9}\u{301}");
        assert!(first.style().unwrap().bold);
        assert!(first.fg_color().unwrap().is_some());
        assert_eq!(first.bg_color().unwrap(), None);
        let second = walk.next().unwrap();
        text.clear();
        second.graphemes_utf8(&mut text).unwrap();
        assert_eq!(text, "\u{4e16}");
        assert_eq!(second.fg_color().unwrap(), None);
    }

    #[test]
    fn cursor_reads_position_and_shape() {
        let mut terminal = terminal();
        terminal.vt_write(b"ab\x1b[4 q");
        let mut state = RenderState::new().unwrap();
        let snapshot = state.update(&terminal).unwrap();
        assert!(snapshot.cursor_visible().unwrap());
        assert_eq!(
            snapshot.cursor_visual_style().unwrap(),
            CursorVisualStyle::Underline
        );
        assert!(!snapshot.cursor_blinking().unwrap());
        let position = snapshot.cursor_viewport().unwrap().unwrap();
        assert_eq!((position.x, position.y), (2, 0));
    }
}
