//! The terminal emulator.

use std::{ffi::c_void, marker::PhantomData, mem::ManuallyDrop, mem::MaybeUninit, ptr::NonNull};

use crate::{
    error::{Error, Result, from_optional_result, from_result, from_result_with_len, infallible},
    ffi::{self, TerminalData as Data, TerminalOption as Opt},
    key,
    screen::{GridRef, Screen, ScreenPages},
    style::{Palette, RawPalette, RgbColor},
};

#[doc(inline)]
pub use ffi::TerminalScrollbar as Scrollbar;

/// A terminal: a grid with scrollback that VT input draws on.
///
/// The library calls the effects registered with the `on_*` methods during
/// [`Terminal::vt_write`], on the calling thread. They see the terminal
/// through a shared reference, so they can read it but not change it.
#[derive(Debug)]
pub struct Terminal<'cb> {
    inner: NonNull<ffi::TerminalImpl>,
    /// The effects, owned by the terminal that registered them and absent
    /// from the borrowed views effects are passed. Kept behind a raw pointer
    /// so the library's userdata copy of it stays valid when the terminal
    /// moves.
    effects: Option<NonNull<Effects<'cb>>>,
    resize_failed: bool,
    _effects: PhantomData<Box<Effects<'cb>>>,
}

/// A new terminal's size and scrollback.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Width in cells; at least one.
    pub cols: u16,
    /// Height in cells; at least one.
    pub rows: u16,
    /// The most scrollback to keep, in bytes. Ghostty keeps history in whole
    /// pages, so this is approximate; zero keeps none.
    pub max_scrollback: usize,
}

