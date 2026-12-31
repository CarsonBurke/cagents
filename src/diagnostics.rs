//! Private, bounded production evidence. Free-form application data cannot be
//! passed to this API: messages, errors, payloads and paths stay outside records.
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[cfg(feature = "host")]
mod daemon_trace;
#[cfg(feature = "host")]
pub use daemon_trace::install as install_daemon_tracing;
#[cfg(feature = "host")]
#[doc(hidden)]
pub use daemon_trace::{record_left_running, record_lock_stall};
mod adoption;
#[cfg(feature = "host")]
pub use adoption::record_update_failures;
pub use adoption::{AdoptionFailure, AdoptionProblem, AdoptionStep};
mod chat_send;
pub use chat_send::ChatSendRefusal;
#[cfg(feature = "ui")]
pub use chat_send::start_writer as start_chat_send_writer;
#[cfg(feature = "ui")]
pub mod ui_trace_log;

pub const SCHEMA_VERSION: u16 = 1;
const GENERATIONS: usize = 5;
const FILE_BYTES: u64 = 2 * 1024 * 1024;
const RECORD_BYTES: usize = 1024;
const RECENT_RECORDS: usize = 256;
/// How many distinct storage refusals the human report lists per product.
const REPORTED_REFUSALS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Product {
    Ui,
    Daemon,
    Editor,
}
impl Product {
    fn filename(self, generation: usize) -> String {
        format!("{}.{generation}.jsonl", self.name())
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Ui => "cagents-ui",
            Self::Daemon => "cagentsd",
            Self::Editor => "ceditor",
        }
    }
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "cagents-ui" => Some(Self::Ui),
            "cagentsd" => Some(Self::Daemon),
            "ceditor" | "ceditor-development" => Some(Self::Editor),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Busy,
    ReadOnly,
    DiskFull,
    PermissionDenied,
    StorageUnavailable,
    Corrupt,
    Conflict,
    Serialization,
    InvalidData,
    Io,
    Database,
    Unknown,
}

/// What a write storage refused by construction would have saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusedWrite {
    /// The window's layout and panes.
    Workspace,
    /// The latest changes to one open pane.
    Pane,
    /// The fresh identity of a relaunched terminal.
    RelaunchedTerminal,
    /// A new conversation started in a chat pane.
    NewConversation,
    Project,
    Worktree,
    /// A reviewed repair of which pane owns a terminal.
    TerminalRepair,
    /// The read-only copy of a chat kept when its pane moves on.
    RetainedChatCopy,
    /// A chat pane's move to a recovered or upgraded conversation.
    ConversationRecovery,
}

impl RefusedWrite {
    fn label(self) -> &'static str {
        match self {
            Self::Workspace => "the window's layout and panes",
            Self::Pane => "the latest changes to pane",
            Self::RelaunchedTerminal => "the relaunched terminal in pane",
            Self::NewConversation => "the new conversation in pane",
            Self::Project => "project",
            Self::Worktree => "worktree",
            Self::TerminalRepair => "the terminal ownership repair of pane",
            Self::RetainedChatCopy => "the retained chat copy",
            Self::ConversationRecovery => "the conversation recovery in pane",
        }
    }
}

/// The rule storage refused a write for, such as `chat card … changed
/// conversation identity (identity)`.
///
/// It is text written into cagents or its database schema - never the write's
/// content - and is bounded: longer text is cut at `CHECK_BYTES`, and a record
/// read back with more, or with control characters, is invalid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Check(String);

const CHECK_BYTES: usize = 160;

impl Check {
    /// The window store names the rule without including persisted content.
    pub fn new(rule: &str) -> Self {
        Self(bounded(rule))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Check {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if is_bounded(&text) {
            Ok(Self(text))
        } else {
            Err("invalid refusal check")
        }
    }
}

impl std::fmt::Display for Check {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<Check> for String {
    fn from(check: Check) -> Self {
        check.0
    }
}

/// Text cut at `CHECK_BYTES`, with control characters replaced, so a record
/// holding it fits `RECORD_BYTES` and renders on one line.
fn bounded(text: &str) -> String {
    let mut text = text.replace(char::is_control, " ");
    if text.len() > CHECK_BYTES {
        let mut end = CHECK_BYTES - '…'.len_utf8();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

fn is_bounded(text: &str) -> bool {
    text.len() <= CHECK_BYTES && !text.contains(char::is_control)
}

/// Text compiled into a cagents executable that says where or why it
/// panicked: a source location such as `src/host/work.rs:120:9`, or a panic
/// message the source wrote as a literal. A formatted message can carry the
/// values it was formatted with, which may be prompts, paths or tokens, so it
/// is never kept; its location says which message it was in that version.
///
/// A literal can still name the builder's paths when it was built with
/// `concat!(env!(…))` or `file!()`; such text is the builder's, never the
/// user's content.
///
/// Bounded like [`Check`]; a record read back with more, or with control
/// characters, is invalid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SourceText(String);

impl SourceText {
    /// Where `location` is, relative to its crate's source, so a dependency
    /// compiled from the builder's home directory does not record it.
    fn location(location: &std::panic::Location<'_>) -> Self {
        Self(bounded(&format!(
            "{}:{}:{}",
            source_path(location.file()),
            location.line(),
            location.column()
        )))
    }

    /// The message when the source wrote it as a literal: `panic!("…")`,
    /// `unreachable!("…")` without arguments, and the standard library's own
    /// fixed messages, such as an arithmetic overflow.
    fn literal(payload: &(dyn std::any::Any + Send)) -> Option<Self> {
        payload
            .downcast_ref::<&'static str>()
            .map(|message| Self(bounded(message)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A path within its crate: Cargo's registry and Git checkouts, and the
/// standard library's source, are absolute and name the builder's home.
fn source_path(file: &str) -> &str {
    if !file.starts_with('/') {
        return file;
    }
    // `…/registry/src/INDEX/CRATE-VERSION/src/lib.rs`,
    // `…/git/checkouts/REPOSITORY/REVISION/src/lib.rs` (kept from the
    // repository on) and
    // `/rustc/HASH/library/core/src/…` keep their part from the crate on.
    for (marker, skipped) in [
        ("/registry/src/", 1),
        ("/git/checkouts/", 0),
        ("/rustc/", 1),
    ] {
        if let Some(index) = file.rfind(marker) {
            let mut rest = &file[index + marker.len()..];
            for _ in 0..skipped {
                rest = rest.split_once('/').map_or("", |(_, rest)| rest);
            }
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    // Any other absolute path, such as a path dependency, may sit directly
    // in a home directory, so it keeps only its part from its last `src` on,
    // or its file name.
    file.rfind("/src/")
        .map(|index| &file[index + 1..])
        .or_else(|| file.rsplit_once('/').map(|(_, name)| name))
        .unwrap_or(file)
}

impl TryFrom<String> for SourceText {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if is_bounded(&text) {
            Ok(Self(text))
        } else {
            Err("invalid panic source text")
        }
    }
}

impl From<SourceText> for String {
    fn from(text: SourceText) -> Self {
        text.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceLevel {
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Startup,
    Ready,
    StartupFailed,
    Exit {
        success: bool,
    },
    Panic {
        recovered: bool,
        /// Where it panicked. Absent from records written before it was kept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<SourceText>,
        /// Its message, only when the source wrote it as a literal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<SourceText>,
    },
    DaemonTrace {
        level: TraceLevel,
        at: SourceText,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<SourceText>,
    },
    /// Stopping a chat or closing a terminal left `pid` running because it
    /// may be the daemon or hold another session.
    LeftRunning {
        pid: i32,
        reason: SourceText,
    },
    /// The daemon stopped itself: the hold on `lock` taken at `holder` kept
    /// other work waiting past the limit.
    LockStall {
        lock: SourceText,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<SourceText>,
    },
    PersistenceStarted,
    PersistenceFailed {
        category: Failure,
        exhausted: bool,
    },
    PersistenceRecovered,
    WriterUnavailable,
    FinalFlush {
        complete: bool,
        unsaved: u32,
        refused: u32,
        category: Option<Failure>,
    },
    SettingsFailed {
        category: Failure,
    },
    /// Storage refused a write by construction and set it aside. Recorded
    /// when it first refuses the subject, and again only when it refuses a
    /// newer write of it for a different reason.
    StorageRefused {
        write: RefusedWrite,
        /// The pane, project or worktree, when the write concerns one.
        id: Option<Uuid>,
        check: Check,
    },
    UpdateAdoptionFailed(AdoptionFailure),
    ChatSendRefused {
        card: crate::model::CardId,
        generation: u64,
        reason: ChatSendRefusal,
    },
    ProtocolMismatch,
    EventsSkipped {
        count: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub schema_version: u16,
    pub product: Product,
    pub run: Uuid,
    pub pid: u32,
    pub at_unix_ms: u64,
    pub version: String,
    pub protocol: u16,
    pub event: Event,
}

static SINK: OnceLock<Mutex<Option<Recorder>>> = OnceLock::new();
static FAILED: AtomicBool = AtomicBool::new(false);
static FAILURE_PENDING: AtomicBool = AtomicBool::new(false);
static SKIPPED: AtomicU32 = AtomicU32::new(0);
static BUSY_REPORTED: AtomicBool = AtomicBool::new(false);
static BUSY_PENDING: AtomicBool = AtomicBool::new(false);
pub const GAP_NOTICE: &str =
    "Some private diagnostics were skipped; later ones are still recorded.";

fn skipped(count: u32) {
    let _ = SKIPPED.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
        Some(current.saturating_add(count))
    });
    if !BUSY_REPORTED.swap(true, Ordering::AcqRel) {
        BUSY_PENDING.store(true, Ordering::Release);
        eprintln!("cagents: {GAP_NOTICE}");
    }
}

pub fn take_notice() -> Option<&'static str> {
    if take_failure_notice() {
        Some(FAILURE_NOTICE)
    } else if BUSY_PENDING.swap(false, Ordering::AcqRel) {
        Some(GAP_NOTICE)
    } else {
        None
    }
}

pub const FAILURE_NOTICE: &str =
    "Private diagnostics are unavailable. Failures from this process may not be retained.";

fn fail_sink() {
    if !FAILED.swap(true, Ordering::AcqRel) {
        FAILURE_PENDING.store(true, Ordering::Release);
        // A fixed message, never the sink error (which may contain a path).
        eprintln!("cagents: {FAILURE_NOTICE}");
    }
}

pub fn take_failure_notice() -> bool {
    FAILURE_PENDING.swap(false, Ordering::AcqRel)
}
pub fn local_debug() -> bool {
    std::env::var_os("CAGENTS_LOCAL_DEBUG").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub fn state_path() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
        .ok_or_else(|| io::Error::other("state directory unavailable"))?;
    Ok(base
        .join(crate::instance::storage_name())
        .join("diagnostics"))
}

pub fn initialize(product: Product, version: &'static str) {
    SINK.get_or_init(|| {
        Mutex::new(
            match state_path().and_then(|path| Recorder::open_version(&path, product, version)) {
                Ok(recorder) => Some(recorder),
                Err(_) => {
                    fail_sink();
                    None
                }
            },
        )
    });
}

pub fn record(event: Event) {
    if FAILED.load(Ordering::Acquire) {
        return;
    }
    // Tests and library consumers without a process entrypoint have no sink.
    let Some(sink) = SINK.get() else {
        return;
    };
    let Ok(mut sink) = sink.lock() else {
        fail_sink();
        return;
    };
    append_global(&mut sink, event);
}

/// A panic may interrupt a thread holding the ordinary writer mutex. Never
/// block that thread on its own lock or recursively format its payload: only
/// its location and a literal message are kept, never formatted text.
pub fn record_panic(recovered: bool, panic: &std::panic::PanicHookInfo<'_>) {
    let Some(sink) = SINK.get() else {
        return;
    };
    if FAILED.load(Ordering::Acquire) {
        return;
    }
    match sink.try_lock() {
        Ok(mut sink) => append_global(&mut sink, panic_event(recovered, panic)),
        Err(std::sync::TryLockError::WouldBlock) => skipped(1),
        Err(std::sync::TryLockError::Poisoned(_)) => fail_sink(),
    }
}

fn panic_event(recovered: bool, panic: &std::panic::PanicHookInfo<'_>) -> Event {
    Event::Panic {
        recovered,
        at: panic.location().map(SourceText::location),
        message: SourceText::literal(panic.payload()),
    }
}

fn append_global(sink: &mut Option<Recorder>, event: Event) {
    let Some(recorder) = sink.as_mut() else {
        return;
    };
    let mut pending = SKIPPED.swap(0, Ordering::AcqRel);
    if let Err(error) = recorder.append_with_gap(event, &mut pending) {
        if transient(&error) {
            skipped(pending.saturating_add(1));
        } else {
            *sink = None;
            fail_sink();
        }
    }
}

/// Whether a failed append leaves the storage sound and may succeed later.
///
/// Every append opens the lock and generation files afresh, so a process that
/// briefly runs out of descriptors or memory, or meets a full disk, fails one
/// append without anything being wrong with its storage. Giving up on the
/// sink then would lose the records that matter most - a window's
/// `final_flush` and `exit` come after whatever exhausted it. These count as
/// a gap instead, recorded with the next append that succeeds. Unsafe storage
/// and every other error still end recording for the process.
fn transient(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|error| error.is::<LockBusy>())
        || matches!(
            error.raw_os_error(),
            Some(
                libc::EMFILE
                    | libc::ENFILE
                    | libc::ENOMEM
                    | libc::ENOBUFS
                    | libc::EINTR
                    | libc::EAGAIN
                    | libc::ENOSPC
                    | libc::EDQUOT
                    | libc::EIO
            )
        )
}

#[derive(Debug)]
struct LockBusy;
impl std::fmt::Display for LockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("diagnostic lock busy")
    }
}
impl std::error::Error for LockBusy {}

fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unsafe diagnostic storage")
}
fn c_name(name: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| unsafe_path())
}
fn open_at(parent: &File, name: &std::ffi::OsStr, flags: i32, mode: u32) -> io::Result<File> {
    crate::descriptor::openat(
        parent.as_raw_fd(),
        &c_name(name)?,
        flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        libc::mode_t::try_from(mode).map_err(|_| unsafe_path())?,
    )
    .map(File::from)
}

fn sealed_system_link(name: &std::ffi::OsStr) -> bool {
    let component = Path::new("/").join(name);
    std::fs::symlink_metadata(&component)
        .is_ok_and(|metadata| crate::secure_file::is_sealed_system_link(&component, &metadata))
}

/// Hold every ancestor while descending; a renamed ancestor cannot redirect
/// subsequent operations. Existing shared sticky root directories are allowed
/// for private test/cache roots, but application directories are always 0700.
fn directory(path: &Path, create: bool) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(unsafe_path());
    }
    let mut parent = File::open("/")?;
    // The application directory remains private even when opening a
    // separate stream one level below the ordinary diagnostics log.
    let private_levels = if path.parent().is_some_and(|p| p.ends_with("diagnostics")) {
        3
    } else {
        2
    };
    let parts: Vec<_> = path.components().collect();
    for (index, part) in parts.iter().enumerate().skip(1) {
        let Component::Normal(name) = part else {
            return Err(unsafe_path());
        };
        let child = match open_at(&parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Ok(file) => file,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                let name_c = c_name(name)?;
                let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) };
                if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::last_os_error());
                }
                if result == 0 {
                    parent.sync_all()?;
                }
                open_at(&parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?
            }
            Err(error) if index == 1 && sealed_system_link(name) => {
                // Darwin's `/var` and `/tmp` are fixed links to
                // `private/<name>` on the sealed system volume; descend there.
                let private = open_at(
                    &parent,
                    "private".as_ref(),
                    libc::O_RDONLY | libc::O_DIRECTORY,
                    0,
                )
                .map_err(|_| error)?;
                open_at(&private, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?
            }
            Err(error) => return Err(error),
        };
        let m = child.metadata()?;
        let uid = unsafe { libc::geteuid() };
        let sticky_root = m.uid() == 0 && m.mode() & 0o1000 != 0;
        if !m.is_dir()
            || (m.uid() != uid && m.uid() != 0)
            || (m.mode() & 0o022 != 0 && !sticky_root)
        {
            return Err(unsafe_path());
        }
        if index + private_levels >= parts.len() && (m.uid() != uid || m.mode() & 0o777 != 0o700) {
            return Err(unsafe_path());
        }
        parent = child;
    }
    Ok(parent)
}

