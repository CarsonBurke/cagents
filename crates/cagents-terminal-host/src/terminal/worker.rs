mod actor;
mod admission;
mod archive;
mod carry;
mod close_processes;
#[cfg(test)]
mod close_tests;
mod conversation_reports;
mod crash_history;
#[cfg(test)]
mod event_dispatch_tests;
mod handle;
pub(crate) mod holder;
mod input_queue;
mod joins;
mod last_agent;
mod manager_environment;
mod pruned_rows;
mod pty_reader;
#[cfg(test)]
mod pty_reader_tests;
mod scrollback_compression;
mod search;
mod viewport;
mod visual;

#[cfg(any(test, feature = "test-support"))]
pub use close_processes::fail_next_census_for_test;
use close_processes::{FrozenFamily, ObservedFamily, RootIdentity, SessionStatus};
pub use last_agent::LastAgentHint;
use pty_reader::Reader;
pub use viewport::ViewportAnchor;
use viewport::{ViewportAnchors, ViewportPosition};

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::CStr,
    fs::File,
    io::Write,
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, TrySendError};
use ghostty_vt::{
    Terminal, TerminalOptions, focus,
    key::{self, Encoder as KeyEncoder},
    mouse::{self, Encoder as MouseEncoder},
    style::{PaletteIndex, RgbColor},
    terminal::{Clipboard, ColorScheme, CompressionMode, CompressionResult, Mode, ScrollViewport},
};
use holder::CommandBuilder;
use portable_pty::{ExitStatus, PtySize};

use crate::{
    model::{
        LaunchRecipe, TerminalExit, TerminalId, TerminalOutputActivity, TerminalSession,
        agent_recovery::{AgentProcess, AgentProcessIdentity, ForegroundObservation, reports},
    },
    pinned_process::PinnedProcess,
    secure_file::open_private_read_append_file,
};

use super::{
    KeyAction, KeyInput, KeyModifiers, KeypadKey, ModifierKey, MouseAction, MouseButton,
    MouseInput, PasteOrigin, ProgramClipboard, RenderSnapshot, TRANSCRIPT_TRUNCATED_MARKER,
    TerminalConfig, TerminalEvent, TerminalKey, TerminalSendError, TerminalSize, TerminalTheme,
    TerminalWake, service_init::ServiceInit,
};
use visual::VisualResources;

#[derive(Debug, thiserror::Error)]
pub enum TerminalStartError {
    #[error("terminal worker failed to start: {0}")]
    Worker(String),
    #[error("terminal worker exited before startup completed")]
    WorkerExited,
    /// The original worker and already-read output remain owned. This is not
    /// a successful startup, and callers must retain the handle for recovery.
    #[error("terminal startup retained original custody: {message}")]
    CustodyRetained {
        handle: TerminalHandle,
        message: String,
    },
}

const PTY_READ_SIZE: usize = 16 * 1024;
/// The most text a program may put on the clipboard at once. It is refused
/// more, since cutting a copy short would lose the rest unseen.
const PROGRAM_CLIPBOARD_BYTES: usize = 1024 * 1024;
const PROGRAM_CLIPBOARD_INTERVAL: Duration = Duration::from_millis(250);
/// How soon, and then at most how often, a terminal looks whether what its
/// ended program left running has ended too.
const LEFT_RUNNING_CHECK: Duration = Duration::from_secs(1);
const LEFT_RUNNING_CHECK_MAX: Duration = Duration::from_secs(8);
const PTY_BATCH_LIMIT: usize = 256 * 1024;
/// Encoded ordinary input plus pre-reserved physical-release capacity.
const PTY_WRITE_CAPACITY: usize = admission::ORDINARY_BYTES + admission::CLEANUP_LIMIT * 512 + 128;
const PTY_WRITE_RETRY: Duration = Duration::from_millis(10);
/// Foreground observation cadence. Every tick descends `/proc` over the PTY
/// foreground subtree, so it is only worth paying while that group is moving:
/// an unchanged group backs the interval off, any change resets it, and a
/// terminal nobody is watching is never observed on the timer at all.
const FOREGROUND_POLL_MIN: Duration = Duration::from_secs(2);
const FOREGROUND_POLL_MAX: Duration = Duration::from_secs(30);
/// Allow a root's HUP handler to finish before forcing its pinned family.
const CHILD_HANGUP_GRACE: Duration = Duration::from_millis(500);
/// Total budget for hangup, escalation and an authoritative holder exit report.
const CHILD_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(3);
/// Keep a bounded tail for exact-child exit and PTY/session confirmation.
const CHILD_SHUTDOWN_CONFIRMATION_RESERVE: Duration = CHILD_HANGUP_GRACE;
/// Actual OS joins happen off-caller; ordinary shutdown shares this deadline.
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a checked close may inspect and stop a terminal's family. The
/// worker enforces it and answers by then, with the outcome or the reason
/// the inspection expired; a close that waits for a natural exit answers
/// once its teardown finishes.
const CHECKED_CLOSE_BUDGET: Duration = Duration::from_secs(3);
/// How much longer than a deadline the worker enforces itself a caller waits
/// for the worker's answer. It only detects a worker that stopped answering.
/// A caller that stopped waiting exactly at that deadline would lose the
/// answer the worker sends then, and could report a family it had already
/// killed as unconfirmed.
const WORKER_REPLY_GUARD: Duration = Duration::from_secs(2);

/// The wall-clock budget ordinary shutdown gives a terminal's family, and
/// itself, to end and confirm that end. The product always runs with
/// [`ShutdownBudget::PRODUCT`]; a test terminal starts with
/// [`ShutdownBudget::PATIENT_PRODUCT_GRACE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ShutdownBudget {
    /// Total for hangup, escalation and an authoritative holder exit report.
    deadline: Duration,
    /// How long the family may run its hangup handlers before it is stopped.
    hangup_grace: Duration,
    /// The tail of `deadline` kept to confirm the exact child's exit and the
    /// PTY session's end.
    confirmation_reserve: Duration,
    /// How long a caller of [`TerminalHandle::shutdown`] waits for the worker.
    join: Duration,
}

impl ShutdownBudget {
    const PRODUCT: Self = Self {
        deadline: CHILD_SHUTDOWN_DEADLINE,
        hangup_grace: CHILD_HANGUP_GRACE,
        confirmation_reserve: CHILD_SHUTDOWN_CONFIRMATION_RESERVE,
        join: WORKER_JOIN_TIMEOUT,
    };

    /// For a test of what shutdown decides rather than how fast a shared,
    /// loaded host runs it. Each wait in shutdown ends as soon as its
    /// condition holds, so only a step that never finishes can exhaust these
    /// budgets. That includes the hangup grace: a family that handles its
    /// hangup and exits ends it early, however long a busy host takes to run
    /// the handler. A family that ignores its hangup waits out the whole
    /// grace, so a test with one keeps [`Self::PATIENT_PRODUCT_GRACE`].
    #[cfg(any(test, feature = "test-support"))]
    pub(super) const PATIENT: Self = Self {
        deadline: Duration::from_secs(45),
        hangup_grace: Duration::from_secs(15),
        confirmation_reserve: Duration::from_secs(15),
        join: Duration::from_secs(60),
    };

    /// [`Self::PATIENT`], except that a family that ignores its hangup is
    /// stopped after the product's grace. Every test terminal starts with it.
    /// Only a lower bound on that grace is safe to assert, since a busy host
    /// only makes it last longer.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) const PATIENT_PRODUCT_GRACE: Self = Self {
        hangup_grace: CHILD_HANGUP_GRACE,
        ..Self::PATIENT
    };

    /// A new terminal's budget: [`Self::PATIENT_PRODUCT_GRACE`] in a test
    /// binary, and the product's in a daemon built with test support, as the
    /// daemon's integration tests run it.
    #[cfg(any(test, feature = "test-support"))]
    fn for_new_terminal() -> Self {
        if crate::test_binary::is_test_binary() {
            Self::PATIENT_PRODUCT_GRACE
        } else {
            Self::PRODUCT
        }
    }
}

/// A carry or shutdown waits this long for the reactor to release its reader.
const READER_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// How long a synchronized update (DEC mode 2026) may withhold output from the
/// published grid. A program brackets a frame it has to emit in several writes -
/// clearing the screen, then repainting it - so that no half-drawn frame is
/// shown; reads split that frame arbitrarily, and publishing between them
/// flashes an empty screen. Ghostty bounds the hold the same way, so a program
/// that dies or never ends the update cannot freeze its card.
const SYNCHRONIZED_OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);
/// Bells signal attention, not a count of bytes. Publish the first promptly,
/// then at most one pending reminder per interval, independently of PTY rate.
const BELL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
enum Command {
    InputClaim {
        claim: Arc<admission::Cleanup>,
        ticket: Option<admission::QueuedPress>,
        command: Box<Command>,
    },
    Admitted {
        permit: Arc<admission::Permit>,
        command: Box<Command>,
    },
    Interrupt(Option<KeyInput>),
    OrderedInput {
        generation: u64,
        // Lives through encoding/cancellation, not through PTY consumption.
        admission: Option<Arc<u64>>,
        input: Box<Command>,
    },

    Input(Vec<u8>),
    Paste(String, PasteOrigin),
    Key(KeyInput),
    Mouse(MouseInput),
    ReadViewport {
        position: ViewportPosition,
        /// `None` reads as many rows as the terminal has.
        rows: Option<u16>,
        share_rows: bool,
        reply: Sender<Result<Arc<RenderSnapshot>, String>>,
    },
    Focus(bool),
    Resize(TerminalSize),
    Scroll(ScrollCommand),
    SetTheme(TerminalTheme, crate::terminal::TerminalMinimumContrast),
    ClearScrollback,
    CopySelection {
        request: uuid::Uuid,
        selection: super::SearchMatch,
    },
    Search {
        owner: Option<u64>,
        request: u64,
        query: String,
        case_sensitive: bool,
        latest: Arc<AtomicU64>,
    },
    Hide,
    Reveal,
    Hibernate,
    Restore {
        visible: bool,
    },
    ObserveAgent(Sender<ForegroundObservation>),
    PrepareInputHandoff {
        token: Arc<AtomicBool>,
        resumed: Sender<Result<(), String>>,
        reply: Sender<Result<(), InputHandoffRefusal>>,
    },
    PrepareUpgrade(Sender<Result<UpgradeSnapshot, InputHandoffRefusal>>),
    PreviewUpgrade(Sender<Result<UpgradePreview, String>>),
    Carry {
        socket: PathBuf,
        reply: Sender<Result<Carried, String>>,
    },
    PreserveForRestart(Sender<Result<(), String>>),
    ObserveAgentProcess(Sender<Option<AgentProcess>>),
    ApplyAgentActivity {
        process: Box<AgentProcess>,
        activity: Option<crate::agent::Activity>,
        title: Option<String>,
        reply: Sender<Option<crate::agent::Activity>>,
        deadline: std::time::Instant,
    },
    CloseChecked {
        allow_active: bool,
        deadline: std::time::Instant,
        reply: Sender<super::ipc::TerminalCloseResult>,
    },
    /// Explicitly retire a terminal whose root already exited without
    /// signalling any unproved lingering processes.
    AbandonExited {
        reply: Sender<super::ipc::TerminalCloseResult>,
    },
    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(test), allow(dead_code))]
    Shutdown,
}

/// Input a terminal has accepted but not yet settled, which an update's
/// preparation waits for rather than checkpoint it unsent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputSettling {
    /// Bytes the program in it has not read yet.
    Input,
    /// A reply the terminal owes the program, such as a cursor report.
    Reply,
    /// A key or button whose release it could not send.
    HeldInput,
    /// Input or a control it accepted and has not handled yet.
    Control,
}

/// Why a terminal could not be prepared for an update or input handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputHandoffRefusal {
    message: String,
    settling: bool,
}

impl InputHandoffRefusal {
    fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            settling: false,
        }
    }

    fn settling(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            settling: true,
        }
    }

    /// The cut was refused only because input or a reply was still on its
    /// way, which settles by itself or once the program reads; trying again
    /// later can succeed. The terminal resumed as it was.
    pub fn is_settling(&self) -> bool {
        self.settling
    }
}

impl std::fmt::Display for InputHandoffRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InputHandoffRefusal {}

impl InputSettling {
    const SETTLED: u8 = 0;

    fn published(self) -> u8 {
        match self {
            Self::Input => 1,
            Self::Reply => 2,
            Self::HeldInput => 3,
            Self::Control => 4,
        }
    }

    fn from_published(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Input),
            2 => Some(Self::Reply),
            3 => Some(Self::HeldInput),
            4 => Some(Self::Control),
            _ => None,
        }
    }
}

/// Reversible process freeze. Dropping an uncommitted snapshot resumes its
/// exact pidfd-bound family; only committed handoff is allowed to kill it.
pub struct UpgradeSnapshot {
    pub hint: Option<String>,
    pub active: bool,
    pub size: TerminalSize,
    pub theme: TerminalTheme,
    pub minimum_contrast: crate::terminal::TerminalMinimumContrast,
    family: FrozenFamily,
}

impl UpgradeSnapshot {
    pub fn only_agent_tree(&self, pid: i32) -> bool {
        self.family.only_agent_tree(pid)
    }

    pub fn stop(&mut self) -> Result<(), String> {
        self.family
            .kill(std::time::Instant::now() + std::time::Duration::from_secs(10))
    }
}

/// What preparing an update would find in a terminal, read without stopping
/// its processes, so an update's review can say what its preparation will
/// refuse. Its processes keep running, so this predicts an
/// [`UpgradeSnapshot`] rather than proving one.
pub struct UpgradePreview {
    pub hint: Option<String>,
    pub active: bool,
    /// The agent in the foreground, as of the same look.
    pub agent: Option<AgentProcess>,
    /// Why preparing would refuse to checkpoint the terminal, as it found it.
    pub refusal: Option<String>,
    family: ObservedFamily,
}

/// What checkpointing a terminal for an update decides on: what it last
/// observed, and whether its processes are only an agent's.
pub trait UpgradeView {
    fn hint(&self) -> Option<&str>;
    fn active(&self) -> bool;
    fn only_agent_tree(&self, pid: i32) -> bool;
}