impl<'cb> Terminal<'cb> {
    /// A terminal of the given size, with nothing drawn and no effects.
    pub fn new(options: Options) -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a null allocator selects the library's default.
        from_result(unsafe {
            ffi::ghostty_terminal_new(std::ptr::null(), &raw mut raw, options.cols, options.rows)
        })?;
        let inner = NonNull::new(raw).ok_or(Error::OutOfMemory)?;
        // SAFETY: the library just made this terminal for the caller.
        let terminal = unsafe { Self::from_raw(inner) }?;
        terminal.set(Opt::SCROLLBACK_MAX_BYTES, &options.max_scrollback)?;
        Ok(terminal)
    }

    /// # Safety
    ///
    /// `inner` must be a live terminal without effects, which this now owns.
    pub(crate) unsafe fn from_raw(inner: NonNull<ffi::TerminalImpl>) -> Result<Self> {
        let effects = NonNull::from(Box::leak(Box::<Effects<'cb>>::default()));
        let terminal = Self {
            inner,
            effects: Some(effects),
            resize_failed: false,
            _effects: PhantomData,
        };
        terminal.set_pointer(Opt::USERDATA, effects.as_ptr().cast())?;
        Ok(terminal)
    }

    pub(crate) fn as_raw(&self) -> ffi::Terminal {
        self.inner.as_ptr()
    }

    fn set<T>(&self, option: ffi::TerminalOption::Type, value: &T) -> Result<()> {
        self.set_pointer(option, std::ptr::from_ref(value).cast())
    }

    fn set_pointer(&self, option: ffi::TerminalOption::Type, value: *const c_void) -> Result<()> {
        // SAFETY: each option is passed the type its documentation names.
        from_result(unsafe { ffi::ghostty_terminal_set(self.as_raw(), option, value) })
    }

    fn get<T>(&self, data: ffi::TerminalData::Type) -> Result<T> {
        let mut value = MaybeUninit::<T>::zeroed();
        // SAFETY: each caller names the type its query writes.
        from_result(unsafe {
            ffi::ghostty_terminal_get(self.as_raw(), data, value.as_mut_ptr().cast())
        })?;
        // SAFETY: a successful query initialized the value.
        Ok(unsafe { value.assume_init() })
    }

    fn get_optional<T>(&self, data: ffi::TerminalData::Type) -> Result<Option<T>> {
        let mut value = MaybeUninit::<T>::zeroed();
        // SAFETY: as in `get`.
        let result =
            unsafe { ffi::ghostty_terminal_get(self.as_raw(), data, value.as_mut_ptr().cast()) };
        // SAFETY: a value is present only when the query initialized it.
        Ok(from_optional_result(result, value)?.map(|value| unsafe { value.assume_init() }))
    }

    /// Parses VT input and draws it. Malformed input is dropped, never
    /// reported.
    pub fn vt_write(&mut self, data: &[u8]) {
        // SAFETY: `data` is readable for its length; effects run during the
        // call and see the terminal only through a shared view.
        unsafe { ffi::ghostty_terminal_vt_write(self.as_raw(), data.as_ptr(), data.len()) }
    }

    /// Whether the input so far ended between sequences and characters,
    /// rather than partway through one.
    pub fn at_ground(&self) -> Result<bool> {
        self.get(Data::VT_GROUND)
    }

    /// Keeps up to `bytes` of an unfinished sequence for
    /// [`Self::unfinished_input`], starting with the next write.
    pub fn keep_unfinished_input(&mut self, bytes: usize) -> Result<()> {
        self.set(Opt::CONTINUATION_MAX_BYTES, &bytes)
    }

    /// The bytes that bring another terminal's parser to where this one is
    /// partway through a sequence or a character, without repeating anything
    /// it already did. Empty between them. An invalid value when they were
    /// not kept, or are longer than [`Self::keep_unfinished_input`] allowed.
    pub fn unfinished_input(&self) -> Result<Vec<u8>> {
        let copy = |buf: &mut [u8]| {
            let mut len = 0;
            // SAFETY: the terminal is live and `buf` is writable for its
            // length.
            let result = unsafe {
                ffi::ghostty_terminal_continuation_buf(
                    self.as_raw(),
                    buf.as_mut_ptr(),
                    buf.len(),
                    &raw mut len,
                )
            };
            from_result_with_len(result, len)
        };
        let mut unfinished = vec![0; 256];
        let length = match copy(&mut unfinished) {
            Err(Error::OutOfSpace { required }) => {
                unfinished.resize(required, 0);
                copy(&mut unfinished)?
            }
            result => result?,
        };
        unfinished.truncate(length);
        Ok(unfinished)
    }

    /// Resizes the grid, reflowing wrapped lines. The cell size in pixels
    /// answers size reports.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        // SAFETY: the terminal is live.
        let result = from_result(unsafe {
            ffi::ghostty_terminal_resize(self.as_raw(), cols, rows, cell_width_px, cell_height_px)
        });
        self.resize_failed |= result.is_err();
        result
    }

    /// Whether a call to [`Self::resize`] has failed. Some storage pages
    /// can remain at a different width after a partially completed reflow.
    pub fn has_failed_resize(&self) -> bool {
        self.resize_failed
    }

    /// Moves the viewport through the scrollback.
    pub fn scroll_viewport(&mut self, scroll: ScrollViewport) {
        // SAFETY: the terminal is live; every `ScrollViewport` is a valid
        // request, clamped to the scrollback.
        infallible(unsafe { ffi::ghostty_terminal_scroll_viewport(self.as_raw(), scroll.into()) });
    }

    /// A reference to the cell at `point`.
    pub fn grid_ref(&self, point: Point) -> Result<GridRef<'_>> {
        let mut grid_ref = ffi::GridRef::default();
        // SAFETY: the terminal is live.
        from_result(unsafe {
            ffi::ghostty_terminal_grid_ref(self.as_raw(), point.into(), &raw mut grid_ref)
        })?;
        // SAFETY: the reference came from this terminal, which it borrows.
        Ok(unsafe { GridRef::from_raw(grid_ref) })
    }

    /// Moves `reference` up by one row in O(1) time, stepping to the previous
    /// storage page when `reference` is at row 0 of its page. Returns `None`
    /// when `reference` is already on the oldest row of the active screen.
    ///
    /// Kept private because `ghostty_terminal_selection_adjust` requires
    /// `reference` to belong to `self`'s active screen without checking.
    fn grid_ref_row_up<'t>(&'t self, reference: &GridRef<'t>) -> Result<Option<GridRef<'t>>> {
        if let Some(y) = reference.inner.y.checked_sub(1) {
            return Ok(Some(unsafe {
                GridRef::from_raw(ffi::GridRef {
                    y,
                    ..reference.inner
                })
            }));
        }
        let mut selection = ffi::Selection {
            start: reference.inner,
            end: reference.inner,
            rectangle: false,
        };
        // SAFETY: `self` is live, `reference` borrows `self`, and
        // `SelectionAdjust::UP` only reads the active screen's page links to
        // update `selection.end` in place.
        from_result(unsafe {
            ffi::ghostty_terminal_selection_adjust(
                self.as_raw(),
                &raw mut selection,
                ffi::SelectionAdjust::UP,
            )
        })?;
        // At row 0 of the oldest page, `UP` falls back to `BEGINNING_OF_LINE`
        // on the same page node with `y == 0`.
        if selection.end.node == reference.inner.node && selection.end.y == 0 {
            return Ok(None);
        }
        // SAFETY: Ghostty produced `selection.end` from `self`'s page list.
        Ok(Some(unsafe { GridRef::from_raw(selection.end) }))
    }

    /// Builds an O(P) index of every storage page on the active screen (at
    /// `column`), enabling O(1)-amortized row lookups without repeated
    /// page-list walks. Returns `Err(Error::InvalidValue)` after a failed
    /// resize whose pages may differ in width.
    pub fn screen_pages(&self, column: u16) -> Result<ScreenPages<'_>> {
        if self.has_failed_resize() {
            return Err(Error::InvalidValue);
        }
        let total = self.total_rows()? as u64;
        let active_rows = self.rows()?;
        if total == 0 || active_rows == 0 {
            return Ok(ScreenPages::new(Vec::new(), 0));
        }
        let mut current = self.grid_ref(Point::Active(PointCoordinate {
            x: column,
            y: u32::from(active_rows - 1),
        }))?;
        let mut rev_pages = Vec::new();
        let mut counted = 0u64;
        loop {
            let row_count = current
                .page_row()
                .checked_add(1)
                .ok_or(Error::InvalidValue)?;
            let top = current.at_page_row(0)?;
            rev_pages.push((row_count, current));
            counted += u64::from(row_count);
            if counted > total {
                return Err(Error::InvalidValue);
            }
            match self.grid_ref_row_up(&top)? {
                Some(prev) => {
                    if prev.page_col() != column {
                        return Err(Error::InvalidValue);
                    }
                    current = prev;
                }
                None => break,
            }
        }
        if counted != total {
            return Err(Error::InvalidValue);
        }
        rev_pages.reverse();
        Ok(ScreenPages::new(rev_pages, total))
    }

    /// Resolves `count` contiguous screen rows starting at `start_row` (at
    /// `column`) with a single page-list walk instead of one per row.
    pub fn screen_row_refs(
        &self,
        start_row: u64,
        count: usize,
        column: u16,
    ) -> Result<Vec<GridRef<'_>>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let total = self.total_rows()? as u64;
        let active_rows = self.rows()?;
        let end_row = start_row
            .checked_add((count - 1) as u64)
            .ok_or(Error::InvalidValue)?;
        if end_row >= total || active_rows == 0 {
            return Err(Error::InvalidValue);
        }
        let screen_ref = |row: u64| -> Result<GridRef<'_>> {
            let y = u32::try_from(row).map_err(|_| Error::InvalidValue)?;
            self.grid_ref(Point::Screen(PointCoordinate { x: column, y }))
        };
        let end_ref = if !self.has_failed_resize() && end_row >= total / 2 {
            let mut current = self.grid_ref(Point::Active(PointCoordinate {
                x: column,
                y: u32::from(active_rows - 1),
            }))?;
            let mut rows_above_end = total - 1 - end_row;
            loop {
                let page_y = u64::from(current.page_row());
                if rows_above_end <= page_y {
                    break current.at_page_row((page_y - rows_above_end) as u16)?;
                }
                rows_above_end -= page_y + 1;
                let top = current.at_page_row(0)?;
                match self.grid_ref_row_up(&top)? {
                    Some(prev) if prev.page_col() == column => current = prev,
                    _ => break screen_ref(end_row)?,
                }
            }
        } else {
            screen_ref(end_row)?
        };
        let mut refs = Vec::with_capacity(count);
        let mut cur = end_ref;
        refs.push(cur.clone());
        for i in 1..count {
            match self.grid_ref_row_up(&cur)? {
                Some(prev) if prev.page_col() == column => {
                    cur = prev;
                    refs.push(cur.clone());
                }
                _ => {
                    cur = screen_ref(end_row - i as u64)?;
                    refs.push(cur.clone());
                }
            }
        }
        refs.reverse();
        Ok(refs)
    }

    /// Tracks a grid position across updates to the terminal.
    pub fn track_grid_ref(&self, point: Point) -> Result<TrackedGridRef> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: The terminal is live and the output is writable.
        from_result(unsafe {
            ffi::ghostty_terminal_grid_ref_track(self.as_raw(), point.into(), &raw mut raw)
        })?;
        Ok(TrackedGridRef(
            NonNull::new(raw).ok_or(Error::InvalidValue)?,
        ))
    }

    /// Whether `mode` is set.
    pub fn mode(&self, mode: Mode) -> Result<bool> {
        let mut config = ffi::TerminalModeConfig {
            mode: mode.0,
            value: false,
        };
        // SAFETY: MODE reads and writes a GhosttyTerminalModeConfig.
        from_result(unsafe {
            ffi::ghostty_terminal_get(self.as_raw(), Data::MODE, (&raw mut config).cast())
        })?;
        Ok(config.value)
    }

    /// Compresses idle scrollback; see [`CompressionMode`].
    pub fn compress(&mut self, mode: CompressionMode) -> Result<CompressionResult> {
        let mode = match mode {
            CompressionMode::Incremental => ffi::TerminalCompressionMode::INCREMENTAL,
            CompressionMode::Full => ffi::TerminalCompressionMode::FULL,
        };
        let mut result = ffi::TerminalCompressionResult::UNSUPPORTED;
        // SAFETY: the terminal is live.
        from_result(unsafe {
            ffi::ghostty_terminal_compress(self.as_raw(), mode, &raw mut result)
        })?;
        Ok(match result {
            ffi::TerminalCompressionResult::PENDING => CompressionResult::Pending,
            ffi::TerminalCompressionResult::COMPLETE => CompressionResult::Complete,
            _ => CompressionResult::Unsupported,
        })
    }

    /// A token that changes whenever there may be new scrollback to compress.
    pub fn compression_activity(&self) -> Result<CompressionActivity> {
        let mut activity = 0;
        // SAFETY: the terminal is live.
        from_result(unsafe {
            ffi::ghostty_terminal_compression_activity(self.as_raw(), &raw mut activity)
        })?;
        Ok(CompressionActivity(activity))
    }

    /// Width in cells.
    pub fn cols(&self) -> Result<u16> {
        self.get(Data::COLS)
    }

    /// Height in cells.
    pub fn rows(&self) -> Result<u16> {
        self.get(Data::ROWS)
    }

    /// The cursor's column in the active area.
    pub fn cursor_x(&self) -> Result<u16> {
        self.get(Data::CURSOR_X)
    }

    /// The cursor's row in the active area.
    pub fn cursor_y(&self) -> Result<u16> {
        self.get(Data::CURSOR_Y)
    }

    /// The Kitty keyboard protocol's flags the program set.
    pub fn kitty_keyboard_flags(&self) -> Result<key::KittyKeyFlags> {
        self.get::<ffi::KittyKeyFlags>(Data::KITTY_KEYBOARD_FLAGS)
            .map(key::KittyKeyFlags::from_bits_retain)
    }

    /// The scrollable area and where the viewport is in it.
    pub fn scrollbar(&self) -> Result<Scrollbar> {
        self.get(Data::SCROLLBAR)
    }

    /// The screen being drawn on.
    pub fn active_screen(&self) -> Result<Screen> {
        self.get(Data::ACTIVE_SCREEN).map(Screen::from_raw)
    }

    /// Whether the program tracks the mouse.
    pub fn is_mouse_tracking(&self) -> Result<bool> {
        self.get(Data::MOUSE_TRACKING)
    }

    fn string(&self, data: ffi::TerminalData::Type) -> Result<&str> {
        let string = self.get::<ffi::String>(data)?;
        // SAFETY: the library lends the string until the terminal next
        // changes, which the borrow of `self` rules out.
        std::str::from_utf8(unsafe { string.as_bytes() }).map_err(|_| Error::InvalidValue)
    }

    /// The title the program set, empty when it set none.
    pub fn title(&self) -> Result<&str> {
        self.string(Data::TITLE)
    }

    /// The working directory the program reported with OSC 7, empty when it
    /// reported none.
    pub fn pwd(&self) -> Result<&str> {
        self.string(Data::PWD)
    }

    /// Rows in the scrollback and the active area together.
    pub fn total_rows(&self) -> Result<usize> {
        self.get(Data::TOTAL_ROWS)
    }

    /// Rows in the scrollback.
    pub fn scrollback_rows(&self) -> Result<usize> {
        self.get(Data::SCROLLBACK_ROWS)
    }

    fn color(&self, data: ffi::TerminalData::Type) -> Result<Option<RgbColor>> {
        Ok(self.get_optional::<ffi::ColorRgb>(data)?.map(Into::into))
    }

    /// The text color, the program's when it set one.
    pub fn fg_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_FOREGROUND)
    }

    /// The text color the program's resets return to.
    pub fn default_fg_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_FOREGROUND_DEFAULT)
    }

    /// The background color, the program's when it set one.
    pub fn bg_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_BACKGROUND)
    }

    /// The background color the program's resets return to.
    pub fn default_bg_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_BACKGROUND_DEFAULT)
    }

    /// The cursor color, the program's when it set one.
    pub fn cursor_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_CURSOR)
    }

    /// The cursor color the program's resets return to.
    pub fn default_cursor_color(&self) -> Result<Option<RgbColor>> {
        self.color(Data::COLOR_CURSOR_DEFAULT)
    }

    fn set_color(
        &mut self,
        option: ffi::TerminalOption::Type,
        color: Option<RgbColor>,
    ) -> Result<&mut Self> {
        let color = color.map(ffi::ColorRgb::from);
        self.set_pointer(
            option,
            color
                .as_ref()
                .map_or(std::ptr::null(), |color| std::ptr::from_ref(color).cast()),
        )?;
        Ok(self)
    }

    /// Sets the text color resets return to, or restores Ghostty's.
    pub fn set_default_fg_color(&mut self, color: Option<RgbColor>) -> Result<&mut Self> {
        self.set_color(Opt::COLOR_FOREGROUND, color)
    }

    /// Sets the background color resets return to, or restores Ghostty's.
    pub fn set_default_bg_color(&mut self, color: Option<RgbColor>) -> Result<&mut Self> {
        self.set_color(Opt::COLOR_BACKGROUND, color)
    }

    /// Sets the cursor color resets return to, or restores Ghostty's.
    pub fn set_default_cursor_color(&mut self, color: Option<RgbColor>) -> Result<&mut Self> {
        self.set_color(Opt::COLOR_CURSOR, color)
    }

    /// The palette, with the program's changes.
    pub fn color_palette(&self) -> Result<Palette> {
        self.get::<RawPalette>(Data::COLOR_PALETTE)
            .map(Palette::from)
    }

    /// The palette the program's resets return to.
    pub fn default_color_palette(&self) -> Result<Palette> {
        self.get::<RawPalette>(Data::COLOR_PALETTE_DEFAULT)
            .map(Palette::from)
    }

    /// Sets the palette resets return to, or restores Ghostty's.
    pub fn set_default_color_palette(&mut self, palette: Option<Palette>) -> Result<&mut Self> {
        let palette = palette.map(RawPalette::from);
        self.set_pointer(
            Opt::COLOR_PALETTE,
            palette
                .as_ref()
                .map_or(std::ptr::null(), |palette| palette.as_ptr().cast()),
        )?;
        Ok(self)
    }
}

