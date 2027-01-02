//! Writing the screen out as text, VT sequences or HTML.

use std::{ffi::c_void, marker::PhantomData, ptr::NonNull};

use crate::{
    error::{Error, Result, from_result, from_result_with_len, infallible},
    ffi,
    selection::Selection,
    terminal::Terminal,
};

/// The output a formatter writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Text alone.
    Plain,
    /// Text and the sequences that redraw it on another terminal.
    Vt,
    /// Styled HTML.
    Html,
}

/// What a formatter writes. A new value formats the whole active screen as
/// plain text, without trimming or unwrapping, and with no extras.
#[derive(Debug, Clone)]
pub struct FormatterOptions<'t> {
    emit: Format,
    unwrap: bool,
    trim: bool,
    selection: Option<ffi::Selection>,
    extras: u32,
    _selection: PhantomData<Selection<'t>>,
}

impl Default for FormatterOptions<'_> {
    fn default() -> Self {
        Self::new()
    }
}

macro_rules! extras {
    ($($(#[$meta:meta])* $name:ident => $flag:ident,)*) => {$(
        $(#[$meta])*
        #[must_use]
        pub fn $name(mut self, value: bool) -> Self {
            if value {
                self.extras |= ffi::$flag;
            } else {
                self.extras &= !ffi::$flag;
            }
            self
        }
    )*};
}

impl<'t> FormatterOptions<'t> {
    /// Plain text of the whole active screen, as written.
    #[must_use]
    pub fn new() -> Self {
        Self {
            emit: Format::Plain,
            unwrap: false,
            trim: false,
            selection: None,
            extras: ffi::FORMATTER_EXTRAS_NONE,
            _selection: PhantomData,
        }
    }

    /// The output format.
    #[must_use]
    pub fn with_format(mut self, value: Format) -> Self {
        self.emit = value;
        self
    }

    /// Joins rows the terminal wrapped back into the lines that were written.
    #[must_use]
    pub fn with_unwrap(mut self, value: bool) -> Self {
        self.unwrap = value;
        self
    }

    /// Removes the blanks that end each line.
    #[must_use]
    pub fn with_trim(mut self, value: bool) -> Self {
        self.trim = value;
        self
    }

    /// Formats only `selection`.
    #[must_use]
    pub fn with_selection(mut self, selection: &Selection<'t>) -> Self {
        self.selection = Some(selection.inner);
        self
    }

    extras! {
        /// VT output restores the palette.
        with_palette => FORMATTER_EXTRA_PALETTE,
        /// VT output restores modes that differ from their defaults.
        with_modes => FORMATTER_EXTRA_MODES,
        /// VT output restores the scrolling region.
        with_scrolling_region => FORMATTER_EXTRA_SCROLLING_REGION,
        /// VT output restores tab stops.
        with_tabstops => FORMATTER_EXTRA_TABSTOPS,
        /// VT output restores the working directory.
        with_pwd => FORMATTER_EXTRA_PWD,
        /// VT output restores keyboard modes such as modifyOtherKeys.
        with_keyboard => FORMATTER_EXTRA_KEYBOARD,
        /// VT output restores the cursor's position.
        with_cursor => FORMATTER_EXTRA_CURSOR,
        /// VT output restores the style the cursor writes with.
        with_style => FORMATTER_EXTRA_STYLE,
        /// VT output restores the hyperlink the cursor writes with.
        with_hyperlink => FORMATTER_EXTRA_HYPERLINK,
        /// VT output restores character protection.
        with_protection => FORMATTER_EXTRA_PROTECTION,
        /// VT output restores the Kitty keyboard protocol's flags.
        with_kitty_keyboard => FORMATTER_EXTRA_KITTY_KEYBOARD,
        /// VT output restores the character sets.
        with_charsets => FORMATTER_EXTRA_CHARSETS,
    }
}

/// Formats a terminal's active screen; it reads the terminal on every call.
#[derive(Debug)]
pub struct Formatter<'t> {
    inner: NonNull<ffi::FormatterImpl>,
    _terminal: PhantomData<&'t ffi::TerminalImpl>,
}

impl<'t> Formatter<'t> {
    /// A formatter of `terminal` that writes what `options` asks for.
    pub fn new(terminal: &'t Terminal<'_>, options: FormatterOptions<'t>) -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: the terminal outlives the formatter, which borrows it.
        from_result(unsafe {
            ffi::ghostty_formatter_terminal_new(std::ptr::null(), &raw mut raw, terminal.as_raw())
        })?;
        let formatter = Self {
            inner: NonNull::new(raw).ok_or(Error::OutOfMemory)?,
            _terminal: PhantomData,
        };
        let emit = match options.emit {
            Format::Plain => ffi::FormatterFormat::PLAIN,
            Format::Vt => ffi::FormatterFormat::VT,
            Format::Html => ffi::FormatterFormat::HTML,
        };
        formatter.set(ffi::FormatterOption::EMIT, &emit);
        formatter.set(ffi::FormatterOption::UNWRAP, &options.unwrap);
        formatter.set(ffi::FormatterOption::TRIM, &options.trim);
        formatter.set(ffi::FormatterOption::EXTRAS, &options.extras);
        if let Some(selection) = &options.selection {
            // A selection of refs from this terminal is valid; the borrow of
            // the terminal keeps them current. The library rejects any other,
            // which must not silently format the whole screen instead.
            // SAFETY: SELECTION takes a GhosttySelection.
            from_result(unsafe {
                ffi::ghostty_formatter_set(
                    formatter.inner.as_ptr(),
                    ffi::FormatterOption::SELECTION,
                    std::ptr::from_ref(selection).cast(),
                )
            })?;
        }
        Ok(formatter)
    }

    fn set<T>(&self, option: ffi::FormatterOption::Type, value: &T) {
        // SAFETY: each option is passed the type its documentation names.
        infallible(unsafe {
            ffi::ghostty_formatter_set(
                self.inner.as_ptr(),
                option,
                std::ptr::from_ref(value).cast(),
            )
        });
    }

    /// Updates or clears the selection formatted by subsequent calls.
    pub fn set_selection(&mut self, selection: Option<&Selection<'t>>) -> Result<()> {
        let ptr = selection.map_or(std::ptr::null(), |sel| {
            std::ptr::from_ref(&sel.inner).cast()
        });
        // SAFETY: SELECTION takes a GhosttySelection pointer, or NULL to clear.
        from_result(unsafe {
            ffi::ghostty_formatter_set(self.inner.as_ptr(), ffi::FormatterOption::SELECTION, ptr)
        })
    }

    /// Formats into `out` (reusing its capacity), cancelling as soon as
    /// `cancelled` returns `true`. Returns `Ok(true)` on completion and
    /// `Ok(false)` when stopped early by `cancelled`.
    pub fn format_into_vec<F: Fn() -> bool>(
        &mut self,
        out: &mut Vec<u8>,
        cancelled: F,
    ) -> Result<bool> {
        struct Sink<'a, F> {
            out: &'a mut Vec<u8>,
            cancelled: F,
            was_cancelled: bool,
            out_of_memory: bool,
        }
        unsafe extern "C" fn write<F: Fn() -> bool>(
            userdata: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> bool {
            // SAFETY: `userdata` is the `Sink` below, borrowed exclusively for
            // the synchronous format call, and `data` holds `len` bytes.
            let sink = unsafe { &mut *userdata.cast::<Sink<'_, F>>() };
            if (sink.cancelled)() {
                sink.was_cancelled = true;
                return false;
            }
            if sink.out.try_reserve(len).is_err() {
                sink.out_of_memory = true;
                return false;
            }
            if len > 0 {
                sink.out
                    .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
            }
            true
        }
        out.clear();
        if cancelled() {
            return Ok(false);
        }
        let mut sink = Sink {
            out,
            cancelled,
            was_cancelled: false,
            out_of_memory: false,
        };
        let writer = ffi::Writer {
            write: Some(write::<F>),
            userdata: (&raw mut sink).cast(),
        };
        // SAFETY: the writer's callback only touches `sink`, which outlives
        // the call.
        let result = unsafe { ffi::ghostty_formatter_format(self.inner.as_ptr(), writer) };
        match from_result(result) {
            Ok(()) => Ok(true),
            Err(_) if sink.was_cancelled => Ok(false),
            Err(_) if sink.out_of_memory => Err(Error::OutOfMemory),
            Err(error) => Err(error),
        }
    }

    /// The formatted output.
    pub fn format_vec(&mut self) -> Result<Vec<u8>> {
        self.format_vec_inner::<false>(usize::MAX)?
            .ok_or(Error::OutOfMemory)
    }

    /// The formatted output, or `None` if it would exceed the byte limit.
    /// This cancels formatting as soon as output exceeds `limit`.
    pub fn format_vec_up_to(&mut self, limit: usize) -> Result<Option<Vec<u8>>> {
        self.format_vec_inner::<true>(limit)
    }

    fn format_vec_inner<const BOUNDED: bool>(&mut self, limit: usize) -> Result<Option<Vec<u8>>> {
        struct Sink {
            out: Vec<u8>,
            limit: usize,
            exceeded_limit: bool,
            out_of_memory: bool,
        }
        unsafe extern "C" fn write<const BOUNDED: bool>(
            userdata: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> bool {
            // SAFETY: `userdata` is the `Sink` below, borrowed exclusively for
            // the synchronous format call, and `data` holds `len` bytes.
            let sink = unsafe { &mut *userdata.cast::<Sink>() };
            if BOUNDED && len > sink.limit - sink.out.len() {
                sink.exceeded_limit = true;
                return false;
            }
            if sink.out.try_reserve(len).is_err() {
                sink.out_of_memory = true;
                return false;
            }
            if len > 0 {
                sink.out
                    .extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
            }
            true
        }
        let mut sink = Sink {
            out: Vec::new(),
            limit,
            exceeded_limit: false,
            out_of_memory: false,
        };
        let writer = ffi::Writer {
            write: Some(write::<BOUNDED>),
            userdata: (&raw mut sink).cast(),
        };
        // SAFETY: the writer's callback only touches `sink`, which outlives
        // the call.
        let result = unsafe { ffi::ghostty_formatter_format(self.inner.as_ptr(), writer) };
        match from_result(result) {
            Ok(()) => Ok(Some(sink.out)),
            Err(_) if sink.exceeded_limit => Ok(None),
            Err(_) if sink.out_of_memory => Err(Error::OutOfMemory),
            Err(error) => Err(error),
        }
    }

    /// Writes the output into `buf` and returns its length. A short `buf`
    /// fails with the length the output needs.
    pub fn format_buf(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut len = 0;
        // SAFETY: `buf` is writable for its length.
        let result = unsafe {
            ffi::ghostty_formatter_format_buf(
                self.inner.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut len,
            )
        };
        from_result_with_len(result, len)
    }

    /// The length of the output.
    pub fn format_len(&mut self) -> Result<usize> {
        let mut len = 0;
        // SAFETY: a null buffer asks for the length alone.
        let result = unsafe {
            ffi::ghostty_formatter_format_buf(
                self.inner.as_ptr(),
                std::ptr::null_mut(),
                0,
                &raw mut len,
            )
        };
        // Output that needs room reports it as being out of space; empty
        // output succeeds.
        match from_result_with_len(result, len) {
            Ok(len) | Err(Error::OutOfSpace { required: len }) => Ok(len),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Formatter<'_> {
    fn drop(&mut self) {
        // SAFETY: the formatter is live and dropped once.
        unsafe { ffi::ghostty_formatter_free(self.inner.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TerminalOptions;

    #[test]
    fn bounded_output_accepts_an_exact_fit_and_can_retry_after_overflow() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            max_scrollback: 0,
        })
        .unwrap();
        terminal.vt_write(b"\x1b[31mcolored\r\ntext");
        let mut formatter =
            Formatter::new(&terminal, FormatterOptions::new().with_format(Format::Vt)).unwrap();
        let expected = formatter.format_vec().unwrap();

        assert_eq!(formatter.format_vec_up_to(0).unwrap(), None);
        assert_eq!(
            formatter.format_vec_up_to(expected.len() - 1).unwrap(),
            None
        );
        assert_eq!(
            formatter.format_vec_up_to(expected.len()).unwrap(),
            Some(expected)
        );

        let mut reused = Vec::new();
        assert!(formatter.format_into_vec(&mut reused, || false).unwrap());
        assert_eq!(reused, formatter.format_vec().unwrap());
        assert!(!formatter.format_into_vec(&mut reused, || true).unwrap());
    }
}