impl UpgradeView for UpgradeSnapshot {
    fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
    fn active(&self) -> bool {
        self.active
    }
    fn only_agent_tree(&self, pid: i32) -> bool {
        UpgradeSnapshot::only_agent_tree(self, pid)
    }
}

impl UpgradeView for UpgradePreview {
    fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
    fn active(&self) -> bool {
        self.active
    }
    fn only_agent_tree(&self, pid: i32) -> bool {
        self.family.only_agent_tree(pid)
    }
}

/// What a successor needs to show a carried terminal as it was.
#[derive(Clone, Debug)]
pub struct Carried {
    pub size: TerminalSize,
    pub theme: TerminalTheme,
    pub minimum_contrast: crate::terminal::TerminalMinimumContrast,
    /// The conversation its agent was last seen in, as of the carry.
    pub hint: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum ScrollCommand {
    Top,
    Bottom,
    Delta(isize),
    Row(usize),
}

#[derive(Debug)]
enum PtyMessage {
    Bytes(Vec<u8>),
    Eof,
    Error(String),
}

/// An exact root exit can be observed even when the holder cannot report its
/// wait status. A wait failure carries no such observation.
type ChildExit = Result<Option<ExitStatus>, String>;

#[derive(Debug)]
enum WorkerEvent {
    Command(Option<Command>),
    Pty(Option<PtyMessage>),
    ChildExit(Option<ChildExit>),
    Capture,
    /// Foreground observation or a synchronized update's hold came due.
    Timer,
}

#[derive(Debug)]
enum Effect {
    PtyWrite(Vec<u8>),
    Bell,
    Title(String),
    WorkingDirectoryChanged,
    ClipboardWrite(crate::terminal::ProgramClipboard, String),
}

/// Collapse parser metadata before it can allocate one effect per escape or
/// bell byte. PTY replies remain ordered and lossless; titles and cwd describe
/// the final parser state of this batch.
#[derive(Default)]
struct Effects {
    replaying: bool,
    ordered: Vec<Effect>,
    bell: bool,
    title: Option<usize>,
    cwd: bool,
}

impl Effects {
    fn push(&mut self, effect: Effect) {
        match effect {
            Effect::Bell => {
                if !std::mem::replace(&mut self.bell, true) {
                    self.ordered.push(Effect::Bell);
                }
            }
            Effect::WorkingDirectoryChanged => {
                if !std::mem::replace(&mut self.cwd, true) {
                    self.ordered.push(Effect::WorkingDirectoryChanged);
                }
            }
            Effect::Title(title) => {
                if let Some(index) = self.title {
                    self.ordered[index] = Effect::Title(title);
                } else {
                    self.title = Some(self.ordered.len());
                    self.ordered.push(Effect::Title(title));
                }
            }
            effect => self.ordered.push(effect),
        }
    }

    fn retain_title(&mut self) {
        let old = std::mem::take(self);
        for effect in old.ordered {
            if matches!(effect, Effect::Title(_)) {
                self.push(effect);
            }
        }
    }
}

#[derive(Default)]
struct Bell {
    pending: bool,
    next: Option<std::time::Instant>,
}

impl Bell {
    fn take_ready(&mut self, now: std::time::Instant) -> bool {
        if self.pending && self.next.is_none_or(|next| now >= next) {
            self.pending = false;
            self.next = Some(now + BELL_INTERVAL);
            true
        } else {
            false
        }
    }

    fn release_after(&self) -> Option<Duration> {
        self.pending.then(|| {
            self.next.map_or(Duration::ZERO, |next| {
                next.saturating_duration_since(std::time::Instant::now())
            })
        })
    }
}

/// What programs copied, on its way to the clipboard. Only what a clipboard
/// ends up holding matters, so a program that copies faster than
/// `PROGRAM_CLIPBOARD_INTERVAL` has the copies in between left out.
#[derive(Default)]
struct ProgramCopies {
    pending: Vec<(ProgramClipboard, String)>,
    next: Option<Instant>,
}

impl ProgramCopies {
    fn push(&mut self, clipboard: ProgramClipboard, text: String) {
        self.pending.retain(|(waiting, _)| *waiting != clipboard);
        self.pending.push((clipboard, text));
    }

    fn take_ready(&mut self, now: Instant) -> Vec<(ProgramClipboard, String)> {
        if self.pending.is_empty() || self.next.is_some_and(|next| now < next) {
            return Vec::new();
        }
        self.next = Some(now + PROGRAM_CLIPBOARD_INTERVAL);
        std::mem::take(&mut self.pending)
    }

    fn release_after(&self) -> Option<Duration> {
        (!self.pending.is_empty()).then(|| {
            self.next.map_or(Duration::ZERO, |next| {
                next.saturating_duration_since(Instant::now())
            })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    Visible,
    Hidden,
    Hibernated,
}

/// The visibility the host last asked a live worker for, until the worker
/// applies it.
///
/// Host visibility is a level, not an edge: only the newest request matters,
/// so it is a slot the worker reconciles rather than a command in its bounded
/// queue. A queued request could be refused when the queue is full, and a
/// refused reveal left the worker hidden, capturing nothing, while a client
/// showed it. It could also be overtaken: a reveal accepted while an earlier
/// hide waited in the queue was undone by that hide.
struct PendingVisibility(AtomicU8);

impl PendingVisibility {
    const NONE: u8 = 0;

    fn new() -> Self {
        Self(AtomicU8::new(Self::NONE))
    }

    fn set(&self, visibility: Visibility) {
        let encoded = match visibility {
            Visibility::Visible => 1,
            Visibility::Hidden => 2,
            Visibility::Hibernated => 3,
        };
        self.0.store(encoded, Ordering::Release);
    }

    fn take(&self) -> Option<Visibility> {
        Self::decode(self.0.swap(Self::NONE, Ordering::AcqRel))
    }

    fn decode(encoded: u8) -> Option<Visibility> {
        match encoded {
            1 => Some(Visibility::Visible),
            2 => Some(Visibility::Hidden),
            3 => Some(Visibility::Hibernated),
            _ => None,
        }
    }
}

type WakeCallback = dyn Fn(TerminalWake) + Send + Sync + 'static;

enum ArchivePhase {
    Live,
    Preparing,
    Frozen {
        history: Result<archive::History, String>,
        events: Arc<Sender<TerminalEvent>>,
    },
    Released,
}

struct ArchiveViewport {
    generation: u64,
    omitted: u64,
}

struct RetainedHolder {
    holder: holder::Holder,
    natural_cleanup: Option<NaturalCleanup>,
}

impl Drop for RetainedHolder {
    fn drop(&mut self) {
        if self.natural_cleanup.is_some() && self.holder.registered() {
            // Daemon shutdown leaves the original holder and its cached
            // screen available to a successor without waiting for the jobs.
            self.holder.leave_after_unconfirmed_shutdown();
        }
    }
}

struct NaturalCleanup {
    child: Arc<holder::HeldChild>,
    child_identity: Option<Arc<RootIdentity>>,
    completion: TerminalEvent,
    events: Arc<Sender<TerminalEvent>>,
}

type ArchiveObserver = dyn Fn(TerminalEvent) + Send + Sync;

/// Dispatches live and completed terminals' subscriber callbacks off-thread.
///
/// A completed terminal has no worker, so its commands execute on whichever
/// thread sends them, and the daemon sends them while holding the host mutex
/// its wake and event callbacks lock. Calling either inline deadlocks that
/// thread against itself and, behind it, every other user of the host. The
/// same shared thread delivers live semantic events without an idle monitor
/// thread per terminal. Each terminal's events retain their publication order.
type Notice = Box<dyn FnOnce() + Send>;

fn event_notifier() -> Result<&'static Sender<Notice>, String> {
    static NOTIFIER: ServiceInit<Sender<Notice>> = ServiceInit::new();
    NOTIFIER.get_or_try_init(|| {
        let (notices, pending) = crossbeam_channel::unbounded::<Notice>();
        thread::Builder::new()
            .name("terminal-event-notify".into())
            .spawn(move || {
                for notice in pending {
                    // Isolate subscriber panics so later terminals still
                    // receive metadata and completion notifications.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(notice));
                }
            })
            .map_err(|error| format!("start shared terminal event monitor: {error}"))?;
        Ok(notices)
    })
}

fn notify_archived(notice: impl FnOnce() + Send + 'static) {
    match event_notifier() {
        Ok(notifier) => {
            let _ = notifier.send(Box::new(notice));
        }
        Err(error) => tracing::error!(%error, "terminals cannot notify their subscribers"),
    }
}

/// Returns once every notice queued before this call has run.
#[cfg(any(test, feature = "test-support"))]
pub fn flush_archived_notices() {
    let (done, flushed) = crossbeam_channel::bounded(1);
    notify_archived(move || {
        let _ = done.send(());
    });
    flushed
        .recv_timeout(Duration::from_secs(5))
        .expect("the archive notifier stalled");
}

#[derive(Default)]
struct InputOrder {
    /// Ownership change or checked close has fenced admission until its outcome is known.
    handoff: bool,
    prepared_input: Option<Arc<AtomicBool>>,
    cleanup_sealed: bool,
    generation: u64,
    interrupt_key: Option<KeyInput>,
    interrupt_claim: Option<Arc<admission::Cleanup>>,
    interrupt_ticket: Option<admission::QueuedPress>,
    next_sequence: u64,
    pending: VecDeque<Weak<u64>>,
}

impl InputOrder {
    fn next_sequence(&mut self) -> u64 {
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .expect("terminal input admission order exhausted");
        self.next_sequence
    }

    fn track_input(&mut self) -> Arc<u64> {
        // At most one ticket per accepted ordinary input command, plus the
        // current admission attempt while this same lock is held. Tickets do
        // not retain encoded byte credits or wait for the child to read.
        self.pending.retain(|ticket| ticket.strong_count() != 0);
        let ticket = Arc::new(self.next_sequence());
        self.pending.push_back(Arc::downgrade(&ticket));
        ticket
    }

    fn earliest_pending(&mut self) -> Option<u64> {
        while let Some(front) = self.pending.front() {
            if let Some(ticket) = front.upgrade() {
                return Some(*ticket);
            }
            self.pending.pop_front();
        }
        None
    }
}

#[derive(Clone, Copy)]
enum WaitingAgent {
    Watching(AgentProcessIdentity),
    Exited(AgentProcessIdentity),
}

impl WaitingAgent {
    fn process(self) -> AgentProcessIdentity {
        match self {
            Self::Watching(process) | Self::Exited(process) => process,
        }
    }
}

struct PublishedState {
    execution_instance: uuid::Uuid,
    snapshot: ArcSwap<RenderSnapshot>,
    published_generation: AtomicU64,
    acknowledged_generation: AtomicU64,
    capture_tx: Sender<()>,
    capture_rx: Receiver<()>,
    activity: Mutex<Option<TerminalOutputActivity>>,
    agent_activity: Mutex<Option<crate::agent::Activity>>,
    agent_process: Mutex<Option<AgentProcess>>,
    last_agent: Mutex<last_agent::LastAgent>,
    waiting_agent: Mutex<Option<WaitingAgent>>,
    agent_observer: OnceLock<Arc<dyn Fn() + Send + Sync>>,
    semantic_events: OnceLock<Weak<Sender<TerminalEvent>>>,
    searches: Mutex<HashMap<Option<u64>, Weak<AtomicU64>>>,
    archive: Mutex<ArchivePhase>,
    archive_viewport: OnceLock<ArchiveViewport>,
    archive_ready: Condvar,
    archive_observer: OnceLock<Arc<ArchiveObserver>>,
    event_observer: Mutex<Option<Arc<ArchiveObserver>>>,
    completed: AtomicBool,
    /// The worker has seen its root exit, whether or not jobs the root
    /// started still keep the terminal open.
    root_exited: AtomicBool,
    completion_observer: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(target_os = "macos")]
    completed_screen_cached: AtomicBool,
    /// An adopted original has not proved its startup commit. Its raw prefix
    /// and parked reader remain on the original worker until explicit Close.
    startup_unresolved: AtomicBool,
    /// An installed update still holds the promotion ticket. Even checked
    /// Close cannot act on the original before the ticket is released.
    startup_parked: AtomicBool,
    startup_diagnostic: Mutex<Option<String>>,
    #[cfg(any(test, feature = "test-support"))]
    test_fail_startup_commit: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    test_startup_probe: Mutex<Option<Sender<(Vec<u8>, bool, bool)>>>,
    #[cfg(test)]
    test_before_transcript: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    shutdown_requested: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_census_failure: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_census_delay: Mutex<Option<Sender<Duration>>>,
    #[cfg(any(test, feature = "test-support"))]
    shutdown_budget: Mutex<ShutdownBudget>,
    #[cfg(any(test, feature = "test-support"))]
    test_holder_reservation: Mutex<Option<crate::daemon::child_reaper::Reservation>>,
    interrupt_requested: AtomicBool,
    /// What the worker last found still settling in its input, published
    /// each time it waits, so asking costs the worker nothing: no command,
    /// no queue slot, no lock it takes.
    input_settling: AtomicU8,
    input_order: Mutex<InputOrder>,
    command_budget: OnceLock<Arc<admission::Budget>>,
    input_storage: admission::StoragePool,
    priority_permit: Arc<admission::Permit>,
    cleanup_pool: admission::CleanupPool,
    cleanup_commands: Mutex<VecDeque<(Arc<admission::Cleanup>, u64, Command)>>,
    priority_close: Mutex<Option<Command>>,
    #[cfg(any(test, feature = "test-support"))]
    close_inspection_gate: Mutex<Option<(Sender<Instant>, Receiver<()>)>>,
    #[cfg(any(test, feature = "test-support"))]
    test_input_root_pidfd: OnceLock<PinnedProcess>,
    /// Final result ownership survives emulator teardown and daemon crashes.
    retained_holder: Mutex<Option<RetainedHolder>>,
    completed_without_status: OnceLock<TerminalExit>,
    holder_identity: OnceLock<super::holder::Record>,
    launch_directory: OnceLock<(holder::LaunchDirectoryPin, PinnedProcess)>,
    original_holder_process: OnceLock<Arc<PinnedProcess>>,
    original_holder_role: OnceLock<crate::daemon::holder_registry::OriginalRole>,
    // The source descriptors pin both identities through terminal retirement;
    // numeric inode receipts alone cannot distinguish later inode reuse.
    transcript_location: OnceLock<crate::transcript_location::ValidatedTranscript>,
    /// The newest generation a wake has already announced to the subscriber
    /// side of this protocol.
    ///
    /// Announcing each published generation exactly once is still one wake per
    /// drawn frame, because `capture_if_ready` withholds the next capture until
    /// that generation is acknowledged. A "a wake is pending" flag measured the
    /// same thing but could only be cleared by an acknowledgement, so an edge
    /// its callback dropped - a repaint broadcast while no subscriber was
    /// visible - suppressed every later generation, including the capture a
    /// reveal forces.
    announced_generation: AtomicU64,
    visible: AtomicBool,
    /// What [`TerminalHandle::set_host_visibility`] last asked a live worker
    /// for, until the worker applies it.
    host_visibility: PendingVisibility,
    /// The newest generation published before the worker last stopped
    /// showing the terminal. `visible` turns on when a reveal starts, before
    /// its capture is published or while a synchronized update holds it back;
    /// until a later generation is published, the screen is from before.
    hidden_through: AtomicU64,
    wake: Arc<WakeCallback>,
    output_observer: OnceLock<Arc<dyn Fn(u64) + Send + Sync>>,
    output_armed: AtomicBool,
}

impl PublishedState {
    fn has_retained_holder(&self) -> bool {
        self.retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    fn can_release_retained_holder(&self) -> bool {
        let retained = self
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        retained.as_ref().is_none_or(|retained| {
            retained.natural_cleanup.is_some() || self.completed.load(Ordering::Acquire)
        })
    }

    fn publish_released_archive_if_available(&self) {
        let archive = match self.archive.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        };
        if let Some(mut archive) = archive {
            *archive = ArchivePhase::Released;
            self.archive_ready.notify_all();
        }
    }