impl Drop for Terminal<'_> {
    fn drop(&mut self) {
        // SAFETY: the terminal is live and dropped once; only the owner
        // holds `effects`, which the library no longer calls once freed.
        unsafe {
            ffi::ghostty_terminal_free(self.as_raw());
            if let Some(effects) = self.effects {
                drop(Box::from_raw(effects.as_ptr()));
            }
        }
    }
}

/// A position on the grid, in one of its coordinate spaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// From the top left of the active area, which the program draws on.
    Active(PointCoordinate),
    /// From the top left of the viewport.
    Viewport(PointCoordinate),
    /// From the oldest scrollback row.
    Screen(PointCoordinate),
    /// From the oldest scrollback row, within the scrollback.
    History(PointCoordinate),
}

/// A column and row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub struct PointCoordinate {
    pub x: u16,
    pub y: u32,
}

impl From<Point> for ffi::Point {
    fn from(value: Point) -> Self {
        let (tag, PointCoordinate { x, y }) = match value {
            Point::Active(coordinate) => (ffi::PointTag::ACTIVE, coordinate),
            Point::Viewport(coordinate) => (ffi::PointTag::VIEWPORT, coordinate),
            Point::Screen(coordinate) => (ffi::PointTag::SCREEN, coordinate),
            Point::History(coordinate) => (ffi::PointTag::HISTORY, coordinate),
        };
        Self {
            tag,
            value: ffi::PointValue {
                coordinate: ffi::PointCoordinate { x, y },
            },
        }
    }
}