fn private_file(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let file = open_at(dir, name.as_ref(), flags | libc::O_NONBLOCK, 0o600)?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o777 != 0o600
        || m.nlink() != 1
    {
        return Err(unsafe_path());
    }
    Ok(file)
}
struct Lock(File);
impl Lock {
    fn acquire(file: File, exclusive: bool) -> io::Result<Self> {
        for _ in 0..10 {
            if unsafe {
                libc::flock(
                    file.as_raw_fd(),
                    (if exclusive {
                        libc::LOCK_EX
                    } else {
                        libc::LOCK_SH
                    }) | libc::LOCK_NB,
                )
            } == 0
            {
                return Ok(Self(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(io::Error::new(io::ErrorKind::WouldBlock, LockBusy))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

struct Recorder {
    dir: File,
    product: Product,
    run: Uuid,
    limit: u64,
    version: &'static str,
    #[cfg(test)]
    data_syncs: usize,
    #[cfg(test)]
    dir_syncs: usize,
}
impl Recorder {
    #[cfg(test)]
    fn open(path: &Path, product: Product) -> io::Result<Self> {
        Self::open_version(path, product, crate::version())
    }
    fn open_version(path: &Path, product: Product, version: &'static str) -> io::Result<Self> {
        if version.len() > 128
            || semver::Version::parse(version).is_err()
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        {
            return Err(unsafe_path());
        }
        Ok(Self {
            dir: directory(path, true)?,
            product,
            run: Uuid::new_v4(),
            limit: FILE_BYTES,
            version,
            #[cfg(test)]
            data_syncs: 0,
            #[cfg(test)]
            dir_syncs: 0,
        })
    }
    #[cfg(test)]
    fn append(&mut self, event: Event) -> io::Result<()> {
        self.append_with_gap(event, &mut 0)
    }
    /// Appends `event` after a gap record for `skipped` earlier events, and
    /// zeroes `skipped` once that gap record is written, so a failure of the
    /// event itself leaves only the event to count again.
    fn append_with_gap(&mut self, event: Event, skipped: &mut u32) -> io::Result<()> {
        let directory = self.dir.metadata()?;
        if directory.uid() != unsafe { libc::geteuid() } || directory.mode() & 0o777 != 0o700 {
            return Err(unsafe_path());
        }
        let lock_name = format!("{}.lock", self.product.name());
        let (lock_file, lock_created) = match private_file(&self.dir, &lock_name, libc::O_RDWR) {
            Ok(file) => (file, false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (
                private_file(&self.dir, &lock_name, libc::O_RDWR | libc::O_CREAT)?,
                true,
            ),
            Err(error) => return Err(error),
        };
        let _lock = Lock::acquire(lock_file, true)?;
        let had_gap = *skipped != 0;
        let mut dir_changed = lock_created;
        if had_gap {
            self.append_locked(Event::EventsSkipped { count: *skipped }, dir_changed, true)?;
            dir_changed = false;
            *skipped = 0;
        }
        self.append_locked(event, dir_changed, had_gap)
    }
    /// Whether `event` must call `sync_data` on a steady-state append where no
    /// directory entry changed and no gap record was prepended. Routine startup
    /// markers and non-fatal daemon trace warnings omit `sync_data`; errors,
    /// failures, panics, lock stalls, persistence, flush, gap and exit records
    /// always sync data before returning.
    fn sync_on_steady_append(event: &Event) -> bool {
        !matches!(
            event,
            Event::Startup
                | Event::Ready
                | Event::DaemonTrace {
                    level: TraceLevel::Warn,
                    ..
                }
        )
    }
    fn append_locked(
        &mut self,
        event: Event,
        mut dir_changed: bool,
        must_sync_data: bool,
    ) -> io::Result<()> {
        let record = Record {
            schema_version: SCHEMA_VERSION,
            product: self.product,
            run: self.run,
            pid: std::process::id(),
            at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
            version: self.version.into(),
            protocol: crate::terminal::ipc::PROTOCOL_VERSION,
            event,
        };
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        if bytes.len() > RECORD_BYTES || bytes.len() as u64 > self.limit {
            return Err(unsafe_path());
        }
        let mut lengths = [0; GENERATIONS];
        for (i, length) in lengths.iter_mut().enumerate() {
            match private_file(&self.dir, &self.product.filename(i), libc::O_RDONLY) {
                Ok(file) => {
                    *length = file.metadata()?.len();
                    if *length > self.limit {
                        return Err(unsafe_path());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let rotated = lengths[0] + bytes.len() as u64 > self.limit;
        if rotated {
            dir_changed = true;
            for i in (0..GENERATIONS).rev() {
                if lengths[i] == 0 {
                    continue;
                }
                let source = CString::new(self.product.filename(i)).unwrap();
                let result = if i == GENERATIONS - 1 {
                    unsafe { libc::unlinkat(self.dir.as_raw_fd(), source.as_ptr(), 0) }
                } else {
                    let dest = CString::new(self.product.filename(i + 1)).unwrap();
                    unsafe {
                        libc::renameat(
                            self.dir.as_raw_fd(),
                            source.as_ptr(),
                            self.dir.as_raw_fd(),
                            dest.as_ptr(),
                        )
                    }
                };
                if result < 0 {
                    // Not transient: by now later generations have moved up,
                    // so a retry would unlink the oldest again, losing one
                    // generation per attempt.
                    return Err(io::Error::other(io::Error::last_os_error()));
                }
            }
        }
        // Never retain an append descriptor across lock acquisition/rotation.
        let gen0 = self.product.filename(0);
        let mut file = if rotated {
            private_file(
                &self.dir,
                &gen0,
                libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
            )?
        } else {
            match private_file(&self.dir, &gen0, libc::O_WRONLY | libc::O_APPEND) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    dir_changed = true;
                    private_file(
                        &self.dir,
                        &gen0,
                        libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
                    )?
                }
                Err(error) => return Err(error),
            }
        };
        let length = file.metadata()?.len();
        if length + bytes.len() as u64 > self.limit {
            return Err(unsafe_path());
        }
        dir_changed |= length == 0;
        if let Err(error) = file.write_all(&bytes) {
            // A torn line makes every later read refuse the file, so a
            // failure counts as transient only once the line is taken back.
            // The product lock excludes every other writer meanwhile.
            return Err(match file.set_len(length) {
                Ok(()) => error,
                Err(_) => unsafe_path(),
            });
        }
        if dir_changed {
            file.sync_data()?;
            #[cfg(test)]
            {
                self.data_syncs += 1;
            }
            self.dir.sync_all()?;
            #[cfg(test)]
            {
                self.dir_syncs += 1;
            }
        } else if must_sync_data || Self::sync_on_steady_append(&record.event) {
            file.sync_data()?;
            #[cfg(test)]
            {
                self.data_syncs += 1;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Unknown,
    Started,
    Ready,
    StartupFailed,
    Panicked,
    Exited,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Persistence {
    Unknown,
    Pending,
    Failed,
    Recovered,
    Complete,
}
#[derive(Debug, Serialize)]
pub struct Observation {
    pub run: Uuid,
    pub pid: u32,
    pub at_unix_ms: u64,
    pub version: String,
    pub protocol: u16,
    pub lifecycle: Lifecycle,
    pub clean_shutdown: Option<bool>,
    pub persistence: Persistence,
    pub final_flush: Option<Event>,
    pub skipped_events: u32,
}
#[derive(Debug, Serialize)]
pub struct ProductReport {
    pub product: Product,
    pub available: bool,
    /// False means malformed, truncated or unsafe storage; health is unknown.
    pub readable: bool,
    pub last_observed: Option<Observation>,
    pub records: Vec<Record>,
}
impl ProductReport {
    fn from_records(product: Product, readable: bool, records: Vec<Record>) -> Self {
        let last_observed = records.last().map(|last| {
            let mut observed = Observation {
                run: last.run,
                pid: last.pid,
                at_unix_ms: last.at_unix_ms,
                version: last.version.clone(),
                protocol: last.protocol,
                lifecycle: Lifecycle::Unknown,
                clean_shutdown: None,
                persistence: Persistence::Unknown,
                final_flush: None,
                skipped_events: 0,
            };
            let mut started = false;
            let mut writer_seen = false;
            let mut settings_failed = false;
            let mut unrecovered_failure = false;
            for record in records.iter().filter(|record| record.run == last.run) {
                match &record.event {
                    Event::Startup => {
                        started = true;
                        observed.lifecycle = Lifecycle::Started;
                        observed.clean_shutdown = None;
                    }
                    Event::Ready => observed.lifecycle = Lifecycle::Ready,
                    Event::StartupFailed => {
                        unrecovered_failure = true;
                        observed.lifecycle = Lifecycle::StartupFailed;
                        observed.clean_shutdown = Some(false);
                    }
                    Event::Panic {
                        recovered: false, ..
                    } => {
                        unrecovered_failure = true;
                        observed.lifecycle = Lifecycle::Panicked;
                        observed.clean_shutdown = Some(false);
                    }
                    Event::Exit { success } => {
                        observed.lifecycle = Lifecycle::Exited;
                        observed.clean_shutdown = Some(*success);
                    }
                    Event::PersistenceStarted => {
                        writer_seen = true;
                        observed.persistence = Persistence::Pending;
                        observed.final_flush = None;
                    }
                    Event::PersistenceFailed { .. } | Event::WriterUnavailable => {
                        writer_seen = true;
                        observed.persistence = Persistence::Failed
                    }
                    Event::PersistenceRecovered => {
                        writer_seen = true;
                        observed.persistence = Persistence::Recovered;
                    }
                    event @ Event::FinalFlush { complete, .. } => {
                        writer_seen = true;
                        observed.persistence = if *complete {
                            Persistence::Complete
                        } else {
                            Persistence::Failed
                        };
                        observed.final_flush = Some(event.clone());
                    }
                    Event::SettingsFailed { .. } => settings_failed = true,
                    Event::EventsSkipped { count } => {
                        observed.skipped_events = observed.skipped_events.saturating_add(*count)
                    }
                    _ => {}
                }
            }
            if observed.clean_shutdown == Some(true) {
                observed.clean_shutdown = if settings_failed
                    || unrecovered_failure
                    || observed.persistence == Persistence::Failed
                {
                    Some(false)
                } else if observed.skipped_events != 0 || !started {
                    None
                } else if writer_seen {
                    match observed.persistence {
                        Persistence::Complete => Some(true),
                        Persistence::Failed => Some(false),
                        _ => None,
                    }
                } else if started {
                    Some(true)
                } else {
                    None
                };
            }
            observed
        });
        Self {
            product,
            available: !records.is_empty(),
            readable,
            last_observed,
            records,
        }
    }
}
#[derive(Debug, Serialize)]
pub struct HolderReport {
    pub terminal: crate::model::TerminalId,
    pub pid: i32,
    pub kind: String,
    pub version: Option<String>,
    pub outdated: bool,
    /// None means the holder changed or procfs could not be inspected.
    pub zombie_children: Option<usize>,
}

fn observe_holders() -> (bool, Vec<HolderReport>) {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let mut readable = true;
    let mut holders = Vec::new();
    for kind in [Kind::Terminal, Kind::Native] {
        match registry::observed(kind) {
            Ok(records) => holders.extend(records.into_iter().map(|record| {
                HolderReport {
                    terminal: record.terminal,
                    pid: record.holder.pid,
                    kind: match kind {
                        Kind::Terminal => "terminal",
                        Kind::Native => "native",
                    }
                    .into(),
                    version: record.build.as_ref().map(|build| build.version.clone()),
                    outdated: record.is_outdated(),
                    zombie_children: record.zombie_children().ok(),
                }
            })),
            Err(_) => readable = false,
        }
    }
    holders.sort_by_key(|holder| holder.pid);
    (readable, holders)
}

#[derive(Debug, Default, Serialize)]
pub struct TranscriptDatabases {
    pub disk: Option<crate::transcript_cache::Usage>,
    pub runtime: Option<crate::transcript_cache::Usage>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u16,
    pub cli_version: &'static str,
    pub cli_protocol: u16,
    pub path: PathBuf,
    pub products: Vec<ProductReport>,
    /// Separate from lifecycle evidence, which must survive chat retry bursts.
    pub chat_send_records: Option<Vec<Record>>,
    /// The version on each record is the daemon that failed its trial.
    pub update_adoption_records: Option<Vec<Record>>,
    /// Original aggregate over the cache directories, including actor journals.
    pub transcript_caches: Option<crate::transcript_cache::Usage>,
    pub transcript_databases: TranscriptDatabases,
    pub holders_readable: bool,
    pub holders: Vec<HolderReport>,
}
impl Report {
    pub fn human(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_millis().min(u64::MAX as u128) as u64);
        self.human_at(now)
    }

    fn human_at(&self, now: u64) -> String {
        let mut lines = vec![format!("cagents {} (protocol {})", self.cli_version, self.cli_protocol),
            format!("Private diagnostics: {}", self.path.display()),
            "Recorded evidence only; sibling versions and health are last observed, not a live check.".into()];
        for (location, usage) in [
            ("disk cache", &self.transcript_databases.disk),
            ("runtime directory", &self.transcript_databases.runtime),
        ] {
            lines.push(match usage {
                Some(usage) => format!(
                    "Transcript databases ({location}): {} ({} bytes)",
                    usage.count, usage.bytes
                ),
                None => format!("Transcript databases ({location}): unavailable"),
            });
        }
        for product in &self.products {
            match &product.last_observed {
                Some(last) => lines.push(format!("{}: last observed {} (protocol {}), {}; lifecycle {}; clean shutdown {}; persistence {}; skipped events {}; run {}", product.product.name(), last.version, last.protocol, relative_time(last.at_unix_ms, now), lifecycle_label(last.lifecycle), match last.clean_shutdown { Some(true) => "yes", Some(false) => "no", None => "unknown" }, persistence_label(last.persistence), last.skipped_events, last.run)),
                None => lines.push(format!("{}: health unknown ({})", product.product.name(), if product.readable { "no retained evidence" } else { "evidence unavailable or invalid" })),
            }
            if let Some(failure) = product.records.iter().rev().find(|record| {
                matches!(
                    record.event,
                    Event::StartupFailed
                        | Event::Panic { .. }
                        | Event::Exit { success: false }
                        | Event::PersistenceFailed { .. }
                        | Event::WriterUnavailable
                        | Event::FinalFlush {
                            complete: false,
                            ..
                        }
                        | Event::SettingsFailed { .. }
                        | Event::ProtocolMismatch
                )
            }) {
                lines.push(format!(
                    "{}: latest retained failure {}, run {}, {} (historical record; may have recovered)",
                    product.product.name(), relative_time(failure.at_unix_ms, now), failure.run, event_label(&failure.event)
                ));
            }
            // The final flush of a window that ends with refused writes counts
            // them, which says nothing about why; each refusal said why.
            let mut refusals: Vec<(&Record, usize)> = Vec::new();
            for record in product.records.iter().rev() {
                if !matches!(record.event, Event::StorageRefused { .. }) {
                    continue;
                }
                match refusals
                    .iter_mut()
                    .find(|(newest, _)| newest.event == record.event)
                {
                    Some((_, count)) => *count += 1,
                    None => refusals.push((record, 1)),
                }
            }
            for (record, count) in refusals.iter().take(REPORTED_REFUSALS) {
                lines.push(format!(
                    "{}: {}, {}, run {}{} (historical record; may have been saved since)",
                    product.product.name(),
                    event_label(&record.event),
                    relative_time(record.at_unix_ms, now),
                    record.run,
                    match count {
                        1 => String::new(),
                        count => format!("; recorded {count} times"),
                    }
                ));
            }
            if refusals.len() > REPORTED_REFUSALS {
                lines.push(format!(
                    "{}: {} earlier storage refusals not listed",
                    product.product.name(),
                    refusals.len() - REPORTED_REFUSALS
                ));
            }
        }
        adoption::report(&mut lines, self.update_adoption_records.as_deref(), now);
        match &self.chat_send_records {
            Some(records) => {
                if let Some(record) = records
                    .iter()
                    .rev()
                    .find(|record| matches!(record.event, Event::ChatSendRefused { .. }))
                {
                    lines.push(format!(
                        "cagents-ui: {}, {}, window process {}",
                        event_label(&record.event),
                        relative_time(record.at_unix_ms, now),
                        record.pid
                    ));
                }
            }
            None => lines.push("Chat send diagnostics unavailable".into()),
        }
        lines.push(if self.holders_readable {
            format!("Live holder observations: {}", self.holders.len())
        } else {
            "Live holder observations: partially unavailable".into()
        });
        for holder in &self.holders {
            lines.push(format!(
                "{} holder {}: terminal {}; version {}; build {}; zombie children {}",
                holder.kind,
                holder.pid,
                holder.terminal,
                holder.version.as_deref().unwrap_or("unknown"),
                if holder.outdated {
                    "outdated"
                } else {
                    "current"
                },
                holder
                    .zombie_children
                    .map_or_else(|| "unknown".into(), |count| count.to_string())
            ));
        }
        lines.join("\n")
    }
}

fn relative_time(at: u64, now: u64) -> String {
    let seconds = at.abs_diff(now) / 1000;
    if seconds == 0 {
        return "just now".into();
    }
    let (amount, unit) = match seconds {
        1..=59 => (seconds, "sec"),
        60..=3599 => (seconds / 60, "min"),
        3600..=86399 => (seconds / 3600, "hr"),
        _ => (seconds / 86400, "day"),
    };
    let plural = if unit == "day" && amount != 1 {
        "s"
    } else {
        ""
    };
    if at > now {
        format!("in {amount} {unit}{plural}")
    } else {
        format!("{amount} {unit}{plural} ago")
    }
}

fn lifecycle_label(value: Lifecycle) -> &'static str {
    match value {
        Lifecycle::Unknown => "unknown",
        Lifecycle::Started => "started",
        Lifecycle::Ready => "ready",
        Lifecycle::StartupFailed => "startup failed",
        Lifecycle::Panicked => "panicked",
        Lifecycle::Exited => "exited",
    }
}

fn persistence_label(value: Persistence) -> &'static str {
    match value {
        Persistence::Unknown => "unknown",
        Persistence::Pending => "pending",
        Persistence::Failed => "failed",
        Persistence::Recovered => "recovered",
        Persistence::Complete => "complete",
    }
}

fn failure_label(value: Failure) -> &'static str {
    match value {
        Failure::Busy => "busy",
        Failure::ReadOnly => "read only",
        Failure::DiskFull => "disk full",
        Failure::PermissionDenied => "permission denied",
        Failure::StorageUnavailable => "storage unavailable",
        Failure::Corrupt => "corrupt",
        Failure::Conflict => "conflict",
        Failure::Serialization => "serialization",
        Failure::InvalidData => "change refused by storage",
        Failure::Io => "I/O",
        Failure::Database => "database",
        Failure::Unknown => "unknown",
    }
}

fn event_label(value: &Event) -> String {
    match *value {
        Event::Startup => "startup".into(),
        Event::Ready => "ready".into(),
        Event::StartupFailed => "startup failed".into(),
        Event::Exit { success } => if success { "clean exit" } else { "failed exit" }.into(),
        Event::Panic {
            recovered,
            ref at,
            ref message,
        } => {
            let mut label = String::from(if recovered {
                "panic (recovered)"
            } else {
                "panic (unrecovered)"
            });
            if let Some(at) = at {
                label.push_str(&format!(" at {}", at.as_str()));
            }
            if let Some(message) = message {
                label.push_str(&format!(": {}", message.as_str()));
            }
            label
        }
        Event::DaemonTrace {
            level,
            ref at,
            ref name,
        } => {
            let level = match level {
                TraceLevel::Warn => "warning",
                TraceLevel::Error => "error",
            };
            match name {
                Some(name) => format!("{level} at {} ({})", at.as_str(), name.as_str()),
                None => format!("{level} at {}", at.as_str()),
            }
        }
        Event::LeftRunning { pid, ref reason } => {
            format!("left process {pid} running: {}", reason.as_str())
        }
        Event::LockStall {
            ref lock,
            ref holder,
        } => {
            let holder = holder.as_ref().map_or("unknown", SourceText::as_str);
            format!(
                "stopped itself: lock {} was never released (taken at {holder})",
                lock.as_str()
            )
        }
        Event::PersistenceStarted => "persistence started".into(),
        Event::PersistenceFailed {
            category,
            exhausted,
        } => format!(
            "persistence failed: {}{}",
            failure_label(category),
            if exhausted {
                " (retries exhausted)"
            } else {
                ""
            }
        ),
        Event::PersistenceRecovered => "persistence recovered".into(),
        Event::WriterUnavailable => "writer unavailable".into(),
        Event::FinalFlush {
            complete,
            unsaved,
            refused,
            category,
        } => {
            let mut label = format!(
                "final flush {}: {unsaved} unsaved, {refused} refused",
                if complete { "complete" } else { "incomplete" }
            );
            if let Some(category) = category {
                label.push_str(&format!("; {}", failure_label(category)));
            }
            label
        }
        Event::SettingsFailed { category } => {
            format!("settings failed: {}", failure_label(category))
        }
        Event::StorageRefused {
            write,
            id,
            ref check,
        } => match id {
            Some(id) => format!("storage refused {} {id}: {}", write.label(), check.as_str()),
            None => format!("storage refused {}: {}", write.label(), check.as_str()),
        },
        Event::ChatSendRefused {
            card,
            generation,
            reason,
        } => {
            format!(
                "chat send refused for pane {card}, generation {generation} ({})",
                reason.label()
            )
        }
        Event::UpdateAdoptionFailed(failure) => failure.label(),
        Event::ProtocolMismatch => "protocol mismatch".into(),
        Event::EventsSkipped { count } => format!("{count} skipped events"),
    }
}

/// Reads recorded lifecycle evidence, transcript-cache file metadata and a
/// read-only procfs snapshot of live holders. It never starts services or
/// connects to runtime sockets. Missing evidence does not prove a clean shutdown.
pub fn inspect() -> io::Result<Report> {
    let runtime = crate::daemon::RuntimePaths::discover().ok();
    let disk = crate::transcript_cache::disk_root();
    let mut report = inspect_at_with_caches(
        state_path()?,
        runtime.as_ref().map(|paths| paths.directory.as_path()),
        disk.as_deref(),
    )?;
    (report.holders_readable, report.holders) = observe_holders();
    Ok(report)
}
fn inspect_at_with_caches(
    path: PathBuf,
    runtime_root: Option<&Path>,
    disk_root: Option<&Path>,
) -> io::Result<Report> {
    let mut report = inspect_at(path)?;
    let runtime = runtime_root.and_then(|root| crate::transcript_cache::usage(root).ok());
    let disk = disk_root.and_then(|root| crate::transcript_cache::disk_usage(root).ok());
    report.transcript_caches =
        runtime
            .as_ref()
            .zip(disk.as_ref())
            .map(|(runtime, disk)| crate::transcript_cache::Usage {
                count: runtime
                    .directories
                    .count
                    .saturating_add(disk.directories.count),
                bytes: runtime
                    .directories
                    .bytes
                    .saturating_add(disk.directories.bytes),
            });
    report.transcript_databases = TranscriptDatabases {
        disk: disk.map(|usage| usage.databases),
        runtime: runtime.map(|usage| usage.databases),
    };
    Ok(report)
}

#[doc(hidden)]
pub fn inspect_at(path: PathBuf) -> io::Result<Report> {
    let (dir, readable) = match directory(&path, false) {
        Ok(dir) => (Some(dir), true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (None, true),
        Err(_) => (None, false),
    };
    let products = [Product::Ui, Product::Daemon, Product::Editor]
        .into_iter()
        .map(|product| match &dir {
            Some(dir) => match read_product(dir, product) {
                Ok(records) => ProductReport::from_records(product, true, records),
                Err(_) => ProductReport::from_records(product, false, Vec::new()),
            },
            None => ProductReport::from_records(product, readable, Vec::new()),
        })
        .collect();
    let auxiliary = |name: &str, product| match directory(&path.join(name), false) {
        Ok(dir) => read_product(&dir, product).ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        cli_version: crate::version(),
        cli_protocol: crate::terminal::ipc::PROTOCOL_VERSION,
        chat_send_records: auxiliary(chat_send::DIRECTORY, Product::Ui),
        update_adoption_records: auxiliary(adoption::DIRECTORY, Product::Daemon),
        path,
        products,
        transcript_caches: None,
        transcript_databases: TranscriptDatabases::default(),
        holders_readable: true,
        holders: Vec::new(),
    })
}

/// Whether UI process `pid` recorded a complete final flush at or after
/// `since_unix_ms`, with no later persistence restart. The caller pins `pid`
/// from before `since_unix_ms`, so its records cannot belong to a reused PID.
pub(crate) fn ui_final_flush_complete(pid: u32, since_unix_ms: u64) -> io::Result<bool> {
    final_flush_complete_at(&state_path()?, pid, since_unix_ms)
}

fn final_flush_complete_at(path: &Path, pid: u32, since_unix_ms: u64) -> io::Result<bool> {
    // The window being proven may be the writer: one stopped mid-append keeps
    // the lock forever, so this proof must not wait for it.
    let records = read_product_snapshot(&directory(path, false)?, Product::Ui)?;
    let mut complete = false;
    for record in records
        .iter()
        .filter(|record| record.pid == pid && record.at_unix_ms >= since_unix_ms)
    {
        match record.event {
            Event::FinalFlush {
                complete: flushed, ..
            } => complete = flushed,
            Event::PersistenceStarted
            | Event::PersistenceFailed { .. }
            | Event::WriterUnavailable
            // Its dropped events may have restarted persistence.
            | Event::EventsSkipped { .. } => complete = false,
            _ => {}
        }
    }
    Ok(complete)
}

/// Whether a generation's bytes must end at a record boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tail {
    Complete,
    /// An unfinished append may follow the last complete record.
    Appending,
}

fn read_product(dir: &File, product: Product) -> io::Result<Vec<Record>> {
    let lock = match private_file(dir, &format!("{}.lock", product.name()), libc::O_RDONLY) {
        Ok(file) => Some(Lock::acquire(file, false)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let generations = open_generations(dir, product)?;
    if lock.is_none() && !generations.is_empty() {
        return Err(unsafe_path());
    }
    let mut records = std::collections::VecDeque::new();
    for (_, file) in &generations {
        parse_generation(file, product, Tail::Complete, &mut records)?;
    }
    Ok(records.into())
}

/// Reads `product`'s records without its writer lock. Appends never rewrite a
/// complete record, and only rotation renames a generation, so a read during
/// which every opened generation kept its name is a consistent snapshot. A
/// rotation can only make the read fail, never supply records it lacked.
fn read_product_snapshot(dir: &File, product: Product) -> io::Result<Vec<Record>> {
    for _ in 0..3 {
        let generations = open_generations(dir, product)?;
        let mut records = std::collections::VecDeque::new();
        for (generation, file) in &generations {
            let tail = if *generation == 0 {
                Tail::Appending
            } else {
                Tail::Complete
            };
            parse_generation(file, product, tail, &mut records)?;
        }
        // Each file stays open, so its inode cannot be reused by another
        // file that a rotation moved to the same name.
        let mut unmoved = true;
        for (generation, opened) in &generations {
            match private_file(dir, &product.filename(*generation), libc::O_RDONLY) {
                Ok(current) => {
                    let (opened, current) = (opened.metadata()?, current.metadata()?);
                    unmoved &= (opened.dev(), opened.ino()) == (current.dev(), current.ino());
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => unmoved = false,
                Err(e) => return Err(e),
            }
        }
        if unmoved {
            return Ok(records.into());
        }
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, LockBusy))
}

/// The existing generations, oldest first.
fn open_generations(dir: &File, product: Product) -> io::Result<Vec<(usize, File)>> {
    let mut generations = Vec::new();
    for generation in (0..GENERATIONS).rev() {
        match private_file(dir, &product.filename(generation), libc::O_RDONLY) {
            Ok(file) => generations.push((generation, file)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(generations)
}

fn parse_generation(
    file: &File,
    product: Product,
    tail: Tail,
    records: &mut std::collections::VecDeque<Record>,
) -> io::Result<()> {
    if file.metadata()?.len() > FILE_BYTES {
        return Err(unsafe_path());
    }
    let mut bytes = Vec::new();
    file.take(FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > FILE_BYTES {
        return Err(unsafe_path());
    }
    let complete = match tail {
        Tail::Complete if bytes.last() != Some(&b'\n') => return Err(unsafe_path()),
        Tail::Complete => &bytes[..],
        Tail::Appending => {
            let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            &bytes[..end]
        }
    };
    for line in complete.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        if line.len() > RECORD_BYTES {
            return Err(unsafe_path());
        }
        let record: Record = serde_json::from_slice(line).map_err(|_| unsafe_path())?;
        if record.schema_version != SCHEMA_VERSION
            || record.product != product
            || semver::Version::parse(&record.version).is_err()
            || record.version.len() > 128
            || !record
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        {
            return Err(unsafe_path());
        }
        if records.len() == RECENT_RECORDS {
            records.pop_front();
        }
        records.push_back(record);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("cagents/diagnostics");
        (root, path)
    }
    #[test]
    fn absence_is_unknown_and_inspection_creates_nothing() {
        let (root, path) = fixture();
        let report = inspect_at(path.clone()).unwrap();
        assert_eq!(report.schema_version, 1);
        assert!(
            report
                .products
                .iter()
                .all(|p| p.readable && p.last_observed.is_none())
        );
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
    #[test]
    fn transcript_database_usage_reports_each_location_independently() {
        let (root, path) = fixture();
        let runtime = root.path().join("runtime");
        let disk = root.path().join("cache");
        let missing = inspect_at_with_caches(path.clone(), Some(&runtime), Some(&disk)).unwrap();
        for location in ["disk cache", "runtime directory"] {
            assert!(
                missing
                    .human()
                    .contains(&format!("Transcript databases ({location}): 0 (0 bytes)"))
            );
        }
        assert!(!runtime.exists());
        assert!(!disk.exists());

        std::fs::create_dir(&disk).unwrap();
        std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cache = disk.join(format!("chat-{}", Uuid::from_u128(1)));
        std::fs::create_dir_all(&cache).unwrap();
        let fallback = runtime.join(format!("chat-{}", Uuid::from_u128(2)));
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(fallback.join("transcript.sqlite"), b"data").unwrap();
        let journal_only = runtime.join(format!("chat-{}", Uuid::from_u128(3)));
        std::fs::create_dir(&journal_only).unwrap();
        std::fs::write(journal_only.join("actor-journal.sqlite"), [1; 32]).unwrap();
        std::fs::write(cache.join("transcript.sqlite"), b"private-payload").unwrap();
        std::fs::write(cache.join("transcript.sqlite-wal"), [1, 2, 3]).unwrap();
        let report = inspect_at_with_caches(path.clone(), Some(&runtime), Some(&disk)).unwrap();
        let human = report.human();
        assert!(human.contains("Transcript databases (disk cache): 1 (18 bytes)"));
        assert!(human.contains("Transcript databases (runtime directory): 1 (4 bytes)"));
        let json = serde_json::to_string(&report).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["transcript_caches"],
            serde_json::json!({"count": 3, "bytes": 54})
        );
        assert_eq!(
            value["transcript_databases"],
            serde_json::json!({
                "disk": {"count": 1, "bytes": 18},
                "runtime": {"count": 1, "bytes": 4},
            })
        );
        assert!(!json.contains("private-payload"));

        let not_directory = root.path().join("not-a-directory");
        std::fs::write(&not_directory, b"").unwrap();
        for runtime_unavailable in [
            inspect_at_with_caches(path.clone(), None, Some(&disk)).unwrap(),
            inspect_at_with_caches(path.clone(), Some(&not_directory), Some(&disk)).unwrap(),
        ] {
            let value = serde_json::to_value(&runtime_unavailable).unwrap();
            assert!(value["transcript_caches"].is_null());
            assert!(value["transcript_databases"]["runtime"].is_null());
            assert_eq!(value["transcript_databases"]["disk"]["count"], 1);
        }

        std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o755)).unwrap();
        let disk_unavailable =
            inspect_at_with_caches(path.clone(), Some(&runtime), Some(&disk)).unwrap();
        let human = disk_unavailable.human();
        assert!(human.contains("Transcript databases (disk cache): unavailable"));
        assert!(human.contains("Transcript databases (runtime directory): 1 (4 bytes)"));
        let value = serde_json::to_value(&disk_unavailable).unwrap();
        assert!(value["transcript_caches"].is_null());
        assert!(value["transcript_databases"]["disk"].is_null());
        assert_eq!(value["transcript_databases"]["runtime"]["count"], 1);
        assert!(!path.exists());
    }

    #[test]
    fn only_a_later_complete_final_flush_of_that_process_proves_it_saved() {
        let (_root, path) = fixture();
        let pid = std::process::id();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder.append(Event::PersistenceStarted).unwrap();
        assert!(!final_flush_complete_at(&path, pid, 0).unwrap());
        let flush = |complete| Event::FinalFlush {
            complete,
            unsaved: u32::from(!complete),
            refused: 0,
            category: (!complete).then_some(Failure::Unknown),
        };
        recorder.append(flush(false)).unwrap();
        assert!(!final_flush_complete_at(&path, pid, 0).unwrap());
        recorder.append(flush(true)).unwrap();
        assert!(final_flush_complete_at(&path, pid, 0).unwrap());
        // Another process's evidence, or a save before the commit, is no proof.
        assert!(!final_flush_complete_at(&path, pid + 1, 0).unwrap());
        assert!(!final_flush_complete_at(&path, pid, u64::MAX).unwrap());
        // A writer that started again has unsaved state once more.
        recorder.append(Event::PersistenceStarted).unwrap();
        assert!(!final_flush_complete_at(&path, pid, 0).unwrap());
        // Neither is a save followed by events that were dropped unseen.
        recorder.append(flush(true)).unwrap();
        recorder.append(Event::EventsSkipped { count: 1 }).unwrap();
        assert!(!final_flush_complete_at(&path, pid, 0).unwrap());
    }

    #[test]
    fn a_window_stopped_inside_its_append_cannot_hide_its_saved_proof() {
        let (_root, path) = fixture();
        let pid = std::process::id();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::PersistenceStarted).unwrap();
        recorder
            .append(Event::FinalFlush {
                complete: true,
                unsaved: 0,
                refused: 0,
                category: None,
            })
            .unwrap();
        // The window stalls holding its writer lock, mid-way through the next
        // record. flock belongs to the open description, so this blocks the
        // locked reader exactly as a stopped window's lock would.
        let dir = directory(&path, false).unwrap();
        let _held = Lock::acquire(
            private_file(&dir, &format!("{}.lock", Product::Ui.name()), libc::O_RDWR).unwrap(),
            true,
        )
        .unwrap();
        let mut partial = private_file(
            &dir,
            &Product::Ui.filename(0),
            libc::O_WRONLY | libc::O_APPEND,
        )
        .unwrap();
        partial
            .write_all(br#"{"schema_version":1,"product":"ui""#)
            .unwrap();
        assert!(
            read_product(&dir, Product::Ui).is_err(),
            "inspection still waits for the writer"
        );
        assert!(final_flush_complete_at(&path, pid, 0).unwrap());
        assert!(!final_flush_complete_at(&path, pid + 1, 0).unwrap());
    }

    #[test]
    fn an_unfinished_record_is_never_read_as_evidence() {
        let (_root, path) = fixture();
        let pid = std::process::id();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::PersistenceStarted).unwrap();
        let dir = directory(&path, false).unwrap();
        // A complete final flush, cut before its newline, proves nothing yet.
        let mut line = serde_json::to_vec(&Record {
            schema_version: SCHEMA_VERSION,
            product: Product::Ui,
            run: Uuid::new_v4(),
            pid,
            at_unix_ms: 1,
            version: "1.0.0".into(),
            protocol: crate::terminal::ipc::PROTOCOL_VERSION,
            event: Event::FinalFlush {
                complete: true,
                unsaved: 0,
                refused: 0,
                category: None,
            },
        })
        .unwrap();
        let mut file = private_file(
            &dir,
            &Product::Ui.filename(0),
            libc::O_WRONLY | libc::O_APPEND,
        )
        .unwrap();
        file.write_all(&line).unwrap();
        assert!(!final_flush_complete_at(&path, pid, 0).unwrap());
        line.clear();
        line.push(b'\n');
        file.write_all(&line).unwrap();
        assert!(final_flush_complete_at(&path, pid, 0).unwrap());
    }

    #[test]
    fn after_exit_evidence_and_restart_do_not_invent_health() {
        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder.append(Event::PersistenceStarted).unwrap();
        recorder
            .append(Event::FinalFlush {
                complete: false,
                unsaved: 7,
                refused: 2,
                category: Some(Failure::DiskFull),
            })
            .unwrap();
        recorder.append(Event::Exit { success: true }).unwrap();
        drop(recorder);
        let report = inspect_at(path.clone()).unwrap();
        let previous = report.products[0].last_observed.as_ref().unwrap();
        assert_eq!(previous.persistence, Persistence::Failed);
        assert_eq!(previous.clean_shutdown, Some(false));
        assert!(matches!(
            previous.final_flush,
            Some(Event::FinalFlush {
                unsaved: 7,
                refused: 2,
                ..
            })
        ));
        assert_eq!(previous.version, crate::version());
        let run = previous.run;
        let mut next = Recorder::open(&path, Product::Ui).unwrap();
        next.append(Event::Startup).unwrap();
        let report = inspect_at(path).unwrap();
        let current = report.products[0].last_observed.as_ref().unwrap();
        assert_ne!(current.run, run);
        assert_eq!(current.clean_shutdown, None);
        assert_eq!(current.persistence, Persistence::Unknown);
        assert_eq!(current.final_flush, None);
    }
    #[test]
    fn bounded_recent_history_cannot_claim_clean_after_losing_run_startup_context() {
        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder
            .append(Event::Panic {
                recovered: false,
                at: None,
                message: None,
            })
            .unwrap();
        for _ in 0..RECENT_RECORDS {
            recorder.append(Event::PersistenceRecovered).unwrap();
        }
        recorder
            .append(Event::FinalFlush {
                complete: true,
                unsaved: 0,
                refused: 0,
                category: None,
            })
            .unwrap();
        recorder.append(Event::Exit { success: true }).unwrap();
        let report = inspect_at(path).unwrap();
        let product = &report.products[0];
        assert!(product.readable);
        assert_eq!(product.records.len(), RECENT_RECORDS);
        assert!(
            !product
                .records
                .iter()
                .any(|r| matches!(r.event, Event::Startup))
        );
        let last = product.last_observed.as_ref().unwrap();
        assert_eq!(last.persistence, Persistence::Complete);
        assert_eq!(last.clean_shutdown, None);
    }

    #[test]
    fn historical_failure_remains_visible_without_changing_a_later_runs_health() {
        let (_root, path) = fixture();
        let mut failed = Recorder::open(&path, Product::Ui).unwrap();
        failed.append(Event::Startup).unwrap();
        failed.append(Event::StartupFailed).unwrap();
        let run = failed.run;
        drop(failed);
        let mut later = Recorder::open(&path, Product::Ui).unwrap();
        later.append(Event::Startup).unwrap();
        let pending = inspect_at(path.clone()).unwrap();
        assert_eq!(
            pending.products[0]
                .last_observed
                .as_ref()
                .unwrap()
                .clean_shutdown,
            None
        );
        later.append(Event::Exit { success: true }).unwrap();
        let report = inspect_at(path).unwrap();
        assert_eq!(
            report.products[0]
                .last_observed
                .as_ref()
                .unwrap()
                .clean_shutdown,
            Some(true)
        );
        let human = report.human();
        assert!(human.contains("startup failed"));
        assert!(human.contains(&format!("run {run}")));
        assert!(human.contains("historical record; may have recovered"));
        assert!(human.contains("clean shutdown yes"));
        assert!(!human.contains("at_unix_ms="));
        assert!(!human.contains("Some("));
        assert!(!human.contains("None"));
    }

    #[test]
    fn human_diagnostics_keep_failure_details_and_exact_json_timestamps() {
        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Daemon).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder
            .append(Event::FinalFlush {
                complete: false,
                unsaved: 3,
                refused: 2,
                category: Some(Failure::DiskFull),
            })
            .unwrap();
        let report = inspect_at(path).unwrap();
        let at = report.products[1]
            .last_observed
            .as_ref()
            .unwrap()
            .at_unix_ms;
        let human = report.human_at(at + 180_000);
        assert!(human.contains("3 min ago"), "{human}");
        assert!(
            human.contains("final flush incomplete: 3 unsaved, 2 refused; disk full"),
            "{human}"
        );
        for debug in ["Some(", "None", "FinalFlush", "at_unix_ms="] {
            assert!(!human.contains(debug), "{human}");
        }
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["products"][1]["last_observed"]["at_unix_ms"], at);
        assert_eq!(relative_time(at + 120_000, at), "in 2 min");
        assert_eq!(relative_time(at, at), "just now");
        assert_eq!(relative_time(0, 86_400_000), "1 day ago");
        assert_eq!(relative_time(0, 172_800_000), "2 days ago");
    }

    #[test]
    fn normal_exit_requires_final_writer_evidence_before_claiming_clean() {
        for (final_event, expected) in [
            (None, None),
            (
                Some(Event::FinalFlush {
                    complete: true,
                    unsaved: 0,
                    refused: 0,
                    category: None,
                }),
                Some(true),
            ),
            (Some(Event::WriterUnavailable), Some(false)),
        ] {
            let (_root, path) = fixture();
            let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
            recorder.append(Event::Startup).unwrap();
            recorder.append(Event::PersistenceStarted).unwrap();
            if let Some(event) = final_event {
                recorder.append(event).unwrap();
            }
            recorder.append(Event::Exit { success: true }).unwrap();
            assert_eq!(
                inspect_at(path).unwrap().products[0]
                    .last_observed
                    .as_ref()
                    .unwrap()
                    .clean_shutdown,
                expected
            );
        }
        // A retained exit with no retained startup/writer context is unknown.
        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Daemon).unwrap();
        recorder.append(Event::Exit { success: true }).unwrap();
        assert_eq!(
            inspect_at(path).unwrap().products[1]
                .last_observed
                .as_ref()
                .unwrap()
                .clean_shutdown,
            None
        );
    }

    #[test]
    fn unrecovered_failure_is_not_erased_by_a_later_normal_return() {
        for failure in [
            Event::Panic {
                recovered: false,
                at: None,
                message: None,
            },
            Event::StartupFailed,
            Event::SettingsFailed {
                category: Failure::Unknown,
            },
        ] {
            let (_root, path) = fixture();
            let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
            recorder.append(Event::Startup).unwrap();
            recorder.append(failure).unwrap();
            recorder.append(Event::Exit { success: true }).unwrap();
            assert_eq!(
                inspect_at(path).unwrap().products[0]
                    .last_observed
                    .as_ref()
                    .unwrap()
                    .clean_shutdown,
                Some(false)
            );
        }
    }
    #[test]
    fn editor_records_its_own_compiled_version_and_unknown_products_do_not_alias() {
        let (_root, path) = fixture();
        let mut editor = Recorder::open_version(&path, Product::Editor, "0.9.1").unwrap();
        editor.append(Event::Startup).unwrap();
        let report = inspect_at(path).unwrap();
        assert_eq!(
            report.products[2].last_observed.as_ref().unwrap().version,
            "0.9.1"
        );
        assert_eq!(
            Product::from_name("ceditor-development"),
            Some(Product::Editor)
        );
        assert_eq!(Product::from_name("unknown"), None);
        assert_eq!(Product::from_name("cagents"), None);
    }

    #[test]
    fn truncated_or_unknown_fields_are_not_health_evidence() {
        for invalid in [
            b"{\"kind\":\"startup\"}".as_slice(),
            b"{\"prompt\":\"TOKEN=secret\"}\n".as_slice(),
        ] {
            let (_root, path) = fixture();
            let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
            recorder.append(Event::Exit { success: true }).unwrap();
            let mut file = private_file(
                &recorder.dir,
                &Product::Ui.filename(0),
                libc::O_WRONLY | libc::O_APPEND,
            )
            .unwrap();
            file.write_all(invalid).unwrap();
            let report = inspect_at(path).unwrap();
            assert!(!report.products[0].readable);
            assert!(report.products[0].last_observed.is_none());
            assert!(!serde_json::to_string(&report).unwrap().contains("TOKEN"));
        }
    }
    #[test]
    fn redaction_is_structural_even_for_oversized_secret_errors() {
        let (_root, path) = fixture();
        let sensitive = format!(
            "\x1b[31m terminal --prompt private environment TOKEN=secret https://user:password@example.test/path?token=value#secret {}",
            "X".repeat(3 * 1024 * 1024)
        );
        let error = io::Error::new(io::ErrorKind::PermissionDenied, sensitive);
        let category = match error.kind() {
            io::ErrorKind::PermissionDenied => Failure::PermissionDenied,
            _ => Failure::Io,
        };
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder
            .append(Event::PersistenceFailed {
                category,
                exhausted: true,
            })
            .unwrap();
        recorder
            .append(Event::Panic {
                recovered: false,
                at: None,
                message: None,
            })
            .unwrap();
        let mut report = inspect_at(path.clone()).unwrap();
        // The report names its folder, whose random name can hold any of these.
        report.path = PathBuf::new();
        let data = serde_json::to_string(&report).unwrap();
        for forbidden in [
            "terminal",
            "--prompt",
            "TOKEN",
            "user:password",
            "example.test",
            "token=value",
            "XXX",
            "\\u001b",
        ] {
            assert!(!data.contains(forbidden), "{forbidden}");
        }
        assert!(
            std::fs::metadata(path.join(Product::Ui.filename(0)))
                .unwrap()
                .len()
                < 1024
        );
    }
    #[test]
    fn unsafe_ancestors_files_and_hardlinks_are_rejected() {
        let (root, path) = fixture();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, root.path().join("cagents")).unwrap();
        assert!(Recorder::open(&path, Product::Ui).is_err());
        assert!(
            inspect_at(path.clone())
                .unwrap()
                .products
                .iter()
                .all(|p| !p.readable && p.last_observed.is_none())
        );
        assert!(std::fs::read_dir(&target).unwrap().next().is_none());
        std::fs::remove_file(root.path().join("cagents")).unwrap();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        let file = path.join(Product::Ui.filename(0));
        std::fs::hard_link(&file, root.path().join("alias")).unwrap();
        let before = std::fs::read(&file).unwrap();
        assert!(recorder.append(Event::Startup).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(!inspect_at(path.clone()).unwrap().products[0].readable);
        std::fs::remove_file(root.path().join("alias")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(recorder.append(Event::Startup).is_err());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(recorder.append(Event::Startup).is_err());
    }
    #[test]
    fn cooperating_writers_and_crash_loops_share_five_bounded_generations() {
        let (_root, path) = fixture();
        Recorder::open(&path, Product::Daemon).unwrap();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut written = 0;
                    for _ in 0..40 {
                        let mut recorder = Recorder::open(&path, Product::Daemon).unwrap();
                        recorder.limit = 1024;
                        for event in [
                            Event::Startup,
                            Event::Panic {
                                recovered: false,
                                at: None,
                                message: None,
                            },
                        ] {
                            // Production may skip a bounded busy attempt. Exercise
                            // that same contention policy rather than requiring
                            // flock fairness or retrying until every event lands.
                            match recorder.append(event) {
                                Ok(()) => written += 1,
                                Err(error)
                                    if error.get_ref().is_some_and(|e| e.is::<LockBusy>()) => {}
                                Err(error) => panic!("concurrent append failed: {error}"),
                            }
                        }
                    }
                    written
                })
            })
            .collect();
        let written: usize = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .sum();
        assert!(
            written >= GENERATIONS * 4,
            "not enough writes to exercise rotation"
        );
        // Once contenders leave, a fresh healthy writer remains usable.
        let mut recorder = Recorder::open(&path, Product::Daemon).unwrap();
        recorder.limit = 1024;
        recorder.append(Event::Exit { success: true }).unwrap();
        let files: Vec<_> = std::fs::read_dir(&path)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(files.len(), GENERATIONS + 1); // Five data files and the empty stable lock.
        for generation in 0..GENERATIONS {
            let file = path.join(Product::Daemon.filename(generation));
            let metadata = file.metadata().unwrap();
            assert!(metadata.len() <= 1024);
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::read(file).unwrap().last(), Some(&b'\n'));
        }
        assert!(inspect_at(path).unwrap().products[1].readable);
    }
    #[test]
    fn rotation_or_oversize_failure_never_appends_past_cap() {
        for oversized in [false, true] {
            let (_root, path) = fixture();
            let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
            recorder.limit = 1024;
            recorder.append(Event::Startup).unwrap();
            let current = path.join(Product::Ui.filename(0));
            if oversized {
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&current)
                    .unwrap();
                file.write_all(&vec![b'X'; 1025]).unwrap();
            } else {
                // A replaced rotation destination fails validation before any write.
                std::fs::create_dir(path.join(Product::Ui.filename(4))).unwrap();
            }
            let before = std::fs::read(&current).unwrap();
            for _ in 0..10 {
                assert!(recorder.append(Event::Startup).is_err());
            }
            assert_eq!(std::fs::read(current).unwrap(), before);
        }
    }

    #[test]
    fn adoption_diagnostics_name_the_failed_version_even_after_rollback() {
        use crate::agent::Provider;
        let (_root, path) = fixture();
        let session = Uuid::new_v4();
        let separate = path.join(adoption::DIRECTORY);
        let mut trial = Recorder::open_version(&separate, Product::Daemon, "0.9.1").unwrap();
        let failure = AdoptionFailure {
            session,
            provider: Some(Provider::Codex),
            step: AdoptionStep::ConfirmChat,
            problem: AdoptionProblem::ConversationChanged,
        };
        trial.append(Event::UpdateAdoptionFailed(failure)).unwrap();
        let mut previous = Recorder::open_version(&path, Product::Daemon, "0.9.0").unwrap();
        previous.append(Event::Startup).unwrap();
        previous.append(Event::Ready).unwrap();
        let report = inspect_at(path.clone()).unwrap();
        let records = report.update_adoption_records.as_ref().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].version, "0.9.1");
        assert_eq!(
            serde_json::to_value(&records[0].event).unwrap(),
            serde_json::json!({
                "kind":"update_adoption_failed", "session":session,
                "provider":"Codex", "step":"confirm_chat", "problem":"conversation_changed"
            })
        );
        let human = report.human();
        assert!(
            human.contains(&format!(
                "Update to 0.9.1 could not carry over session {session}, Codex"
            )),
            "{human}"
        );
        assert!(human.contains("provider confirmed a different conversation"));
        let daemon = &report.products[1];
        assert_eq!(daemon.records.len(), 2);
        assert_eq!(daemon.last_observed.as_ref().unwrap().version, "0.9.0");

        let application = path.parent().unwrap();
        std::fs::set_permissions(application, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(
            inspect_at(path.clone())
                .unwrap()
                .update_adoption_records
                .is_none()
        );
        assert!(Recorder::open(&separate, Product::Daemon).is_err());
        std::fs::set_permissions(application, PermissionsExt::from_mode(0o700)).unwrap();

        // A corrupt supplemental record leaves ordinary diagnostics readable.
        std::fs::write(separate.join(Product::Daemon.filename(0)), b"bad record\n").unwrap();
        let damaged = inspect_at(path).unwrap();
        assert!(damaged.update_adoption_records.is_none());
        assert!(
            damaged
                .human()
                .contains("Update adoption diagnostics unavailable")
        );
        assert_eq!(damaged.products[1].records.len(), 2);
    }

    #[test]
    fn a_chat_send_refusal_is_retained_and_reported_without_changing_health() {
        let (_root, path) = fixture();
        let card = crate::model::CardId::new();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder.append(Event::Exit { success: true }).unwrap();
        let mut chat_sends = Recorder::open(&path.join(chat_send::DIRECTORY), Product::Ui).unwrap();
        chat_sends
            .append(Event::ChatSendRefused {
                card,
                generation: 4,
                reason: ChatSendRefusal::FileChooserOpen,
            })
            .unwrap();

        let report = inspect_at(path).unwrap();
        let ui = &report.products[0];
        assert_eq!(
            ui.last_observed.as_ref().unwrap().clean_shutdown,
            Some(true)
        );
        assert_eq!(ui.records.len(), 2);
        assert_eq!(
            serde_json::to_value(&report.chat_send_records.as_ref().unwrap()[0].event).unwrap(),
            serde_json::json!({
                "kind": "chat_send_refused",
                "card": card,
                "generation": 4,
                "reason": "file_chooser_open"
            })
        );
        assert!(report.human().contains(&format!(
            "chat send refused for pane {card}, generation 4 (file chooser open)"
        )));
    }

    #[test]
    fn a_storage_refusal_names_its_subject_and_rule_in_the_report() {
        let (_root, path) = fixture();
        let pane = Uuid::from_u128(0x5e71);
        let project = Uuid::from_u128(0x9c1b);
        let refused = |write, id, check| Event::StorageRefused {
            write,
            id,
            check: Check::new(check),
        };
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        recorder.append(Event::Startup).unwrap();
        recorder.append(Event::PersistenceStarted).unwrap();
        let identity = "chat card … changed conversation identity (identity)";
        recorder
            .append(refused(RefusedWrite::Pane, Some(pane), identity))
            .unwrap();
        recorder
            .append(refused(
                RefusedWrite::Project,
                Some(project),
                "tombstoned project … cannot be resurrected",
            ))
            .unwrap();
        recorder
            .append(refused(
                RefusedWrite::Workspace,
                None,
                "invalid card ordinal",
            ))
            .unwrap();
        // A later run refuses the same pane for the same rule again.
        drop(recorder);
        let mut later = Recorder::open(&path, Product::Ui).unwrap();
        later
            .append(refused(RefusedWrite::Pane, Some(pane), identity))
            .unwrap();
        later
            .append(Event::FinalFlush {
                complete: false,
                unsaved: 0,
                refused: 1,
                category: Some(Failure::InvalidData),
            })
            .unwrap();

        let human = inspect_at(path).unwrap().human_at(u64::MAX);
        assert!(
            human.contains(
                "final flush incomplete: 0 unsaved, 1 refused; change refused by storage"
            ),
            "{human}"
        );
        let pane_line =
            format!("cagents-ui: storage refused the latest changes to pane {pane}: {identity}, ");
        let lines = human
            .lines()
            .filter(|line| line.contains("storage refused"))
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 3, "{human}");
        assert!(lines[0].starts_with(&pane_line), "{human}");
        assert!(lines[0].contains("; recorded 2 times"), "{human}");
        assert!(
            lines[1].starts_with(
                "cagents-ui: storage refused the window's layout and panes: invalid card ordinal, "
            ),
            "{human}"
        );
        assert!(
            lines[2].starts_with(&format!(
                "cagents-ui: storage refused project {project}: tombstoned project … cannot be resurrected, "
            )),
            "{human}"
        );
    }