    fn mark_completed(&self) {
        if let Some(observer) = self.record_completed(None) {
            observer();
        }
    }

    fn record_completed(&self, event: Option<&TerminalEvent>) -> Option<Box<dyn FnOnce() + Send>> {
        let mut observer = self
            .completion_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if matches!(event, Some(TerminalEvent::CompletedWithoutStatus)) {
            self.completed_without_status.get_or_init(|| TerminalExit {
                code: None,
                signal: None,
                occurred_at_unix_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
                    .unwrap_or_default(),
            });
        }
        self.completed.store(true, Ordering::Release);
        observer.take()
    }

    fn release_retained_holder(&self) {
        *self.archive.lock().unwrap_or_else(|p| p.into_inner()) = ArchivePhase::Released;
        self.archive_ready.notify_all();
        let holder = self
            .retained_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        drop(holder);
    }

    fn new(visible: bool, wake: Arc<WakeCallback>) -> Self {
        let (capture_tx, capture_rx) = crossbeam_channel::bounded(1);
        let cleanup_pool = admission::CleanupPool::new(capture_tx.clone());
        Self {
            snapshot: ArcSwap::from_pointee(RenderSnapshot::empty()),
            execution_instance: uuid::Uuid::new_v4(),
            published_generation: AtomicU64::new(0),
            acknowledged_generation: AtomicU64::new(0),
            capture_tx,
            capture_rx,
            activity: Mutex::new(None),
            agent_activity: Mutex::new(None),
            agent_process: Mutex::new(None),
            last_agent: Mutex::default(),
            waiting_agent: Mutex::new(None),
            agent_observer: OnceLock::new(),
            semantic_events: OnceLock::new(),
            searches: Mutex::new(HashMap::new()),
            archive: Mutex::new(ArchivePhase::Live),
            archive_viewport: OnceLock::new(),
            archive_ready: Condvar::new(),
            archive_observer: OnceLock::new(),
            event_observer: Mutex::new(None),
            completed: AtomicBool::new(false),
            root_exited: AtomicBool::new(false),
            completion_observer: Mutex::new(None),
            #[cfg(target_os = "macos")]
            completed_screen_cached: AtomicBool::new(false),
            startup_unresolved: AtomicBool::new(false),
            startup_parked: AtomicBool::new(false),
            startup_diagnostic: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            test_fail_startup_commit: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            test_startup_probe: Mutex::new(None),
            #[cfg(test)]
            test_before_transcript: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            shutdown_census_failure: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-support"))]
            shutdown_census_delay: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            // Tests reach most terminals through code that creates and shuts
            // them down itself, so every test binary's terminal starts patient.
            // A test that needs another budget sets it before shutdown.
            shutdown_budget: Mutex::new(ShutdownBudget::for_new_terminal()),
            #[cfg(any(test, feature = "test-support"))]
            test_holder_reservation: Mutex::new(None),
            interrupt_requested: AtomicBool::new(false),
            input_settling: AtomicU8::new(InputSettling::SETTLED),
            input_order: Mutex::new(InputOrder::default()),
            command_budget: OnceLock::new(),
            input_storage: admission::StoragePool::ordinary(),
            priority_permit: admission::Permit::generated(
                admission::StoragePool::ordinary().reserve(128, 4).unwrap(),
            ),
            cleanup_pool,
            cleanup_commands: Mutex::new(VecDeque::new()),
            priority_close: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            close_inspection_gate: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            test_input_root_pidfd: OnceLock::new(),
            retained_holder: Mutex::new(None),
            completed_without_status: OnceLock::new(),
            holder_identity: OnceLock::new(),
            launch_directory: OnceLock::new(),
            original_holder_process: OnceLock::new(),
            original_holder_role: OnceLock::new(),
            transcript_location: OnceLock::new(),
            announced_generation: AtomicU64::new(0),
            visible: AtomicBool::new(visible),
            host_visibility: PendingVisibility::new(),
            hidden_through: AtomicU64::new(0),
            wake,
            output_observer: OnceLock::new(),
            output_armed: AtomicBool::new(false),
        }
    }

    fn request_interrupt(&self, key: Option<KeyInput>) -> bool {
        let mut order = self.input_order.lock().unwrap_or_else(|p| p.into_inner());
        if order.handoff || self.shutdown_requested.load(Ordering::Acquire) {
            return false;
        }
        let prepared = if let Some(input) = &key {
            let Some(prepared) = self.cleanup_pool.press(admission::Identity::key(input)) else {
                return false;
            };
            Some(prepared)
        } else {
            None
        };
        if let Some((claim, ticket)) = prepared {
            order.interrupt_ticket = ticket;
            order.interrupt_claim = Some(claim);
        } else {
            order.interrupt_ticket = None;
            order.interrupt_claim = None;
        }
        order.generation = order
            .generation
            .checked_add(1)
            .expect("terminal input generation exhausted");
        order.interrupt_key = key;
        self.interrupt_requested.store(true, Ordering::Release);
        let _ = self.capture_tx.try_send(());
        true
    }

    fn take_cleanup_command(&self, ready_only: bool) -> Option<Command> {
        // Match producer lock order: admission before the reserved mailbox.
        // A later owned up cannot overtake earlier accepted input merely
        // because its own down has already encoded. Earlier input only needs
        // to encode or be explicitly canceled; backpressured bytes stay FIFO.
        let mut order = self.input_order.lock().unwrap_or_else(|p| p.into_inner());
        let earliest = order.earliest_pending();
        let mut commands = self
            .cleanup_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let index = commands.iter().position(|(claim, sequence, _)| {
            !ready_only || claim.ready() && earliest.is_none_or(|pending| pending >= *sequence)
        })?;
        let (claim, _, command) = commands.remove(index).unwrap();
        Some(Command::InputClaim {
            claim,
            ticket: None,
            command: Box::new(command),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn use_product_shutdown_for_test(&self) {
        *self
            .shutdown_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ShutdownBudget::PRODUCT;
    }

    fn shutdown_budget(&self) -> ShutdownBudget {
        #[cfg(any(test, feature = "test-support"))]
        return *self
            .shutdown_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        #[cfg(not(any(test, feature = "test-support")))]
        ShutdownBudget::PRODUCT
    }

    fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        // Wake the same select loop as capture credit. A full wake channel
        // already guarantees a pending event; shutdown cannot wait on input.
        let _ = self.capture_tx.try_send(());
    }

    fn settle_startup(&self) {
        self.startup_parked.store(false, Ordering::Release);
        self.startup_unresolved.store(false, Ordering::Release);
    }

    fn prepare_search(&self, owner: Option<u64>, request: u64) -> Arc<AtomicU64> {
        let mut searches = self.searches.lock().unwrap_or_else(|p| p.into_inner());
        // Only queued or active searches retain their cancellation token.
        searches.retain(|_, token| token.strong_count() > 0);
        let latest = searches
            .get(&owner)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let latest = Arc::new(AtomicU64::new(request));
                searches.insert(owner, Arc::downgrade(&latest));
                latest
            });
        latest.store(request, Ordering::Release);
        latest
    }

    fn archived_command(self: &Arc<Self>, command: Command) -> Result<(), TerminalSendError> {
        match command {
            Command::Admitted {
                permit: _permit,
                command,
            } => return self.archived_command(*command),
            Command::InputClaim {
                claim: _claim,
                ticket: _ticket,
                command,
            } => return self.archived_command(*command),
            Command::OrderedInput {
                admission: _admission,
                input,
                ..
            } => return self.archived_command(*input),
            _ => {}
        }
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(TerminalSendError::Closed);
        }
        // Visibility and focus belong to the retained surface, independent
        // of whether its completed scrollback could be archived. They do not
        // need the parser or history, and must not repeat a retention failure.
        let visible = match &command {
            Command::Hide | Command::Hibernate => Some(false),
            Command::Reveal => Some(true),
            Command::Restore { visible } => Some(*visible),
            Command::Focus(_) => return Ok(()),
            _ => None,
        };
        if let Some(visible) = visible {
            // HostState already offers the retained generation on reveal.
            // A wake here could reenter the host mutex held by its caller.
            self.visible.store(visible, Ordering::Release);
            return Ok(());
        }
        if !matches!(
            &command,
            Command::ReadViewport { .. }
                | Command::Search { .. }
                | Command::CopySelection { .. }
                | Command::Scroll(_)
                | Command::Resize(_)
                | Command::SetTheme(..)
                | Command::ClearScrollback
                | Command::Hide
                | Command::Hibernate
                | Command::Reveal
                | Command::Restore { .. }
                | Command::Focus(_)
        ) {
            return Err(TerminalSendError::Closed);
        }
        let mut phase = self.archive.lock().unwrap_or_else(|p| p.into_inner());
        let ArchivePhase::Frozen { history, events } = &mut *phase else {
            return Err(TerminalSendError::Closed);
        };
        let events = events.clone();
        let result = match history {
            Err(message) => match command {
                Command::ReadViewport { reply, .. } => {
                    // Completion already reported the loss once. The parser
                    // is gone; its final retained screen is still readable,
                    // even when no scrollback could replace it.
                    let _ = reply.send(Ok(self.snapshot.load_full()));
                    return Ok(());
                }
                Command::Scroll(_)
                | Command::Resize(_)
                | Command::SetTheme(..)
                | Command::ClearScrollback => return Ok(()),
                Command::CopySelection { request, .. } => Some(TerminalEvent::ClipboardText {
                    request,
                    result: Err(message.clone()),
                }),
                _ => Some(TerminalEvent::Error {
                    operation: "review completed terminal",
                    message: message.clone(),
                }),
            },
            Ok(history) => {
                match command {
                    Command::Search {
                        owner,
                        request,
                        query,
                        case_sensitive,
                        latest,
                    } => {
                        let source = history.source();
                        drop(phase);
                        let result = source
                            .search(&query, case_sensitive, || {
                                latest.load(Ordering::Acquire) != request
                            })
                            .map(|(matches, truncated)| TerminalEvent::SearchResults {
                                owner,
                                request,
                                query,
                                matches,
                                truncated,
                            });
                        if let Some(event) = result {
                            self.emit_archived(&events, event);
                        }
                        return Ok(());
                    }
                    Command::CopySelection { request, selection } => {
                        let source = history.source();
                        drop(phase);
                        self.emit_archived(
                            &events,
                            TerminalEvent::ClipboardText {
                                request,
                                result: source.copy(selection),
                            },
                        );
                        return Ok(());
                    }
                    Command::ReadViewport {
                        position,
                        rows,
                        reply,
                        ..
                    } => {
                        let _ = reply.send(Ok(history.snapshot_at(
                            position.archived_offset(history.omitted),
                            rows,
                            self.published_generation.load(Ordering::Acquire),
                        )));
                        return Ok(());
                    }
                    Command::Scroll(scroll) => history.scroll(&scroll),
                    Command::Resize(size) => history.resize(size),
                    Command::SetTheme(theme, minimum_contrast) => {
                        if !history.set_theme(theme, minimum_contrast) {
                            return Ok(());
                        }
                    }
                    Command::ClearScrollback => history.clear(),
                    _ => return Err(TerminalSendError::Closed),
                }
                let snapshot = history.snapshot(
                    self.published_generation
                        .load(Ordering::Acquire)
                        .saturating_add(1),
                );
                // Serialize mutations and publication; wake outside the lock
                // so subscriber callbacks can inspect the retained surface,
                // and off this thread because the sender may hold the host.
                let generation = snapshot.generation;
                self.snapshot.store(snapshot);
                self.published_generation
                    .store(generation, Ordering::Release);
                drop(phase);
                let published = Arc::downgrade(self);
                notify_archived(move || {
                    // Announce whatever is newest by now, so a burst of
                    // commands queued behind the host costs one redraw.
                    if let Some(published) = published.upgrade() {
                        published
                            .request_wake(published.published_generation.load(Ordering::Acquire));
                    }
                });
                return Ok(());
            }
        };
        drop(phase);
        if let Some(event) = result {
            self.emit_archived(&events, event);
        }
        Ok(())
    }