/// An owned reference to a grid position. Ghostty updates its position
/// when rows move and invalidates it when they are erased or evicted.
pub struct TrackedGridRef(NonNull<ffi::TrackedGridRefImpl>);

impl TrackedGridRef {
    /// Its current position within the owning screen's scrollback, if any.
    pub fn history_row(&self) -> Result<Option<u32>> {
        self.row(ffi::PointTag::HISTORY)
    }

    /// Its current row from the top of the owning screen, including scrollback.
    pub fn screen_row(&self) -> Result<Option<u32>> {
        self.row(ffi::PointTag::SCREEN)
    }

    fn row(&self, tag: ffi::PointTag::Type) -> Result<Option<u32>> {
        let mut point = ffi::PointCoordinate { x: 0, y: 0 };
        // SAFETY: The handle remains valid even if the owning terminal is
        // gone. Ghostty then reports that the reference has no value.
        let result =
            unsafe { ffi::ghostty_tracked_grid_ref_point(self.0.as_ptr(), tag, &raw mut point) };
        from_optional_result(result, point.y)
    }
}

impl Drop for TrackedGridRef {
    fn drop(&mut self) {
        // SAFETY: This handle is uniquely owned and is freed only here.
        unsafe { ffi::ghostty_tracked_grid_ref_free(self.0.as_ptr()) };
    }
}