    #[test]
    fn a_panic_location_names_its_crate_source_and_not_the_builder_s_home() {
        for (file, kept) in [
            ("src/host/work.rs", "src/host/work.rs"),
            (
                "/home/builder/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/runtime/task/harness.rs",
                "tokio-1.48.0/src/runtime/task/harness.rs",
            ),
            (
                "/home/builder/.cargo/git/checkouts/libcosmic-0123/abcdef0/src/widget/mod.rs",
                "libcosmic-0123/abcdef0/src/widget/mod.rs",
            ),
            (
                "/rustc/17067e9ac6d7e98f18d4d1e7b8e1e6f7c1b2a3d4/library/core/src/str/mod.rs",
                "library/core/src/str/mod.rs",
            ),
            ("/home/builder/elsewhere/crate/src/lib.rs", "src/lib.rs"),
            ("/home/builder/src/lib.rs", "src/lib.rs"),
            ("/home/builder/build.rs", "build.rs"),
            ("/lib.rs", "lib.rs"),
        ] {
            assert_eq!(source_path(file), kept);
        }
    }

    #[test]
    fn a_panic_recorded_before_its_location_was_kept_still_reads() {
        let record = r#"{"schema_version":1,"product":"daemon","run":"9c718d26-4863-40e7-81d4-a927ead88917","pid":6794,"at_unix_ms":1794601201707,"version":"0.1.3+local.43678f2fb","protocol":173,"event":{"kind":"panic","recovered":true}}"#;
        let record = serde_json::from_str::<Record>(record).unwrap();
        assert_eq!(
            record.event,
            Event::Panic {
                recovered: true,
                at: None,
                message: None,
            }
        );
        assert_eq!(event_label(&record.event), "panic (recovered)");
        // An unbounded location is not this executable's.
        let long = format!(
            r#"{{"kind":"panic","recovered":true,"at":"{}"}}"#,
            "x".repeat(CHECK_BYTES + 1)
        );
        assert!(serde_json::from_str::<Event>(&long).is_err());
    }