    fn emit_event(&self, events: &Sender<TerminalEvent>, event: TerminalEvent) {
        // Registration drains the startup queue under this same lock, so an
        // event cannot overtake the startup replay or be delivered twice.
        let observer = self
            .event_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(observer) = observer.as_ref().cloned() {
            // Callers can hold Host or agent-state locks. Only queue here;
            // user callbacks run on the shared dispatcher after those release.
            notify_archived(move || observer(event));
        } else {
            let _ = events.send(event);
        }
    }

    fn emit_archived(&self, events: &Sender<TerminalEvent>, event: TerminalEvent) {
        if let Some(observer) = self.archive_observer.get().cloned() {
            notify_archived(move || observer(event));
        } else {
            self.emit_event(events, event);
        }
    }

    fn set_agent_activity(&self, activity: Option<crate::agent::Activity>) {
        let mut current = self
            .agent_activity
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if *current != activity {
            *current = activity;
            // Serialize metadata and its edge, including timeout invalidation
            // from another thread. The weak sender cannot keep a dead worker's
            // semantic stream open through its host event receiver.
            if let Some(events) = self.semantic_events.get().and_then(Weak::upgrade) {
                self.emit_event(&events, TerminalEvent::AgentActivityChanged(activity));
            }
        }
    }

    fn publish(&self, snapshot: Arc<RenderSnapshot>) {
        let generation = snapshot.generation;
        // The immutable snapshot must be observable before the edge is emitted.
        self.snapshot.store(snapshot);
        self.published_generation
            .store(generation, Ordering::Release);
        self.request_wake(generation);
    }

    fn detach(&self, generation: u64) {
        self.snapshot
            .store(Arc::new(RenderSnapshot::detached(generation)));
        self.published_generation
            .store(generation, Ordering::Release);
    }

    fn request_wake(&self, generation: u64) {
        if !self.visible.load(Ordering::Acquire) {
            return;
        }
        if self
            .announced_generation
            .fetch_max(generation, Ordering::AcqRel)
            < generation
        {
            (self.wake)(TerminalWake { generation });
        }
    }

    /// Stops announcing frames and marks what is published as the screen
    /// from before, which a reveal must replace before reads can trust it.
    fn stop_presenting(&self) {
        self.visible.store(false, Ordering::Release);
        self.hidden_through.store(
            self.published_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
    }

    /// Admits presentation commands after the parser stops, even if process
    /// cleanup is still pending or no history could replace the final frame.
    fn freeze(
        &self,
        history: Result<archive::History, String>,
        events: Arc<Sender<TerminalEvent>>,
    ) {
        self.hidden_through.store(0, Ordering::Release);
        *self.archive.lock().unwrap_or_else(|p| p.into_inner()) =
            ArchivePhase::Frozen { history, events };
        self.archive_ready.notify_all();
        // Wake any `CloseChecked` parked while the worker drained PTY EOF so it
        // immediately sees `ArchivePhase::Frozen` and delegates to retained close.
        drop(
            self.priority_close
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take(),
        );
    }

    fn frozen(&self) -> bool {
        matches!(
            *self.archive.lock().unwrap_or_else(|p| p.into_inner()),
            ArchivePhase::Frozen { .. }
        )
    }

    /// Whether `snapshot`, read from this state, is the screen the worker is
    /// showing now rather than one from before it was last hidden.
    fn presents(&self, snapshot: &RenderSnapshot) -> bool {
        self.visible.load(Ordering::Acquire)
            && snapshot.generation > self.hidden_through.load(Ordering::Acquire)
    }

    /// Records the generation the subscriber drew and releases the capture
    /// credit for the next one.
    ///
    /// It re-arms nothing: a publication announces its own generation, so
    /// there is no edge for an acknowledgement to re-open.
    fn acknowledge(&self, observed_generation: u64) {
        // A subscriber cannot acknowledge a generation this worker never
        // published; that would let the capture loop run ahead of the UI.
        let observed_generation =
            observed_generation.min(self.published_generation.load(Ordering::Acquire));
        let previous = self
            .acknowledged_generation
            .fetch_max(observed_generation, Ordering::AcqRel);
        if observed_generation > previous {
            let _ = self.capture_tx.try_send(());
        }
    }
}

struct HandleInner {
    commands: CommandSender,
    events: Receiver<TerminalEvent>,
    published: Arc<PublishedState>,
    worker: Arc<joins::JoinOwner>,
}

impl Drop for HandleInner {
    fn drop(&mut self) {
        // Dropping an error/observer is not authorization to destroy an
        // adopted replay prefix. HOST owns its separate slot before commit.
        if self.published.startup_unresolved.load(Ordering::Acquire) {
            return;
        }
        self.published.request_shutdown();
        // The body can be this very thread or blocked in a callback/TLS.
        // Pending custody outlives this handle; destruction never joins here.
        joins::request(&self.worker, true, true);
    }
}

#[derive(Clone)]
pub struct TerminalHandle {
    inner: Arc<HandleInner>,
}

/// One-shot authority to activate an installed update's prepared terminal.
/// Before granting it, dropping the ticket abandons the attachment without
/// having acknowledged the original holder's replay.
pub struct ParkedTerminalPromotion {
    grant: Option<Sender<()>>,
    outcome: Receiver<Result<(), String>>,
}

impl ParkedTerminalPromotion {
    pub fn grant(&mut self) -> Result<(), String> {
        self.grant
            .take()
            .ok_or("Terminal promotion was already granted")?
            .try_send(())
            .map_err(|_| "The parked terminal ended before promotion".into())
    }

    pub fn outcome(&self) -> Result<Option<()>, String> {
        match self.outcome.try_recv() {
            Ok(result) => result.map(Some),
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(None),
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                Err("The terminal did not confirm promotion".into())
            }
        }
    }
}

struct WorkerPromotion {
    grant: Receiver<()>,
    outcome: Option<Sender<Result<(), String>>>,
}

impl WorkerPromotion {
    fn report(mut self, result: Result<(), String>) {
        let _ = self
            .outcome
            .take()
            .expect("promotion has one outcome")
            .send(result);
    }
}

impl Drop for WorkerPromotion {
    fn drop(&mut self) {
        // The startup publisher also needs an event for a disconnected
        // outcome channel if this worker unwinds before reporting.
        drop(self.outcome.take());
        crate::daemon::wake();
    }
}

/// Retirement observes actual join and the exact original holder's exit.
/// Completion or transfer to the child reaper alone is not a release receipt.
pub enum TerminalRetirement {
    Pending,
    WaitingForHolder(Arc<PinnedProcess>),
    Released,
    Retained(String),
}

/// Callback identity without retaining the worker through its own wake closure.
pub struct WeakTerminalHandle {
    inner: Weak<HandleInner>,
}

/// Real publication and callback machinery without a PTY, child or worker thread.
/// This fixture tests callback identity, not process retirement or native output.
#[cfg(any(test, feature = "test-support"))]
pub struct RenderStreamFixture {
    pub handle: TerminalHandle,
    events: Arc<Sender<TerminalEvent>>,
    commands: Receiver<Command>,
}

#[cfg(any(test, feature = "test-support"))]
impl RenderStreamFixture {
    pub fn new(wake: impl Fn(TerminalWake) + Send + Sync + 'static) -> Self {
        let (commands, pending) = command_channel(64);
        let (events, received) = crossbeam_channel::unbounded();
        let events = Arc::new(events);
        let published = Arc::new(PublishedState::new(true, Arc::new(wake)));
        let _ = published.semantic_events.set(Arc::downgrade(&events));
        Self {
            handle: TerminalHandle {
                inner: Arc::new(HandleInner {
                    commands,
                    events: received,
                    published: published.clone(),
                    worker: joins::JoinOwner::empty(published),
                }),
            },
            events,
            commands: pending,
        }
    }

    pub fn publish(&self, generation: u64) {
        let mut snapshot = RenderSnapshot::empty();
        snapshot.generation = generation;
        self.handle.inner.published.publish(Arc::new(snapshot));
    }

    /// Publishes a caller-built grid, so row identity can be controlled.
    pub fn publish_snapshot(&self, snapshot: RenderSnapshot) {
        self.handle.inner.published.publish(Arc::new(snapshot));
    }

    pub fn emit(&self, event: TerminalEvent) {
        self.handle.inner.published.emit_event(&self.events, event);
    }

    pub fn complete(&self) {
        self.handle.inner.published.mark_completed();
    }

    /// Reports the agent the worker would observe in the foreground.
    pub fn set_agent_activity(&self, activity: Option<crate::agent::Activity>) {
        self.handle.inner.published.set_agent_activity(activity);
    }

    pub fn acknowledged_generation(&self) -> u64 {
        self.handle
            .inner
            .published
            .acknowledged_generation
            .load(Ordering::Acquire)
    }

    pub fn queued_commands(&self) -> usize {
        self.commands.len()
    }

    /// Lets a test publish concurrently with a pending viewport capture.
    pub fn answer_viewport_read(&self, before_reply: impl FnOnce()) {
        let command = self.commands.recv_timeout(Duration::from_secs(5)).unwrap();
        let Command::Admitted {
            permit: _permit,
            command,
        } = command
        else {
            panic!("expected an admitted worker command");
        };
        let Command::ReadViewport { reply, .. } = *command else {
            panic!("expected a viewport read");
        };
        before_reply();
        reply.send(Ok(self.handle.snapshot())).unwrap();
    }

    /// Takes what a worker would apply next: the host's pending visibility
    /// request, or else the last queued command that sets visibility. Returns
    /// whether it leaves the worker visible. Queued commands are drained.
    pub fn drain_visibility(&self) -> Option<bool> {
        fn visibility(command: &Command) -> Option<bool> {
            match command {
                Command::Admitted { command, .. } => visibility(command),
                Command::Hide | Command::Hibernate => Some(false),
                Command::Reveal => Some(true),
                Command::Restore { visible } => Some(*visible),
                _ => None,
            }
        }
        let queued = self
            .commands
            .try_iter()
            .fold(None, |visible, command| visibility(&command).or(visible));
        self.handle
            .inner
            .published
            .host_visibility
            .take()
            .map(|pending| pending == Visibility::Visible)
            .or(queued)
    }