/// Where to move the viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollViewport {
    /// To the oldest scrollback.
    Top,
    /// To the active area.
    Bottom,
    /// By this many rows; up is negative.
    Delta(isize),
    /// To this row from the oldest scrollback.
    Row(usize),
    /// By this many shell prompts from the top row, as far as there are any;
    /// up is negative. Only a shell that marks its prompts (OSC 133) has some.
    Prompts(isize),
}

impl From<ScrollViewport> for ffi::TerminalScrollViewport {
    fn from(value: ScrollViewport) -> Self {
        let mut raw = Self::default();
        match value {
            ScrollViewport::Top => raw.tag = ffi::TerminalScrollViewportTag::TOP,
            ScrollViewport::Bottom => raw.tag = ffi::TerminalScrollViewportTag::BOTTOM,
            ScrollViewport::Delta(delta) => {
                raw.tag = ffi::TerminalScrollViewportTag::DELTA;
                raw.value.delta = delta;
            }
            ScrollViewport::Row(row) => {
                raw.tag = ffi::TerminalScrollViewportTag::ROW;
                raw.value.row = row;
            }
            ScrollViewport::Prompts(prompts) => {
                raw.tag = ffi::TerminalScrollViewportTag::DELTA_PROMPT;
                raw.value.delta_prompt = prompts;
            }
        }
        raw
    }
}

/// A DEC private or ANSI mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Mode(pub ffi::Mode);

impl Mode {
    #![expect(missing_docs, reason = "the modes' standard names")]

    const ANSI: u16 = 1 << 15;

    const fn dec(value: u16) -> Self {
        Self(value)
    }

    const fn ansi(value: u16) -> Self {
        Self(value | Self::ANSI)
    }

    pub const KAM: Self = Self::ansi(2);
    pub const INSERT: Self = Self::ansi(4);
    pub const SRM: Self = Self::ansi(12);
    pub const LINEFEED: Self = Self::ansi(20);

    pub const DECCKM: Self = Self::dec(1);
    pub const _132_COLUMN: Self = Self::dec(3);
    pub const SLOW_SCROLL: Self = Self::dec(4);
    pub const REVERSE_COLORS: Self = Self::dec(5);
    pub const ORIGIN: Self = Self::dec(6);
    pub const WRAPAROUND: Self = Self::dec(7);
    pub const AUTOREPEAT: Self = Self::dec(8);
    pub const X10_MOUSE: Self = Self::dec(9);
    pub const CURSOR_BLINKING: Self = Self::dec(12);
    pub const CURSOR_VISIBLE: Self = Self::dec(25);
    pub const ENABLE_MODE3: Self = Self::dec(40);
    pub const REVERSE_WRAP: Self = Self::dec(45);
    pub const ALT_SCREEN_LEGACY: Self = Self::dec(47);
    pub const KEYPAD_KEYS: Self = Self::dec(66);
    pub const LEFT_RIGHT_MARGIN: Self = Self::dec(69);
    pub const NORMAL_MOUSE: Self = Self::dec(1000);
    pub const BUTTON_MOUSE: Self = Self::dec(1002);
    pub const ANY_MOUSE: Self = Self::dec(1003);
    pub const FOCUS_EVENT: Self = Self::dec(1004);
    pub const UTF8_MOUSE: Self = Self::dec(1005);
    pub const SGR_MOUSE: Self = Self::dec(1006);
    pub const ALT_SCROLL: Self = Self::dec(1007);
    pub const URXVT_MOUSE: Self = Self::dec(1015);
    pub const SGR_PIXELS_MOUSE: Self = Self::dec(1016);
    pub const NUMLOCK_KEYPAD: Self = Self::dec(1035);
    pub const ALT_ESC_PREFIX: Self = Self::dec(1036);
    pub const ALT_SENDS_ESC: Self = Self::dec(1039);
    pub const REVERSE_WRAP_EXT: Self = Self::dec(1045);
    pub const ALT_SCREEN: Self = Self::dec(1047);
    pub const SAVE_CURSOR: Self = Self::dec(1048);
    pub const ALT_SCREEN_SAVE: Self = Self::dec(1049);
    pub const BRACKETED_PASTE: Self = Self::dec(2004);
    pub const SYNC_OUTPUT: Self = Self::dec(2026);
    pub const GRAPHEME_CLUSTER: Self = Self::dec(2027);
    pub const COLOR_SCHEME_REPORT: Self = Self::dec(2031);
    pub const IN_BAND_RESIZE: Self = Self::dec(2048);
}

/// The light or dark preference color scheme reports (mode 2031) give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "self-explanatory")]
pub enum ColorScheme {
    Light,
    Dark,
}

/// How much scrollback one [`Terminal::compress`] call works through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionMode {
    /// A bounded step, for an idle callback.
    Incremental,
    /// Everything, in one call that can stall on long scrollback.
    Full,
}

/// Where compression stands after a [`Terminal::compress`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressionResult {
    /// This build of the library does not compress.
    Unsupported,
    /// More steps are due while the terminal stays idle.
    Pending,
    /// Done until the compression activity changes.
    Complete,
}

/// An opaque token that changes when there may be scrollback to compress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressionActivity(u64);

impl ColorScheme {
    fn into_raw(self) -> ffi::ColorScheme::Type {
        match self {
            Self::Light => ffi::ColorScheme::LIGHT,
            Self::Dark => ffi::ColorScheme::DARK,
        }
    }