    #[test]
    fn a_refusal_check_is_bounded_and_fits_a_record() {
        let long = format!("{}\u{1b}[31m{}", "é".repeat(100), "x".repeat(400));
        let check = Check::new(&long);
        assert!(check.as_str().len() <= CHECK_BYTES);
        assert!(check.as_str().ends_with('…'));
        assert!(!check.as_str().contains(char::is_control));

        // JSON escapes a quote to two bytes, so a check of nothing else is
        // the longest one a record can hold.
        let quotes = Check::new(&"\"".repeat(CHECK_BYTES));
        assert_eq!(quotes.as_str().len(), CHECK_BYTES);

        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Ui).unwrap();
        for check in [&quotes, &check] {
            recorder
                .append(Event::StorageRefused {
                    write: RefusedWrite::RelaunchedTerminal,
                    id: Some(Uuid::from_u128(u128::MAX)),
                    check: check.clone(),
                })
                .unwrap();
        }
        let report = inspect_at(path.clone()).unwrap();
        assert!(report.products[0].readable);
        let checks = report.products[0]
            .records
            .iter()
            .filter_map(|record| match &record.event {
                Event::StorageRefused { check, .. } => Some(check),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(checks, [&quotes, &check]);

        // A record that holds more than a check can is not evidence.
        let file = path.join(Product::Ui.filename(0));
        let mut line = std::fs::read_to_string(&file).unwrap();
        line = line.replace(check.as_str(), &"x".repeat(CHECK_BYTES + 1));
        std::fs::write(&file, line).unwrap();
        assert!(!inspect_at(path).unwrap().products[0].readable);
    }

    #[test]
    fn steady_state_startup_and_ready_skip_fsyncs_while_dir_mutations_and_durable_events_sync() {
        let (_root, path) = fixture();
        let mut recorder = Recorder::open(&path, Product::Daemon).unwrap();

        // First append creates both the lock and generation 0, so even Startup
        // syncs both file data and the directory.
        recorder.append(Event::Startup).unwrap();
        assert_eq!((recorder.data_syncs, recorder.dir_syncs), (1, 1));

        // Steady-state Startup/Ready and non-fatal DaemonTrace warnings skip
        // both fsyncs, yet are written synchronously and parse cleanly in
        // read_product.
        recorder.append(Event::Ready).unwrap();
        assert_eq!((recorder.data_syncs, recorder.dir_syncs), (1, 1));
        recorder.append(Event::Startup).unwrap();
        assert_eq!((recorder.data_syncs, recorder.dir_syncs), (1, 1));
        let trace_at = SourceText::try_from("host/work.rs:10:1".to_owned()).unwrap();
        for _ in 0..20 {
            recorder
                .append(Event::DaemonTrace {
                    level: TraceLevel::Warn,
                    at: trace_at.clone(),
                    name: None,
                })
                .unwrap();
        }
        assert_eq!((recorder.data_syncs, recorder.dir_syncs), (1, 1));
        let records = read_product(&recorder.dir, Product::Daemon).unwrap();
        assert_eq!(records.len(), 23);
        assert_eq!(records[0].event, Event::Startup);
        assert_eq!(records[1].event, Event::Ready);
        assert_eq!(records[2].event, Event::Startup);
        assert!(matches!(
            records[22].event,
            Event::DaemonTrace {
                level: TraceLevel::Warn,
                ..
            }
        ));

        // Durable lifecycle/failure/error events always sync data, without dir sync.
        let mut expected_data = 1;
        for event in [
            Event::DaemonTrace {
                level: TraceLevel::Error,
                at: trace_at,
                name: None,
            },
            Event::PersistenceStarted,
            Event::PersistenceFailed {
                category: Failure::Io,
                exhausted: false,
            },
            Event::WriterUnavailable,
            Event::FinalFlush {
                complete: true,
                unsaved: 0,
                refused: 0,
                category: None,
            },
            Event::StartupFailed,
            Event::Panic {
                recovered: false,
                at: None,
                message: None,
            },
            Event::Exit { success: true },
        ] {
            recorder.append(event).unwrap();
            expected_data += 1;
            assert_eq!(
                (recorder.data_syncs, recorder.dir_syncs),
                (expected_data, 1)
            );
        }

        // A prepended gap syncs data even when followed by Ready.
        let mut skipped = 2;
        recorder
            .append_with_gap(Event::Ready, &mut skipped)
            .unwrap();
        assert_eq!(skipped, 0);
        expected_data += 2;
        assert_eq!(
            (recorder.data_syncs, recorder.dir_syncs),
            (expected_data, 1)
        );

        // Rotation mutates directory entries and creates generation 0, so even
        // Startup syncs both file data and the directory.
        let gen0 = path.join(Product::Daemon.filename(0));
        let current_len = std::fs::metadata(&gen0).unwrap().len();
        recorder.limit = current_len + 1;
        recorder.append(Event::Startup).unwrap();
        expected_data += 1;
        assert_eq!(
            (recorder.data_syncs, recorder.dir_syncs),
            (expected_data, 2)
        );
        assert!(path.join(Product::Daemon.filename(1)).is_file());
        assert!(read_product(&recorder.dir, Product::Daemon).is_ok());

        // Recreating a missing lock file syncs both file data and directory.
        recorder.limit = FILE_BYTES;
        std::fs::remove_file(path.join(format!("{}.lock", Product::Daemon.name()))).unwrap();
        recorder.append(Event::Ready).unwrap();
        expected_data += 1;
        assert_eq!(
            (recorder.data_syncs, recorder.dir_syncs),
            (expected_data, 3)
        );

        // Recreating a missing generation 0 file syncs both data and directory.
        std::fs::remove_file(&gen0).unwrap();
        recorder.append(Event::Startup).unwrap();
        expected_data += 1;
        assert_eq!(
            (recorder.data_syncs, recorder.dir_syncs),
            (expected_data, 4)
        );
        assert!(inspect_at(path).unwrap().products[1].readable);
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    const TEST_STATE: &str = "CAGENTS_DIAGNOSTICS_TEST_STATE";
    const TEST_MODE: &str = "CAGENTS_DIAGNOSTICS_TEST_MODE";
    #[test]
    fn subprocess_fixture() {
        let Some(path) = std::env::var_os(TEST_STATE) else {
            return;
        };
        // The child has a private XDG state root; HOME/authority are untouched.
        crate::instance::install_panic_hook("cagents-ui");
        // Content reaches a panic formatted into its message, never as a
        // literal of the source.
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("panic")) {
            let content = std::hint::black_box(String::from(
                "TOKEN=secret prompt --api-key private https://user:password@example.test/?token=value#fragment \x1b[31m",
            ));
            panic!("{content}");
        }
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("debug_panic")) {
            local_debug_panic_fixture();
        }
        if std::env::var_os(TEST_MODE).as_deref()
            == Some(std::ffi::OsStr::new("debug_thread_panic"))
        {
            let worker = std::thread::Builder::new()
                .name("panicking-worker".into())
                .spawn(local_debug_panic_fixture)
                .unwrap();
            assert!(worker.join().is_err());
            record(Event::Exit { success: true });
            return;
        }
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("recovered")) {
            let content =
                std::hint::black_box(String::from("RECOVERED_SECRET prompt https://private.test"));
            let _recovered = crate::instance::recovered_panic_scope();
            let formatted = std::panic::catch_unwind(|| panic!("{content}"));
            let literal = std::panic::catch_unwind(|| panic!("a literal panic message"));
            assert!(formatted.is_err() && literal.is_err());
            record(Event::Ready);
            record(Event::Exit { success: true });
            return;
        }
        let file = PathBuf::from(path)
            .join(crate::instance::storage_name())
            .join("diagnostics")
            .join(Product::Ui.filename(0));
        use std::os::unix::fs::PermissionsExt;
        let before = std::fs::read(&file).unwrap();
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("busy")) {
            let dir = directory(file.parent().unwrap(), false).unwrap();
            let lock = Lock::acquire(
                private_file(&dir, &format!("{}.lock", Product::Ui.name()), libc::O_RDWR).unwrap(),
                true,
            )
            .unwrap();
            record(Event::Ready);
            record(Event::Ready);
            assert!(!FAILED.load(Ordering::Acquire));
            assert_eq!(take_notice(), Some(GAP_NOTICE));
            assert_eq!(take_notice(), None);
            assert_eq!(std::fs::read(&file).unwrap(), before);
            drop(lock);
            record(Event::Exit { success: true });
            let report = inspect_at(file.parent().unwrap().to_owned()).unwrap();
            let last = report.products[0].last_observed.as_ref().unwrap();
            assert_eq!(last.skipped_events, 2);
            assert_eq!(last.clean_shutdown, None);
            assert!(
                report.products[0]
                    .records
                    .iter()
                    .any(|r| matches!(r.event, Event::Exit { success: true }))
            );
            assert!(!FAILED.load(Ordering::Acquire));
            return;
        }
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("descriptors")) {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // This subprocess owns its limit; with none to spare, every open
            // an append makes fails with EMFILE, as in a window that ran out.
            unsafe {
                assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
                let exhausted = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: limit.rlim_max,
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &exhausted), 0);
            }
            record(Event::Ready);
            record(Event::FinalFlush {
                complete: true,
                unsaved: 0,
                refused: 0,
                category: None,
            });
            unsafe {
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
            }
            assert!(!FAILED.load(Ordering::Acquire));
            assert_eq!(take_notice(), Some(GAP_NOTICE));
            assert_eq!(take_notice(), None);
            assert_eq!(std::fs::read(&file).unwrap(), before);
            record(Event::Exit { success: true });
            let report = inspect_at(file.parent().unwrap().to_owned()).unwrap();
            let last = report.products[0].last_observed.as_ref().unwrap();
            assert_eq!(last.skipped_events, 2);
            let records = &report.products[0].records;
            assert!(
                records
                    .iter()
                    .any(|r| matches!(r.event, Event::Exit { success: true }))
            );
            // The lost save is a gap, never a proof that the window saved.
            assert!(
                !records
                    .iter()
                    .any(|r| matches!(r.event, Event::FinalFlush { .. }))
            );
            assert!(
                !final_flush_complete_at(file.parent().unwrap(), std::process::id(), 0).unwrap()
            );
            return;
        }
        if std::env::var_os(TEST_MODE).as_deref() == Some(std::ffi::OsStr::new("write_failure")) {
            let limit = libc::rlimit {
                rlim_cur: before.len() as libc::rlim_t,
                rlim_max: before.len() as libc::rlim_t,
            };
            // This exact subprocess owns no production state; force a real
            // write failure without filling storage or affecting the parent.
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            }
        } else {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        for _ in 0..32 {
            record(Event::Ready);
        }
        assert!(take_failure_notice());
        assert!(!take_failure_notice());
        assert_eq!(std::fs::read(file).unwrap(), before);
    }
    /// A named frame for the backtrace tests to find.
    #[inline(never)]
    fn local_debug_panic_fixture() {
        panic!("local debug panic fixture");
    }

    #[test]
    fn sink_failure_is_nonfatal_and_reported_once_without_recursive_logging() {
        // The write failure is forced with RLIMIT_FSIZE, which Darwin does not
        // enforce on these appends.
        let modes: &[&str] = if cfg!(target_os = "linux") {
            &["unsafe_file", "write_failure"]
        } else {
            &["unsafe_file"]
        };
        for &mode in modes {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "diagnostics::process_tests::subprocess_fixture",
                    "--nocapture",
                ])
                .env(TEST_STATE, root.path())
                .env(TEST_MODE, mode)
                .env("XDG_STATE_HOME", root.path())
                .env("CAGENTS_LOCAL_DEBUG", "0")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stderr)
                    .matches(FAILURE_NOTICE)
                    .count(),
                1
            );
            assert!(
                !String::from_utf8_lossy(&output.stderr).contains(root.path().to_str().unwrap())
            );
        }
    }
    #[test]
    fn descriptor_exhaustion_skips_records_without_ending_recording() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::process_tests::subprocess_fixture",
                "--nocapture",
            ])
            .env(TEST_STATE, root.path())
            .env(TEST_MODE, "descriptors")
            .env("XDG_STATE_HOME", root.path())
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains(FAILURE_NOTICE));
    }
    #[test]
    fn transient_real_flock_contention_recovers_and_records_a_typed_gap() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::process_tests::subprocess_fixture",
                "--nocapture",
            ])
            .env(TEST_STATE, root.path())
            .env(TEST_MODE, "busy")
            .env("XDG_STATE_HOME", root.path())
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr)
                .matches(GAP_NOTICE)
                .count(),
            1
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains(FAILURE_NOTICE));
    }
    #[test]
    fn caught_panic_retains_recovered_evidence_and_allows_a_clean_exit() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::process_tests::subprocess_fixture",
                "--nocapture",
            ])
            .env(TEST_STATE, root.path())
            .env(TEST_MODE, "recovered")
            .env("XDG_STATE_HOME", root.path())
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("RECOVERED_SECRET"));
        let report = inspect_at(
            root.path()
                .join(crate::instance::storage_name())
                .join("diagnostics"),
        )
        .unwrap();
        let product = &report.products[0];
        assert_eq!(
            product.last_observed.as_ref().unwrap().clean_shutdown,
            Some(true)
        );
        let panics = product
            .records
            .iter()
            .filter_map(|record| match &record.event {
                Event::Panic {
                    recovered: true,
                    at,
                    message,
                } => Some((
                    at.as_ref().map(SourceText::as_str),
                    message.as_ref().map(SourceText::as_str),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let [
            (Some(formatted_at), None),
            (Some(literal_at), Some("a literal panic message")),
        ] = panics[..]
        else {
            panic!("expected a formatted and a literal recovered panic: {panics:?}");
        };
        for at in [formatted_at, literal_at] {
            assert!(at.starts_with("src/diagnostics.rs:"), "{at}");
        }
        assert_ne!(formatted_at, literal_at);
        let evidence = serde_json::to_string(&report).unwrap();
        assert!(!evidence.contains("RECOVERED_SECRET"));
        assert!(!evidence.contains("private.test"));
        assert!(report.human_at(0).contains(&format!(
            "panic (recovered) at {literal_at}: a literal panic message"
        )));
    }
    #[test]
    fn real_panic_hook_retains_only_typed_evidence_after_exit() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::process_tests::subprocess_fixture",
                "--nocapture",
            ])
            .env(TEST_STATE, root.path())
            .env(TEST_MODE, "panic")
            .env("XDG_STATE_HOME", root.path())
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .env("RUST_LOG", "trace")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let report = inspect_at(
            root.path()
                .join(crate::instance::storage_name())
                .join("diagnostics"),
        )
        .unwrap();
        let last = report.products[0].last_observed.as_ref().unwrap();
        assert_eq!(last.lifecycle, Lifecycle::Panicked);
        assert_eq!(last.clean_shutdown, Some(false));
        let panic = report.products[0]
            .records
            .iter()
            .find_map(|record| match &record.event {
                Event::Panic {
                    recovered: false,
                    at,
                    message,
                } => Some((at.as_ref().map(SourceText::as_str), message.clone())),
                _ => None,
            });
        assert!(
            matches!(panic, Some((Some(at), None)) if at.starts_with("src/diagnostics.rs:")),
            "{panic:?}"
        );
        let evidence = serde_json::to_string(&report).unwrap();
        for forbidden in [
            "TOKEN",
            "--api-key",
            "user:password",
            "example.test",
            "token=value",
            "fragment",
        ] {
            assert!(!evidence.contains(forbidden));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(forbidden));
        }
        assert!(!String::from_utf8_lossy(&output.stderr).contains("stack backtrace"));
    }

    /// A local debug capture prints a backtrace for a panic on the thread
    /// the test harness runs the fixture on and on one it spawns, without
    /// RUST_BACKTRACE set, and leaves the choice to RUST_BACKTRACE when it is
    /// set.
    #[test]
    fn local_debug_panics_print_a_backtrace_without_rust_backtrace() {
        let run = |mode: &str, rust_backtrace: Option<&str>| {
            let root = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "diagnostics::process_tests::subprocess_fixture",
                    "--nocapture",
                ])
                .env(TEST_STATE, root.path())
                .env(TEST_MODE, mode)
                .env("XDG_STATE_HOME", root.path())
                .env("CAGENTS_LOCAL_DEBUG", "1")
                .env_remove("RUST_BACKTRACE");
            if let Some(value) = rust_backtrace {
                command.env("RUST_BACKTRACE", value);
            }
            let output = command.output().unwrap();
            (
                output.status.success(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        for (mode, succeeds, thread) in [
            ("debug_panic", false, None),
            ("debug_thread_panic", true, Some("panicking-worker")),
        ] {
            let (success, stderr) = run(mode, None);
            assert_eq!(success, succeeds, "{mode}: {stderr}");
            assert!(
                stderr.contains("local debug panic fixture"),
                "{mode}: {stderr}"
            );
            if let Some(thread) = thread {
                assert!(
                    stderr.contains(&format!("thread '{thread}'")),
                    "{mode}: {stderr}"
                );
            }
            let backtrace = stderr
                .split_once("stack backtrace:")
                .unwrap_or_else(|| panic!("{mode}: no backtrace: {stderr}"))
                .1;
            assert!(
                backtrace.contains("local_debug_panic_fixture"),
                "{mode}: {stderr}"
            );
            assert_eq!(
                stderr.matches("stack backtrace:").count(),
                1,
                "{mode}: {stderr}"
            );
        }
        // An explicit RUST_BACKTRACE=0 is respected.
        let (_, stderr) = run("debug_panic", Some("0"));
        assert!(stderr.contains("local debug panic fixture"), "{stderr}");
        assert!(!stderr.contains("stack backtrace:"), "{stderr}");
    }
}