    /// Takes the host's visibility request the worker has not applied yet.
    pub fn take_host_visibility(&self) -> Option<super::ipc::TerminalVisibility> {
        use super::ipc::TerminalVisibility;
        self.handle
            .inner
            .published
            .host_visibility
            .take()
            .map(|pending| match pending {
                Visibility::Visible => TerminalVisibility::Visible,
                Visibility::Hidden => TerminalVisibility::Hidden,
                Visibility::Hibernated => TerminalVisibility::Hibernated,
            })
    }
}

impl WeakTerminalHandle {
    pub fn upgrade(&self) -> Option<TerminalHandle> {
        self.inner.upgrade().map(|inner| TerminalHandle { inner })
    }
}

impl std::fmt::Debug for TerminalHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalHandle")
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

fn is_interrupt_key(key: &KeyInput) -> bool {
    key.modifiers.control
        && !key.modifiers.alt
        && !key.modifiers.super_key
        && matches!(key.key, TerminalKey::Character('c' | 'C'))
        // Compound text is ordinary input, not the fixed-size priority key.
        && key.text.as_ref().is_none_or(|text| text.chars().nth(1).is_none())
}

fn command_storage_bound(command: &Command) -> Option<Option<usize>> {
    match command {
        Command::Admitted { command, .. } | Command::InputClaim { command, .. } => {
            command_storage_bound(command)
        }
        Command::OrderedInput { input, .. } => command_storage_bound(input),
        Command::Input(bytes) => Some(Some(bytes.len())),
        Command::Paste(text, _) => Some(text.len().checked_add(BRACKETED_PASTE_FRAME_BYTES)),
        Command::Key(input) if input.action == KeyAction::Tap => {
            Some(key_storage_bound(input).and_then(|bound| bound.checked_add(128)))
        }
        Command::Key(input) => Some(key_storage_bound(input)),
        Command::Mouse(_) | Command::Focus(_) | Command::SetTheme(..) => Some(Some(128)),
        _ => None,
    }
}

fn key_storage_bound(input: &KeyInput) -> Option<usize> {
    input.text.as_ref().map_or(Some(128), |text| {
        text.len()
            .checked_mul(8)
            .and_then(|length| length.checked_add(128))
    })
}

fn command_pair(command: &Command) -> Option<(admission::Identity, KeyAction)> {
    match command {
        Command::Admitted { command, .. } | Command::InputClaim { command, .. } => {
            command_pair(command)
        }
        Command::OrderedInput { input, .. } => command_pair(input),
        Command::Key(input) if input.action != KeyAction::Tap => {
            Some((admission::Identity::key(input), input.action))
        }
        Command::Mouse(input) if input.action != MouseAction::Motion => {
            let button = input.button?;
            if matches!(button, MouseButton::WheelUp | MouseButton::WheelDown) {
                return None;
            }
            Some((
                admission::Identity::Mouse(button),
                if input.action == MouseAction::Release {
                    KeyAction::Release
                } else {
                    KeyAction::Press
                },
            ))
        }
        _ => None,
    }
}

fn is_cancelable_input_before(command: &Command, boundary: u64) -> bool {
    match command {
        Command::Admitted { command, .. } | Command::InputClaim { command, .. } => {
            is_cancelable_input_before(command, boundary)
        }
        Command::OrderedInput {
            generation, input, ..
        } => *generation < boundary && is_cancelable_input_before(input, boundary),
        // A press may already be consumed. Preserve key and button releases
        // while canceling bulk input, so raw/extended apps never keep a key or
        // button pressed merely because Ctrl+C overtook its queued release.
        Command::Key(key) if key.action == KeyAction::Release => false,
        Command::Mouse(mouse) if mouse.action == MouseAction::Release => false,
        Command::Input(_) | Command::Paste(..) | Command::Key(_) | Command::Mouse(_) => true,
        _ => false,
    }
}

/// The handles' end of a worker's command queue. The worker's end drops every
/// command still queued as it goes, with the reply its caller waits on. A
/// bounded crossbeam channel would keep them for as long as a handle lives, and
/// a caller waiting on one would never return. So the queue has no bound of its
/// own: [`TerminalHandle::command_budget`] admits `capacity` commands.
struct CommandSender {
    queue: Sender<Command>,
    capacity: usize,
}

impl CommandSender {
    /// Queues an admitted command, unless the worker is gone.
    fn send(&self, command: Command) -> Result<(), TerminalSendError> {
        self.queue
            .send(command)
            .map_err(|_| TerminalSendError::Closed)
    }
}

fn command_channel(capacity: usize) -> (CommandSender, Receiver<Command>) {
    let (queue, commands) = crossbeam_channel::unbounded();
    let capacity = capacity.max(1);
    (CommandSender { queue, capacity }, commands)
}

struct WorkerCompletion {
    event: Option<TerminalEvent>,
    /// Natural exit/drain, checked teardown or committed carry released ownership.
    ownership_released: bool,
    natural_close: Option<(NaturalClose, bool)>,
    retained_holder: Option<RetainedHolder>,
}

struct NaturalClose {
    deadline: Instant,
    reply: Sender<super::ipc::TerminalCloseResult>,
}

enum CheckedClose {
    Finished(super::ipc::TerminalCloseResult),
    AwaitNaturalExit,
}

struct InputHandoff {
    token: Arc<AtomicBool>,
    resumed: Option<Sender<Result<(), String>>>,
}

struct ViewportRead {
    position: ViewportPosition,
    rows: Option<u16>,
    share_rows: bool,
    reply: Sender<Result<Arc<RenderSnapshot>, String>>,
    _permit: Option<Arc<admission::Permit>>,
}

struct Worker {
    terminal_id: crate::model::TerminalId,
    launch: LaunchRecipe,
    resume_hint: Option<String>,
    /// The last hint a look found and the agent it was for, kept through a look
    /// that found none.
    last_named: Option<(String, crate::model::agent_recovery::AgentProcessIdentity)>,
    conversation_reports: Option<conversation_reports::Reports>,
    reported_session: Option<reports::ReportedSession>,
    resume_foreground: Option<libc::pid_t>,
    /// Current timer interval for foreground observation. Grows while the
    /// foreground process group is unchanged and no agent was found.
    foreground_poll: Duration,
    last_foreground_observation: std::time::Instant,
    agent_provider: Option<crate::agent::Provider>,
    agent_process: Option<AgentProcess>,
    display_title: String,
    /// The terminal's title as it last reported it, without an agent's
    /// activity glyph. A change means a command started or ended, or an
    /// agent renamed its work, even while what shows stays the same.
    reported_title: String,
    /// What the provider calls the conversation of the agent running here,
    /// which names an agent that sets no title of its own.
    agent_conversation_title: Option<String>,
    /// The directory retains the last report while foreground discovery
    /// temporarily loses the process. Only a confirmed observation clears it.
    published_conversation_title: Option<String>,
    /// The agent that report came from: another one here withdraws it.
    published_conversation_agent: Option<crate::model::agent_recovery::AgentProcessIdentity>,
    /// The activity the last title showed, so that only a change of it, not
    /// each frame of a spinner, observes the foreground again.
    title_activity: Option<crate::agent::Activity>,
    /// The title the terminal held while an agent last ran. A shell that sets
    /// none leaves it behind when the agent exits, and it is not the shell's.
    agent_left_title: Option<String>,
    agent_exited: bool,
    exit_completion: Option<TerminalEvent>,
    pty_eof: bool,
    natural_close: Option<NaturalClose>,
    terminal: Terminal<'static>,
    scrollback_compression: Option<scrollback_compression::IdleCompression>,
    theme: Rc<Cell<TerminalTheme>>,
    minimum_contrast: crate::terminal::TerminalMinimumContrast,
    key_encoder: KeyEncoder,
    mouse_encoder: MouseEncoder,
    effects: Rc<RefCell<Effects>>,
    bell: Bell,
    program_copies: ProgramCopies,
    visual: Option<VisualResources>,
    visibility: Visibility,
    generation: u64,
    capture_dirty: bool,
    viewport_cache: visual::ViewportCache,
    viewport_anchors: ViewportAnchors,
    pruned_rows: pruned_rows::PrunedRows,
    viewport_reads: Vec<ViewportRead>,
    force_capture: bool,
    /// When a capture was first withheld for the synchronized update still in
    /// progress. `None` while no update is holding the grid back.
    synchronized_since: Option<std::time::Instant>,
    /// Size the widget last asked for; the size a resumed or upgraded terminal
    /// is rebuilt with.
    current_size: TerminalSize,
    crash_history: Option<crash_history::Recorder>,
    /// Sizes actually in effect. A failed ioctl must never be remembered as
    /// applied: the widget re-sends the same steady-state size, and a cached
    /// failure would short-circuit that retry and leave the child on its old
    /// SIGWINCH dimensions forever.
    applied_pty_size: TerminalSize,
    applied_parser_size: TerminalSize,
    commands: Receiver<Command>,
    pty_rx: Receiver<PtyMessage>,
    events: Arc<Sender<TerminalEvent>>,
    transcript: Option<TranscriptWriter>,
    /// Effects whose preparation changes the PTY or transcript. They remain
    /// parked until the installed target owns selection.
    startup_effects: Option<StartupEffects>,
    published: Arc<PublishedState>,
    master: holder::PtyMaster,
    writer: File,
    pending_input: input_queue::PendingInput,
    writer_failed: bool,
    #[cfg(any(test, feature = "test-support"))]
    test_write_budget: Option<usize>,
    kernel_preservation_warned: bool,
    retained_commands: VecDeque<Command>,
    current_admission: Option<Arc<admission::Permit>>,
    current_input_claim: Option<Arc<admission::Cleanup>>,
    child: holder::HeldChild,
    child_exit_rx: Receiver<ChildExit>,
    child_identity: Option<RootIdentity>,
    checked_shutdown: bool,
    checked_close_started: bool,
    /// The terminal was left to its holder for a successor daemon, so ending
    /// this worker must not end its processes.
    carried: bool,
    /// The process that owns this terminal's PTY and reaps its root.
    /// Released last, once nothing here reads or writes the terminal.
    holder: holder::Holder,
    input_handoff: Option<InputHandoff>,
    reader_restart_pending: bool,
    reply_backpressured: bool,
    reader: Option<pty_reader::Task>,
    #[cfg(any(test, feature = "test-support"))]
    test_startup_queue: Option<Sender<PtyMessage>>,
    pty_capacity: usize,
}

struct StartupEffects {
    redraw: bool,
    transcript: Option<TranscriptOptions>,
}

/// A fresh root needs cleanup even if its renderer was never constructed.
/// During unwinding, the registered holder keeps custody through its endpoint.
struct FreshWorkerStartup<'a> {
    held: &'a mut holder::Held,
    identity: Option<&'a RootIdentity>,
    budget: ShutdownBudget,
    armed: bool,
}

impl Drop for FreshWorkerStartup<'_> {
    fn drop(&mut self) {
        if self.armed && !thread::panicking() {
            self.held
                .holder
                .abort_fresh_start(&self.held.child, self.identity, self.budget);
        }
    }
}

struct TranscriptOptions {
    path: PathBuf,
    max_bytes: u64,
}

impl TranscriptOptions {
    fn start(
        self,
        terminal: TerminalId,
        published: &PublishedState,
    ) -> Result<TranscriptWriter, String> {
        let mut writer = TranscriptWriter::start(self.path, terminal, self.max_bytes)?;
        if let Some(location) = writer.location.take() {
            let _ = published.transcript_location.set(location);
        }
        Ok(writer)
    }
}

fn nonblocking_writer(writer: &File) -> Result<(), String> {
    // Duplicated master descriptors share status flags. Existing reader and
    // detached-holder paths already rearm on WouldBlock.
    let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(format!(
            "make PTY nonblocking: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Registers the co-author hook in a provider's environment when `enabled`
/// says the person asked for it. Only a provider's own process commits as an
/// agent. A shell is the person's, so it never keeps a hook it inherited, and
/// costs no settings read.
fn apply_commit_credit(
    command: &mut CommandBuilder,
    execution: &LaunchRecipe,
    enabled: impl FnOnce() -> bool,
) {
    use crate::agent::coauthor::{Change, ENVIRONMENT, change};
    let credit = crate::agent::Provider::launched(execution).is_some() && enabled();
    match change(credit, command.get_env(ENVIRONMENT)) {
        Some(Change::Set(value)) => command.env(ENVIRONMENT, value),
        Some(Change::Remove) => command.env_remove(ENVIRONMENT),
        None => {}
    }
}

/// Asks for cagents' default subagent cache lifetime in a terminal that runs
/// Claude, where nothing it runs with decides it.
fn apply_subagent_cache(command: &mut CommandBuilder, execution: &LaunchRecipe) {
    use crate::agent::{Provider, claude::subagent_cache};
    if !matches!(Provider::launched(execution), Some((Provider::Claude, _))) {
        return;
    }
    let variables = subagent_cache::variables(execution, |name| {
        command.get_env(name)?.to_str().map(str::to_owned)
    });
    for (name, value) in variables.into_iter().flatten() {
        command.env(name, value);
    }
}

/// Creates `~/.codex` before Codex first runs on this computer. Codex creates
/// it itself when `CODEX_HOME` is unset, but refuses to start, even to sign
/// in, when the variable names a folder that doesn't exist, and cagents always
/// exports it. Any other home was chosen by somebody and may be on a disk
/// that isn't mounted, so Codex's own refusal stands for those.
fn create_default_codex_home(command: &CommandBuilder, execution: &LaunchRecipe) {
    use crate::agent::Provider;
    use std::os::unix::fs::DirBuilderExt;
    if !matches!(Provider::launched(execution), Some((Provider::Codex, _))) {
        return;
    }
    let (Some(home), Some(user)) = (command.get_env("CODEX_HOME"), command.get_env("HOME")) else {
        return;
    };
    let home = std::path::Path::new(home);
    if !home.is_absolute() || home != std::path::Path::new(user).join(".codex") {
        return;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(home) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            tracing::warn!(%error, "could not create the Codex home");
        }
        _ => {}
    }
}

/// The foreground group's command name and working directory, as the kernel
/// has them, each falling back to the launch's when it cannot be read.
fn foreground_process(group: Option<libc::pid_t>, launch: &LaunchRecipe) -> (String, PathBuf) {
    #[cfg(target_os = "linux")]
    let (process, directory) = match group.filter(|group| *group > 0) {
        Some(group) => {
            // The group comes from this PTY's tcgetpgrp. Two bounded reads
            // avoid a process-tree scan for ordinary shells.
            let process = std::fs::read_to_string(format!("/proc/{group}/comm"))
                .ok()
                .and_then(|name| crate::names::normalize_card_name(name.trim()));
            (
                process,
                std::fs::read_link(format!("/proc/{group}/cwd")).ok(),
            )
        }
        None => (None, None),
    };
    #[cfg(target_os = "macos")]
    let (process, directory) = match group.filter(|group| *group > 0) {
        Some(group) => (
            crate::process::table::record(group)
                .ok()
                .and_then(|record| record.name())
                .and_then(|name| crate::names::normalize_card_name(&name)),
            crate::process::inspect::working_directory(group.unsigned_abs()).ok(),
        ),
        None => (None, None),
    };
    let process = process.unwrap_or_else(|| {
        std::path::Path::new(&launch.program)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    (
        process,
        directory.unwrap_or_else(|| launch.working_directory.clone()),
    )
}

#[cfg(test)]
fn foreground_process_title(group: Option<libc::pid_t>, launch: &LaunchRecipe) -> String {
    let (process, directory) = foreground_process(group, launch);
    crate::names::process_title(&process, &directory)
}

/// The home directory a shell writes as `~`.
static HOME_DIRECTORY: std::sync::LazyLock<Option<PathBuf>> =
    std::sync::LazyLock::new(|| std::env::var_os("HOME").map(PathBuf::from));

/// Whether a shell's title only says where it is: fish's default
/// `prompt_pwd` path, bash's and zsh's `user@host: ~/dir`, or a full path,
/// possibly after the running command or a host. The path ending the title
/// must name `directory` itself, in full, under `~` for `home`, or with its
/// parents abbreviated as `prompt_pwd` does; a title naming anything else,
/// such as an editor's file, says more and is kept.
fn title_locates_only(
    title: &str,
    directory: &std::path::Path,
    home: Option<&std::path::Path>,
) -> bool {
    let title = title.trim_end();
    // A path starts the title or follows a space or a `host:` prefix; what
    // precedes it is the command or the host, and only the path decides.
    title
        .char_indices()
        .filter(|&(index, character)| {
            matches!(character, '/' | '~')
                && title[..index]
                    .chars()
                    .next_back()
                    .is_none_or(|before| before.is_whitespace() || before == ':')
        })
        .any(|(index, _)| path_names(&title[index..], directory, home))
}

/// Whether `path`, as a shell writes it, names `directory`.
fn path_names(path: &str, directory: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    fn names(path: &std::path::Path) -> Option<Vec<&str>> {
        path.components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name.to_str()),
                _ => None,
            })
            .collect()
    }
    let Some(actual) = names(directory) else {
        return false;
    };
    let (mut expected, rest) = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let Some(home) = home.and_then(names) else {
                return false;
            };
            (home, rest)
        }
        Some(_) => return false,
        None => (Vec::new(), path),
    };
    let fixed = expected.len();
    expected.extend(rest.split('/').filter(|name| !name.is_empty()));
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(&actual)
            .enumerate()
            .all(|(index, (written, name))| {
                // Home and the directory's own name are written whole; the
                // parents between may be cut to a prefix, `.l` for `.local`.
                written == name
                    || (index >= fixed
                        && index + 1 < actual.len()
                        && !written.is_empty()
                        && name.starts_with(written))
            })
}

/// Whether `provider`'s terminal titles carry its conversation's name, which
/// its titles then also clear, rather than its status reports.
fn titles_name_conversations(provider: crate::agent::Provider) -> bool {
    matches!(
        provider,
        crate::agent::Provider::Omp | crate::agent::Provider::Codex
    )
}

