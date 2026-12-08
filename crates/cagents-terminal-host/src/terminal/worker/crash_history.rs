//! A shared PTY history with a known emulator starting state. The holder
//! keeps the mapping alive across daemon crashes. Only the current reader
//! writes bytes, and only its renderer records changes made outside the PTY.

use std::{
    fs::File,
    io::{self, Read},
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::{self, NonNull},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use ghostty_vt::Terminal;
use portable_pty::PtySize;

use super::{PtyMessage, TerminalSize};

const CAPACITY: usize = 1 << 20;
const MAX_CHANGES: usize = 512;

#[derive(Clone, Copy)]
#[repr(C)]
struct Geometry {
    columns: u16,
    rows: u16,
    cell_width: u32,
    cell_height: u32,
}

impl From<TerminalSize> for Geometry {
    fn from(size: TerminalSize) -> Self {
        Self {
            columns: size.columns,
            rows: size.rows,
            cell_width: size.cell_width_px,
            cell_height: size.cell_height_px,
        }
    }
}

impl From<Geometry> for TerminalSize {
    fn from(size: Geometry) -> Self {
        Self {
            columns: size.columns,
            rows: size.rows,
            cell_width_px: size.cell_width,
            cell_height_px: size.cell_height,
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Event {
    offset: usize,
    // Zero columns encode the renderer's clear-scrollback command.
    size: Geometry,
}

#[repr(C)]
struct Header {
    length: AtomicUsize,
    parsed: AtomicUsize,
    changes: AtomicUsize,
    reading: AtomicBool,
    invalid: AtomicBool,
}

#[repr(C)]
struct Mapping {
    header: Header,
    size: Geometry,
    events: [Event; MAX_CHANGES],
    bytes: [u8; CAPACITY],
}

pub(super) struct History {
    file: File,
    mapping: NonNull<Mapping>,
}

// SAFETY: The reader has exclusive write access to the byte array and the
// renderer has exclusive write access to the event array. The holder takes
// over both only after disconnect. A successor reads only before activation,
// while the holder is waiting for CommitAdoption. Atomics publish lengths so
// a process dying mid-write cannot expose an incomplete entry.
unsafe impl Send for History {}
// SAFETY: The same ownership rules apply to borrows across threads.
unsafe impl Sync for History {}

impl History {
    pub(super) const MAX_SCREEN_ENCODING: usize = CAPACITY.div_ceil(3) * 4;

    #[cfg(target_os = "linux")]
    pub(super) fn create(size: PtySize) -> io::Result<Self> {
        // SAFETY: the name is a static C string and success gives us an fd.
        let fd = unsafe {
            let fd = libc::memfd_create(
                c"cagents-terminal-history".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            use std::os::fd::FromRawFd;
            OwnedFd::from_raw_fd(fd)
        };
        let file = File::from(fd);
        file.set_len(size_of::<Mapping>() as u64)?;
        let history = Self::map(file)?;
        history.reset(
            TerminalSize {
                columns: size.cols.max(1),
                rows: size.rows.max(1),
                cell_width_px: u32::from((size.pixel_width / size.cols.max(1)).max(1)),
                cell_height_px: u32::from((size.pixel_height / size.rows.max(1)).max(1)),
            },
            &[],
        );
        // SAFETY: the fd is live. Seal the size before lending it to a peer.
        if unsafe { libc::fcntl(history.file.as_raw_fd(), libc::F_ADD_SEALS, size_seals()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(history)
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn create(_size: PtySize) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn open(fd: OwnedFd) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the descriptor remains live through the check.
            let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
            if seals < 0 || seals & size_seals() != size_seals() {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        let file = File::from(fd);
        if file.metadata()?.len() != size_of::<Mapping>() as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Self::map(file)
    }

    fn map(file: File) -> io::Result<Self> {
        // SAFETY: the caller has established the extent of this shared file.
        let mapping = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size_of::<Mapping>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapping == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            mapping: NonNull::new(mapping.cast()).expect("non-null mmap"),
        })
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    fn header(&self) -> &Header {
        // SAFETY: all fields in the zero-filled header are valid atomics.
        unsafe { &*ptr::addr_of!((*self.mapping.as_ptr()).header) }
    }

    fn bytes(&self) -> *mut u8 {
        // SAFETY: taking the address does not access any bytes.
        unsafe { ptr::addr_of_mut!((*self.mapping.as_ptr()).bytes).cast() }
    }

    fn events(&self) -> *mut Event {
        // SAFETY: taking the address does not access any events.
        unsafe { ptr::addr_of_mut!((*self.mapping.as_ptr()).events).cast() }
    }

    pub(super) fn available(&self) -> Option<usize> {
        let header = self.header();
        if header.reading.load(Ordering::Acquire) || header.invalid.load(Ordering::Acquire) {
            return None;
        }
        let length = header.length.load(Ordering::Acquire);
        (length <= CAPACITY).then_some(length)
    }

    pub(super) fn invalidate(&self) {
        self.header().invalid.store(true, Ordering::Release);
    }

    /// Called only by the holder with neither daemon reading the PTY.
    pub(super) fn reset(&self, size: TerminalSize, screen: &[u8]) {
        self.invalidate();
        if screen.len() > CAPACITY {
            return;
        }
        // SAFETY: the holder has exclusive use of the mapping.
        unsafe {
            ptr::addr_of_mut!((*self.mapping.as_ptr()).size).write(size.into());
            ptr::copy_nonoverlapping(screen.as_ptr(), self.bytes(), screen.len());
        }
        self.header().changes.store(0, Ordering::Relaxed);
        self.header().reading.store(false, Ordering::Relaxed);
        self.header().parsed.store(screen.len(), Ordering::Relaxed);
        self.header().length.store(screen.len(), Ordering::Relaxed);
        self.header().invalid.store(false, Ordering::Release);
    }

    /// Fold the detached output into history before allowing live reads.
    pub(super) fn commit_detached(&self, bytes: &[u8]) -> Option<usize> {
        let offset = self.available()?;
        if bytes.len() > CAPACITY - offset {
            self.invalidate();
        } else {
            // SAFETY: neither daemon has access to the output region until commit.
            unsafe {
                ptr::copy_nonoverlapping(bytes.as_ptr(), self.bytes().add(offset), bytes.len())
            };
            self.header()
                .length
                .store(offset + bytes.len(), Ordering::Release);
        }
        Some(offset)
    }

    pub(super) fn rollback_detached(&self, offset: usize) {
        self.header().length.store(offset, Ordering::Relaxed);
        self.header().invalid.store(false, Ordering::Release);
    }

    pub(super) fn consumed(&self, offset: usize) {
        self.header().parsed.store(offset, Ordering::Release);
    }

    /// Read straight into shared memory, then make the usual inbox copy. If
    /// SIGKILL interrupts the read/commit pair, the holder cannot know if
    /// the kernel consumed the bytes, so that history cannot be replayed.
    pub(super) fn read(&self, mut file: &File, max: usize) -> Option<io::Result<PtyMessage>> {
        if self.header().invalid.load(Ordering::Acquire) {
            return None;
        }
        let offset = self.header().length.load(Ordering::Relaxed);
        let room = (CAPACITY - offset).min(max);
        self.header().reading.store(true, Ordering::Release);
        if room == 0 {
            let result = super::pty_reader::read_message(file);
            if matches!(result, Ok(PtyMessage::Bytes(_))) {
                self.invalidate();
            }
            self.header().reading.store(false, Ordering::Release);
            return Some(result);
        }
        // SAFETY: this sole reader owns the uncommitted suffix.
        let buffer = unsafe { std::slice::from_raw_parts_mut(self.bytes().add(offset), room) };
        let result = file.read(buffer);
        if let Ok(read) = result {
            self.header().length.store(offset + read, Ordering::Release);
        }
        self.header().reading.store(false, Ordering::Release);
        Some(result.map(|read| {
            if read == 0 {
                PtyMessage::Eof
            } else {
                PtyMessage::Bytes(buffer[..read].to_vec())
            }
        }))
    }

    pub(super) fn resize(&self, offset: usize, size: TerminalSize) {
        self.record(offset, size.into());
    }

    pub(super) fn clear(&self, offset: usize) {
        self.record(
            offset,
            Geometry {
                columns: 0,
                rows: 0,
                cell_width: 0,
                cell_height: 0,
            },
        );
    }

    fn record(&self, offset: usize, size: Geometry) {
        if self.header().invalid.load(Ordering::Acquire) {
            return;
        }
        let index = self.header().changes.load(Ordering::Relaxed);
        if index == MAX_CHANGES {
            self.invalidate();
            return;
        }
        // SAFETY: only the renderer writes events while the daemon is active.
        unsafe { self.events().add(index).write(Event { offset, size }) };
        self.header().changes.store(index + 1, Ordering::Release);
    }

    /// Only called before the successor starts reading, with the holder
    /// parked on the adoption connection.
    pub(super) fn replay(
        &self,
        terminal: &mut Terminal<'_>,
    ) -> Result<(usize, TerminalSize, Vec<u8>), String> {
        let length = self.available().ok_or("terminal history is unavailable")?;
        let parsed = self.header().parsed.load(Ordering::Acquire);
        if parsed > length {
            return Err("invalid terminal history parse offset".into());
        }
        let changes = self.header().changes.load(Ordering::Acquire);
        if changes > MAX_CHANGES {
            return Err("invalid terminal history change count".into());
        }
        // SAFETY: no writer can use the journal while replay is being prepared.
        let (initial, events, bytes) = unsafe {
            (
                ptr::addr_of!((*self.mapping.as_ptr()).size).read(),
                std::slice::from_raw_parts(self.events(), changes),
                std::slice::from_raw_parts(self.bytes(), length),
            )
        };
        let (bytes, unread) = bytes.split_at(parsed);
        let mut size = initial.into();
        let resize = |terminal: &mut Terminal<'_>, size: TerminalSize| {
            terminal
                .resize(
                    size.columns,
                    size.rows,
                    size.cell_width_px,
                    size.cell_height_px,
                )
                .map_err(|error| format!("resize recovered terminal: {error}"))
        };
        resize(terminal, size)?;
        let mut from = 0;
        for event in events {
            let batch = bytes
                .get(from..event.offset)
                .ok_or("invalid terminal history offset")?;
            terminal.vt_write(batch);
            if event.size.columns == 0 {
                terminal.vt_write(b"\x1b[3J");
            } else {
                size = event.size.into();
                resize(terminal, size)?;
            }
            from = event.offset;
        }
        terminal.vt_write(&bytes[from..]);
        Ok((parsed, size, unread.to_vec()))
    }
}

impl Drop for History {
    fn drop(&mut self) {
        // SAFETY: this mapping was established by Self::map and is still live.
        unsafe { libc::munmap(self.mapping.as_ptr().cast(), size_of::<Mapping>()) };
    }
}

#[cfg(target_os = "linux")]
fn size_seals() -> libc::c_int {
    libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use ghostty_vt::{
        TerminalOptions,
        screen::Screen,
        terminal::{Mode, Point, PointCoordinate},
    };
    use std::io::Write;

    fn size() -> PtySize {
        PtySize {
            rows: 4,
            cols: 20,
            pixel_width: 200,
            pixel_height: 80,
        }
    }

    fn terminal() -> Terminal<'static> {
        Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            max_scrollback: 16_384,
        })
        .unwrap()
    }

    #[track_caller]
    fn glyph(terminal: &Terminal<'_>, x: u16, y: u32) -> char {
        let cell = terminal
            .grid_ref(Point::Active(PointCoordinate { x, y }))
            .unwrap();
        let mut buf = [' '; 4];
        assert_eq!(cell.graphemes(&mut buf).unwrap(), 1);
        buf[0]
    }

    #[test]
    fn reload_preserves_resize_mode_and_parser_state_across_both_output_seams() {
        let holder = History::create(size()).unwrap();
        let daemon = History::open(holder.file.as_fd().try_clone_to_owned().unwrap()).unwrap();
        let (read, mut write) = io::pipe().unwrap();
        let read = File::from(OwnedFd::from(read));
        let primary = b"primary";
        write.write_all(primary).unwrap();
        assert!(
            matches!(daemon.read(&read, 4096).unwrap().unwrap(), PtyMessage::Bytes(bytes) if bytes == primary)
        );
        daemon.consumed(primary.len());
        daemon.resize(
            primary.len(),
            TerminalSize {
                columns: 24,
                rows: 6,
                cell_width_px: 10,
                cell_height_px: 20,
            },
        );
        // A 1049 set command is incomplete at the crash, and the UTF-8
        // character on the alternate screen is incomplete at adoption.
        let prefix = b"\x1b[?10";
        write.write_all(prefix).unwrap();
        assert!(
            matches!(daemon.read(&read, 4096).unwrap().unwrap(), PtyMessage::Bytes(bytes) if bytes == prefix)
        );
        daemon.consumed(primary.len() + prefix.len());

        let queued = b"49";
        write.write_all(queued).unwrap();
        assert!(
            matches!(daemon.read(&read, 4096).unwrap().unwrap(), PtyMessage::Bytes(bytes) if bytes == queued)
        );
        drop(daemon);

        let detached = b"h\x1b[H\x1b[?2004h\xe7\x95";
        let successor = History::open(holder.fd().try_clone_to_owned().unwrap()).unwrap();
        let mut parser = terminal();
        let (parsed, _, unread) = successor.replay(&mut parser).unwrap();
        assert_eq!(parsed, primary.len() + prefix.len());
        assert_eq!(unread, queued);
        assert_eq!((parser.cols().unwrap(), parser.rows().unwrap()), (24, 6));
        assert_eq!(parser.active_screen().unwrap(), Screen::Primary);
        let offset = holder.commit_detached(detached).unwrap();
        holder.rollback_detached(offset);
        assert_eq!(holder.available(), Some(offset));
        holder.commit_detached(detached).unwrap();
        parser.vt_write(&unread);
        parser.vt_write(detached);
        successor.consumed(offset + detached.len());
        assert_eq!(parser.active_screen().unwrap(), Screen::Alternate);
        assert!(parser.mode(Mode::BRACKETED_PASTE).unwrap());

        let live = b"\x8c";
        write.write_all(live).unwrap();
        let PtyMessage::Bytes(bytes) = successor.read(&read, 4096).unwrap().unwrap() else {
            panic!("expected live bytes");
        };
        parser.vt_write(&bytes);
        successor.consumed(offset + detached.len() + bytes.len());
        assert_eq!(glyph(&parser, 0, 0), '界');
        assert_eq!(parser.cursor_x().unwrap(), 2);
        drop(successor);

        let mut parser = terminal();
        holder.replay(&mut parser).unwrap();
        assert_eq!(glyph(&parser, 0, 0), '界');
        assert_eq!(parser.cursor_x().unwrap(), 2);
        parser.vt_write(b"\x1b[?1049l");
        assert_eq!(parser.active_screen().unwrap(), Screen::Primary);
        assert_eq!(glyph(&parser, 0, 0), 'p');
        assert_eq!(parser.cursor_x().unwrap(), 7);
    }

    #[test]
    fn an_interrupted_read_or_exhausted_budget_refuses_a_partial_history() {
        let history = History::create(size()).unwrap();
        history.header().reading.store(true, Ordering::Release);
        assert!(history.available().is_none());
        assert!(history.replay(&mut terminal()).is_err());
        history.reset(
            TerminalSize {
                columns: 20,
                rows: 4,
                cell_width_px: 10,
                cell_height_px: 20,
            },
            &[],
        );
        for _ in 0..=MAX_CHANGES {
            history.clear(0);
        }
        assert!(history.available().is_none());
        history.reset(
            TerminalSize {
                columns: 20,
                rows: 4,
                cell_width_px: 10,
                cell_height_px: 20,
            },
            &vec![b'x'; CAPACITY],
        );
        assert_eq!(history.commit_detached(b"overflow"), Some(CAPACITY));
        assert!(history.available().is_none());
    }
}
