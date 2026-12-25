//! A second terminal showing what another one does.

use std::{ffi::c_void, ptr::NonNull};

use crate::{
    error::{Error, Result, from_result},
    ffi,
    terminal::Terminal,
};

/// A copy cut off before its screens are complete is made again this large.
const RETRY_BYTES: usize = 1 << 20;

impl Terminal<'_> {
    /// A terminal of its own with all that this one's program has drawn and
    /// set: both screens, modes, colors, cursors and what they saved, and an
    /// unfinished sequence. Of the scrollback it has the newest rows, those
    /// that `bytes` of the library's snapshot format have room for after the
    /// screens, which are copied whatever their size. It has no effects.
    ///
    /// Fails in the middle of a sequence too long for
    /// [`keep_unfinished_input`](Self::keep_unfinished_input).
    pub fn copy(&self, bytes: usize) -> Result<Terminal<'static>> {
        let mut limit = bytes;
        loop {
            let snapshot = Snapshot::of(self, limit)?;
            match snapshot.restore() {
                Err(_) if snapshot.cut => limit = limit.saturating_mul(2).max(RETRY_BYTES),
                result => return result,
            }
        }
    }
}

/// The start of a terminal's snapshot: its screens, then its scrollback from
/// the newest page to the oldest. The format changes between releases of the
/// library, so none may outlive the process.
struct Snapshot {
    bytes: Vec<u8>,
    limit: usize,
    /// More was to come than `limit` allows.
    cut: bool,
}

impl Snapshot {
    fn of(terminal: &Terminal<'_>, limit: usize) -> Result<Self> {
        let mut snapshot = Self {
            bytes: Vec::new(),
            limit,
            cut: false,
        };
        let writer = ffi::Writer {
            write: Some(write),
            userdata: (&raw mut snapshot).cast(),
        };
        // SAFETY: the terminal is live and does not change while borrowed.
        // The library calls the writer only during this call.
        let result = unsafe { ffi::ghostty_snapshot_encode(terminal.as_raw(), writer) };
        if !snapshot.cut {
            from_result(result)?;
        }
        Ok(snapshot)
    }

    fn restore(&self) -> Result<Terminal<'static>> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: the bytes outlive the decoder, which this function drops.
        from_result(unsafe {
            ffi::ghostty_snapshot_decoder_new_buf(
                std::ptr::null(),
                &raw mut raw,
                self.bytes.as_ptr(),
                self.bytes.len(),
            )
        })?;
        let decoder = Decoder(NonNull::new(raw).ok_or(Error::OutOfMemory)?);
        let mut raw = std::ptr::null_mut();
        // SAFETY: the decoder is live and has not started.
        from_result(unsafe {
            ffi::ghostty_snapshot_decoder_ready(decoder.0.as_ptr(), &raw mut raw)
        })?;
        let raw = NonNull::new(raw).ok_or(Error::OutOfMemory)?;
        // SAFETY: the decoder hands over a terminal nothing else owns.
        let terminal = unsafe { Terminal::from_raw(raw) }?;
        let history = loop {
            // SAFETY: the decoder is live, and so is the terminal it extends.
            match unsafe { ffi::ghostty_snapshot_decoder_next(decoder.0.as_ptr()) } {
                ffi::Result::SUCCESS => {}
                ffi::Result::NO_VALUE => break Ok(()),
                // The page the snapshot was cut off in.
                _ if self.cut => break Ok(()),
                code => break from_result(code),
            }
        };
        // It borrows the terminal until it is freed.
        drop(decoder);
        history.map(|()| terminal)
    }
}

unsafe extern "C" fn write(snapshot: *mut c_void, data: *const u8, len: usize) -> bool {
    // SAFETY: `of` lends the library this snapshot for the call's duration.
    let snapshot = unsafe { &mut *snapshot.cast::<Snapshot>() };
    let room = snapshot.limit - snapshot.bytes.len();
    snapshot.cut |= len > room;
    let len = len.min(room);
    if len > 0 {
        // SAFETY: the library lends `len` bytes or more for this call.
        let data = unsafe { std::slice::from_raw_parts(data, len) };
        snapshot.bytes.extend_from_slice(data);
    }
    !snapshot.cut
}

struct Decoder(NonNull<ffi::SnapshotDecoderImpl>);

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the decoder is live and dropped once.
        unsafe { ffi::ghostty_snapshot_decoder_free(self.0.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        TerminalOptions,
        screen::Screen,
        terminal::{Mode, Point, PointCoordinate, Terminal},
    };

    const COLS: u16 = 8;

    fn terminal() -> Terminal<'static> {
        Terminal::new(TerminalOptions {
            cols: COLS,
            rows: 3,
            max_scrollback: 4 << 20,
        })
        .unwrap()
    }

    fn rows(terminal: &Terminal<'_>) -> Vec<String> {
        let mut buffer = ['\0'; 4];
        (0..terminal.total_rows().unwrap() as u32)
            .map(|y| {
                let mut text = String::new();
                for x in 0..COLS {
                    let cell = terminal
                        .grid_ref(Point::Screen(PointCoordinate { x, y }))
                        .unwrap();
                    match cell.graphemes(&mut buffer).unwrap() {
                        0 => text.push(' '),
                        count => text.extend(&buffer[..count]),
                    }
                }
                text.trim_end().to_owned()
            })
            .collect()
    }

    #[test]
    fn a_copy_has_both_screens_and_leaves_the_original_on_its_own() {
        let mut original = terminal();
        original.vt_write(b"$ vim\x1b[?1049h\x1b[?2004h\x1b[2;2Hedit\x1b[31");
        assert!(original.copy(1 << 20).is_err(), "nothing kept the sequence");
        original.vt_write(b"m");
        original.keep_unfinished_input(64).unwrap();
        original.vt_write(b"\x1b[3");
        let mut copy = original.copy(1 << 20).unwrap();
        for terminal in [&mut original, &mut copy] {
            assert_eq!(terminal.active_screen().unwrap(), Screen::Alternate);
            assert!(terminal.mode(Mode::BRACKETED_PASTE).unwrap());
            assert_eq!(rows(terminal), ["", " edit", ""]);
            terminal.vt_write(b"Gor");
            assert_eq!(rows(terminal), ["", " eort", ""]);
        }
        copy.vt_write(b"\x1b[?1049l!");
        assert_eq!(rows(&copy), ["$ vim!", "", ""]);
        assert_eq!(original.active_screen().unwrap(), Screen::Alternate);
        assert_eq!(rows(&original), ["", " eort", ""]);
    }

    #[test]
    fn a_copy_keeps_its_screens_and_the_newest_scrollback_that_fits() {
        let mut original = terminal();
        for line in 0..20_000 {
            original.vt_write(format!("{line}\r\n").as_bytes());
        }
        let all = rows(&original);
        assert_eq!(rows(&original.copy(usize::MAX).unwrap()), all);
        let some = rows(&original.copy(64 << 10).unwrap());
        assert!((100..all.len()).contains(&some.len()), "{}", some.len());
        assert_eq!(some[..], all[all.len() - some.len()..]);
        // Too few bytes for the screens alone.
        let least = rows(&original.copy(0).unwrap());
        assert_eq!(least[least.len() - 3..], all[all.len() - 3..]);
        assert_eq!(rows(&original), all);
    }
}