/// The title an agent gave its terminal as its pane shows it: without the
/// glyph or status that only animates its activity, which the pane's status
/// icon shows, and OMP's as "π" and its label.
fn agent_own_title(provider: crate::agent::Provider, title: &str) -> String {
    match provider {
        crate::agent::Provider::Omp => canonical_agent_title(
            title,
            provider
                .activity_from_title(title)
                .map(|state| crate::agent::Activity::new(provider, state)),
        ),
        crate::agent::Provider::Codex => provider
            .without_activity_glyph(crate::agent::codex_title_without_status(title))
            .to_owned(),
        _ => provider.without_activity_glyph(title).to_owned(),
    }
}

fn canonical_agent_title(title: &str, activity: Option<crate::agent::Activity>) -> String {
    if let Some(label) = agent_title_label(title, activity) {
        if label.is_empty() {
            "π".into()
        } else {
            format!("π {label}")
        }
    } else {
        title.to_owned()
    }
}

fn agent_title_label(title: &str, activity: Option<crate::agent::Activity>) -> Option<&str> {
    if activity.is_none_or(|activity| activity.provider != crate::agent::Provider::Omp) {
        return None;
    }
    // The lifecycle glyph is view state, never a durable title or recovery ID.
    let rest = title.strip_prefix("π ")?;
    let glyph = rest.chars().next()?;
    Some(rest[glyph.len_utf8()..].strip_prefix(' ').unwrap_or(""))
}

fn theme_scheme(theme: TerminalTheme) -> ColorScheme {
    if theme.palette().light {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    }
}
fn coalesce_scroll_command(
    command: Command,
    commands: &Receiver<Command>,
    carried: &mut Option<Command>,
) -> Command {
    coalesce_scroll_command_with(command, commands, carried, || {})
}

fn coalesce_scroll_command_with(
    mut command: Command,
    commands: &Receiver<Command>,
    carried: &mut Option<Command>,
    mut folded: impl FnMut(),
) -> Command {
    fn delta(command: &Command) -> Option<isize> {
        match command {
            Command::Admitted { command, .. } => delta(command),
            Command::Scroll(ScrollCommand::Delta(delta)) => Some(*delta),
            _ => None,
        }
    }
    fn replace(command: &mut Command, value: isize) {
        match command {
            Command::Admitted { command, .. } => replace(command, value),
            Command::Scroll(ScrollCommand::Delta(delta)) => *delta = value,
            _ => unreachable!("coalesced command is a scroll delta"),
        }
    }
    let Some(mut value) = delta(&command) else {
        return command;
    };
    // Returning a folded command's admission credit lets a producer refill
    // the inbox. Bound this turn to the queue observed at entry so a wheel
    // flood cannot postpone priority interrupts or PTY output indefinitely.
    for _ in 0..commands.len() {
        let Ok(next) = commands.try_recv() else {
            break;
        };
        if let Some(next_delta) = delta(&next) {
            value = value.saturating_add(next_delta);
            drop(next);
            folded();
        } else {
            *carried = Some(next);
            break;
        }
    }
    replace(&mut command, value);
    command
}

fn apply_theme(terminal: &mut Terminal<'_>, theme: TerminalTheme) -> Result<(), ghostty_vt::Error> {
    let palette = theme.palette();
    let rgb = |color: super::ThemeColor| {
        let (r, g, b) = color.rgb();
        RgbColor { r, g, b }
    };
    terminal
        .set_default_fg_color(Some(rgb(palette.foreground)))?
        .set_default_bg_color(Some(rgb(palette.background)))?
        .set_default_cursor_color(Some(rgb(palette.cursor)))?;
    let mut colors = terminal.default_color_palette()?;
    for (index, value) in palette.ansi.into_iter().enumerate() {
        colors.set(PaletteIndex(index as u8), rgb(value));
    }
    terminal.set_default_color_palette(Some(colors))?;
    Ok(())
}

fn wait_for_worker_event(
    commands: &Receiver<Command>,
    pty: &Receiver<PtyMessage>,
    child_exit: &Receiver<ChildExit>,
    capture: &Receiver<()>,
    pty_open: bool,
    child_running: bool,
    observe_after: Duration,
    release_after: Option<Duration>,
) -> WorkerEvent {
    // Foreground observation only applies while the child runs; a withheld
    // synchronized update must be released either way. An unbounded wait is
    // `Duration::MAX`, which the channel treats as no deadline.
    let timer = |observe: Option<Duration>| {
        observe
            .into_iter()
            .chain(release_after)
            .min()
            .unwrap_or(Duration::MAX)
    };
    match (pty_open, child_running) {
        (true, true) => crossbeam_channel::select! {
            recv(commands) -> message => WorkerEvent::Command(message.ok()),
            recv(capture) -> _ => WorkerEvent::Capture,
            recv(pty) -> message => WorkerEvent::Pty(message.ok()),
            recv(child_exit) -> message => WorkerEvent::ChildExit(message.ok()),
            default(timer(Some(observe_after))) => WorkerEvent::Timer,
        },
        (true, false) => crossbeam_channel::select! {
            recv(commands) -> message => WorkerEvent::Command(message.ok()),
            recv(capture) -> _ => WorkerEvent::Capture,
            recv(pty) -> message => WorkerEvent::Pty(message.ok()),
            default(timer(None)) => WorkerEvent::Timer,
        },
        (false, true) => crossbeam_channel::select! {
            recv(commands) -> message => WorkerEvent::Command(message.ok()),
            recv(capture) -> _ => WorkerEvent::Capture,
            recv(child_exit) -> message => WorkerEvent::ChildExit(message.ok()),
            default(timer(Some(observe_after))) => WorkerEvent::Timer,
        },
        (false, false) => crossbeam_channel::select! {
            recv(commands) -> message => WorkerEvent::Command(message.ok()),
            // A stable cut can outlive its child's exit report. Its exact
            // cancellation still has to wake/restart the original reader.
            recv(capture) -> _ => WorkerEvent::Capture,
            default(timer(None)) => WorkerEvent::Timer,
        },
    }
}

/// A root exit alone cannot release the terminal family. Capture its exact
/// jobs before HUP, preserve the shell's graceful exit, and require cleanup
/// before accepting the holder's report.
fn shutdown_child_exit(
    child: &holder::HeldChild,
    identity: Option<&RootIdentity>,
    exits: &Receiver<ChildExit>,
    checked: bool,
    budget: ShutdownBudget,
) -> ChildExit {
    let deadline = Instant::now() + budget.deadline;
    let report = exits.try_recv().ok();
    if !checked {
        // Capture must leave both the full HUP grace and time to confirm KILL.
        let kill_deadline = deadline - budget.confirmation_reserve;
        let capture_deadline = kill_deadline - budget.hangup_grace;
        let captured = identity
            .ok_or_else(|| "Child identity unavailable".to_owned())
            .and_then(|root| FrozenFamily::capture(root, capture_deadline));
        match captured {
            Ok(mut family) => {
                if let Err(error) = family.hangup(child) {
                    tracing::warn!(%error, "could not hang up the complete terminal family");
                }
                let grace = (Instant::now() + budget.hangup_grace).min(deadline);
                if !family.wait_until(grace).unwrap_or(false) {
                    if !child.exited_within(Duration::ZERO).unwrap_or(false) {
                        // Re-census while the exact root still lives, retaining
                        // the first set even if the shell exits during capture.
                        let stopped = FrozenFamily::capture(
                            identity.expect("captured root identity"),
                            kill_deadline,
                        )
                        .and_then(|mut current| current.kill_survivors());
                        if let Err(error) = stopped {
                            tracing::warn!(%error, "could not stop terminal family; escalating only the pinned root");
                            if let Err(error) = child.force_kill() {
                                tracing::warn!(%error, "could not kill the pinned terminal root");
                            }
                        }
                    }
                    // Retained pidfd authority does not expire with census
                    // time. Issue the finite survivor signals even if the
                    // re-census consumed the remaining wait budget.
                    if let Err(error) = family.kill_survivors() {
                        tracing::warn!(%error, "could not stop the complete terminal family");
                    }
                    if !family.wait_until(deadline)? {
                        return Err("Terminal process cleanup remains unconfirmed".into());
                    }
                }
            }
            Err(error) => {
                // Failed capture resumes its stops on drop. Never let a
                // process-scan failure discard the independently pinned root.
                if !child
                    .exited_within(Duration::ZERO)
                    .map_err(|error| format!("observe child exit: {error}"))?
                {
                    tracing::warn!(%error, "could not stop terminal family; escalating only the pinned root");
                    if let Err(error) = child.kill() {
                        tracing::warn!(%error, "could not hang up the pinned terminal root");
                    }
                    if !child
                        .exited_within(
                            budget
                                .hangup_grace
                                .min(deadline.saturating_duration_since(Instant::now())),
                        )
                        .map_err(|error| format!("observe child exit: {error}"))?
                    {
                        child
                            .force_kill()
                            .map_err(|error| format!("terminate child: {error}"))?;
                    }
                }
                if !child
                    .exited_within(deadline.saturating_duration_since(Instant::now()))
                    .map_err(|error| format!("observe child exit: {error}"))?
                {
                    return Err("Terminal process cleanup remains unconfirmed".into());
                }
            }
        }
        confirm_exited_family(child, deadline)?;
    }
    if let Some(report) = report {
        return report;
    }
    exits
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| match error {
            RecvTimeoutError::Disconnected => "child reaper closed".to_owned(),
            RecvTimeoutError::Timeout => {
                "terminal shutdown did not receive a confirmed child exit before its deadline"
                    .to_owned()
            }
        })?
}

fn confirm_exited_family(child: &holder::HeldChild, deadline: Instant) -> Result<(), String> {
    wait_for_exited_family(child, deadline, CleanupWait::LiveJobs)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupWait {
    LiveJobs,
    StableCensus,
}

fn wait_for_exited_family(
    child: &holder::HeldChild,
    deadline: Instant,
    wait: CleanupWait,
) -> Result<(), String> {
    // PTY hangup is independent of session exit. A redirected job can outlive
    // EOF, while a process outside the session can keep the descriptor open.
    // Keep checking the session until it is empty or the deadline expires.
    let deadline = if cfg!(target_os = "macos") {
        deadline.min(Instant::now() + CHILD_SHUTDOWN_DEADLINE)
    } else {
        deadline
    };
    let mut delay = Duration::from_millis(20);
    loop {
        let result = child
            .exited_within(Duration::ZERO)
            .map_err(|error| format!("observe child exit: {error}"))
            .and_then(|exited| {
                if !exited || child.has_live_pinned_family() {
                    Ok(SessionStatus::Live)
                } else {
                    close_processes::session_status(child.pid(), child.reaper(), deadline)
                }
            });
        match result {
            Ok(SessionStatus::Empty) => return Ok(()),
            Ok(SessionStatus::Live) if wait == CleanupWait::StableCensus => {
                return Err("Terminal process cleanup remains unconfirmed".into());
            }
            Err(error) if wait == CleanupWait::StableCensus => return Err(error),
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if let Err(error) = result {
                tracing::warn!(%error, "could not confirm the terminal family's cleanup");
            }
            return Err("Terminal process cleanup remains unconfirmed".into());
        }
        std::thread::sleep(delay.min(remaining));
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

struct ChildExitEvents {
    observed: Option<TerminalEvent>,
    completed: Option<TerminalEvent>,
}

fn child_exit_events(
    exited: &mut bool,
    result: ChildExit,
    kill_requested: bool,
) -> Option<ChildExitEvents> {
    use std::os::unix::process::ExitStatusExt;

    if *exited {
        return None;
    }
    *exited = true;
    Some(match result {
        Ok(Some(status)) => {
            let exit_code = status.exit_code();
            let signal = status.signal().map(str::to_owned);
            // A successful close request must not hide a crash already waiting
            // in the reaper channel, nor turn wait/reaper failures into success.
            let intentional = kill_requested
                && status.signal().is_some()
                && status.signal()
                    == ExitStatus::from(std::process::ExitStatus::from_raw(libc::SIGKILL)).signal();
            ChildExitEvents {
                observed: Some(TerminalEvent::Exited {
                    exit_code,
                    signal: signal.clone(),
                    intentional,
                }),
                completed: Some(TerminalEvent::Completed {
                    exit_code,
                    signal,
                    intentional,
                }),
            }
        }
        Ok(None) => ChildExitEvents {
            observed: None,
            completed: Some(TerminalEvent::CompletedWithoutStatus),
        },
        Err(message) => ChildExitEvents {
            observed: Some(TerminalEvent::Error {
                operation: "wait for child",
                message,
            }),
            completed: None,
        },
    })
}

/// Variables the daemon may have inherited from whatever terminal (or desktop
/// session) launched it. Left in place, a child would believe it is talking to
/// that emulator and emit control sequences libghostty-vt does not implement.
///
/// Some entries are worse than a wrong identity, because they name a live
/// control channel into something of the user's that a card is not inside:
/// `KITTY_LISTEN_ON` fully controls their real kitty instance, `TMUX` and
/// `STY` and `ZELLIJ` reach every pane of their multiplexer session, the
/// `KONSOLE_DBUS_*` triple drives their real Konsole over the session bus, and
/// `NVIM`, `VSCODE_IPC_HOOK_CLI` and `EMACS_SERVER_FILE` each run commands in
/// their editor. A child that inherited any of them could act outside its own
/// card - the exact containment this scrub exists to establish. `LC_TERMINAL`
/// and `LC_TERMINAL_VERSION` match sshd's default `AcceptEnv LC_*`, so they
/// carry the wrong identity onto every host the child then reaches.
///
/// Every emulator here contributes both halves where it has them, identity and
/// channel, because a channel is only reachable once and an identity is only
/// misleading once.
///
/// Color policy from a noninteractive launcher is not the policy of this PTY:
/// inherited NO_COLOR/CLICOLOR can disable ANSI despite TERM and COLORTERM, and
/// COLORFGBG describes the launcher's background rather than our OSC defaults.
/// CI also short-circuits common ANSI capability detectors before truecolor
/// checks; it describes the launcher, not this newly allocated interactive PTY.
/// Explicit recipe entries are restored after this scrub.
const INHERITED_TERMINAL_MARKERS: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "TERMINAL_EMULATOR",
    "TERMINFO",
    "TERMINFO_DIRS",
    "NO_COLOR",
    "FORCE_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLORFGBG",
    "CI",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_INSTALLATION_DIR",
    "KITTY_LISTEN_ON",
    "KITTY_PUBLIC_KEY",
    "KITTY_SHELL_INTEGRATION",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "GHOSTTY_SHELL_INTEGRATION_NO_SUDO",
    "VTE_VERSION",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_SOCKET",
    "ALACRITTY_LOG",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_EXECUTABLE_DIR",
    "WEZTERM_CONFIG_DIR",
    "WEZTERM_CONFIG_FILE",
    "ITERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "WT_SESSION",
    "WT_PROFILE_ID",
    "ZED_TERM",
    "VSCODE_INJECTION",
    "VSCODE_IPC_HOOK_CLI",
    "VSCODE_GIT_IPC_HANDLE",
    "VSCODE_GIT_ASKPASS_NODE",
    "VSCODE_GIT_ASKPASS_MAIN",
    "EMACS_SERVER_FILE",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
    "NVIM",
    "NVIM_LISTEN_ADDRESS",
    "COLORTERM",
];

/// Drops every inherited marker from a command's environment, and the
/// identity of any provider session the host was started from.
///
/// Separate from [`command_from_recipe`] so a test can plant all of them and
/// watch them go, rather than observing that a host which never set them does
/// not have them.
fn scrub_inherited_markers(command: &mut CommandBuilder) {
    command.env_remove("CAGENTS_TERMINAL_ID");
    command.env_remove("CAGENTS_RECOVERY_ORIGIN");
    command.env_remove(holder::CUSTODY_MARKER_ENV);
    for name in INHERITED_TERMINAL_MARKERS {
        command.env_remove(name);
    }
    let sessions = command
        .iter_full_env_as_str()
        .map(|(name, _)| name)
        .filter(|name| crate::agent::is_session_variable(name))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    for name in sessions {
        command.env_remove(name);
    }
}

fn command_from_recipe(recipe: &LaunchRecipe) -> CommandBuilder {
    let mut command = CommandBuilder::new(&recipe.program);
    command.args(&recipe.arguments);
    command.cwd(&recipe.working_directory);
    scrub_inherited_markers(&mut command);
    terminal_environment(&mut command);
    // Last, so an explicit per-session entry still wins over our defaults. A
    // recipe saved before parent sessions were withheld may still name one.
    for (name, value) in &recipe.environment {
        if !crate::agent::is_session_variable(name) && name != holder::CUSTODY_MARKER_ENV {
            command.env(name, value);
        }
    }
    for name in crate::account::launch_credential_overrides(recipe) {
        command.env_remove(name);
    }
    pin_credential_storage(&mut command);
    command
}

/// A returned conversation's exact execution environment, in place of the
/// host's own.
fn command_from_execution(
    execution: &LaunchRecipe,
    environment: &crate::terminal_ipc::ChatExecutionEnvironment,
) -> CommandBuilder {
    let mut command = CommandBuilder::new(&execution.program);
    command.args(&execution.arguments);
    command.cwd(&execution.working_directory);
    command.env_clear();
    for (name, value) in &environment.0 {
        if !execution.unset_environment.contains(name) {
            command.env(name, value);
        }
    }
    scrub_inherited_markers(&mut command);
    terminal_environment(&mut command);
    pin_credential_storage(&mut command);
    command
}

/// An agent in any terminal cagents hosts, whether it runs a conversation, a
/// sign-in or the reader's shell, keeps its login where the agents cagents
/// starts read it, whatever the recipe, the returned environment or the
/// shell would set. A sign-in from any of them is then the one every agent
/// uses. See [`crate::account::credential_storage`].
fn pin_credential_storage(command: &mut CommandBuilder) {
    for (name, value) in crate::account::all_credential_storage() {
        command.env(name, value);
    }
}

fn terminal_environment(command: &mut CommandBuilder) {
    // We ship no private terminfo entry; advertise the emulator we implement.
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("TERM_PROGRAM", "cagents");
    command.env("TERM_PROGRAM_VERSION", crate::version());
}

/// Keep a recovery gap visible on a clean screen. When the holder also
/// retained an older screen, place the marker in scrollback before restoring it.
fn lost_output_marker(terminal: &mut Terminal<'_>, has_screen: bool) -> Result<(), String> {
    terminal.vt_write(
        b"\x1b[2mEarlier terminal output was not kept when cagents restarted.\x1b[0m\r\n",
    );
    if has_screen {
        let rows = terminal.rows().map_err(|error| error.to_string())?;
        for _ in 0..rows {
            terminal.vt_write(b"\r\n");
        }
        terminal.vt_write(b"\x1b[H");
    }
    Ok(())
}

fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.columns,
        pixel_width: u16::try_from(u32::from(size.columns).saturating_mul(size.cell_width_px))
            .unwrap_or(u16::MAX),
        pixel_height: u16::try_from(u32::from(size.rows).saturating_mul(size.cell_height_px))
            .unwrap_or(u16::MAX),
    }
}