    /// Writes the report of this scheme into `buf` and returns its length.
    pub fn encode_report(self, buf: &mut [u8]) -> Result<usize> {
        let mut written = 0;
        // SAFETY: `buf` is writable for its length.
        let result = unsafe {
            ffi::ghostty_color_scheme_report_encode(
                self.into_raw(),
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut written,
            )
        };
        from_result_with_len(result, written)
    }
}

/// A clipboard a program writes to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Clipboard {
    /// The one Copy and Paste use.
    Standard,
    /// The primary selection.
    Primary,
}

impl Clipboard {
    fn of(location: ffi::ClipboardLocation::Type) -> Self {
        match location {
            ffi::ClipboardLocation::SELECTION | ffi::ClipboardLocation::PRIMARY => Self::Primary,
            _ => Self::Standard,
        }
    }
}

/// The plain text of a clipboard write, or why it has none.
trait WrittenText {
    fn text(&self) -> std::result::Result<&str, ffi::ClipboardWriteResult::Type>;
}

impl WrittenText for ffi::ClipboardWrite {
    fn text(&self) -> std::result::Result<&str, ffi::ClipboardWriteResult::Type> {
        // SAFETY: the library lends these strings and the array as long as
        // the request itself.
        let bytes = |value: &ffi::String| match value.len {
            0 => &[][..],
            len => unsafe { std::slice::from_raw_parts(value.ptr, len) },
        };
        let contents = match self.contents_len {
            0 => &[][..],
            len => unsafe { std::slice::from_raw_parts(self.contents, len) },
        };
        let text = contents
            .iter()
            .find(|content| {
                let mime = bytes(&content.mime);
                let kind = mime.split(|byte| *byte == b';').next().unwrap_or(mime);
                kind.eq_ignore_ascii_case(b"text/plain")
            })
            .ok_or(ffi::ClipboardWriteResult::UNSUPPORTED)?;
        std::str::from_utf8(bytes(&text.data)).map_err(|_| ffi::ClipboardWriteResult::INVALID_DATA)
    }
}

//---------------------------------------
// Effects
//---------------------------------------

/// Runs an effect with a view of the terminal the library called it for.
///
/// # Safety
///
/// `terminal` must be live, and `userdata` the `Effects` its owner registered,
/// not otherwise borrowed for the call.
unsafe fn dispatch<'cb, R>(
    terminal: ffi::Terminal,
    userdata: *mut c_void,
    run: impl FnOnce(&mut Effects<'cb>, &Terminal<'cb>) -> R,
) -> R {
    // SAFETY: upheld by the caller; the library calls effects synchronously
    // during `vt_write`, which holds the owner's exclusive borrow.
    let effects = unsafe { &mut *userdata.cast::<Effects<'cb>>() };
    // A view that neither frees the terminal nor owns the effects.
    let view = ManuallyDrop::new(Terminal {
        inner: NonNull::new(terminal).expect("libghostty-vt passed an effect a null terminal"),
        effects: None,
        resize_failed: false,
        _effects: PhantomData,
    });
    run(effects, &view)
}

macro_rules! effects {
    ($(
        $(#[$meta:meta])*
        fn $name:ident = $tag:ident, $trait:ident $(<$lt:lifetime>)? ($($arg:ty),*) $(-> $ret:ty)?;
        extern fn($($raw:ident: $raw_ty:ty),*) $(-> $raw_ret:ty)? |$effect:ident, $view:ident| $body:block
    )*) => {
        $(
            #[doc = concat!("The effect [`Terminal::", stringify!($name), "`] registers.")]
            pub trait $trait<'cb>: $(for<$lt>)? FnMut(&Terminal<'cb>, $($arg),*) $(-> $ret)? + 'cb {}
            impl<'cb, F> $trait<'cb> for F where F: $(for<$lt>)? FnMut(&Terminal<'cb>, $($arg),*) $(-> $ret)? + 'cb {}
        )*

        #[derive(Default)]
        struct Effects<'cb> {
            $($name: Option<Box<dyn $trait<'cb>>>,)*
        }

        impl std::fmt::Debug for Effects<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("Effects")
            }
        }

        impl<'cb> Terminal<'cb> {$(
            $(#[$meta])*
            pub fn $name(&mut self, effect: impl $trait<'cb>) -> Result<&mut Self> {
                unsafe extern "C" fn callback(terminal: ffi::Terminal, userdata: *mut c_void $(, $raw: $raw_ty)*) $(-> $raw_ret)? {
                    fn run<'cb>(effects: &mut Effects<'cb>, $view: &Terminal<'cb> $(, $raw: $raw_ty)*) $(-> $raw_ret)? {
                        let $effect = effects.$name.as_deref_mut().expect("an effect runs only once registered");
                        $body
                    }
                    // SAFETY: the library passes the userdata `new` registered.
                    unsafe { dispatch(terminal, userdata, |effects, view| run(effects, view $(, $raw)*)) }
                }
                let effects = self.effects.expect("only the owner registers effects");
                // SAFETY: the owner's effects are live, and not borrowed
                // outside `vt_write`.
                unsafe { (*effects.as_ptr()).$name = Some(Box::new(effect)) };
                let callback: unsafe extern "C" fn(ffi::Terminal, *mut c_void $(, $raw_ty)*) $(-> $raw_ret)? = callback;
                self.set_pointer(Opt::$tag, callback as *const c_void)?;
                Ok(self)
            }
        )*}
    };
}

