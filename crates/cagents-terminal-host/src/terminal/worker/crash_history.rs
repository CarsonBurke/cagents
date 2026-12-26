//! A shared PTY history with a known emulator starting state. The holder
//! keeps the mapping alive across daemon crashes.
//!
//! The reader copies every PTY read into a byte ring and counts what it has
//! written. The renderer owns everything else: the parsed offset, the
//! changes it makes outside the PTY stream, and baselines. A baseline is the
//! emulator's screen formatted at a parsed offset where the parser was idle.
//! Replay draws the current baseline, then the ring from that offset. The
//! renderer publishes a fresh baseline after each interval of output, so the
//! ring only has to hold the output since the last one.

use std::{
    fs::File,
    io::{self, Read},
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    ptr::{self, NonNull},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use ghostty_vt::Terminal;
use portable_pty::PtySize;

use super::{PtyMessage, TerminalSize, carry, transcript::Printed};

/// PTY output since the current baseline.
const RING: usize = 1 << 20;
/// Large enough for a carried screen. A checkpoint rarely uses much more than
/// `CHECKPOINT_SCROLLBACK` of it, so most of its pages are touched only after
/// a planned carry.
const BASELINE: usize = 1 << 20;
const MAX_CHANGES: usize = 512;
/// The newest scrollback a checkpoint keeps, and how much parsed output
/// earns another one. Formatting runs about seven times slower per byte than
/// parsing, so a 128 KiB screen every 512 KiB costs under a quarter of the
/// parse work, about 4 ms on fw16 at a time when no output is waiting.
const CHECKPOINT_SCROLLBACK: usize = 128 << 10;
const CHECKPOINT_INTERVAL: usize = 512 << 10;
/// A checkpoint taken while the reader is further ahead than this could not
/// last until the next one before the ring overwrote its start.
const CHECKPOINT_MAX_LAG: usize = RING - CHECKPOINT_INTERVAL;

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

/// Offsets count PTY bytes since the holder last reset the history.
#[repr(C)]
struct Header {
    written: AtomicUsize,
    parsed: AtomicUsize,
    current: AtomicUsize,
    reading: AtomicBool,
    invalid: AtomicBool,
}

#[repr(C)]
struct Baseline {
    /// The PTY offset the screen was formatted at.
    origin: usize,
    length: usize,
    size: Geometry,
    changes: AtomicUsize,
    events: [Event; MAX_CHANGES],
    bytes: [u8; BASELINE],
}

#[repr(C)]
struct Mapping {
    header: Header,
    baselines: [Baseline; 2],
    ring: [u8; RING],
}

pub(super) struct History {
    file: File,
    mapping: NonNull<Mapping>,
}

// SAFETY: The reader has exclusive write access to the ring and the written
// offset. The renderer has exclusive write access to the parsed offset and
// the baselines, and it writes a baseline only while the other one is
// current. The holder and a successor take over both only while no daemon is
// reading, the successor before activation while the holder waits for
// CommitAdoption. Atomics publish lengths and the current baseline so a
// process dying mid-write cannot expose an incomplete entry.
unsafe impl Send for History {}
// SAFETY: The same ownership rules apply to borrows across threads.
unsafe impl Sync for History {}

/// What a detached commit replaced, so a failed handover can restore it.
pub(super) struct Detached {
    written: usize,
    end: usize,
    invalid: bool,
}

impl History {
    pub(super) const MAX_SCREEN_ENCODING: usize = BASELINE.div_ceil(3) * 4;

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
        file.set_len(expected_file_len()?)?;
        let history = Self::map(file)?;
        history.reset(initial_terminal_size(size), &[]);
        // SAFETY: the fd is live. Seal the size before lending it to a peer.
        if unsafe { libc::fcntl(history.file.as_raw_fd(), libc::F_ADD_SEALS, size_seals()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(history)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn create(size: PtySize) -> io::Result<Self> {
        use std::{
            collections::hash_map::RandomState, ffi::CString, hash::BuildHasher, os::fd::FromRawFd,
            sync::atomic::AtomicU64,
        };

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id() & 0xFFFFF;
        let mut fd = None;
        for attempt in 0..64_u64 {
            let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let nonce = RandomState::new().hash_one((pid, seq, attempt));
            // macOS PSHMNAMLEN is 31 bytes; "/cgh" + 5 hex + 16 hex is 25 bytes.
            let name = CString::new(format!("/cgh{pid:05x}{nonce:016x}"))
                .expect("hex shm name contains no interior NUL");
            // SAFETY: `name` is a valid NUL-terminated string. `shm_open` is
            // variadic on macOS and C promotes `mode_t` (u16) to `c_uint`.
            let raw = unsafe {
                libc::shm_open(
                    name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                    0o600 as libc::c_uint,
                )
            };
            if raw >= 0 {
                // SAFETY: `raw` is a newly created file descriptor we own.
                let owned = unsafe { OwnedFd::from_raw_fd(raw) };
                // Unlink immediately so the RAM-backed object is reclaimed as
                // soon as the holder and adopting daemons close their fds.
                // SAFETY: `name` is the valid NUL-terminated name just created.
                let _ = unsafe { libc::shm_unlink(name.as_ptr()) };
                fd = Some(owned);
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(error);
            }
        }
        let fd = fd.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique POSIX shared memory name",
            )
        })?;
        // SAFETY: `fd` is a live descriptor we own; mark it close-on-exec
        // before it can cross any child spawn.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = File::from(fd);
        file.set_len(expected_file_len()?)?;
        let history = Self::map(file)?;
        history.reset(initial_terminal_size(size), &[]);
        Ok(history)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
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
        #[cfg(target_os = "macos")]
        verify_posix_shm(&fd)?;
        let file = File::from(fd);
        if file.metadata()?.len() != expected_file_len()? {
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

    fn ring(&self) -> *mut u8 {
        // SAFETY: taking the address does not access any bytes.
        unsafe { ptr::addr_of_mut!((*self.mapping.as_ptr()).ring).cast() }
    }

    fn baseline(&self, index: usize) -> *mut Baseline {
        // SAFETY: taking the address does not access the baseline.
        unsafe { ptr::addr_of_mut!((*self.mapping.as_ptr()).baselines[index & 1]) }
    }

    fn current(&self) -> *mut Baseline {
        self.baseline(self.header().current.load(Ordering::Acquire))
    }

    fn changes(&self, baseline: *mut Baseline) -> &AtomicUsize {
        // SAFETY: the zero-filled counter is a valid atomic.
        unsafe { &*ptr::addr_of!((*baseline).changes) }
    }

    fn origin(&self) -> usize {
        // SAFETY: only the renderer or a sole adopter writes the current
        // baseline's origin, and neither does so concurrently with this read.
        unsafe { ptr::addr_of!((*self.current()).origin).read() }
    }

    /// The offset the replay would end at, when the current baseline and
    /// every byte since it are intact.
    pub(super) fn available(&self) -> Option<usize> {
        let header = self.header();
        if header.reading.load(Ordering::Acquire) || header.invalid.load(Ordering::Acquire) {
            return None;
        }
        let written = header.written.load(Ordering::Acquire);
        let origin = self.origin();
        (origin <= written && written - origin <= RING).then_some(written)
    }

    pub(super) fn written(&self) -> usize {
        self.header().written.load(Ordering::Acquire)
    }

    pub(super) fn invalidate(&self) {
        self.header().invalid.store(true, Ordering::Release);
    }

    /// Called only by the holder with neither daemon reading the PTY.
    pub(super) fn reset(&self, size: TerminalSize, screen: &[u8]) {
        self.invalidate();
        if screen.len() > BASELINE {
            return;
        }
        // SAFETY: the holder has exclusive use of the mapping.
        unsafe { self.write_baseline(0, 0, size, screen) };
        let header = self.header();
        header.current.store(0, Ordering::Relaxed);
        header.reading.store(false, Ordering::Relaxed);
        header.parsed.store(0, Ordering::Relaxed);
        header.written.store(0, Ordering::Relaxed);
        header.invalid.store(false, Ordering::Release);
    }

    /// Start counting again from the adopter's empty parser. Called only by
    /// an adopter that cannot replay, before it activates. The history stays
    /// invalid until the adopter publishes a checkpoint.
    pub(super) fn rebase(&self) {
        let header = self.header();
        header.invalid.store(true, Ordering::Release);
        // SAFETY: with no reader, the adopter has exclusive use of the mapping.
        unsafe {
            let current = self.current();
            ptr::addr_of_mut!((*current).origin).write(0);
            ptr::addr_of_mut!((*current).length).write(0);
        }
        self.changes(self.current()).store(0, Ordering::Relaxed);
        header.reading.store(false, Ordering::Relaxed);
        header.parsed.store(0, Ordering::Relaxed);
        header.written.store(0, Ordering::Release);
    }

    /// # Safety
    ///
    /// The caller must be the only writer of `index`, which is not current
    /// unless no daemon is reading.
    unsafe fn write_baseline(
        &self,
        index: usize,
        origin: usize,
        size: TerminalSize,
        screen: &[u8],
    ) {
        let baseline = self.baseline(index);
        // SAFETY: guaranteed by the caller; `screen` fits the baseline.
        unsafe {
            ptr::addr_of_mut!((*baseline).origin).write(origin);
            ptr::addr_of_mut!((*baseline).length).write(screen.len());
            ptr::addr_of_mut!((*baseline).size).write(size.into());
            ptr::copy_nonoverlapping(
                screen.as_ptr(),
                ptr::addr_of_mut!((*baseline).bytes).cast::<u8>(),
                screen.len(),
            );
        }
        self.changes(baseline).store(0, Ordering::Relaxed);
    }

    /// Fold the detached output into history before allowing live reads.
    pub(super) fn commit_detached(&self, bytes: &[u8]) -> Detached {
        let header = self.header();
        let written = header.written.load(Ordering::Acquire);
        // SAFETY: neither daemon has access to the ring until commit.
        unsafe { self.write_ring(written, bytes) };
        let end = written + bytes.len();
        header.written.store(end, Ordering::Release);
        Detached {
            written,
            end,
            invalid: header.invalid.load(Ordering::Acquire),
        }
    }

    pub(super) fn rollback_detached(&self, detached: Detached) {
        self.header()
            .written
            .store(detached.written, Ordering::Release);
        // The commit overwrote the ring's oldest bytes. They are needed when
        // they come after the current baseline.
        if detached.invalid || detached.end - self.origin().min(detached.end) > RING {
            self.invalidate();
        }
    }

    /// # Safety
    ///
    /// The caller must have exclusive write access to the ring.
    unsafe fn write_ring(&self, offset: usize, bytes: &[u8]) {
        let skip = bytes.len().saturating_sub(RING);
        let (mut offset, mut bytes) = (offset + skip, &bytes[skip..]);
        while !bytes.is_empty() {
            let start = offset % RING;
            let count = bytes.len().min(RING - start);
            // SAFETY: start + count is within the ring.
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), self.ring().add(start), count) };
            offset += count;
            bytes = &bytes[count..];
        }
    }

    /// The ring's bytes from `from` to `to`, which must be at most a ring
    /// apart, in order.
    fn ring_slices(&self, from: usize, to: usize) -> [&[u8]; 2] {
        let start = from % RING;
        let length = to - from;
        let first = length.min(RING - start);
        // SAFETY: both ranges are within the ring, and only a writer that has
        // already been ruled out could change them.
        unsafe {
            [
                std::slice::from_raw_parts(self.ring().add(start), first),
                std::slice::from_raw_parts(self.ring(), length - first),
            ]
        }
    }

    /// Read straight into shared memory, then make the usual inbox copy. If
    /// SIGKILL interrupts the read/commit pair, the holder cannot know if
    /// the kernel consumed the bytes, so that history cannot be replayed.
    /// A read wraps to overwrite the oldest bytes; once those are needed,
    /// replay waits for the next baseline.
    pub(super) fn read(&self, mut file: &File, max: usize) -> io::Result<PtyMessage> {
        let header = self.header();
        let written = header.written.load(Ordering::Relaxed);
        let start = written % RING;
        let room = (RING - start).min(max);
        header.reading.store(true, Ordering::Release);
        // SAFETY: this sole reader owns the ring and no one else reads the
        // bytes being replaced before `reading` clears.
        let buffer = unsafe { std::slice::from_raw_parts_mut(self.ring().add(start), room) };
        let result = file.read(buffer);
        if let Ok(read) = result {
            header.written.store(written + read, Ordering::Release);
        }
        header.reading.store(false, Ordering::Release);
        result.map(|read| {
            if read == 0 {
                PtyMessage::Eof
            } else {
                PtyMessage::Bytes(buffer[..read].to_vec())
            }
        })
    }

    fn record(&self, offset: usize, size: Geometry) {
        if self.header().invalid.load(Ordering::Acquire) {
            return;
        }
        let current = self.current();
        let changes = self.changes(current);
        let index = changes.load(Ordering::Relaxed);
        if index == MAX_CHANGES {
            self.invalidate();
            return;
        }
        // SAFETY: only the renderer writes the current baseline's events.
        unsafe {
            ptr::addr_of_mut!((*current).events)
                .cast::<Event>()
                .add(index)
                .write(Event { offset, size })
        };
        changes.store(index + 1, Ordering::Release);
    }

    /// Make the screen formatted at `offset` the replay's starting point.
    /// Called only by the renderer.
    fn publish(&self, offset: usize, size: TerminalSize, screen: &[u8]) {
        debug_assert!(screen.len() <= BASELINE);
        let next = self.header().current.load(Ordering::Relaxed) ^ 1;
        // SAFETY: the renderer is the only writer of baselines, and replay
        // reads only the current one.
        unsafe { self.write_baseline(next, offset, size, screen) };
        self.header().current.store(next, Ordering::Release);
        self.header().invalid.store(false, Ordering::Release);
    }

    /// Only called before the successor starts reading, with the holder
    /// parked on the adoption connection. Returns the offset parsed, the
    /// size the parser ended at, and the bytes read but not yet parsed.
    fn replay(
        &self,
        terminal: &mut Terminal<'_>,
    ) -> Result<(usize, TerminalSize, Vec<u8>), String> {
        let written = self.available().ok_or("terminal history is unavailable")?;
        let parsed = self.header().parsed.load(Ordering::Acquire);
        let current = self.current();
        let changes = self.changes(current).load(Ordering::Acquire);
        // SAFETY: no writer can use the history while replay is being prepared.
        let (origin, length, initial) = unsafe {
            (
                ptr::addr_of!((*current).origin).read(),
                ptr::addr_of!((*current).length).read(),
                ptr::addr_of!((*current).size).read(),
            )
        };
        if !(origin..=written).contains(&parsed) {
            return Err("invalid terminal history parse offset".into());
        }
        if changes > MAX_CHANGES || length > BASELINE {
            return Err("invalid terminal history baseline".into());
        }
        // SAFETY: as above, and both lengths are within their arrays.
        let (events, screen) = unsafe {
            (
                std::slice::from_raw_parts(
                    ptr::addr_of!((*current).events).cast::<Event>(),
                    changes,
                ),
                std::slice::from_raw_parts(ptr::addr_of!((*current).bytes).cast::<u8>(), length),
            )
        };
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
        terminal.vt_write(screen);
        let write = |terminal: &mut Terminal<'_>, from, to| {
            for bytes in self.ring_slices(from, to) {
                terminal.vt_write(bytes);
            }
        };
        let mut from = origin;
        for event in events {
            if !(from..=parsed).contains(&event.offset) {
                return Err("invalid terminal history offset".into());
            }
            write(terminal, from, event.offset);
            if event.size.columns == 0 {
                terminal.vt_write(b"\x1b[3J");
            } else {
                size = event.size.into();
                resize(terminal, size)?;
            }
            from = event.offset;
        }
        write(terminal, from, parsed);
        Ok((parsed, size, self.ring_slices(parsed, written).concat()))
    }
}