struct TranscriptWriter {
    location: Option<crate::transcript_location::ValidatedTranscript>,
    pending: Arc<Mutex<PendingTranscript>>,
    /// Holds a wake for as long as there is something the writer has not taken.
    wake: Sender<()>,
    worker: JoinHandle<()>,
}

/// Output the writer has yet to take. The transcript's own cap bounds it, so
/// output is recorded however long the disk takes, and in how many pieces it
/// came makes no difference.
struct PendingTranscript {
    bytes: Vec<u8>,
    /// What the transcript still takes before its cap.
    room: u64,
    /// Output has crossed the cap, and none after it is recorded.
    capped: bool,
}

// A resumed terminal can have a different ID but append to the same inode.
// Keep the cap and any literal marker's ending offset on the transcript inode.
const TRANSCRIPT_CAP_ATTRIBUTE: &CStr = c"user.cagents.transcript-cap.v1";
const TRANSCRIPT_CAPPED: &[u8] = b"1";
const TRANSCRIPT_MARKER_LEN: usize = TRANSCRIPT_TRUNCATED_MARKER.len();

impl TranscriptWriter {
    fn start(path: PathBuf, terminal: TerminalId, max_bytes: u64) -> Result<Self, String> {
        Self::start_with_cap_save(path, terminal, max_bytes, |file| {
            save_transcript_cap_attribute(file, TRANSCRIPT_CAPPED)
        })
    }

    fn start_with_cap_save(
        path: PathBuf,
        terminal: TerminalId,
        max_bytes: u64,
        save_cap: impl Fn(&File) -> std::io::Result<()> + Send + 'static,
    ) -> Result<Self, String> {
        let file = open_private_read_append_file(&path)
            .map_err(|error| format!("open transcript {}: {error}", path.display()))?;
        // A second writer could append past a fallback cap marker or make
        // another writer's recorded byte offset stale. Readers do not lock.
        let file = crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
            .map_err(|error| format!("lock transcript {}: {error}", path.display()))?;
        let location = crate::transcript_location::capture(terminal, &path, &file);
        let (written, capped, tail) = transcript_write_position(&file, max_bytes)
            .map_err(|error| format!("inspect transcript {}: {error}", path.display()))?;
        let pending = Arc::new(Mutex::new(PendingTranscript {
            bytes: Vec::new(),
            room: max_bytes.saturating_sub(written),
            capped,
        }));
        let (wake, woken) = crossbeam_channel::bounded(1);
        let given = Arc::clone(&pending);
        let worker = thread::Builder::new()
            .name("terminal-transcript-writer".into())
            .spawn(move || {
                let mut writer = &*file;
                let mut written = written;
                let mut capped = capped;
                let mut tail = tail;
                // Ends once the terminal has let go and its last output is
                // written.
                while woken.recv().is_ok() {
                    // Never held during a write, which would stall the PTY.
                    let (bytes, crossed) = {
                        let mut pending = given.lock().unwrap_or_else(|p| p.into_inner());
                        (std::mem::take(&mut pending.bytes), pending.capped)
                    };
                    if !bytes.is_empty() {
                        advance_transcript_tail(&mut tail, &bytes);
                        if writer.write_all(&bytes).is_err() {
                            break;
                        }
                        written += bytes.len() as u64;
                        if tail.as_slice() == TRANSCRIPT_TRUNCATED_MARKER {
                            log_transcript_attribute_failure(file.sync_data().and_then(|()| {
                                save_transcript_cap_attribute(&file, &written.to_le_bytes())
                            }));
                        }
                    }
                    if crossed && !capped {
                        capped = true;
                        if let Err(error) = finish_transcript_cap(writer, &save_cap) {
                            tracing::warn!(%error, "could not persist terminal transcript truncation");
                        }
                    }
                }
            })
            .map_err(|error| format!("start transcript writer: {error}"))?;
        Ok(Self {
            location,
            pending,
            wake,
            worker,
        })
    }

    /// Whether a batch can still be recorded. After the cap none is.
    fn accepts(&self) -> bool {
        !self.pending().capped
    }

    /// Hands output over without waiting for the disk. Only a dead writer
    /// thread reports an error.
    fn send(&self, bytes: Vec<u8>) -> Result<(), ()> {
        {
            let mut pending = self.pending();
            if pending.capped {
                return Ok(());
            }
            match pending.room.checked_sub(bytes.len() as u64) {
                Some(room) => {
                    pending.room = room;
                    if pending.bytes.is_empty() {
                        pending.bytes = bytes;
                    } else {
                        pending.bytes.extend_from_slice(&bytes);
                    }
                }
                None => pending.capped = true,
            }
        }
        match self.wake.try_send(()) {
            // The wake already waiting covers this output too.
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => Err(()),
        }
    }

    fn pending(&self) -> MutexGuard<'_, PendingTranscript> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn finish(self) {
        drop(self.wake);
        let _ = self.worker.join();
    }
}

fn transcript_write_position(
    file: &File,
    max_bytes: u64,
) -> std::io::Result<(u64, bool, [u8; TRANSCRIPT_MARKER_LEN])> {
    let written = file.metadata()?.len();
    let mut tail = [0; TRANSCRIPT_MARKER_LEN];
    if written > max_bytes {
        return Ok((written, true, tail));
    }
    let literal_marker_end =
        match crate::fs_safety::read_attribute_with_limit(file, TRANSCRIPT_CAP_ATTRIBUTE, 8) {
            Ok(Some(value)) if value == TRANSCRIPT_CAPPED => return Ok((written, true, tail)),
            Ok(Some(value)) if value.len() == 8 => Some(u64::from_le_bytes(
                value.try_into().expect("eight-byte offset"),
            )),
            Ok(None) => None,
            Ok(Some(_)) => {
                tracing::warn!("unrecognized terminal transcript cap state");
                None
            }
            Err(error) => {
                if !transcript_attributes_unsupported(&error) {
                    tracing::warn!(%error, "could not read terminal transcript cap state");
                }
                None
            }
        };
    let tail_len = written.min(TRANSCRIPT_MARKER_LEN as u64) as usize;
    file.read_exact_at(
        &mut tail[TRANSCRIPT_MARKER_LEN - tail_len..],
        written - tail_len as u64,
    )?;
    let capped =
        tail.as_slice() == TRANSCRIPT_TRUNCATED_MARKER && literal_marker_end != Some(written);
    Ok((written, capped, tail))
}

fn advance_transcript_tail(tail: &mut [u8; TRANSCRIPT_MARKER_LEN], bytes: &[u8]) {
    let count = bytes.len().min(TRANSCRIPT_MARKER_LEN);
    tail.copy_within(count.., 0);
    tail[TRANSCRIPT_MARKER_LEN - count..].copy_from_slice(&bytes[bytes.len() - count..]);
}

fn finish_transcript_cap(
    mut file: &File,
    save_cap: impl FnOnce(&File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // A failed attribute update leaves at most a proof about an earlier
    // offset. The appended marker still establishes the cap on reopen.
    log_transcript_attribute_failure(save_cap(file));
    let marker = file.write_all(TRANSCRIPT_TRUNCATED_MARKER);
    let sync = file.sync_all();
    marker.and(sync)
}

fn save_transcript_cap_attribute(file: &File, value: &[u8]) -> std::io::Result<()> {
    crate::fs_safety::write_attribute(file, TRANSCRIPT_CAP_ATTRIBUTE, value)
}

fn log_transcript_attribute_failure(result: std::io::Result<()>) {
    if let Err(error) = result
        && !transcript_attributes_unsupported(&error)
    {
        tracing::warn!(%error, "could not save terminal transcript cap state");
    }
}

fn transcript_attributes_unsupported(error: &std::io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|errno| errno == libc::ENOTSUP || errno == libc::EOPNOTSUPP)
}

fn encode_mouse_input(
    terminal: &Terminal<'_>,
    encoder: &mut MouseEncoder,
    input: &MouseInput,
) -> Result<Vec<u8>, ghostty_vt::Error> {
    let mut event = mouse::Event::new()?;
    event
        .set_action(map_mouse_action(input.action))
        .set_button(input.button.map(map_mouse_button))
        .set_mods(map_modifiers(input.modifiers))
        .set_position(mouse::Position {
            x: input.x,
            y: input.y,
        });
    encoder
        .set_options_from_terminal(terminal)
        .set_any_button_pressed(input.any_button_pressed)
        .set_size(mouse::EncoderSize {
            screen_width: input.screen_width.max(1),
            screen_height: input.screen_height.max(1),
            cell_width: input.cell_width.max(1),
            cell_height: input.cell_height.max(1),
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        });
    let mut encoded = Vec::with_capacity(32);
    encoder.encode_to_vec(&event, &mut encoded)?;
    Ok(encoded)
}

/// The main keyboard's key that types what this keypad key does. The keypad's
/// movement keys keep their modifiers as they are.
fn main_key(keypad: KeypadKey) -> Option<TerminalKey> {
    Some(match keypad {
        KeypadKey::Enter => TerminalKey::Enter,
        KeypadKey::Digit(digit) => TerminalKey::Character(char::from_digit(u32::from(digit), 10)?),
        KeypadKey::Decimal => TerminalKey::Character('.'),
        KeypadKey::Separator => TerminalKey::Character(','),
        KeypadKey::Divide => TerminalKey::Character('/'),
        KeypadKey::Multiply => TerminalKey::Character('*'),
        KeypadKey::Subtract => TerminalKey::Character('-'),
        KeypadKey::Add => TerminalKey::Character('+'),
        KeypadKey::Equal => TerminalKey::Character('='),
        _ => return None,
    })
}