effects! {
    /// Receives the bytes the terminal answers queries with, for the program.
    fn on_pty_write = WRITE_PTY, PtyWriteFn<'t>(&'t [u8]);
    extern fn(data: *const u8, len: usize) |effect, view| {
        // SAFETY: the library lends `len` bytes for the call.
        let data = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
        effect(view, data);
    }

    /// Runs on BEL.
    fn on_bell = BELL, BellFn();
    extern fn() |effect, view| {
        effect(view);
    }

    /// Runs when the program asks for a desktop notification, with OSC 9 or
    /// OSC 777.
    fn on_desktop_notification = DESKTOP_NOTIFICATION, DesktopNotificationFn();
    extern fn(_request: *const ffi::TerminalDesktopNotification) |effect, view| {
        effect(view);
    }

    /// Runs when the program sets the title.
    fn on_title_changed = TITLE_CHANGED, TitleChangedFn();
    extern fn() |effect, view| {
        effect(view);
    }

    /// Runs when the program reports its working directory.
    fn on_pwd_changed = PWD_CHANGED, PwdChangedFn();
    extern fn() |effect, view| {
        effect(view);
    }

    /// Receives text the program puts on a clipboard, and says whether it
    /// took it. A write that clears a clipboard, or holds no text, is refused
    /// here. No effect answers a program that asks to read one.
    fn on_clipboard_write = CLIPBOARD_WRITE, ClipboardWriteFn<'t>(Clipboard, &'t str) -> bool;
    extern fn(write: *const ffi::ClipboardWrite) |effect, view| {
        // SAFETY: the library lends the request, and all it points to, for
        // the call.
        let request = unsafe { &*write };
        let result = match request.text() {
            Ok(text) if effect(view, Clipboard::of(request.location), text) => {
                ffi::ClipboardWriteResult::SUCCESS
            }
            Ok(_) => ffi::ClipboardWriteResult::DENIED,
            Err(refusal) => refusal,
        };
        let reply = ffi::ClipboardWriteReply {
            size: size_of::<ffi::ClipboardWriteReply>(),
            result,
            remember: false,
        };
        if let Some(answer) = request.reply {
            // SAFETY: the request is answered once, inside its call.
            unsafe { answer(write, &raw const reply) };
        }
    }

    /// Answers the program's color scheme queries; `None` leaves one
    /// unanswered.
    fn on_color_scheme = COLOR_SCHEME, ColorSchemeFn() -> Option<ColorScheme>;
    extern fn(out: *mut ffi::ColorScheme::Type) -> bool |effect, view| {
        match effect(view) {
            Some(scheme) => {
                // SAFETY: the library passes a writable scheme.
                unsafe { *out = scheme.into_raw() };
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn terminal<'cb>(max_scrollback: usize) -> Terminal<'cb> {
        Terminal::new(Options {
            cols: 8,
            rows: 3,
            max_scrollback,
        })
        .unwrap()
    }

    #[test]
    fn effects_see_the_terminal_after_it_moves() {
        let titles = RefCell::new(Vec::new());
        let replies = RefCell::new(Vec::new());
        let mut terminal = terminal(0);
        terminal
            .on_title_changed(|terminal| {
                titles
                    .borrow_mut()
                    .push(terminal.title().unwrap().to_owned())
            })
            .unwrap()
            .on_pty_write(|_, bytes| replies.borrow_mut().extend_from_slice(bytes))
            .unwrap();
        let mut terminal = Box::new(terminal);
        terminal.vt_write(b"\x1b]2;one\x1b\\\x1b[5n");
        let mut terminal = *terminal;
        terminal.vt_write(b"\x1b]2;two\x07");
        assert_eq!(*titles.borrow(), ["one", "two"]);
        assert_eq!(*replies.borrow(), b"\x1b[0n");
    }

    #[test]
    fn a_reference_moves_only_to_columns_known_to_be_in_its_row() {
        use crate::error::Error;
        let mut terminal = terminal(1 << 20);
        terminal.vt_write(b"abcdefgh\r\nijklmnop");
        let at = |x| {
            terminal
                .grid_ref(Point::Screen(PointCoordinate { x, y: 1 }))
                .unwrap()
        };
        let last = at(7);
        for column in 0..8 {
            assert_eq!(
                last.at_column(column).unwrap().cell().unwrap(),
                at(column).cell().unwrap()
            );
        }
        assert!(matches!(at(3).at_column(4), Err(Error::InvalidValue)));
    }

    #[test]
    fn unfinished_input_brings_another_parser_to_the_same_place() {
        let mut original = terminal(0);
        original.keep_unfinished_input(1024).unwrap();
        let title = format!("\x1b]2;{}", "t".repeat(500));
        let cases: [(&[u8], &[u8]); 4] = [
            (b"\x1b[3", b"1m"),
            (b"\x1b", b"[1m"),
            (&"界".as_bytes()[..2], &"界".as_bytes()[2..]),
            (title.as_bytes(), b"\x07"),
        ];
        for (unfinished, rest) in cases {
            original.vt_write(b"text");
            assert!(original.at_ground().unwrap());
            assert!(original.unfinished_input().unwrap().is_empty());
            // A sequence can arrive a byte at a time.
            for byte in unfinished {
                original.vt_write(std::slice::from_ref(byte));
            }
            assert!(!original.at_ground().unwrap());
            assert_eq!(original.unfinished_input().unwrap(), unfinished);
            original.vt_write(rest);
        }
        original.vt_write(b"\x1b]2;");
        original.vt_write(&[b't'; 2048]);
        assert_eq!(original.unfinished_input(), Err(Error::InvalidValue));
        assert_eq!(terminal(0).unfinished_input(), Err(Error::InvalidValue));
    }

    #[test]
    fn color_scheme_queries_are_answered() {
        let replies = RefCell::new(Vec::new());
        let mut terminal = terminal(0);
        terminal
            .on_color_scheme(|_| Some(ColorScheme::Dark))
            .unwrap()
            .on_pty_write(|_, bytes| replies.borrow_mut().extend_from_slice(bytes))
            .unwrap();
        terminal.vt_write(b"\x1b[?996n");
        assert_eq!(*replies.borrow(), b"\x1b[?997;1n");
    }

    #[test]
    fn modes_scrollback_and_colors_read_back() {
        let mut terminal = terminal(1 << 20);
        assert!(!terminal.mode(Mode::BRACKETED_PASTE).unwrap());
        terminal.vt_write(b"\x1b[?2004h");
        assert!(terminal.mode(Mode::BRACKETED_PASTE).unwrap());
        terminal.vt_write(b"1\r\n2\r\n3\r\n4\r\n5");
        assert_eq!(terminal.scrollback_rows().unwrap(), 2);
        assert_eq!(terminal.total_rows().unwrap(), 5);
        assert_eq!(
            (terminal.cursor_x().unwrap(), terminal.cursor_y().unwrap()),
            (1, 2)
        );
        terminal.scroll_viewport(ScrollViewport::Top);
        assert_eq!(terminal.scrollbar().unwrap().offset, 0);
        let red = RgbColor { r: 255, g: 0, b: 0 };
        terminal.set_default_fg_color(Some(red)).unwrap();
        assert_eq!(terminal.default_fg_color().unwrap(), Some(red));
        assert_eq!(terminal.fg_color().unwrap(), Some(red));
        terminal.set_default_fg_color(None).unwrap();
        assert_ne!(terminal.default_fg_color().unwrap(), Some(red));
    }

    #[test]
    fn no_scrollback_keeps_no_history() {
        let mut terminal = terminal(0);
        terminal.vt_write(b"1\r\n2\r\n3\r\n4\r\n5");
        assert_eq!(terminal.scrollback_rows().unwrap(), 0);
    }

    #[test]
    fn screen_pages_and_row_refs_match_point_screen_across_pages() {
        let mut terminal = Terminal::new(Options {
            cols: 120,
            rows: 8,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        for row in 0..3_000u32 {
            terminal.vt_write(format!("row-{row:04}\r\n").as_bytes());
        }
        let total = terminal.total_rows().unwrap() as u64;
        assert!(total > 2_500);
        let pages = terminal.screen_pages(119).unwrap();
        assert_eq!(pages.total_rows(), total);

        let bottom = pages.row(total - 1).unwrap();
        assert!(
            u64::from(bottom.page_row()) + 1 < total,
            "history must span multiple pages"
        );

        // Verify sequential and random lookups match Point::Screen cell-for-cell.
        for row in [0, 1, 50, total / 2, total - 5, total - 1] {
            let expected = terminal
                .grid_ref(Point::Screen(PointCoordinate {
                    x: 119,
                    y: row as u32,
                }))
                .unwrap();
            let indexed = pages.row(row).unwrap();
            assert_eq!(
                indexed.at_column(0).unwrap().cell().unwrap(),
                expected.at_column(0).unwrap().cell().unwrap()
            );
            assert_eq!(indexed.row().unwrap(), expected.row().unwrap());
        }

        // Verify screen_row_refs from top, middle, and bottom ranges.
        for (start, count) in [(0, 16), (total / 2 - 8, 20), (total - 16, 16)] {
            let refs = terminal.screen_row_refs(start, count, 119).unwrap();
            assert_eq!(refs.len(), count);
            for (offset, got) in refs.iter().enumerate() {
                let expected = terminal
                    .grid_ref(Point::Screen(PointCoordinate {
                        x: 119,
                        y: (start + offset as u64) as u32,
                    }))
                    .unwrap();
                assert_eq!(
                    got.at_column(4).unwrap().cell().unwrap(),
                    expected.at_column(4).unwrap().cell().unwrap()
                );
            }
        }

        // Stepping up from row 0 returns None.
        let top = pages.row(0).unwrap();
        assert!(terminal.grid_ref_row_up(&top).unwrap().is_none());
    }

    #[test]
    fn screen_pages_and_row_refs_match_after_pruning_and_compression() {
        let mut terminal = Terminal::new(Options {
            cols: 120,
            rows: 8,
            // Small scrollback cap so older pages are pruned before indexing.
            max_scrollback: 16 * 1024,
        })
        .unwrap();
        for row in 0..4_000u32 {
            terminal.vt_write(format!("pruned-{row:04}\r\n").as_bytes());
        }
        let total = terminal.total_rows().unwrap() as u64;
        assert!(
            total > 10 && total < 4_000,
            "expected pruned history, got {total}"
        );

        let _ = terminal.compress(CompressionMode::Full).unwrap();

        let pages = terminal.screen_pages(119).unwrap();
        assert_eq!(pages.total_rows(), total);
        for row in [0, 1, total / 2, total - 1] {
            let expected = terminal
                .grid_ref(Point::Screen(PointCoordinate {
                    x: 119,
                    y: row as u32,
                }))
                .unwrap();
            let indexed = pages.row(row).unwrap();
            assert_eq!(
                indexed.at_column(7).unwrap().cell().unwrap(),
                expected.at_column(7).unwrap().cell().unwrap()
            );
        }

        let count = (total as usize).min(12);
        for start in [0, total / 2, total.saturating_sub(count as u64)] {
            let len = count.min((total - start) as usize);
            let refs = terminal.screen_row_refs(start, len, 119).unwrap();
            assert_eq!(refs.len(), len);
            for (offset, got) in refs.iter().enumerate() {
                let expected = terminal
                    .grid_ref(Point::Screen(PointCoordinate {
                        x: 119,
                        y: (start + offset as u64) as u32,
                    }))
                    .unwrap();
                assert_eq!(
                    got.at_column(7).unwrap().cell().unwrap(),
                    expected.at_column(7).unwrap().cell().unwrap()
                );
            }
        }
    }
}