impl Drop for History {
    fn drop(&mut self) {
        // SAFETY: this mapping was established by Self::map and is still live.
        unsafe { libc::munmap(self.mapping.as_ptr().cast(), size_of::<Mapping>()) };
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn initial_terminal_size(size: PtySize) -> TerminalSize {
    TerminalSize {
        columns: size.cols.max(1),
        rows: size.rows.max(1),
        cell_width_px: u32::from((size.pixel_width / size.cols.max(1)).max(1)),
        cell_height_px: u32::from((size.pixel_height / size.rows.max(1)).max(1)),
    }
}

fn expected_file_len() -> io::Result<u64> {
    let size = size_of::<Mapping>();
    #[cfg(target_os = "macos")]
    {
        // XNU rounds POSIX shared memory objects up to the system page size
        // during ftruncate and fixes their size afterwards.
        // SAFETY: sysconf(_SC_PAGESIZE) takes no pointers.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page = usize::try_from(page)
            .ok()
            .filter(|&page| page > 0)
            .ok_or_else(|| io::Error::other("invalid system page size"))?;
        let rounded = size
            .checked_next_multiple_of(page)
            .ok_or_else(|| io::Error::other("terminal history mapping size overflow"))?;
        u64::try_from(rounded)
            .map_err(|_| io::Error::other("terminal history mapping size overflow"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        u64::try_from(size).map_err(|_| io::Error::other("terminal history mapping size overflow"))
    }
}

#[cfg(target_os = "macos")]
fn verify_posix_shm(fd: &OwnedFd) -> io::Result<()> {
    // `PROC_PIDFDPSHMINFO` (4) and `PROX_FDTYPE_PSHM` (4) from `<sys/proc_info.h>`.
    // XNU rejects non-`DTYPE_PSXSHM` descriptors with `EBADF` (`written == 0`);
    // a sized POSIX shared memory object cannot be resized after `ftruncate`.
    const PROC_PIDFDPSHMINFO: libc::c_int = 4;
    const PROX_FDTYPE_PSHM: i32 = 4;

    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: i64,
        fi_type: i32,
        fi_guardflags: u32,
    }

    #[repr(C)]
    struct PshmFdInfo {
        pfi: ProcFileInfo,
        // `struct pshm_info` is 1168 bytes (`vinfo_stat` + `u64` + `MAXPATHLEN`);
        // leave ample room for the kernel struct while validating `pfi.fi_type`.
        rest: [u8; 4096],
    }

    // SAFETY: all-zero bytes are valid for this plain C buffer.
    let mut info: PshmFdInfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<PshmFdInfo>()).expect("buffer fits c_int");
    // SAFETY: `info` is writable for `size` bytes and `fd` is live.
    let written = unsafe {
        libc::proc_pidfdinfo(
            std::process::id() as libc::c_int,
            fd.as_raw_fd(),
            PROC_PIDFDPSHMINFO,
            (&raw mut info).cast(),
            size,
        )
    };
    if written < size_of::<ProcFileInfo>() as libc::c_int || info.pfi.fi_type != PROX_FDTYPE_PSHM {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn size_seals() -> libc::c_int {
    libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL
}

/// The renderer's side of a history: what it has parsed.
pub(super) struct Recorder {
    history: Arc<History>,
    offset: usize,
    /// A failed checkpoint waits for this offset before formatting again.
    retry_at: usize,
}

impl Recorder {
    pub(super) fn new(history: Arc<History>, offset: usize) -> Self {
        history.header().parsed.store(offset, Ordering::Release);
        Self {
            history,
            offset,
            retry_at: 0,
        }
    }

    /// Replay the history into `terminal`, then record from where it ends.
    pub(super) fn replay(
        history: Arc<History>,
        terminal: &mut Terminal<'_>,
    ) -> Result<(Self, TerminalSize, Vec<u8>), String> {
        let (offset, size, unread) = history.replay(terminal)?;
        Ok((
            Self {
                history,
                offset,
                retry_at: 0,
            },
            size,
            unread,
        ))
    }

    pub(super) fn history(&self) -> &Arc<History> {
        &self.history
    }

    /// What the terminal printed before this, as far back as the ring goes.
    /// Called only before the reader starts.
    pub(super) fn printed(&self) -> Printed {
        let from = self.history.written().saturating_sub(RING);
        Printed {
            bytes: self
                .history
                .ring_slices(from.min(self.offset), self.offset)
                .concat(),
            cut: from > 0,
        }
    }

    /// Note that the parser has consumed `bytes`.
    pub(super) fn parsed(&mut self, bytes: &[u8]) {
        self.offset += bytes.len();
        self.history
            .header()
            .parsed
            .store(self.offset, Ordering::Release);
    }

    pub(super) fn resize(&self, size: TerminalSize) {
        self.history.record(self.offset, size.into());
    }

    pub(super) fn clear(&self) {
        self.history.record(
            self.offset,
            Geometry {
                columns: 0,
                rows: 0,
                cell_width: 0,
                cell_height: 0,
            },
        );
    }

    pub(super) fn invalidate(&self) {
        self.history.invalidate();
    }

    fn can_checkpoint(terminal: &Terminal<'_>, size: TerminalSize) -> bool {
        matches!(terminal.at_ground(), Ok(true))
            && !terminal.has_failed_resize()
            && terminal.cols().ok() == Some(size.columns)
            && terminal.rows().ok() == Some(size.rows)
    }

    /// Publish a fresh baseline right before `CommitAdoption` folds
    /// `detached_len` bytes into the ring, bypassing `CHECKPOINT_INTERVAL`
    /// and `CHECKPOINT_MAX_LAG` while keeping the emulator safety guards.
    pub(super) fn checkpoint_for_adoption(
        &mut self,
        terminal: &Terminal<'_>,
        size: TerminalSize,
        detached_len: usize,
    ) {
        let history = &*self.history;
        let invalid = history.header().invalid.load(Ordering::Acquire);
        let origin = history.origin();
        let would_overflow = self.offset > origin
            && history
                .written()
                .saturating_sub(origin)
                .saturating_add(detached_len)
                > RING;
        if (!invalid && !would_overflow) || !Self::can_checkpoint(terminal, size) {
            return;
        }
        match carry::checkpoint(terminal, CHECKPOINT_SCROLLBACK, BASELINE) {
            Ok(screen) => {
                history.publish(self.offset, size, &screen);
                self.retry_at = 0;
            }
            Err(error) => {
                tracing::debug!(%error, "adoption terminal history checkpoint was skipped");
                self.retry_at = self.offset + CHECKPOINT_INTERVAL;
            }
        }
    }

    /// Publish a new baseline once enough output has passed since the last
    /// one, once the changes to replay on it fill half their table, or once
    /// something invalidated it. Waits for the parser to be between
    /// sequences, when a replay has nothing to resume.
    pub(super) fn checkpoint(&mut self, terminal: &Terminal<'_>, size: TerminalSize) {
        let history = &*self.history;
        let due = history.header().invalid.load(Ordering::Acquire)
            || self.offset.saturating_sub(history.origin()) >= CHECKPOINT_INTERVAL
            || history.changes(history.current()).load(Ordering::Relaxed) >= MAX_CHANGES / 2;
        if !due
            || self.offset < self.retry_at
            || history.written().saturating_sub(self.offset) > CHECKPOINT_MAX_LAG
            || !Self::can_checkpoint(terminal, size)
        {
            return;
        }
        let started = std::time::Instant::now();
        match carry::checkpoint(terminal, CHECKPOINT_SCROLLBACK, BASELINE) {
            Ok(screen) => {
                history.publish(self.offset, size, &screen);
                let elapsed_us = started.elapsed().as_micros();
                let bytes = screen.len();
                tracing::debug!(elapsed_us, bytes, "terminal history checkpoint was taken");
            }
            Err(error) => {
                tracing::debug!(%error, "terminal history checkpoint was skipped");
                self.retry_at = self.offset + CHECKPOINT_INTERVAL;
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