fn encode_key_input(
    terminal: &Terminal<'_>,
    encoder: &mut KeyEncoder,
    input: KeyInput,
) -> Result<Vec<u8>, ghostty_vt::Error> {
    // Use the same checked bound reserved before Handle admission. The pinned
    // wrapper retries a short buffer only once; allocating the proved bound
    // also handles large associated-text events across negotiated modes.
    let capacity = key_storage_bound(&input).ok_or(ghostty_vt::Error::OutOfSpace {
        required: usize::MAX,
    })?;
    // Legacy encodings have no repeat event type, so a repeated event must be
    // encoded as another press. Keep Repeat only when the child asked for it.
    let kitty = terminal.kitty_keyboard_flags()?;
    let report_events = kitty.contains(key::KittyKeyFlags::REPORT_EVENTS);
    // The legacy encoding of the keys the keypad shares with the main keyboard
    // drops their modifiers: Shift+Enter there would submit where the main one
    // starts a line, and Alt+1 type a 1. Only the kitty protocol and the
    // application keypad tell the two apart.
    let application_keypad =
        terminal.mode(Mode::KEYPAD_KEYS)? && !terminal.mode(Mode::NUMLOCK_KEYPAD)?;
    let main = match input.key {
        TerminalKey::Keypad(keypad) if kitty.is_empty() && !application_keypad => main_key(keypad),
        _ => None,
    };
    let key = main.unwrap_or(input.key);
    let unshifted_codepoint = match main {
        Some(TerminalKey::Character(typed)) => Some(typed),
        _ => input.unshifted_codepoint,
    };
    let mut event = key::Event::new()?;
    event
        .set_action(map_key_action(input.action, report_events))
        .set_key(map_key(key))
        .set_mods(map_modifiers(input.modifiers))
        .set_utf8(input.text);
    if let Some(codepoint) = unshifted_codepoint {
        event.set_unshifted_codepoint(codepoint);
    }

    encoder.set_options_from_terminal(terminal);
    let mut encoded = Vec::with_capacity(capacity);
    encoder.encode_to_vec(&event, &mut encoded)?;
    // Legacy shells cannot distinguish Ctrl+Backspace's BS from Ctrl+H.
    // Use their conventional backward-kill-word binding, but leave negotiated
    // CSI-u/modifyOtherKeys encodings and release events intact.
    if input.key == TerminalKey::Backspace
        && input.modifiers.control
        && !input.modifiers.alt
        && !input.modifiers.shift
        && !input.modifiers.super_key
        && matches!(encoded.as_slice(), b"\x08" | b"\x7f")
    {
        encoded[0] = 0x17;
    }
    Ok(encoded)
}

/// The `ESC [ 200 ~` and `ESC [ 201 ~` a bracketed paste is framed with.
const BRACKETED_PASTE_FRAME_BYTES: usize = 12;

/// The bytes a paste puts on the child's input, encoded by Ghostty against the
/// mode the child is in now.
///
/// In either mode Ghostty turns ESC - which a forged `ESC [ 201 ~` needs to
/// end a bracketed paste early - NUL, DEL, and the tty's signal and line
/// editing characters into spaces. A child that asked for bracketed paste
/// gets the text framed and otherwise as it was: it reads the whole of it as
/// one paste, line breaks included, and decides for itself what to do.
///
/// Any other child reads the text as typed, so a carriage return or line feed
/// in it is Enter, and the readline keys Ghostty leaves alone - ^P for the
/// previous command, ^A, ^E, ^K and the rest - act as they would from the
/// keyboard. A clipboard paste keeps its line breaks, as a paste into any
/// terminal does, arriving as the carriage return Enter sends; a CRLF becomes
/// one of them rather than the two xterm would send, or pasting Windows text
/// would enter every line twice. A drop keeps none of them: every control
/// character but TAB becomes a space, so text dragged in - which its source
/// chose - can be read, edited and entered, but never enters itself.
fn encode_paste(
    terminal: &Terminal<'_>,
    text: &str,
    origin: PasteOrigin,
) -> Result<Vec<u8>, ghostty_vt::Error> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let bracketed = terminal.mode(Mode::BRACKETED_PASTE)?;
    let mut data = match (bracketed, origin) {
        (true, _) => text.as_bytes().to_vec(),
        (false, PasteOrigin::Clipboard) => text.replace("\r\n", "\r").into_bytes(),
        (false, PasteOrigin::Drop) => text
            .chars()
            .map(|character| {
                if character.is_control() && character != '\t' {
                    ' '
                } else {
                    character
                }
            })
            .collect::<String>()
            .into_bytes(),
    };
    // Encoding only replaces bytes in place and adds the frame, so this is
    // the most it can write.
    let mut encoded = vec![0; data.len() + BRACKETED_PASTE_FRAME_BYTES];
    let written = ghostty_vt::paste::encode(&mut data, bracketed, &mut encoded)?;
    encoded.truncate(written);
    Ok(encoded)
}

fn map_key_action(action: KeyAction, report_events: bool) -> key::Action {
    match action {
        KeyAction::Press | KeyAction::Tap => key::Action::Press,
        KeyAction::Release => key::Action::Release,
        KeyAction::Repeat if report_events => key::Action::Repeat,
        KeyAction::Repeat => key::Action::Press,
    }
}

fn map_key(input: TerminalKey) -> key::Key {
    match input {
        TerminalKey::Unidentified => key::Key::Unidentified,
        TerminalKey::Character(character) => match character.to_ascii_lowercase() {
            'a' => key::Key::A,
            'b' => key::Key::B,
            'c' => key::Key::C,
            'd' => key::Key::D,
            'e' => key::Key::E,
            'f' => key::Key::F,
            'g' => key::Key::G,
            'h' => key::Key::H,
            'i' => key::Key::I,
            'j' => key::Key::J,
            'k' => key::Key::K,
            'l' => key::Key::L,
            'm' => key::Key::M,
            'n' => key::Key::N,
            'o' => key::Key::O,
            'p' => key::Key::P,
            'q' => key::Key::Q,
            'r' => key::Key::R,
            's' => key::Key::S,
            't' => key::Key::T,
            'u' => key::Key::U,
            'v' => key::Key::V,
            'w' => key::Key::W,
            'x' => key::Key::X,
            'y' => key::Key::Y,
            'z' => key::Key::Z,
            '0' => key::Key::Digit0,
            '1' => key::Key::Digit1,
            '2' => key::Key::Digit2,
            '3' => key::Key::Digit3,
            '4' => key::Key::Digit4,
            '5' => key::Key::Digit5,
            '6' => key::Key::Digit6,
            '7' => key::Key::Digit7,
            '8' => key::Key::Digit8,
            '9' => key::Key::Digit9,
            ' ' => key::Key::Space,
            '-' => key::Key::Minus,
            '=' => key::Key::Equal,
            ',' => key::Key::Comma,
            '.' => key::Key::Period,
            '/' => key::Key::Slash,
            ';' => key::Key::Semicolon,
            '\'' => key::Key::Quote,
            '`' => key::Key::Backquote,
            '[' => key::Key::BracketLeft,
            ']' => key::Key::BracketRight,
            '\\' => key::Key::Backslash,
            _ => key::Key::Unidentified,
        },
        TerminalKey::Backspace => key::Key::Backspace,
        TerminalKey::Enter => key::Key::Enter,
        TerminalKey::Tab => key::Key::Tab,
        TerminalKey::Escape => key::Key::Escape,
        TerminalKey::Delete => key::Key::Delete,
        TerminalKey::Insert => key::Key::Insert,
        TerminalKey::Home => key::Key::Home,
        TerminalKey::End => key::Key::End,
        TerminalKey::PageUp => key::Key::PageUp,
        TerminalKey::PageDown => key::Key::PageDown,
        TerminalKey::ArrowUp => key::Key::ArrowUp,
        TerminalKey::ArrowDown => key::Key::ArrowDown,
        TerminalKey::ArrowLeft => key::Key::ArrowLeft,
        TerminalKey::ArrowRight => key::Key::ArrowRight,
        TerminalKey::Function(number) => match number {
            1 => key::Key::F1,
            2 => key::Key::F2,
            3 => key::Key::F3,
            4 => key::Key::F4,
            5 => key::Key::F5,
            6 => key::Key::F6,
            7 => key::Key::F7,
            8 => key::Key::F8,
            9 => key::Key::F9,
            10 => key::Key::F10,
            11 => key::Key::F11,
            12 => key::Key::F12,
            13 => key::Key::F13,
            14 => key::Key::F14,
            15 => key::Key::F15,
            16 => key::Key::F16,
            17 => key::Key::F17,
            18 => key::Key::F18,
            19 => key::Key::F19,
            20 => key::Key::F20,
            21 => key::Key::F21,
            22 => key::Key::F22,
            23 => key::Key::F23,
            24 => key::Key::F24,
            25 => key::Key::F25,
            _ => key::Key::Unidentified,
        },
        TerminalKey::Keypad(key) => match key {
            KeypadKey::Digit(0) => key::Key::Numpad0,
            KeypadKey::Digit(1) => key::Key::Numpad1,
            KeypadKey::Digit(2) => key::Key::Numpad2,
            KeypadKey::Digit(3) => key::Key::Numpad3,
            KeypadKey::Digit(4) => key::Key::Numpad4,
            KeypadKey::Digit(5) => key::Key::Numpad5,
            KeypadKey::Digit(6) => key::Key::Numpad6,
            KeypadKey::Digit(7) => key::Key::Numpad7,
            KeypadKey::Digit(8) => key::Key::Numpad8,
            KeypadKey::Digit(9) => key::Key::Numpad9,
            KeypadKey::Digit(_) => key::Key::Unidentified,
            KeypadKey::Decimal => key::Key::NumpadDecimal,
            KeypadKey::Separator => key::Key::NumpadSeparator,
            KeypadKey::Divide => key::Key::NumpadDivide,
            KeypadKey::Multiply => key::Key::NumpadMultiply,
            KeypadKey::Subtract => key::Key::NumpadSubtract,
            KeypadKey::Add => key::Key::NumpadAdd,
            KeypadKey::Equal => key::Key::NumpadEqual,
            KeypadKey::Enter => key::Key::NumpadEnter,
            KeypadKey::Insert => key::Key::NumpadInsert,
            KeypadKey::Delete => key::Key::NumpadDelete,
            KeypadKey::Home => key::Key::NumpadHome,
            KeypadKey::End => key::Key::NumpadEnd,
            KeypadKey::PageUp => key::Key::NumpadPageUp,
            KeypadKey::PageDown => key::Key::NumpadPageDown,
            KeypadKey::ArrowUp => key::Key::NumpadUp,
            KeypadKey::ArrowDown => key::Key::NumpadDown,
            KeypadKey::ArrowLeft => key::Key::NumpadLeft,
            KeypadKey::ArrowRight => key::Key::NumpadRight,
            KeypadKey::Begin => key::Key::NumpadBegin,
        },
        TerminalKey::Modifier(key) => match key {
            ModifierKey::ShiftLeft => key::Key::ShiftLeft,
            ModifierKey::ShiftRight => key::Key::ShiftRight,
            ModifierKey::ControlLeft => key::Key::ControlLeft,
            ModifierKey::ControlRight => key::Key::ControlRight,
            ModifierKey::AltLeft => key::Key::AltLeft,
            ModifierKey::AltRight => key::Key::AltRight,
            ModifierKey::SuperLeft => key::Key::MetaLeft,
            ModifierKey::SuperRight => key::Key::MetaRight,
            ModifierKey::CapsLock => key::Key::CapsLock,
            ModifierKey::NumLock => key::Key::NumLock,
            ModifierKey::ScrollLock => key::Key::ScrollLock,
        },
    }
}

fn map_modifiers(input: KeyModifiers) -> key::Mods {
    let mut output = key::Mods::empty();
    output.set(key::Mods::SHIFT, input.shift);
    output.set(key::Mods::ALT, input.alt);
    output.set(key::Mods::CTRL, input.control);
    output.set(key::Mods::SUPER, input.super_key);
    output.set(key::Mods::CAPS_LOCK, input.caps_lock);
    output
}

fn map_mouse_action(action: MouseAction) -> mouse::Action {
    match action {
        MouseAction::Press => mouse::Action::Press,
        MouseAction::Release => mouse::Action::Release,
        MouseAction::Motion => mouse::Action::Motion,
    }
}

fn map_mouse_button(button: MouseButton) -> mouse::Button {
    match button {
        MouseButton::Left => mouse::Button::Left,
        MouseButton::Right => mouse::Button::Right,
        MouseButton::Middle => mouse::Button::Middle,
        MouseButton::Back => mouse::Button::Four,
        MouseButton::Forward => mouse::Button::Five,
        MouseButton::WheelUp => mouse::Button::Four,
        MouseButton::WheelDown => mouse::Button::Five,
        MouseButton::Other(number) => match number {
            4 => mouse::Button::Four,
            5 => mouse::Button::Five,
            6 => mouse::Button::Six,
            7 => mouse::Button::Seven,
            8 => mouse::Button::Eight,
            9 => mouse::Button::Nine,
            10 => mouse::Button::Ten,
            11 => mouse::Button::Eleven,
            _ => mouse::Button::Unknown,
        },
    }
}

/// `local_host` is asked only when the URL names a host; see
/// [`crate::file_url::localize`].
fn working_directory_path<S: AsRef<str>>(
    raw: &str,
    local_host: impl FnOnce() -> Option<S>,
) -> Option<PathBuf> {
    if let Ok(mut uri) = url::Url::parse(raw) {
        if uri.scheme() != "file" {
            return None;
        }
        crate::file_url::localize(&mut uri, local_host);
        uri.to_file_path().ok()
    } else {
        let path = PathBuf::from(raw);
        path.is_absolute().then_some(path)
    }
}

/// Format characters (Unicode category Cf) that a title could use to hide or
/// reorder text: soft hyphen, zero-width characters, directional marks,
/// embeddings, overrides and isolates, invisible operators and the byte order
/// mark. The standard library does not expose general categories.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

#[cfg(test)]
mod tests;
