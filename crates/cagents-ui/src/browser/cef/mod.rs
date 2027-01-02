//! Browser panes rendered by CEF, in a host process of their own (#5557).
//!
//! One client thread serves every browser pane in the process: it starts the
//! host with the first pane, relays each pane's commands to it and its events
//! back, and presents its frames on the pane's child surface. The thread never
//! waits on the host: it polls the host's socket, the compositor's connection
//! and a wake the panes' mailboxes signal, so a busy or hung host cannot stall
//! the UI or its compositor traffic.
//!
//! Panes render pages, follow navigation, take the pointer, the wheel, the
//! keyboard and input methods, and share text with the system clipboard.
//! Chromium opens a page's file dialogs itself. A pane reopens with its
//! back and forward history and its scroll offset; see [`navigation`].
//! A window a page opens is open in the host before its card is; see
//! [`popup`].
//!
//! Sign-ins imported from another browser go to the host, which keeps them
//! in the person's profile; the host also says when to offer that import.

mod devtools;
mod host;
mod input;
mod navigation;
mod popup;
mod surface;

pub use popup::PageWindow;
#[cfg(test)]
pub(crate) use tests::HostedPage;

use std::{
    collections::{HashMap, HashSet},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_browser::{
    agent::Profile,
    protocol::{self as wire, Event, ImportOutcome, PaneId, Request},
};
use cosmic::iced::mouse::Interaction;
use crossbeam_channel::{Receiver, Sender, TryRecvError};
use url::Url;

use crate::model::BrowserId;

use super::{
    AgentPane, BackendSelection, BrowserBackend, BrowserError, BrowserEvent, BrowserLifecycle,
    BrowserRestoreState, ContextMenuCommand, DelegateRequest, DelegateRequestId, DocumentArrival,
    DownloadDecision, DownloadId, DownloadUpdate, ImportOffer, ImportReport, ImportRequest,
    InputMethodState, PdfFetchUpdate, PhysicalViewport, SurfacePlacement, UnrenderableDocument,
    downloads::{DownloadBridge, DownloadCommand},
    engine::Registration,
    handle::{CoalescedCommands, Command, CommandMailbox, EventBus, Waker},
    lifecycle::LifecycleMachine,
    subsurface::{SharedWayland, WaylandSubsurfaceFactory},
};

/// What a pane reports when the host process ends under it.
const HOST_GONE: &str = "The browser host stopped unexpectedly";

/// Reported when the browser host beside this executable speaks another
/// protocol version.
pub(crate) const HOST_VERSION_MISMATCH: &str =
    "The browser is from a different version of cagents. Reopen this window to use it.";

/// What a pane says about a browser that never served it.
fn could_not_start(why: &str) -> String {
    format!("The browser couldn't start: {}.", why.trim_end_matches('.'))
}

/// Why no sign-ins are imported while another version's window has the browser.
const IMPORT_WAITS: &str = "Another version of cagents is using the browser, so nothing was imported. Close its windows, then retry.";

/// How long a cancelled import waits for the host to say what it set.
const CANCEL_DEADLINE: Duration = Duration::from_secs(5);

/// What a cancelled import reports when the host doesn't answer in time.
const CANCEL_UNCONFIRMED: &str =
    "The browser didn't say how many cookies it had imported. Those already imported remain.";

/// An import the host is setting, and who waits for its answer.
struct Import {
    job: u64,
    cancel: Arc<AtomicBool>,
    /// When the host was asked to stop it.
    cancelled: Option<Instant>,
    result: Sender<Result<ImportReport, String>>,
}

impl Import {
    /// Asks the host to stop the import once the person cancels it, and
    /// gives up on the host's answer once that takes too long. Returns the
    /// request to send, and whether the import is over.
    fn watch(&mut self, now: Instant) -> (Option<Request>, bool) {
        match self.cancelled {
            None if self.cancel.load(Ordering::Relaxed) => {
                self.cancelled = Some(now);
                (Some(Request::CancelImport { job: self.job }), false)
            }
            Some(asked) if now.duration_since(asked) >= CANCEL_DEADLINE => {
                let _ = self.result.send(Err(CANCEL_UNCONFIRMED.into()));
                (None, true)
            }
            _ => (None, false),
        }
    }

    /// How long the client may sleep before [`Import::watch`] has work.
    /// Returns `None` while the import has not been cancelled so the client
    /// sleeps until woken by [`Command::CancelImport`] or host activity (#8095).
    fn wake_within(&self, now: Instant) -> Option<Duration> {
        self.cancelled
            .map(|asked| (asked + CANCEL_DEADLINE).saturating_duration_since(now))
    }
}

/// How long a page stays open after a window it opened has closed, for it to
/// act on what the window told it: a sign-in's page trades that for a session,
/// which would be lost with it.
const PARTED_GRACE: Duration = Duration::from_secs(30);

/// How many pages stay open off screen only because the person typed in them.
/// Each holds a renderer's memory, beyond the panes the window keeps live.
const MAX_TYPED_PAGES: usize = 4;

/// Why a download under way stopped with its page's browser: the window or
/// pane closed it, the page closed itself, the page stopped, or the host did.
const DOWNLOAD_CLOSED: &str = "The download stopped when its page closed.";
const DOWNLOAD_CLOSED_BY_PAGE: &str = "The page closed itself, which stopped the download.";
const DOWNLOAD_PAGE_STOPPED: &str = "The page stopped, and the download with it.";
/// Why a PDF fetch ended. What an agent's page saves goes on as it moves.
const PAGE_MOVED: &str = "The page moved to another window before the PDF finished loading.";
const DOWNLOAD_HOST_GONE: &str = "The browser stopped unexpectedly, and the download with it.";

/// The last [`DownloadId`] given out.
static DOWNLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
struct ClientThread {
    registrations: Sender<(Registration, Option<AgentPane>)>,
    wake: Arc<Wake>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Registry {
    live: Option<ClientThread>,
    shutting_down: bool,
}

static CLIENT: Mutex<Registry> = Mutex::new(Registry {
    live: None,
    shutting_down: false,
});

/// How the running CEF host draws browser frames, for Settings → About (#8090).
static FRAME_MODE: Mutex<Option<wire::FrameMode>> = Mutex::new(None);

fn set_frame_mode(mode: Option<wire::FrameMode>) {
    *FRAME_MODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
}

/// Formats how the running CEF host draws frames, if it has reported it.
pub(super) fn frame_mode_diagnostic() -> Option<String> {
    let mode = FRAME_MODE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    Some(format_frame_mode(&mode))
}

fn format_frame_mode(mode: &wire::FrameMode) -> String {
    match mode {
        wire::FrameMode::Gpu { device } if device.is_empty() => "GPU".to_owned(),
        wire::FrameMode::Gpu { device } => format!("GPU ({device})"),
        wire::FrameMode::Software { reason } if reason.is_empty() => "software".to_owned(),
        wire::FrameMode::Software { reason } => format!("software ({reason})"),
    }
}

fn lock_registry() -> std::sync::MutexGuard<'static, Registry> {
    CLIENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hands a pane to the client thread, starting it with the first pane. An
/// agent's pane names its profile, which keeps it apart from the person's.
pub(crate) fn register(
    registration: Registration,
    agent: Option<AgentPane>,
) -> Result<(), BrowserError> {
    let mut slot = lock_registry();
    if slot.shutting_down {
        return Err(BrowserError::ThreadStopped);
    }
    if slot.live.is_none() {
        let wake = Arc::new(Wake::new().map_err(|error| {
            BrowserError::Host(format!("could not create the browser wake: {error}"))
        })?);
        let (registrations, received) = crossbeam_channel::unbounded();
        let thread_wake = wake.clone();
        let thread = std::thread::Builder::new()
            .name("cagents-cef-client".into())
            .spawn(move || Client::run(received, thread_wake))
            .map_err(|error| {
                BrowserError::Host(format!("could not start the browser thread: {error}"))
            })?;
        slot.live = Some(ClientThread {
            registrations,
            wake,
            thread: Some(thread),
        });
    }
    let live = slot.live.as_ref().ok_or(BrowserError::ThreadStopped)?;
    live.registrations
        .send((registration, agent))
        .map_err(|_| BrowserError::ThreadStopped)?;
    live.wake.wake();
    Ok(())
}

/// Closes every pane, lets go of the host and joins the client thread, at the
/// end of the process.
pub(crate) fn shutdown() {
    let live = {
        let mut slot = lock_registry();
        slot.shutting_down = true;
        slot.live.take()
    };
    if let Some(ClientThread {
        registrations,
        wake,
        thread,
    }) = live
    {
        drop(registrations);
        wake.wake();
        if let Some(thread) = thread
            && thread.join().is_err()
        {
            tracing::error!("the CEF browser thread panicked during shutdown");
        }
    }
    set_frame_mode(None);
}

/// An eventfd the panes' mailboxes and the registry signal.
#[derive(Debug)]
struct Wake(OwnedFd);

impl Wake {
    fn new() -> std::io::Result<Self> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just created and nothing else owns it.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn wake(&self) {
        let one = 1u64;
        // SAFETY: an eight-byte write to an eventfd this owns. A full
        // counter already means the thread will wake.
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn clear(&self) {
        let mut count = 0u64;
        // SAFETY: an eight-byte read from a nonblocking eventfd this owns.
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut count).cast(), 8) };
    }
}

/// Tracks whether a CEF pane should show the normal loading indicator: while
/// Chromium reports it is loading, and—while visible—until its current browser
/// has presented its first frame. Keeping the indicator up while waiting on
/// the first frame and across a software-frame reopen avoids a blank idle pane
/// and lets a reopen read as one load (issue #8089).
#[derive(Default)]
struct LoadingIndicator {
    browser_loading: bool,
    painted: bool,
    has_pane: bool,
    visible: bool,
    /// For a host, which may be long.
    waiting: bool,
    reported: bool,
}

impl LoadingIndicator {
    fn active(&self) -> bool {
        !self.waiting && (self.browser_loading || (self.has_pane && self.visible && !self.painted))
    }

    fn sync(&mut self) -> Option<&'static str> {
        let next = self.active();
        if next == self.reported {
            return None;
        }
        self.reported = next;
        Some(if next { "Started" } else { "Complete" })
    }

    fn opened(&mut self, visible: bool) -> Option<&'static str> {
        self.has_pane = true;
        self.visible = visible;
        self.browser_loading = false;
        self.painted = false;
        self.sync()
    }

    /// Resets browser state ahead of an immediate reopen without emitting
    /// `"Complete"` in between, so the two loads read as one.
    fn reopening(&mut self) {
        self.has_pane = false;
        self.browser_loading = false;
        self.painted = false;
    }

    fn closed(&mut self) -> Option<&'static str> {
        self.has_pane = false;
        self.browser_loading = false;
        self.painted = false;
        self.sync()
    }

    fn set_loading(&mut self, loading: bool) -> Option<&'static str> {
        self.browser_loading = loading;
        self.sync()
    }

    fn set_waiting(&mut self, waiting: bool) -> Option<&'static str> {
        self.waiting = waiting;
        self.sync()
    }

    fn set_painted(&mut self) -> Option<&'static str> {
        self.painted = true;
        self.sync()
    }

    fn set_visible(&mut self, visible: bool) -> Option<&'static str> {
        self.visible = visible;
        self.sync()
    }
}

struct Card {
    mailbox: Arc<CommandMailbox>,
    events: Arc<EventBus>,
    factory: Option<Arc<dyn WaylandSubsurfaceFactory>>,
    restore: BrowserRestoreState,
    lifecycle: LifecycleMachine,
    residency: bool,
    presentation: bool,
    visible: bool,
    focused: bool,
    placement: SurfacePlacement,
    /// The agent profile its browsers run in; `None` for the person's.
    profile: Option<Profile>,
    /// The agent's pane it is, by which its agent drives it; `None` for the
    /// person's.
    browser: Option<BrowserId>,
    /// An agent's DevTools connection has a session on it.
    connected: bool,
    /// Its page opens once another version's window lets go of the browser.
    waiting: bool,
    /// Its page, an agent's, is in another window.
    elsewhere: bool,
    /// The agent controls it. It stays open and shown to the browser while
    /// off screen, so the agent's page runs on, and opens no input method,
    /// dialog or prompt.
    driven: bool,
    /// The window let it hibernate while something held it open; it does
    /// once nothing does.
    hibernation_deferred: bool,
    /// Its page has a text field focused, so keys edit that rather than
    /// scroll the page or press its shortcuts.
    field_focused: bool,
    /// When the person last typed or pasted into the document it shows, which
    /// would lose that if it hibernated.
    typed: Option<Instant>,
    /// Whether the document it shows may hold something the person did: they
    /// clicked, touched or pressed a key in it, or it answered a form.
    used: bool,
    /// The pane the host has a browser for, if any. Each browser the card
    /// opens gets a new one, so events for one it closed are ignored.
    pane: Option<PaneId>,
    /// The pane of the page that opened its browser as a window and waits
    /// for it, as for a sign-in. Neither hibernates while both are open,
    /// which would part them.
    opener: Option<PaneId>,
    /// When the last window its page opened closed, within [`PARTED_GRACE`].
    parted: Option<Instant>,
    /// Its page closed itself, so its pane is on its way out: showing it,
    /// as a dialog that covered it goes, opens no browser. Asking for it does.
    closed_by_page: bool,
    /// Its history across the browsers it opens; `restore` holds what it
    /// shows and reopens.
    history: navigation::PaneHistory,
    /// The pane each paste the UI hasn't answered came from. An answer
    /// reaches only that pane, while the card still has it.
    requests: HashMap<DelegateRequestId, (PaneId, u64)>,
    surface: Option<surface::PaneSurface>,
    /// Its pane's frames are drawn in software.
    software: bool,
    loading: LoadingIndicator,
    /// An active host-side PDF fetch for an agent pane, by job and pane.
    pdf_fetch: Option<(u64, PaneId)>,
    /// Dropped with the card, after its surface: see `BrowserHandle::shutdown`.
    _teardown: Sender<()>,
    closed: bool,
}

impl Card {
    fn emit_loading(&self, state: Option<&'static str>) {
        if let Some(state) = state {
            self.events
                .semantic(BrowserEvent::LoadStateChanged(state.to_owned()));
        }
    }

    fn fault(&mut self, reason: String) {
        self.ended(BrowserEvent::Crashed {
            reason,
            backtrace: None,
        });
    }

    /// No browser serves it, `reason` being why.
    fn unreached(&mut self, reason: String) {
        self.ended(BrowserEvent::Unreached { reason });
    }

    /// Its browser is gone, for the reason `event` gives.
    fn ended(&mut self, event: BrowserEvent) {
        let _ = self.loading.closed();
        self.events.semantic(event);
        self.mailbox.mark_engine_gone();
        self.closed = true;
    }

    /// Says whether an agent is connected to it, when that changed.
    fn set_connected(&mut self, connected: bool) {
        if std::mem::replace(&mut self.connected, connected) != connected {
            self.events
                .semantic(BrowserEvent::AgentConnected(connected));
        }
    }

    /// Says whether another version's window has the browser, when that changed.
    /// A page that waits for it isn't loading.
    fn set_waiting(&mut self, waiting: bool) {
        if std::mem::replace(&mut self.waiting, waiting) != waiting {
            self.events.semantic(BrowserEvent::Waiting(waiting));
            self.settle_waiting();
        }
    }

    /// Whether the pane is on screen with something of the window's own over the
    /// page, such as a PDF. A pane out of view presents nothing either, but its
    /// residency ends too.
    fn covered(&self) -> bool {
        self.residency && !self.presentation
    }

    /// Says whether its page is in another window, when that changed. A page
    /// that comes from one brings its history, and one that goes takes all
    /// that is known of it but where it was.
    fn set_elsewhere(&mut self, elsewhere: bool) {
        if std::mem::replace(&mut self.elsewhere, elsewhere) == elsewhere {
            return;
        }
        if elsewhere {
            self.set_connected(false);
            self.pdf_fetch_lost(PAGE_MOVED);
            self.requests.clear();
            self.typed = None;
            self.used = false;
            self.field_focused = false;
            for event in [
                BrowserEvent::InputMethod(None),
                BrowserEvent::CursorChanged(Interaction::Idle),
                BrowserEvent::Dialog(None),
                BrowserEvent::CutOff(false),
            ] {
                self.events.semantic(event);
            }
        } else {
            self.history.arrived(&mut self.restore);
            // Whether the person typed in it there isn't known.
            self.typed = Some(Instant::now());
            self.used = true;
        }
        self.events.semantic(BrowserEvent::Elsewhere(elsewhere));
        self.settle_waiting();
    }

    /// A page that isn't here to load isn't loading.
    fn settle_waiting(&mut self) {
        let change = self.loading.set_waiting(self.waiting || self.elsewhere);
        self.emit_loading(change);
    }

    /// Its active PDF fetch ends, `reason` being why its browser stopped.
    fn pdf_fetch_lost(&mut self, reason: &str) {
        if let Some((job, _)) = self.pdf_fetch.take() {
            let pdf_reason = if reason == DOWNLOAD_HOST_GONE {
                "The browser stopped unexpectedly before the PDF finished loading."
            } else if reason == PAGE_MOVED {
                PAGE_MOVED
            } else {
                "The page stopped before the PDF finished loading."
            };
            self.pdf_fetch_update(
                job,
                PdfFetchUpdate::Failed {
                    reason: pdf_reason.to_owned(),
                },
            );
        }
    }

    fn pdf_fetch_update(&self, job: u64, update: PdfFetchUpdate) {
        if !self.events.semantic(BrowserEvent::PdfFetch { job, update }) {
            tracing::debug!(job, "a PDF fetch's progress waits for the next");
        }
    }

    fn pdf_fetch_event(&mut self, pane: PaneId, job: u64, state: wire::PdfFetchState) -> bool {
        if self.pdf_fetch != Some((job, pane)) {
            return false;
        }
        let update = match state {
            wire::PdfFetchState::Progress { received, total } => {
                PdfFetchUpdate::Progress { received, total }
            }
            wire::PdfFetchState::Done { path, bytes } => {
                self.pdf_fetch = None;
                PdfFetchUpdate::Finished {
                    path: path.into(),
                    bytes,
                }
            }
            wire::PdfFetchState::TooLarge => {
                self.pdf_fetch = None;
                PdfFetchUpdate::TooLarge
            }
            wire::PdfFetchState::Failed { reason } => {
                self.pdf_fetch = None;
                PdfFetchUpdate::Failed { reason }
            }
        };
        let ended = update.is_edge();
        self.pdf_fetch_update(job, update);
        ended && self.pdf_fetch.is_none()
    }

    /// Says it has a browser, which ends the window's wait for one.
    fn ready(&self) {
        self.events.semantic(BrowserEvent::Ready {
            backend: BackendSelection {
                selected: BrowserBackend::CefHost,
            },
        });
    }

    fn lifecycle_changed(&self) {
        self.events
            .semantic(BrowserEvent::LifecycleChanged(self.lifecycle.state()));
    }

    /// Whether the card wants a browser in the host.
    fn wants_browser(&self) -> bool {
        self.visible || self.driven
    }

    fn publish_history(&self) {
        self.events.semantic(BrowserEvent::HistoryChanged {
            entries: self.restore.history.clone(),
            current: self.restore.history_index,
        });
    }

    /// Runs `change` on its history, then tells the window of the new
    /// address or scroll offset it made, if any: a step back or forward
    /// shows its entry's address before its page commits, as a closed pane
    /// takes it straight away.
    fn with_history<R>(
        &mut self,
        change: impl FnOnce(&mut navigation::PaneHistory, &mut BrowserRestoreState) -> R,
    ) -> R {
        let before = navigation::scroll_of(&self.restore);
        let url = self.restore.url.clone();
        let result = change(&mut self.history, &mut self.restore);
        if self.restore.url != url {
            self.events
                .semantic(BrowserEvent::UrlChanged(self.restore.url.clone()));
        }
        let after = navigation::scroll_of(&self.restore);
        if after != before {
            self.events.semantic(BrowserEvent::ScrollChanged {
                x: after.x,
                y: after.y,
            });
        }
        result
    }
}

/// An in-flight `"Try again"` download request awaiting host confirmation
/// ([`Event::DownloadRetry`]) before the failed UI row is removed.
struct PendingRetry {
    retry: u64,
    download: DownloadId,
    pane: PaneId,
    url: String,
    /// One-shot replacement pane set when `reopen_in_software` replaces `pane`
    /// while the retry is still in flight.
    reroute_pane: Option<PaneId>,
}

struct Client {
    registrations: Option<Receiver<(Registration, Option<AgentPane>)>>,
    wake: Arc<Wake>,
    cards: Vec<Card>,
    host: Option<host::Host>,
    /// The sockets to the daemon this window makes for the host's DevTools
    /// relay.
    handoff: devtools::Handoff,
    presenter: Option<surface::Presenter>,
    /// A GPU-frame check DMA-BUF is in flight with the compositor, so the
    /// presenter must stay alive until the compositor answers.
    checking_frames: bool,
    panes: u64,
    /// Panes open with frames drawn in software, in shared memory, from
    /// when the desktop refused a pane's DMA-BUFs or the host said a pane's
    /// GPU frames failed.
    software: bool,
    import: Option<Import>,
    imports: u64,
    /// The import the host asks the person to be offered, until one of the
    /// person's cards takes it to the application.
    offer: Option<ImportOffer>,
    /// Why the host's pages run outside Chromium's sandbox, until an open
    /// card takes it to the application.
    unsandboxed: Option<wire::Unsandboxed>,
    /// Whether the host asked to tell the person once that cookies are stored
    /// without the system keyring, until one of the person's cards delivers it.
    cookies_without_keyring: bool,
    /// Shared window-level download bridge (#8120).
    downloads_bridge: Arc<DownloadBridge>,
    /// The person's downloads under way across open and retired panes, each
    /// with the pane and the host's id for it.
    downloads: Vec<(DownloadId, PaneId, u32)>,
    /// Host panes whose UI cards closed (or reopened in software) while their
    /// downloads were still running; the host closes each once its last active
    /// download ends or is cancelled.
    retired_panes: HashSet<PaneId>,
    /// The windows pages opened that no card shows yet.
    windows: popup::Windows,
    /// Next correlation ID for [`Request::StartDownload`].
    next_retry: u64,
    /// `"Try again"` requests sent to the host and awaiting [`Event::DownloadRetry`].
    pending_retries: Vec<PendingRetry>,
}

impl Client {
    fn run(registrations: Receiver<(Registration, Option<AgentPane>)>, wake: Arc<Wake>) {
        crate::runtime_state::enter_browser_engine_thread();
        let downloads_bridge = super::downloads::live_bridge();
        let download_wake = wake.clone();
        downloads_bridge.set_waker(Some(Waker(Box::new(move || download_wake.wake()))));
        let mut client = Client {
            registrations: Some(registrations),
            windows: popup::Windows::new(wake.clone()),
            wake,
            cards: Vec::new(),
            host: None,
            handoff: devtools::Handoff::default(),
            presenter: None,
            checking_frames: false,
            panes: 0,
            software: false,
            import: None,
            imports: 0,
            offer: None,
            unsandboxed: None,
            cookies_without_keyring: false,
            downloads_bridge,
            downloads: Vec::new(),
            retired_panes: HashSet::new(),
            next_retry: 0,
            pending_retries: Vec::new(),
        };
        loop {
            client.wake.clear();
            client.accept_registrations();
            client.close_abandoned_windows();
            client.pass_on_relay();
            client.serve_cards();
            client.serve_downloads();
            client.read_host();
            client.give_up_on_host(Instant::now());
            client.watch_import();
            client.pass_on_offer();
            client.pass_on_unsandboxed();
            client.pass_on_cookies_without_keyring();
            client.read_compositor();
            client.reap();
            client.hibernate_deferred(Instant::now());
            if client.registrations.is_none() && client.cards.is_empty() {
                break;
            }
            client.flush();
            client.wait();
        }
        client.downloads_bridge.set_waker(None);
        if let Some(host) = client.host.take() {
            host.leave();
        }
    }

    fn accept_registrations(&mut self) {
        loop {
            let Some(registrations) = &self.registrations else {
                return;
            };
            match registrations.try_recv() {
                Ok((registration, agent)) => self.register(registration, agent),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    // The process is ending: every pane closes.
                    self.registrations = None;
                    for card in &mut self.cards {
                        card.closed = true;
                    }
                    return;
                }
            }
        }
    }

    fn register(&mut self, registration: Registration, agent: Option<AgentPane>) {
        let Registration {
            mailbox,
            events,
            restore,
            visible,
            subsurface_factory,
            window,
            teardown,
        } = registration;
        let restore = restore.normalized();
        let (profile, browser, driven) = match agent {
            Some(agent) => (Some(agent.profile), Some(agent.browser), agent.driven),
            None => (None, None, false),
        };
        let wake = self.wake.clone();
        mailbox.set_waker(Waker(Box::new(move || wake.wake())));
        self.cards.push(Card {
            mailbox,
            events,
            factory: subsurface_factory,
            lifecycle: LifecycleMachine::new(visible),
            residency: visible,
            presentation: true,
            visible,
            focused: false,
            placement: SurfacePlacement::unclipped(restore.viewport, restore.scale_factor),
            restore,
            profile,
            browser,
            connected: false,
            waiting: false,
            elsewhere: false,
            driven,
            hibernation_deferred: false,
            field_focused: false,
            typed: None,
            used: false,
            pdf_fetch: None,
            pane: None,
            opener: None,
            parted: None,
            closed_by_page: false,
            history: navigation::PaneHistory::default(),
            requests: HashMap::new(),
            surface: None,
            software: false,
            loading: LoadingIndicator::default(),
            _teardown: teardown,
            closed: false,
        });
        let last = self.cards.len() - 1;
        if let Some(waiting) = window.and_then(|window| self.windows.take(&window)) {
            self.adopt(last, waiting);
        } else if self.cards[last].wants_browser() {
            self.open(last);
        }
    }

    /// Shows the window a page opened in card `index`, which opened for it.
    fn adopt(&mut self, index: usize, waiting: popup::Waiting) {
        let popup::Waiting {
            pane,
            opener,
            software,
            events,
            ..
        } = waiting;
        let surface = match self.surface(index) {
            Ok(surface) => surface,
            Err(error) => {
                if let Some(host) = &mut self.host {
                    host.send(Request::Close { pane });
                }
                self.cards[index].fault(format!("Browser initialization failed: {error}"));
                return;
            }
        };
        let card = &mut self.cards[index];
        card.history.open(&mut card.restore);
        card.software = software;
        card.opener = opener;
        let (size, scale) = (size(card.restore.viewport), card.restore.scale_factor);
        let (hidden, covered, focused) = (!card.visible, card.covered(), card.focused);
        self.opened(index, pane, surface);
        self.send(index, |pane| Request::Resize { pane, size, scale });
        self.send(index, |pane| Request::SetHidden {
            pane,
            hidden,
            covered,
        });
        if focused {
            self.send(index, |pane| Request::SetFocus { pane, focused });
        }
        for (event, fds) in events {
            self.host_event(event, fds);
        }
    }

    /// Closes the windows pages opened that no card is going to show.
    fn close_abandoned_windows(&mut self) {
        let abandoned = self.windows.abandoned();
        self.close_panes(abandoned);
    }

    fn close_panes(&mut self, panes: Vec<PaneId>) {
        if let Some(host) = &mut self.host {
            for pane in panes {
                host.send(Request::Close { pane });
            }
        }
    }

    /// A window of the page in `opener` closed.
    fn parted(&mut self, opener: Option<PaneId>) {
        if let Some(index) = opener.and_then(|opener| self.card_for(opener)) {
            self.cards[index].parted = Some(Instant::now());
        }
    }

    /// Whether card `index`'s page and one it opened as a window, in a card or
    /// not yet, or the one that opened it, are both open, or such a window
    /// closed only just now: see [`Card::opener`].
    fn has_window_open(&self, index: usize) -> bool {
        let card = &self.cards[index];
        card.pane.is_some_and(|pane| {
            card.parted.is_some()
                || self.windows.opened_by(pane)
                || card
                    .opener
                    .is_some_and(|opener| self.card_for(opener).is_some())
                || self
                    .cards
                    .iter()
                    .any(|other| other.pane.is_some() && other.opener == card.pane)
        })
    }

    /// Opens a browser for card `index` in the host, starting the host and
    /// the presenter if this is the first.
    fn open(&mut self, index: usize) {
        if let Err(error) = self.try_open(index) {
            self.cards[index].unreached(could_not_start(&error));
        }
    }

    /// A surface for card `index`'s browser, starting the host if need be.
    fn surface(&mut self, index: usize) -> Result<surface::PaneSurface, String> {
        let shared = self.start_host(index)?;
        let presenter = self.presenter.as_ref().ok_or("no presenter")?;
        let card = &self.cards[index];
        presenter.surface(
            shared,
            card.placement,
            card.mailbox.position().clone(),
            card.visible,
        )
    }

    fn try_open(&mut self, index: usize) -> Result<(), String> {
        let surface = self.surface(index)?;
        self.panes += 1;
        let pane = PaneId(self.panes);
        let card = &mut self.cards[index];
        let host = self.host.as_mut().ok_or("no browser host")?;
        let scroll = card.history.open(&mut card.restore);
        // A saved address too long for a message still opens.
        let (url, fds) = match address(&card.restore.url) {
            Ok(address) => address,
            Err(error) => {
                card.history.close(&mut card.restore);
                return Err(error);
            }
        };
        host.send_with(
            Request::Open {
                pane,
                url,
                size: size(card.restore.viewport),
                scale: card.restore.scale_factor,
                hidden: !card.visible,
                focused: card.focused,
                profile: card.profile.clone(),
                // Another device's daemon knows its agents' panes, and no
                // agent there reaches this host.
                browser: card.browser.filter(|_| !crate::device::is_remote()),
                driven: card.driven,
                software: self.software,
                scroll,
            },
            fds,
        );
        card.software = self.software;
        let covered = card.covered();
        self.opened(index, pane, surface);
        if covered {
            self.send(index, |pane| Request::SetHidden {
                pane,
                hidden: true,
                covered,
            });
        }
        Ok(())
    }

    /// Card `index` has the browser `pane` in the host, shown on `surface`.
    fn opened(&mut self, index: usize, pane: PaneId, surface: surface::PaneSurface) {
        let waiting = self.waits();
        let card = &mut self.cards[index];
        card.pane = Some(pane);
        card.closed_by_page = false;
        card.field_focused = false;
        card.typed = None;
        card.used = false;
        // Requests from a browser the card had before can't be answered.
        card.requests.clear();
        card.surface = Some(surface);
        let _ = card.lifecycle.resources_created(card.visible);
        card.ready();
        card.lifecycle_changed();
        card.set_waiting(waiting);
        let change = card.loading.opened(card.visible);
        card.emit_loading(change);
    }

    /// Reaches the host and starts the presenter, in card `index`'s window, unless
    /// they run, and returns that window's connection.
    fn start_host(&mut self, index: usize) -> Result<SharedWayland, String> {
        let shared = self.cards[index]
            .factory
            .as_ref()
            .ok_or("no window to show the browser in")?
            .shared()
            .map_err(|error| error.to_string())?;
        if self.presenter.is_none() {
            self.presenter = Some(surface::Presenter::new(&shared)?);
        }
        let presenter = self.presenter.as_ref().ok_or("no presenter")?;
        if self.host.is_none() {
            // A window that shows another device's daemon can't hand it a
            // socket.
            let relays = !crate::device::is_remote();
            self.host = Some(host::Host::reach(presenter.display(), relays)?);
        }
        Ok(shared)
    }

    /// Closes card `index`'s browser, retiring it in the host if
    /// `retire_downloads` is set and it still has active downloads. The host's
    /// confirmation is not awaited.
    fn close_browser(&mut self, index: usize, retire_downloads: bool, downloads: &str) {
        self.close_browser_inner(index, true, retire_downloads, downloads);
    }

    fn close_browser_inner(
        &mut self,
        index: usize,
        emit_loading: bool,
        retire_downloads: bool,
        downloads: &str,
    ) {
        let opener;
        let pane = {
            let card = &mut self.cards[index];
            card.history.close(&mut card.restore);
            let pane = card.pane.take();
            opener = card.opener.take();
            card.parted = None;
            if pane.is_some() {
                card.set_connected(false);
                card.set_waiting(false);
                // Not as if its page came: its history stays closed.
                if std::mem::take(&mut card.elsewhere) {
                    card.events.semantic(BrowserEvent::Elsewhere(false));
                    card.settle_waiting();
                }
                card.pdf_fetch_lost(downloads);
                // A closed browser has no text field for an input method, and
                // its pointer shape goes with it.
                card.events.semantic(BrowserEvent::InputMethod(None));
                card.events
                    .semantic(BrowserEvent::CursorChanged(Interaction::Idle));
                // Nor does anything wait on an answer.
                card.events.semantic(BrowserEvent::Dialog(None));
                card.events.semantic(BrowserEvent::CutOff(false));
            }
            card.surface = None;
            if emit_loading {
                let change = card.loading.closed();
                card.emit_loading(change);
            } else {
                card.loading.reopening();
            }
            pane
        };
        self.parted(opener);
        if let Some(pane) = pane {
            if retire_downloads && self.pane_has_downloads(pane) {
                self.retired_panes.insert(pane);
                if let Some(host) = &mut self.host {
                    host.send(Request::Retire { pane });
                }
            } else {
                if let Some(host) = &mut self.host {
                    host.send(Request::Close { pane });
                }
                self.downloads_lost_for_pane(pane, downloads);
            }
        }
    }

    fn pane_has_downloads(&self, pane: PaneId) -> bool {
        self.downloads.iter().any(|&(_, of, _)| of == pane)
    }

    fn card_has_downloads(&self, index: usize) -> bool {
        self.cards[index]
            .pane
            .is_some_and(|pane| self.pane_has_downloads(pane))
    }

    fn card_has_pending_retries(&self, index: usize) -> bool {
        self.cards[index]
            .pane
            .is_some_and(|pane| self.pending_retries.iter().any(|entry| entry.pane == pane))
    }

    fn download_update(&self, id: DownloadId, update: DownloadUpdate) {
        self.downloads_bridge.publish(id, update);
    }

    fn downloads_lost_for_pane(&mut self, pane: PaneId, reason: &str) {
        let mut lost = Vec::new();
        self.downloads.retain(|&(id, of, _)| {
            if of == pane {
                lost.push(id);
                false
            } else {
                true
            }
        });
        for id in lost {
            self.download_update(
                id,
                DownloadUpdate::Failed {
                    reason: reason.to_owned(),
                },
            );
        }
    }

    fn all_downloads_lost(&mut self, reason: &str) {
        self.retired_panes.clear();
        for (id, ..) in std::mem::take(&mut self.downloads) {
            self.download_update(
                id,
                DownloadUpdate::Failed {
                    reason: reason.to_owned(),
                },
            );
        }
    }

    /// Passes on how download `host_id` of `pane` is getting on, returning the
    /// owning card's index if its end left that card with no active downloads.
    fn download_event(
        &mut self,
        pane: PaneId,
        host_id: u32,
        state: wire::DownloadState,
    ) -> Option<usize> {
        let known = self
            .downloads
            .iter()
            .position(|&(_, of, id)| of == pane && id == host_id);
        let fresh = || DownloadId(DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
        let (id, update) = match (state, known) {
            (
                wire::DownloadState::Started {
                    name,
                    url,
                    total,
                    unasked,
                    ..
                },
                None,
            ) => {
                // Only live cards can start new downloads. If a retired pane
                // emitted Started before Request::Retire reached the host,
                // cancel it immediately so the host doesn't hold the retired
                // pane open waiting for a decision.
                if self.card_for(pane).is_none() {
                    if self.retired_panes.contains(&pane)
                        && let Some(host) = &mut self.host
                    {
                        host.send(Request::DownloadDecision {
                            pane,
                            id: host_id,
                            decision: wire::DownloadDecision::Cancel,
                        });
                    }
                    return None;
                }
                let id = fresh();
                self.downloads.push((id, pane, host_id));
                (
                    id,
                    DownloadUpdate::Started {
                        name,
                        url,
                        total,
                        unasked,
                    },
                )
            }
            // It never began, so nothing waits on it.
            (wire::DownloadState::Refused { name }, None) => {
                (fresh(), DownloadUpdate::Refused { name })
            }
            (wire::DownloadState::Progress { received, total }, Some(index)) => (
                self.downloads[index].0,
                DownloadUpdate::Progress { received, total },
            ),
            (wire::DownloadState::Interrupted { reason }, Some(index)) => (
                self.downloads[index].0,
                DownloadUpdate::Interrupted { reason },
            ),
            (wire::DownloadState::Done { path, bytes }, Some(index)) => (
                self.downloads.remove(index).0,
                DownloadUpdate::Finished {
                    path: path.into(),
                    bytes,
                },
            ),
            (wire::DownloadState::Failed { reason }, Some(index)) => (
                self.downloads.remove(index).0,
                DownloadUpdate::Failed { reason },
            ),
            // One the UI cancelled, or a repeat.
            _ => return None,
        };
        let ended = matches!(
            update,
            DownloadUpdate::Finished { .. } | DownloadUpdate::Failed { .. }
        );
        self.download_update(id, update);
        if ended && !self.pane_has_downloads(pane) {
            self.card_for(pane)
        } else {
            None
        }
    }

    fn serve_downloads(&mut self) {
        let mut served = 0;
        while let Some(command) = self.downloads_bridge.try_recv() {
            match command {
                DownloadCommand::Decide { id, decision } => self.decide_download(id, decision),
                DownloadCommand::Retry { id, url } => self.retry_download(id, url),
                DownloadCommand::CancelAll => self.cancel_all_downloads(),
            }
            served += 1;
            if served == 64 {
                self.wake.wake();
                break;
            }
        }
    }

    fn is_live_person_pane(&self, pane: PaneId) -> bool {
        self.cards
            .iter()
            .any(|card| card.profile.is_none() && card.pane == Some(pane) && !card.closed)
    }

    fn send_retry(&mut self, download: DownloadId, pane: PaneId, url: String) {
        let Some(host) = &mut self.host else {
            self.download_update(download, DownloadUpdate::RetryUnavailable);
            return;
        };
        let retry = self.next_retry.saturating_add(1);
        let request = Request::StartDownload {
            pane,
            retry,
            url: url.clone(),
        };
        if !serde_json::to_vec(&request).is_ok_and(|bytes| bytes.len() <= wire::MAX_MESSAGE) {
            self.download_update(download, DownloadUpdate::RetryUnavailable);
            return;
        }
        self.next_retry = retry;
        host.send(request);
        self.pending_retries.push(PendingRetry {
            retry,
            download,
            pane,
            url,
            reroute_pane: None,
        });
    }

    fn retry_download(&mut self, id: DownloadId, url: String) {
        let pane = self
            .cards
            .iter()
            .find(|card| {
                card.profile.is_none() && card.pane.is_some() && !card.closed && card.visible
            })
            .or_else(|| {
                self.cards
                    .iter()
                    .find(|card| card.profile.is_none() && card.pane.is_some() && !card.closed)
            })
            .and_then(|card| card.pane);
        if let Some(pane) = pane
            && self.host.is_some()
        {
            // Keep the failed row until the host answers `Event::DownloadRetry`
            // confirming Chromium actually accepted the download.
            self.send_retry(id, pane, url);
        } else {
            self.download_update(id, DownloadUpdate::RetryUnavailable);
        }
    }

    fn download_retry_event(&mut self, pane: PaneId, retry: u64, started: bool) {
        let Some(pos) = self
            .pending_retries
            .iter()
            .position(|entry| entry.retry == retry && entry.pane == pane)
        else {
            return;
        };
        let entry = self.pending_retries.remove(pos);
        if started && self.is_live_person_pane(pane) {
            self.download_update(entry.download, DownloadUpdate::RetryStarted);
        } else {
            self.resolve_failed_retry(entry);
            if let Some(index) = self.card_for(pane) {
                self.hibernate_when_idle(index);
            }
        }
    }

    fn resolve_failed_retry(&mut self, entry: PendingRetry) {
        if let Some(next_pane) = entry.reroute_pane
            && self.host.is_some()
            && self.is_live_person_pane(next_pane)
        {
            self.send_retry(entry.download, next_pane, entry.url);
        } else {
            self.download_update(entry.download, DownloadUpdate::RetryUnavailable);
        }
    }

    fn fail_pending_retries_for_pane(&mut self, pane: PaneId) {
        let mut failed = Vec::new();
        let mut i = 0;
        while i < self.pending_retries.len() {
            if self.pending_retries[i].pane == pane {
                failed.push(self.pending_retries.remove(i));
            } else {
                i += 1;
            }
        }
        for entry in failed {
            self.resolve_failed_retry(entry);
        }
    }

    fn fail_all_pending_retries(&mut self) {
        let retries = std::mem::take(&mut self.pending_retries);
        for entry in retries {
            self.download_update(entry.download, DownloadUpdate::RetryUnavailable);
        }
    }

    fn cancel_all_downloads(&mut self) {
        let downloads = std::mem::take(&mut self.downloads);
        let retired = std::mem::take(&mut self.retired_panes);
        self.pending_retries.clear();
        if let Some(host) = &mut self.host {
            for (_, pane, host_id) in downloads {
                host.send(Request::DownloadDecision {
                    pane,
                    id: host_id,
                    decision: wire::DownloadDecision::Cancel,
                });
            }
            for pane in retired {
                host.send(Request::Close { pane });
            }
        }
        for index in 0..self.cards.len() {
            self.hibernate_when_idle(index);
        }
    }

    fn serve_cards(&mut self) {
        for index in 0..self.cards.len() {
            // Bounded, so one pane's flood cannot starve the others or the
            // compositor's events.
            let mut served = 0;
            while let Some(command) = self.cards[index].mailbox.try_recv() {
                self.command(index, command);
                if self.cards[index].closed {
                    break;
                }
                served += 1;
                if served == 64 {
                    // The mailbox wakes this thread only when it was empty,
                    // so come back for the rest.
                    self.wake.wake();
                    break;
                }
            }
        }
    }

    fn send(&mut self, index: usize, request: impl FnOnce(PaneId) -> Request) {
        if let (Some(pane), Some(host)) = (self.cards[index].pane, &mut self.host) {
            host.send(request(pane));
        }
    }

    fn command(&mut self, index: usize, command: Command) {
        let fresh = matches!(command, Command::FreshNavigate(_) | Command::FreshReload);
        match command {
            Command::WakeCoalesced => {
                let coalesced = self.cards[index].mailbox.drain_coalesced();
                self.apply_coalesced(index, coalesced);
            }
            Command::Navigate(url) | Command::FreshNavigate(url)
                if url.as_str().len() > wire::MAX_ATTACHED_URL =>
            {
                self.cards[index]
                    .events
                    .semantic(BrowserEvent::Error(BrowserError::Host(format!(
                        "the address is longer than the {} MB the browser opens",
                        wire::MAX_ATTACHED_URL / (1024 * 1024)
                    ))));
            }
            Command::Navigate(url) | Command::FreshNavigate(url) => {
                let card = &mut self.cards[index];
                let load =
                    card.with_history(|history, restore| history.navigate(restore, url.clone()));
                card.publish_history();
                if load {
                    self.load(index, &url, fresh);
                }
            }
            Command::Back => self.traverse(index, -1),
            Command::Forward => self.traverse(index, 1),
            Command::Reload | Command::ReloadPastCache | Command::FreshReload => {
                let past_cache = matches!(command, Command::ReloadPastCache);
                self.send(index, |pane| Request::Reload {
                    pane,
                    fresh,
                    past_cache,
                })
            }
            Command::OpenAnew { kept } => {
                if !self.open_anew(index) {
                    let _ = kept.send(());
                }
            }
            Command::Follow {
                url,
                history,
                current,
            } => {
                let card = &mut self.cards[index];
                if card.pane.is_none() || card.elsewhere {
                    card.history
                        .follow(&mut card.restore, url, history, current);
                    card.events.semantic(BrowserEvent::Followed);
                }
            }
            Command::Take => self.send(index, |pane| Request::Take { pane }),
            Command::Stop => self.send(index, |pane| Request::Stop { pane }),
            Command::Find {
                text,
                match_case,
                forward,
                next,
            } => self.send(index, |pane| Request::Find {
                pane,
                text,
                match_case,
                forward,
                next,
            }),
            Command::StopFinding => self.send(index, |pane| Request::StopFinding { pane }),
            Command::Zoom(step) => self.send(index, |pane| Request::Zoom { pane, step }),
            Command::SignIn { id, name, password } => self.send(index, |pane| Request::SignIn {
                pane,
                id,
                name,
                password,
            }),
            Command::AnswerDialog {
                id,
                accept,
                text,
                silence,
            } => {
                self.cards[index].used |= accept;
                self.send(index, |pane| Request::AnswerDialog {
                    pane,
                    id,
                    accept,
                    text,
                    silence,
                });
            }
            Command::Hibernate => self.hibernate(index),
            Command::Restore => self.restore(index),
            Command::Import(request) => self.import(index, request),
            Command::CancelImport => self.watch_import(),
            Command::ImportOffered => {
                self.offer = None;
                if let Some(host) = &mut self.host {
                    host.send(Request::ImportOffered);
                }
            }
            Command::Input(event) => self.input(index, event),
            Command::Keys(keys) => {
                for key in keys {
                    self.input(index, key);
                }
            }
            Command::ClipboardText { id, result } => {
                let text = result
                    .inspect_err(|error| tracing::debug!(error, "a page's paste found no text"))
                    .ok();
                self.paste(index, id, text);
            }
            Command::FetchPdf {
                job,
                url,
                user_agent,
                path,
                max_bytes,
            } => self.fetch_pdf(index, job, url, user_agent, path, max_bytes),
            Command::CancelPdfFetch { job } => self.cancel_pdf_fetch(index, job),
            Command::ContextMenu { id, command } => {
                let command = match command {
                    ContextMenuCommand::Copy => wire::MenuCommand::Copy,
                    ContextMenuCommand::Cut => wire::MenuCommand::Cut,
                    ContextMenuCommand::Paste => wire::MenuCommand::Paste,
                    ContextMenuCommand::SelectAll => wire::MenuCommand::SelectAll,
                    ContextMenuCommand::Dismiss => wire::MenuCommand::Dismiss,
                };
                self.send(index, |pane| Request::ContextMenu { pane, id, command });
            }
        }
    }

    /// Asks card `index`'s browser for `url`, in a memfd when it is long.
    fn load(&mut self, index: usize, url: &Url, fresh: bool) {
        let card = &mut self.cards[index];
        match address(url) {
            Ok((url, fds)) => {
                if let (Some(pane), Some(host)) = (card.pane, &mut self.host) {
                    host.send_with(Request::Navigate { pane, url, fresh }, fds);
                }
            }
            Err(error) => {
                card.events
                    .semantic(BrowserEvent::Error(BrowserError::Host(error)));
            }
        }
    }

    /// Moves card `index` one entry back (`-1`) or forward (`1`) in its
    /// history, which its browser may not hold.
    fn traverse(&mut self, index: usize, delta: isize) {
        let card = &mut self.cards[index];
        // The page comes here for it, and its history is what it went through
        // there.
        if card.elsewhere {
            self.send(index, |pane| match delta {
                ..0 => Request::Back { pane },
                _ => Request::Forward { pane },
            });
            return;
        }
        let Some(step) = card.with_history(|history, restore| history.traverse(restore, delta))
        else {
            return;
        };
        card.publish_history();
        match step {
            Some(navigation::Step::Back) => self.send(index, |pane| Request::Back { pane }),
            Some(navigation::Step::Forward) => self.send(index, |pane| Request::Forward { pane }),
            Some(navigation::Step::Stop) => self.send(index, |pane| Request::Stop { pane }),
            Some(navigation::Step::Load(url)) => self.load(index, &url, false),
            None => {}
        }
    }

    /// Passes the UI's decision on download `id` to the host, whether its
    /// owning pane is still open or retired. One cancelled is the UI's no
    /// longer, whatever the host says of it after.
    fn decide_download(&mut self, id: DownloadId, decision: DownloadDecision) {
        let Some(position) = self.downloads.iter().position(|(known, ..)| *known == id) else {
            return;
        };
        let (_, pane, host_id) = self.downloads[position];
        let decision = match decision {
            DownloadDecision::Accept(path) => match path.to_str() {
                Some(path) => wire::DownloadDecision::Accept {
                    path: path.to_owned(),
                },
                None => {
                    self.downloads.remove(position);
                    self.download_update(
                        id,
                        DownloadUpdate::Failed {
                            reason: "The browser can't write to the app's cache folder.".to_owned(),
                        },
                    );
                    wire::DownloadDecision::Cancel
                }
            },
            DownloadDecision::Resume => wire::DownloadDecision::Resume,
            DownloadDecision::Cancel => {
                self.downloads.remove(position);
                wire::DownloadDecision::Cancel
            }
        };
        if (self.card_for(pane).is_some() || self.retired_panes.contains(&pane))
            && let Some(host) = &mut self.host
        {
            host.send(Request::DownloadDecision {
                pane,
                id: host_id,
                decision,
            });
        }
        if let Some(index) = self.card_for(pane) {
            self.hibernate_when_idle(index);
        }
    }

    /// Starts a host-side fetch of an agent pane's PDF into `path`.
    fn fetch_pdf(
        &mut self,
        index: usize,
        job: u64,
        url: String,
        user_agent: String,
        path: std::path::PathBuf,
        max_bytes: Option<u64>,
    ) {
        let card = &mut self.cards[index];
        let Some(path) = path.to_str().map(str::to_owned) else {
            card.pdf_fetch_update(
                job,
                PdfFetchUpdate::Failed {
                    reason: "The browser can't write to the app's cache folder.".to_owned(),
                },
            );
            return;
        };
        let (Some(pane), Some(host)) = (card.pane, &mut self.host) else {
            card.pdf_fetch_update(
                job,
                PdfFetchUpdate::Failed {
                    reason: "The page stopped before the PDF finished loading.".to_owned(),
                },
            );
            return;
        };
        card.pdf_fetch = Some((job, pane));
        host.send(Request::FetchPdf {
            pane,
            job,
            url,
            user_agent,
            path,
            max_bytes,
        });
    }

    /// Cancels an active host-side PDF fetch.
    fn cancel_pdf_fetch(&mut self, index: usize, job: u64) {
        let card = &mut self.cards[index];
        let Some((active, pane)) = card.pdf_fetch else {
            return;
        };
        if active != job {
            return;
        }
        card.pdf_fetch = None;
        if card.pane == Some(pane)
            && let Some(host) = &mut self.host
        {
            host.send(Request::CancelPdfFetch { pane, job });
        }
        self.hibernate_when_idle(index);
    }

    /// Whether something under way in card `index`'s page would end if it
    /// hibernated.
    fn is_busy(&self, index: usize) -> bool {
        self.cards[index].driven
            || self.cards[index].pdf_fetch.is_some()
            || self.card_has_downloads(index)
            || self.card_has_pending_retries(index)
            || self.has_window_open(index)
    }

    /// Hibernates card `index` once nothing holds it open, if the window let
    /// it hibernate meanwhile.
    fn hibernate_when_idle(&mut self, index: usize) {
        if !self.is_busy(index) {
            let card = &mut self.cards[index];
            if !card.visible && std::mem::take(&mut card.hibernation_deferred) {
                self.hibernate(index);
            }
        }
    }

    /// Hibernates the cards that waited for a window that has closed, once
    /// their time after it is over, or for typed text whose page has gone.
    fn hibernate_deferred(&mut self, now: Instant) {
        for index in 0..self.cards.len() {
            self.cards[index]
                .parted
                .take_if(|parted| now.saturating_duration_since(*parted) >= PARTED_GRACE);
            if self.cards[index].hibernation_deferred {
                self.hibernate_when_idle(index);
            }
        }
    }

    /// Answers a page's paste, with the text in a memfd when it is long.
    fn paste(&mut self, index: usize, request: DelegateRequestId, text: Option<String>) {
        let card = &mut self.cards[index];
        let Some((pane, id)) = card.requests.remove(&request) else {
            return;
        };
        if card.pane != Some(pane) {
            return;
        }
        let Some(host) = &mut self.host else { return };
        let (text, fds) = match text {
            Some(text) if text.len() > wire::MAX_CLIPBOARD_TEXT => {
                tracing::warn!(
                    bytes = text.len(),
                    "did not paste text over the clipboard limit"
                );
                (None, Vec::new())
            }
            Some(text) => match attach(text) {
                Ok((text, fds)) => (Some(text), fds),
                Err(error) => {
                    tracing::warn!(%error, "could not pass on pasted text");
                    (None, Vec::new())
                }
            },
            None => (None, Vec::new()),
        };
        if text.is_some() {
            card.used = true;
            if card.field_focused {
                card.typed = Some(Instant::now());
            }
        }
        host.send_with(Request::Paste { pane, id, text }, fds);
    }

    /// Sends one input event to the pane's browser. A hidden pane takes none.
    fn input(&mut self, index: usize, event: super::BrowserInput) {
        let card = &mut self.cards[index];
        if !card.visible {
            return;
        }
        let (Some(pane), Some(host)) = (card.pane, &mut self.host) else {
            return;
        };
        let Some(request) = input::request(pane, event) else {
            return;
        };
        card.used |= input::uses_page(&request);
        if card.field_focused && input::edits_field(&request) {
            card.typed = Some(Instant::now());
        }
        // Many files' paths may be too long for one message.
        if let Request::DropFiles { pane, x, y, paths } = request {
            match attach(paths) {
                Ok((paths, fds)) => host.send_with(Request::DropFiles { pane, x, y, paths }, fds),
                Err(error) => {
                    tracing::warn!(%error, "could not pass on dropped files");
                    host.send(Request::DragFiles { pane, at: None });
                }
            }
            return;
        }
        host.send(request);
    }

    fn apply_coalesced(&mut self, index: usize, commands: CoalescedCommands) {
        let card = &mut self.cards[index];
        let mut resized = false;
        if let Some(viewport) = commands.viewport {
            resized |= card.restore.viewport != viewport;
            card.restore.viewport = viewport;
        }
        if let Some(scale) = commands.scale_factor {
            let scale = if scale.is_finite() {
                scale.max(0.01)
            } else {
                1.0
            };
            resized |= card.restore.scale_factor != scale;
            card.restore.scale_factor = scale;
        }
        if let Some(placement) = commands.placement {
            card.placement = placement;
            if let Some(surface) = &mut card.surface {
                surface.set_placement(placement);
            }
        }
        if resized {
            let (size, scale) = (size(card.restore.viewport), card.restore.scale_factor);
            self.send(index, |pane| Request::Resize { pane, size, scale });
        }

        let card = &mut self.cards[index];
        if commands.residency.is_some() || commands.presented.is_some() {
            let was_covered = card.covered();
            if let Some(residency) = commands.residency {
                card.residency = residency;
            }
            if let Some(presented) = commands.presented {
                card.presentation = presented;
            }
            let visible = card.residency && card.presentation;
            let covered = card.covered();
            if visible == card.visible && covered != was_covered {
                self.send(index, |pane| Request::SetHidden {
                    pane,
                    hidden: !visible,
                    covered,
                });
            } else if visible != card.visible {
                // A hibernation that waits still does: only the window's
                // `Restore` ends that, and it sends none for a pane the
                // camera merely crosses.
                card.visible = visible;
                let elsewhere = card.elsewhere;
                if card.pane.is_some() {
                    let released = card
                        .surface
                        .as_mut()
                        .and_then(|surface| surface.set_visible(visible && !elsewhere));
                    if card.lifecycle.set_visible(visible).is_ok() {
                        card.lifecycle_changed();
                    }
                    let change = card.loading.set_visible(visible);
                    card.emit_loading(change);
                    if let Some((pool, index_in_pool)) = released {
                        self.send(index, |pane| Request::Released {
                            pane,
                            pool,
                            index: index_in_pool,
                        });
                    }
                    self.send(index, |pane| Request::SetHidden {
                        pane,
                        hidden: !visible,
                        covered,
                    });
                } else if visible && !card.closed_by_page {
                    self.restore(index);
                }
            }
        }
        if let Some(driven) = commands.driven {
            self.set_driven(index, driven);
        }
        if let Some(focused) = commands.focused {
            self.cards[index].focused = focused;
            self.send(index, |pane| Request::SetFocus { pane, focused });
        }
        // Motion and scrolling come after the geometry they are measured in.
        for event in [commands.pointer_motion, commands.wheel]
            .into_iter()
            .flatten()
        {
            self.input(index, event);
        }
    }

    /// Whether the agent controls card `index`, as the window says.
    fn set_driven(&mut self, index: usize, driven: bool) {
        let card = &mut self.cards[index];
        if card.browser.is_none() || card.driven == driven {
            return;
        }
        card.driven = driven;
        if driven {
            // An input method open for the person's typing goes; the
            // agent's focus opens none.
            card.events.semantic(BrowserEvent::InputMethod(None));
        }
        if card.pane.is_none() {
            if driven {
                self.restore(index);
            }
            return;
        }
        self.send(index, |pane| Request::SetDriven { pane, driven });
        let card = &mut self.cards[index];
        if !driven && std::mem::take(&mut card.hibernation_deferred) && !card.visible {
            self.hibernate(index);
        }
    }

    /// Closes the card's browser while keeping where it was, to reopen. A
    /// busy one stays open until it no longer is, and one the person typed in
    /// until its page goes, within [`MAX_TYPED_PAGES`].
    fn hibernate(&mut self, index: usize) {
        if self.cards[index].pane.is_none() {
            return;
        }
        if self.is_busy(index) {
            self.cards[index].hibernation_deferred = true;
        } else if self.cards[index].typed.is_some() {
            self.cards[index].hibernation_deferred = true;
            self.limit_typed_pages();
        } else {
            self.close_to_reopen(index);
        }
    }

    /// Opens card `index`'s page again at the address it shows, if that loses
    /// nothing. Returns whether it loads anew, now or when it is next shown.
    ///
    /// A reload would send a form again if the page is what one answered.
    fn open_anew(&mut self, index: usize) -> bool {
        let card = &self.cards[index];
        if card.pane.is_none() {
            return true;
        }
        if card.used
            || card.typed.is_some()
            || card.elsewhere
            || card.opener.is_some()
            || self.is_busy(index)
        {
            return false;
        }
        if card.wants_browser() {
            self.close_browser_inner(index, false, false, DOWNLOAD_CLOSED);
            self.open(index);
        } else {
            self.close_to_reopen(index);
        }
        true
    }

    /// Hibernates the pages typed in longest ago, of those that stay open for
    /// that alone, once there are more than [`MAX_TYPED_PAGES`].
    fn limit_typed_pages(&mut self) {
        let mut kept: Vec<(Instant, usize)> = self
            .cards
            .iter()
            .enumerate()
            .filter(|(index, card)| {
                card.hibernation_deferred
                    && !card.visible
                    && card.pane.is_some()
                    && !self.is_busy(*index)
            })
            .filter_map(|(index, card)| card.typed.map(|typed| (typed, index)))
            .collect();
        kept.sort_unstable();
        let excess = kept.len().saturating_sub(MAX_TYPED_PAGES);
        for (_, index) in kept.into_iter().take(excess) {
            self.cards[index].hibernation_deferred = false;
            self.close_to_reopen(index);
        }
    }

    /// Closes card `index`'s browser, which opens again when it is shown.
    fn close_to_reopen(&mut self, index: usize) {
        if self.cards[index].lifecycle.begin_hibernation().is_ok() {
            self.cards[index].lifecycle_changed();
        }
        self.close_browser(index, false, DOWNLOAD_CLOSED);
        if self.cards[index].lifecycle.resources_destroyed().is_ok() {
            self.cards[index].lifecycle_changed();
        }
    }

    fn restore(&mut self, index: usize) {
        let card = &mut self.cards[index];
        card.hibernation_deferred = false;
        if card.pane.is_some() {
            // It never hibernated, but the window waits as if it had, and
            // wouldn't let it hibernate again.
            card.ready();
            return;
        }
        if !card.wants_browser() {
            return;
        }
        if card.lifecycle.state() == BrowserLifecycle::Hibernated {
            let _ = card.lifecycle.begin_restore();
            card.lifecycle_changed();
        }
        self.open(index);
    }

    /// Hands `request`'s cookies to the host, for the person's profile
    /// whichever card it came from: agents' profiles never get them.
    fn import(&mut self, index: usize, request: ImportRequest) {
        let ImportRequest {
            cookies,
            cancel,
            result,
        } = request;
        if self.import.is_some() {
            let _ = result.send(Err(
                "Another import is still running. Wait for it to finish, then retry.".into(),
            ));
            return;
        }
        // Every tab may be hibernated: the import starts the host itself.
        if let Err(error) = self.start_host(index) {
            let _ = result.send(Err(format!(
                "The in-app browser couldn't start, so nothing was imported: {error}"
            )));
            return;
        }
        if self.waits() {
            let _ = result.send(Err(IMPORT_WAITS.to_owned()));
            return;
        }
        let Some(host) = &mut self.host else {
            let _ = result.send(Err(
                "The in-app browser couldn't start, so nothing was imported.".into(),
            ));
            return;
        };
        // The values are zeroed as they leave: the wire cookies when
        // dropped here, the buffer they are laid out in once written.
        let fd = match cagents_browser::cookies::attachment(&super::import::to_wire(cookies)) {
            Ok(fd) => fd,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                let _ = result.send(Err(
                    "Too many cookies are selected. Select fewer sites, then retry.".into(),
                ));
                return;
            }
            Err(error) => {
                let _ = result.send(Err(format!(
                    "Couldn't pass the cookies to the browser: {error}"
                )));
                return;
            }
        };
        self.imports += 1;
        let job = self.imports;
        host.send_with(Request::ImportCookies { job }, vec![fd]);
        self.import = Some(Import {
            job,
            cancel,
            cancelled: None,
            result,
        });
    }

    /// Asks the host to stop the running import once the person cancels
    /// it, and ends it if the host doesn't answer: the dialog always closes.
    fn watch_import(&mut self) {
        let Some(import) = &mut self.import else {
            return;
        };
        let (request, over) = import.watch(Instant::now());
        if let (Some(request), Some(host)) = (request, &mut self.host) {
            host.send(request);
        }
        if over {
            // A late answer names a job no longer waited for.
            self.import = None;
        }
    }

    /// Takes the offer the host asked for to the first of the person's
    /// cards with a browser, which shows it to the application.
    fn pass_on_offer(&mut self) {
        let Some(reason) = self.offer else { return };
        if let Some(card) = self
            .cards
            .iter()
            .find(|card| card.profile.is_none() && card.pane.is_some() && !card.closed)
            && card.events.semantic(BrowserEvent::OfferImport(reason))
        {
            self.offer = None;
        }
    }

    /// Takes the host's one-time unsandboxed notice to the first open card
    /// with a browser, even if the host started while every pane was
    /// hibernated.
    fn pass_on_unsandboxed(&mut self) {
        let Some(why) = self.unsandboxed else { return };
        if let Some(card) = self
            .cards
            .iter()
            .find(|card| card.pane.is_some() && !card.closed)
            && card.events.semantic(BrowserEvent::Unsandboxed(why))
        {
            self.unsandboxed = None;
        }
    }

    /// Takes the host's one-time no-keyring notice to the first of the
    /// person's cards with a browser (never an agent's in-memory profile).
    fn pass_on_cookies_without_keyring(&mut self) {
        if !self.cookies_without_keyring {
            return;
        }
        if let Some(card) = self
            .cards
            .iter()
            .find(|card| card.profile.is_none() && card.pane.is_some() && !card.closed)
            && card.events.semantic(BrowserEvent::CookiesWithoutKeyring)
        {
            self.cookies_without_keyring = false;
        }
    }

    fn card_for(&self, pane: PaneId) -> Option<usize> {
        self.cards.iter().position(|card| card.pane == Some(pane))
    }

    fn read_host(&mut self) {
        // Bounded like the mailboxes; the poll comes straight back if more
        // is queued.
        for _ in 0..256 {
            let Some(host) = &self.host else { return };
            match host.receive() {
                Ok(Some(received)) => self.host_event(received.message, received.fds),
                Ok(None) => return,
                Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                    tracing::warn!(%error, "ignored a malformed message from the browser host");
                }
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::UnexpectedEof {
                        tracing::warn!(%error, "the browser host's socket failed");
                    }
                    if host.starts_over() {
                        self.start_over();
                    } else {
                        let reason = host.ended();
                        self.host_gone(reason);
                    }
                    return;
                }
            }
        }
    }

    /// Asks the host whether it still acts on requests, and lets go of one that
    /// hangs: it answers nothing, whichever window started it.
    fn give_up_on_host(&mut self, now: Instant) {
        let Some(host) = &mut self.host else {
            return;
        };
        host.ping(now);
        if !host.is_hung(now) {
            return;
        }
        let event = if host.ready {
            tracing::warn!("the browser host doesn't answer");
            BrowserEvent::Hung {
                reason: wire::HUNG.to_owned(),
            }
        } else {
            BrowserEvent::Unreached {
                reason: could_not_start(host::UNANSWERED),
            }
        };
        self.lose_host(event);
    }

    /// Gives the host the socket to the daemon it asked for, once there is one.
    fn pass_on_relay(&mut self) {
        if let Some(socket) = self.handoff.take()
            && let Some(host) = &mut self.host
        {
            host.send_with(Request::Relay, vec![socket.into()]);
        }
    }

    /// The host ended before it served this window, or another does: finds that
    /// one, or starts one. The panes, which never showed anything, open there.
    fn start_over(&mut self) {
        let Some(host) = self.host.take() else {
            return;
        };
        match host.start_over() {
            Ok(host) => {
                self.host = Some(host);
                self.set_waiting(false);
            }
            Err(error) => self.host_gone(could_not_start(&error)),
        }
    }

    /// Another version's window has the browser, which shares it with this one
    /// no more than Chromium lets two have the profile. The panes say so, and
    /// open once that window lets go.
    fn wait_for_other(&mut self) {
        if let Some(host) = &mut self.host {
            host.wait_for_other();
        }
        self.set_waiting(true);
        if let Some(import) = self.import.take() {
            let _ = import.result.send(Err(IMPORT_WAITS.to_owned()));
        }
    }

    fn set_waiting(&mut self, waiting: bool) {
        for card in &mut self.cards {
            if card.pane.is_some() {
                card.set_waiting(waiting);
            }
        }
    }

    /// Whether another version's window has the browser.
    fn waits(&self) -> bool {
        self.host.as_ref().is_some_and(host::Host::waits)
    }

    /// The host ended, `reason` being how.
    fn host_gone(&mut self, reason: String) {
        let served = self.host.as_ref().is_some_and(|host| host.ready);
        self.lose_host(if served {
            BrowserEvent::Crashed {
                reason,
                backtrace: None,
            }
        } else {
            BrowserEvent::Unreached { reason }
        });
    }

    /// Lets go of the host. Every open pane fails with `event`; the next one to
    /// open reaches for a host again.
    fn lose_host(&mut self, event: BrowserEvent) {
        // One this window started ends its processes itself: see `host::watch`.
        self.host = None;
        // The next host chooses its frames afresh.
        self.software = false;
        self.checking_frames = false;
        set_frame_mode(None);
        if let Some(import) = self.import.take() {
            let _ = import.result.send(Err(
                "The in-app browser stopped during the import. Some cookies may not have been saved; retry it."
                    .into(),
            ));
        }
        self.windows.clear();
        self.all_downloads_lost(DOWNLOAD_HOST_GONE);
        self.fail_all_pending_retries();
        for card in &mut self.cards {
            if card.pane.take().is_some() {
                card.surface = None;
                card.set_connected(false);
                card.pdf_fetch_lost(DOWNLOAD_HOST_GONE);
                card.ended(event.clone());
            }
        }
    }

    fn host_event(&mut self, event: Event, fds: Vec<OwnedFd>) {
        if let Event::Popup {
            pane,
            opened: Some(opened),
            ..
        } = event
        {
            let software = self
                .card_for(pane)
                .map_or(self.software, |opener| self.cards[opener].software);
            // Known already, if its opener waited for a card itself.
            if !self.windows.waits(opened.pane) {
                self.windows.opened(pane, opened, software);
            }
        }
        let mut close = Vec::new();
        let kept = self.windows.keep((event, fds), &mut close);
        self.close_panes(close);
        let Some((event, fds)) = kept else {
            return;
        };
        let pane = match &event {
            Event::Ready {
                protocol,
                engine,
                sandbox,
                frames,
            } => {
                if *protocol != wire::PROTOCOL_VERSION {
                    if self.host.as_ref().is_some_and(host::Host::is_ours) {
                        self.host_gone(HOST_VERSION_MISMATCH.to_owned());
                    } else {
                        self.wait_for_other();
                    }
                    return;
                }
                if let Some(host) = &mut self.host {
                    host.serves();
                }
                tracing::info!(engine, ?sandbox, "the browser host is ready");
                if let Some(mode) = frames {
                    set_frame_mode(Some(mode.clone()));
                }
                if let wire::Sandbox::Off { why, notify: true } = *sandbox {
                    self.unsandboxed = Some(why);
                }
                return;
            }
            Event::FrameMode { mode } => {
                set_frame_mode(Some(mode.clone()));
                return;
            }
            Event::Pong { serial } => {
                if let Some(host) = &mut self.host {
                    host.answered(*serial);
                }
                return;
            }
            Event::RelayWanted => {
                self.handoff.begin(self.wake.clone());
                return;
            }
            Event::CookiesImported { job, outcome } => {
                if let Some(import) = self.import.take_if(|import| import.job == *job) {
                    let _ = import.result.send(match outcome {
                        ImportOutcome::Imported {
                            accepted,
                            skipped,
                            sites,
                            cancelled,
                        } => Ok(ImportReport {
                            cookies: *accepted as usize,
                            sites: *sites as usize,
                            skipped: *skipped as usize,
                            cancelled: *cancelled,
                        }),
                        ImportOutcome::Failed { reason } => Err(reason.clone()),
                    });
                }
                return;
            }
            Event::OfferImport { reason } => {
                self.offer = Some(*reason);
                return;
            }
            Event::CookiesWithoutKeyring => {
                self.cookies_without_keyring = true;
                return;
            }
            Event::FrameCheck {
                size,
                fourcc,
                memory,
            } => {
                // The host may have started for an import while every tab was
                // hibernated, after which `reap` dropped the presenter.
                if self.presenter.is_none()
                    && let Some(shared) = self.cards.iter().find_map(|card| {
                        card.factory
                            .as_ref()
                            .and_then(|factory| factory.shared().ok())
                    })
                {
                    match surface::Presenter::new(&shared) {
                        Ok(presenter) => self.presenter = Some(presenter),
                        Err(error) => {
                            tracing::warn!(
                                error,
                                "could not reopen presenter to check the browser's GPU frames"
                            );
                        }
                    }
                }
                let checking = self
                    .presenter
                    .as_mut()
                    .ok_or_else(|| "no presenter".to_owned())
                    .and_then(|presenter| presenter.check(*size, *fourcc, memory, &fds));
                // Answered once the compositor has.
                match checking {
                    Ok(()) => self.checking_frames = true,
                    Err(error) => {
                        tracing::warn!(error, "could not check the browser's GPU frames");
                        if let Some(host) = &mut self.host {
                            host.send(Request::FrameChecked { imported: false });
                        }
                    }
                }
                return;
            }
            // Only a snapshot host draws snapshots, and panes never ask one.
            Event::Snapshot { .. } => return,
            Event::Download { pane, id, state } => {
                if let Some(index) = self.download_event(*pane, *id, state.clone()) {
                    self.hibernate_when_idle(index);
                }
                return;
            }
            Event::DownloadRetry {
                pane,
                retry,
                started,
            } => {
                self.download_retry_event(*pane, *retry, *started);
                return;
            }
            Event::Closed { pane } if self.retired_panes.remove(pane) => {
                self.downloads_lost_for_pane(*pane, DOWNLOAD_CLOSED);
                self.fail_pending_retries_for_pane(*pane);
                return;
            }
            Event::Terminated { pane, .. } if self.retired_panes.remove(pane) => {
                if let Some(host) = &mut self.host {
                    host.send(Request::Close { pane: *pane });
                }
                self.downloads_lost_for_pane(*pane, DOWNLOAD_PAGE_STOPPED);
                self.fail_pending_retries_for_pane(*pane);
                return;
            }
            Event::ProfileInUse => {
                self.wait_for_other();
                return;
            }
            Event::Shared => {
                self.start_over();
                return;
            }
            Event::Failed {
                pane: None,
                message,
            } if self.host.as_ref().is_some_and(|host| !host.ready) => {
                // Its last word before exiting.
                self.host_gone(could_not_start(message));
                return;
            }
            Event::Failed {
                pane: None,
                message,
            } => {
                // Its last word before it ends because it hangs, which another
                // window noticed.
                tracing::warn!(message, "the browser host hangs");
                self.lose_host(BrowserEvent::Hung {
                    reason: message.clone(),
                });
                return;
            }
            event => event.pane(),
        };
        let Some(index) = pane.and_then(|pane| self.card_for(pane)) else {
            if let Event::Closed { pane } | Event::Terminated { pane, .. } = event {
                self.fail_pending_retries_for_pane(pane);
            }
            // Its opener's card closed meanwhile.
            if let Event::Popup {
                opened: Some(opened),
                ..
            } = event
            {
                let mut close = Vec::new();
                self.windows.refuse(opened.pane, &mut close);
                self.close_panes(close);
            }
            return;
        };
        let card = &mut self.cards[index];
        let mut released = Vec::new();
        let mut close = None;
        let mut lost_downloads: Option<(PaneId, &'static str)> = None;
        // Its GPU frames failed: it opens again, drawn in software.
        let mut reopen = None;
        // A paste the UI couldn't take, answered at once.
        let mut paste = None;
        // It was this page's window, and has closed.
        let mut parted = None;
        // Its last download ended while its hibernation waited for it.
        let mut rehibernate = false;
        match event {
            Event::Buffer {
                pane,
                pool,
                index: buffer,
                size,
                fourcc,
                memory,
            } => {
                let (Some(presenter), Some(surface)) = (&mut self.presenter, &mut card.surface)
                else {
                    return;
                };
                let key = surface::BufferKey {
                    pane,
                    pool,
                    index: buffer,
                };
                match presenter.import(key, size, fourcc, &memory, &fds) {
                    Ok(created) => {
                        surface.buffer_added(pool, buffer);
                        if let Some(created) = created {
                            released = surface.imported(pool, buffer, created);
                        }
                    }
                    // Its frames would never show.
                    Err(error) => {
                        tracing::warn!(error, "the browser shared a buffer that can't be shown");
                        close = card.pane.take();
                        if let Some(pane) = close {
                            lost_downloads = Some((pane, DOWNLOAD_PAGE_STOPPED));
                        }
                        card.set_connected(false);
                        card.surface = None;
                        card.pdf_fetch_lost(DOWNLOAD_PAGE_STOPPED);
                        card.fault("The desktop can't show this browser's frames.".to_owned());
                    }
                }
            }
            Event::PoolRetired { pool, .. } => {
                if let Some(surface) = &mut card.surface {
                    surface.retire(pool);
                }
            }
            Event::Frame {
                pool,
                index: buffer,
                content,
                damage,
                ..
            } => match &mut card.surface {
                Some(surface) => {
                    released = surface.frame(pool, buffer, content, damage);
                    if surface.presented() {
                        let change = card.loading.set_painted();
                        card.emit_loading(change);
                    }
                }
                None => released.push((pool, buffer)),
            },
            // The page is there now, so its address always replaces the last.
            Event::Address { url, .. } => {
                let url = navigation::reported(&url, card.history.held(&card.restore))
                    .unwrap_or_else(navigation::unavailable);
                card.history.address(&mut card.restore, url.clone());
                card.events.semantic(BrowserEvent::UrlChanged(url));
            }
            Event::Title { title, .. } => {
                card.events.semantic(BrowserEvent::TitleChanged(title));
            }
            Event::Found { current, total, .. } => {
                card.events.semantic(BrowserEvent::Found { current, total });
            }
            Event::Zoomed { percent, .. } => {
                card.events.semantic(BrowserEvent::Zoomed(percent));
            }
            Event::Document {
                arrival,
                unverified,
                posted,
                ..
            } => {
                let arrival = match arrival {
                    wire::Arrival::Reload => DocumentArrival::Reload,
                    wire::Arrival::Typed => DocumentArrival::Typed,
                    wire::Arrival::History => DocumentArrival::History,
                    wire::Arrival::Other => DocumentArrival::Other,
                };
                card.typed = None;
                // What a form was answered with is what they did in the page
                // before, and a page gone back to has its fields filled again.
                card.used = posted || arrival == DocumentArrival::History;
                card.with_history(|history, restore| history.document_started(restore));
                card.events.semantic(BrowserEvent::DocumentStarted {
                    arrival,
                    unverified,
                });
            }
            Event::CutOff { cut_off, .. } => {
                card.events.semantic(BrowserEvent::CutOff(cut_off));
            }
            Event::Scrolled { scroll, .. } => {
                card.with_history(|history, restore| history.scrolled(restore, scroll));
            }
            Event::Loading { loading, .. } => {
                let change = card.loading.set_loading(loading);
                card.emit_loading(change);
            }
            Event::History {
                entries,
                current,
                first,
                ..
            } => {
                card.with_history(|history, restore| {
                    history.engine_history(restore, entries, current, first);
                });
                card.publish_history();
            }
            Event::Cursor { cursor, .. } => {
                card.events
                    .semantic(BrowserEvent::CursorChanged(input::interaction(cursor)));
            }
            // The agent's focus opens no input method on the person's
            // desktop.
            Event::TextInput { caret, .. } if card.driven => {
                card.field_focused = caret.is_some();
                card.events.semantic(BrowserEvent::InputMethod(None));
            }
            Event::TextInput { caret, secure, .. } => {
                card.field_focused = caret.is_some();
                card.events
                    .semantic(BrowserEvent::InputMethod(caret.map(|caret| {
                        InputMethodState {
                            id: DelegateRequestId(0),
                            text: String::new(),
                            insertion_point: None,
                            device_rect: (
                                caret.x as i32,
                                caret.y as i32,
                                caret.width as i32,
                                caret.height as i32,
                            ),
                            multiline: true,
                            allow_virtual_keyboard: true,
                            secure,
                        }
                    })));
            }
            Event::ClipboardWrite { text, primary, .. } => {
                let text = match fds.first() {
                    Some(fd) if text.is_empty() => {
                        match cagents_browser::transport::attached_text(
                            fd,
                            wire::MAX_CLIPBOARD_TEXT,
                        ) {
                            Ok(text) => text,
                            Err(error) => {
                                tracing::warn!(%error, "could not read a page's copied text");
                                return;
                            }
                        }
                    }
                    _ => text,
                };
                card.events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::ClipboardWrite {
                        text,
                        primary,
                    }));
            }
            Event::ClipboardRead { pane, id, primary } => {
                let request = DelegateRequestId::clipboard();
                card.requests.insert(request, (pane, id));
                if !card
                    .events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::ClipboardRead {
                        id: request,
                        primary,
                    }))
                {
                    paste = Some(request);
                }
            }
            Event::ClipboardPermission {
                pane,
                id,
                origin,
                embedder,
            } => {
                let request = DelegateRequestId::clipboard();
                card.requests.insert(request, (pane, id));
                // An agent's pane never asks the person, nor does a page
                // whose question can't reach the window: both are refused.
                if card.driven
                    || !card.events.semantic(BrowserEvent::Delegate(
                        DelegateRequest::ClipboardPermission {
                            id: request,
                            origin,
                            embedder,
                        },
                    ))
                {
                    paste = Some(request);
                }
            }
            // An agent's pane offers the person nothing to choose; its
            // host asks for no menu either.
            Event::ContextMenu { .. } if card.driven => {}
            Event::ContextMenu {
                id,
                x,
                y,
                link,
                image,
                selection,
                editable,
                edit,
                ..
            } => {
                let address = |url| menu_address(url, &card.restore.url);
                card.events
                    .semantic(BrowserEvent::ContextMenu(super::ContextMenu {
                        id,
                        at: menu_point(&card.placement, x, y),
                        scrolled_by: card.placement.scrolled_by as f32,
                        link: address(link),
                        image: address(image),
                        selection,
                        editable,
                        can_copy: edit.copy,
                        can_cut: edit.cut,
                        can_select_all: edit.select_all,
                    }));
            }
            Event::Dialog { dialog, .. } => {
                card.events.semantic(BrowserEvent::Dialog(dialog));
            }
            Event::ContextMenuGone { id, .. } => {
                card.events.semantic(BrowserEvent::ContextMenuGone(id));
            }
            Event::Popup {
                url,
                background,
                opened,
                ..
            } => {
                let url = url.and_then(|url| navigation::reported(&url, None));
                let window = opened.and_then(|opened| self.windows.handle(opened.pane));
                card.events
                    .semantic(BrowserEvent::Delegate(DelegateRequest::NewWindow {
                        url,
                        background,
                        window,
                    }));
            }
            Event::Connected { connected, .. } => card.set_connected(connected),
            Event::Elsewhere { elsewhere, .. } => {
                card.set_elsewhere(elsewhere);
                if let Some(surface) = &mut card.surface {
                    released.extend(surface.set_visible(card.visible && !elsewhere));
                }
                if elsewhere {
                    rehibernate = true;
                }
            }
            Event::SoftwareNeeded { reason, .. } if !card.software => {
                reopen = Some(reason);
            }
            Event::Terminated { reason, .. } | Event::SoftwareNeeded { reason, .. } => {
                // The browser outlives its page's process; close it too.
                close = card.pane.take();
                if let Some(pane) = close {
                    lost_downloads = Some((pane, DOWNLOAD_PAGE_STOPPED));
                }
                card.history.close(&mut card.restore);
                card.set_connected(false);
                card.surface = None;
                card.pdf_fetch_lost(DOWNLOAD_PAGE_STOPPED);
                card.fault(reason);
            }
            Event::Closed { pane } => {
                // A browser the card closed is no longer its pane, so this
                // is one the page closed itself.
                card.pane = None;
                card.parted = None;
                card.closed_by_page = true;
                parted = card.opener.take();
                lost_downloads = Some((pane, DOWNLOAD_CLOSED_BY_PAGE));
                card.history.close(&mut card.restore);
                card.set_connected(false);
                card.surface = None;
                let change = card.loading.closed();
                card.emit_loading(change);
                card.pdf_fetch_lost(DOWNLOAD_CLOSED_BY_PAGE);
                card.events.semantic(BrowserEvent::InputMethod(None));
                card.events
                    .semantic(BrowserEvent::CursorChanged(Interaction::Idle));
                card.events.semantic(BrowserEvent::ClosedByContent);
            }
            Event::Failed { message, .. } => {
                card.events
                    .semantic(BrowserEvent::Error(BrowserError::Host(message)));
            }
            Event::Refused { scheme, popup, .. } => {
                card.events
                    .semantic(BrowserEvent::Refused { scheme, popup });
            }
            Event::Pdf {
                url,
                content_type,
                user_agent,
                ..
            } => match agent_pdf(&url, &card.restore.url) {
                Some(url) => {
                    card.events.semantic(BrowserEvent::Unrenderable(
                        UnrenderableDocument::agent_pdf(url, content_type, user_agent),
                    ));
                }
                None => tracing::debug!(bytes = url.len(), "ignored a PDF not the page shown"),
            },
            Event::PdfFetch { pane, job, state } => {
                rehibernate = card.pdf_fetch_event(pane, job, state);
            }
            Event::Download { .. }
            | Event::DownloadRetry { .. }
            | Event::Ready { .. }
            | Event::RelayWanted
            | Event::FrameMode { .. }
            | Event::FrameCheck { .. }
            | Event::Pong { .. }
            | Event::Snapshot { .. }
            | Event::CookiesImported { .. }
            | Event::OfferImport { .. }
            | Event::ProfileInUse
            | Event::Shared
            | Event::CookiesWithoutKeyring => {}
        }
        for (pool, buffer) in released {
            self.send(index, |pane| Request::Released {
                pane,
                pool,
                index: buffer,
            });
        }
        if let Some((pane, reason)) = lost_downloads {
            self.downloads_lost_for_pane(pane, reason);
            self.fail_pending_retries_for_pane(pane);
        }
        if let (Some(pane), Some(host)) = (close, &mut self.host) {
            host.send(Request::Close { pane });
        }
        if let Some(id) = paste {
            self.paste(index, id, None);
        }
        if let Some(reason) = reopen {
            self.reopen_in_software(index, &reason);
        }
        self.parted(parted);
        if rehibernate {
            self.hibernate_when_idle(index);
        }
    }

    /// Opens card `index`'s browser again with frames drawn in software, as
    /// every pane opens from now on, at the address it showed.
    fn reopen_in_software(&mut self, index: usize, reason: &str) {
        tracing::warn!(
            reason,
            "a browser pane's GPU frames failed; drawing its frames in software"
        );
        self.software = true;
        set_frame_mode(Some(wire::FrameMode::Software {
            reason: reason.to_owned(),
        }));
        let old_pane = self.cards[index].pane;
        self.close_browser_inner(index, false, true, DOWNLOAD_PAGE_STOPPED);
        if self.cards[index].wants_browser() {
            self.open(index);
        } else {
            let change = self.cards[index].loading.sync();
            self.cards[index].emit_loading(change);
        }
        // If any download retry was in flight on the replaced person pane,
        // reroute it once to the replacement pane if the old pane refuses it.
        if let (Some(old_pane), Some(new_pane)) = (old_pane, self.cards[index].pane)
            && self.cards[index].profile.is_none()
        {
            for entry in &mut self.pending_retries {
                if entry.pane == old_pane {
                    entry.reroute_pane = Some(new_pane);
                }
            }
        }
    }

    fn read_compositor(&mut self) {
        let Some(presenter) = &mut self.presenter else {
            return;
        };
        let presentations = match presenter.dispatch() {
            Ok(presentations) => presentations,
            Err(error) => {
                tracing::error!(error, "the CEF presenter lost the compositor");
                self.presenter = None;
                self.checking_frames = false;
                for card in &mut self.cards {
                    if card.surface.take().is_some() {
                        card.fault(format!("The browser lost the compositor: {error}"));
                    }
                }
                return;
            }
        };
        for presentation in presentations {
            let (key, released) = match presentation {
                surface::Presentation::Imported(key, buffer) => match self.card_for(key.pane) {
                    Some(index) => match self.cards[index].surface.as_mut() {
                        Some(surface) => {
                            let released = surface.imported(key.pool, key.index, buffer);
                            if surface.presented() {
                                let change = self.cards[index].loading.set_painted();
                                self.cards[index].emit_loading(change);
                            }
                            (key, released)
                        }
                        None => {
                            buffer.destroy();
                            continue;
                        }
                    },
                    None => {
                        buffer.destroy();
                        continue;
                    }
                },
                surface::Presentation::Refused(key) => {
                    // The host's DMA-BUFs all share a layout the compositor
                    // has just turned down, so later frames would be too;
                    // frames in shared memory it takes.
                    if let Some(index) = self.card_for(key.pane) {
                        self.reopen_in_software(index, "the desktop refused its DMA-BUFs");
                    }
                    continue;
                }
                surface::Presentation::Checked(imported) => {
                    self.checking_frames = false;
                    if !imported {
                        tracing::warn!("the desktop refused the browser's GPU frames");
                    }
                    if let Some(host) = &mut self.host {
                        host.send(Request::FrameChecked { imported });
                    }
                    continue;
                }
                surface::Presentation::Released(key) => {
                    let released = self
                        .card_surface(key.pane)
                        .and_then(|surface| surface.released(key.pool, key.index));
                    (key, released.into_iter().collect())
                }
            };
            if let Some(host) = &mut self.host {
                for (pool, index) in released {
                    host.send(Request::Released {
                        pane: key.pane,
                        pool,
                        index,
                    });
                }
            }
        }
    }

    fn card_surface(&mut self, pane: PaneId) -> Option<&mut surface::PaneSurface> {
        let index = self.card_for(pane)?;
        self.cards[index].surface.as_mut()
    }

    fn reap(&mut self) {
        let retire_downloads = self.registrations.is_some();
        for index in 0..self.cards.len() {
            if self.cards[index].mailbox.shutdown_requested() {
                self.cards[index].closed = true;
            }
            if self.cards[index].closed {
                self.close_browser(index, retire_downloads, DOWNLOAD_CLOSED);
                let card = &mut self.cards[index];
                card.lifecycle.close();
                card.mailbox.mark_engine_gone();
                card.events
                    .semantic(BrowserEvent::LifecycleChanged(BrowserLifecycle::Closed));
            }
        }
        if !retire_downloads {
            for pane in std::mem::take(&mut self.retired_panes) {
                if let Some(host) = &mut self.host {
                    host.send(Request::Close { pane });
                }
                self.downloads_lost_for_pane(pane, DOWNLOAD_CLOSED);
            }
            self.fail_all_pending_retries();
        }
        // Without a surface the presenter has nothing to do, and a later
        // pane may be in another window. It goes before the closed cards'
        // barriers do: once they are released, the window and its display
        // may close.
        let has_open_cards = self.cards.iter().any(|card| !card.closed);
        if self.cards.iter().all(|card| card.surface.is_none())
            && (!self.checking_frames || !has_open_cards)
        {
            self.checking_frames = false;
            self.presenter = None;
        } else if let Some(presenter) = &self.presenter {
            let _ = presenter.flush();
        }
        let released = released_profiles(
            self.cards
                .iter()
                .map(|card| (card.closed, card.profile.as_ref())),
        );
        self.cards.retain(|card| !card.closed);
        if let Some(host) = &mut self.host {
            for profile in released {
                host.send(Request::ReleaseProfile { profile });
            }
        }
    }

    fn flush(&mut self) {
        if let Some(presenter) = &self.presenter
            && let Err(error) = presenter.flush()
        {
            tracing::warn!(error, "could not send to the compositor");
        }
        if let Some(host) = &mut self.host
            && let Err(error) = host.flush()
        {
            tracing::warn!(%error, "could not send to the browser host");
            // One that couldn't start says why before it exits, and one that
            // ended is started over from.
            self.read_host();
            // One that ended again already is read again, up to its last attempt.
            if let Some(host) = &mut self.host
                && host.flush().is_err()
                && !host.starts_over()
            {
                let reason = host.ended();
                self.host_gone(reason);
            }
        }
    }

    /// Sleeps until a pane has work, the host sends or has room for what
    /// waits, or the compositor sends.
    fn wait(&mut self) {
        let read = match &self.presenter {
            Some(presenter) => match presenter.prepare_read() {
                Some(read) => Some(read),
                // Events are already queued: dispatch them first.
                None => return,
            },
            None => None,
        };
        let mut fds = vec![libc::pollfd {
            fd: self.wake.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        if let Some(host) = &self.host {
            let mut events = libc::POLLIN;
            if host.backlogged() {
                events |= libc::POLLOUT;
            }
            fds.push(libc::pollfd {
                fd: host.socket().as_raw_fd(),
                events,
                revents: 0,
            });
        }
        let compositor = read.as_ref().map(|read| {
            fds.push(libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            fds.len() - 1
        });
        // SAFETY: polling descriptors this thread holds open throughout.
        // Sleep indefinitely unless a cancelled import is waiting on its
        // confirmation deadline; cancelling wakes the client via `self.wake` (#8095).
        // Or unless a page is to hibernate a while after its window closed.
        let now = Instant::now();
        let parted = self
            .cards
            .iter()
            .filter(|card| card.hibernation_deferred)
            .filter_map(|card| card.parted)
            .map(|parted| (parted + PARTED_GRACE).saturating_duration_since(now));
        let timeout = self
            .import
            .as_ref()
            .and_then(|import| import.wake_within(now))
            .into_iter()
            .chain(parted)
            .chain(self.host.as_ref().and_then(|host| host.wakes_within(now)))
            .min()
            .map_or(-1, |wait| {
                // Rounded up, so it never wakes just short of the deadline.
                wait.as_micros()
                    .div_ceil(1000)
                    .try_into()
                    .unwrap_or(libc::c_int::MAX)
            });
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if let (Some(read), Some(slot)) = (read, compositor) {
            // Reading promptly matters: the UI thread's own read of the
            // display waits for every reader that prepared.
            if ready > 0
                && fds[slot].revents != 0
                && let Err(error) = read.read()
            {
                tracing::debug!(%error, "reading the compositor's events");
            }
        }
    }
}

/// The PDF an agent's pane says it loaded at `url`, which the UI shows for
/// it: only the whole web address of the page the pane is showing, as
/// `current`, the address it last reported, is.
fn agent_pdf(url: &str, current: &Url) -> Option<Url> {
    if wire::clipped(url, wire::MAX_URL) {
        return None;
    }
    let url = Url::parse(url).ok()?;
    let document = |url: &Url| {
        let mut url = url.clone();
        url.set_fragment(None);
        url
    };
    (matches!(url.scheme(), "http" | "https") && document(&url) == document(current)).then_some(url)
}

/// An address as a request carries it: in the message, or in a memfd
/// attached to it when too long for one.
fn address(url: &Url) -> Result<(String, Vec<OwnedFd>), String> {
    let url = url.as_str();
    if url.len() <= wire::MAX_URL {
        return Ok((url.to_owned(), Vec::new()));
    }
    if url.len() > wire::MAX_ATTACHED_URL {
        return Err(format!(
            "the address is longer than the {} MB the browser opens",
            wire::MAX_ATTACHED_URL / (1024 * 1024)
        ));
    }
    let fd = cagents_browser::transport::sealed_text(url)
        .map_err(|error| format!("could not pass on a long address: {error}"))?;
    Ok((String::new(), vec![fd]))
}

/// Text to send in a request, or empty with a memfd holding it when it is
/// longer than a message carries.
fn attach(text: String) -> std::io::Result<(String, Vec<OwnedFd>)> {
    if text.len() <= wire::MAX_INLINE_TEXT {
        return Ok((text, Vec::new()));
    }
    let fd = cagents_browser::transport::sealed_text(&text)?;
    Ok((String::new(), vec![fd]))
}

/// Where a point `x`, `y` of a pane's view, in physical pixels, is in the
/// window's surface, in its logical pixels, which are what an xdg popup is
/// placed in: within the part of the view shown, so a menu asked for at its
/// edge opens beside what the person sees.
///
/// The placement itself relates the view's physical pixels to the surface's
/// logical ones. The view's scale factor would not: it also carries the
/// interface scale, which the surface's logical pixels already include.
fn menu_point(placement: &SurfacePlacement, x: u32, y: u32) -> (f32, f32) {
    let along = |point: u32, source: u32, source_extent: u32, logical: i32, extent: i32| {
        let extent = extent.max(0) as f32;
        let per_pixel = if source_extent > 0 {
            extent / source_extent as f32
        } else {
            1.0
        };
        let offset = (point as f32 - source as f32) * per_pixel;
        logical as f32 + offset.clamp(0.0, extent)
    };
    (
        along(
            x,
            placement.source_x,
            placement.source_width,
            placement.logical_x,
            placement.logical_width,
        ),
        along(
            y,
            placement.source_y,
            placement.source_height,
            placement.logical_y,
            placement.logical_height,
        ),
    )
}

/// The address a menu asked for over `page` offers to open or copy: none
/// for one cut short, and none for a file's unless `page` is itself a file,
/// as Chromium lets only such a page follow it.
fn menu_address(url: Option<String>, page: &Url) -> Option<Url> {
    url.filter(|url| !wire::clipped(url, wire::MAX_MENU_URL))
        .and_then(|url| Url::parse(&url).ok())
        .filter(|url| url.scheme() != "file" || page.scheme() == "file")
}

fn size(viewport: PhysicalViewport) -> wire::Size {
    wire::Size::new(viewport.width, viewport.height)
}

/// The agent profiles to release once the `closed` cards among `cards`, each
/// with the profile it runs in, are gone: those a closed card ran in and no
/// card left runs in, each once. A hibernated card has closed its browser,
/// so it doesn't keep its profile; one woken after the host's grace starts
/// signed out.
fn released_profiles<'a>(
    cards: impl Iterator<Item = (bool, Option<&'a Profile>)> + Clone,
) -> Vec<Profile> {
    let mut released: Vec<Profile> = cards
        .clone()
        .filter_map(|(closed, profile)| profile.filter(|_| closed))
        .filter(|profile| {
            !cards
                .clone()
                .any(|(closed, held)| !closed && held == Some(*profile))
        })
        .cloned()
        .collect();
    released.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    released.dedup();
    released
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_menu_opens_where_the_page_was_clicked_in_the_window() {
        let placement = super::SurfacePlacement {
            logical_x: 300,
            logical_y: 80,
            logical_width: 800,
            logical_height: 600,
            source_x: 0,
            source_y: 150,
            source_width: 1600,
            source_height: 1200,
            scrolled_by: 0,
            corners: None,
        };
        assert_eq!(super::menu_point(&placement, 200, 350), (400.0, 180.0));
        // A point scrolled out of what is shown opens at its edge.
        assert_eq!(super::menu_point(&placement, 4000, 0), (1100.0, 80.0));
    }

    #[test]
    fn only_a_file_page_offers_a_files_address_from_its_menu() {
        let web = url::Url::parse("https://example.test/").unwrap();
        let local = url::Url::parse("file:///home/page.html").unwrap();
        let file = || Some("file:///etc/passwd".to_owned());
        let link = || Some("https://example.test/next".to_owned());
        assert_eq!(super::menu_address(file(), &web), None);
        assert_eq!(
            super::menu_address(file(), &local).map(String::from),
            file()
        );
        assert_eq!(super::menu_address(link(), &web).map(String::from), link());
        assert_eq!(super::menu_address(None, &local), None);
    }

    #[test]
    fn a_menu_opens_where_the_page_was_clicked_at_an_interface_scale() {
        // A display at scale 1 with the interface at 1.5: the view's scale
        // factor is 1.5, but its physical pixels are the surface's logical
        // pixels, which the interface scale already enlarged the pane to.
        let interface_scale = 1.5_f32;
        let (left, top, width, height) = (200.0, 40.0, 600.0, 400.0);
        let placement = super::SurfacePlacement {
            logical_x: (left * interface_scale) as i32,
            logical_y: (top * interface_scale) as i32,
            logical_width: (width * interface_scale) as i32,
            logical_height: (height * interface_scale) as i32,
            source_x: 0,
            source_y: 0,
            source_width: (width * interface_scale) as u32,
            source_height: (height * interface_scale) as u32,
            scrolled_by: 0,
            corners: None,
        };
        assert_eq!(super::menu_point(&placement, 300, 150), (600.0, 210.0));
    }

    use cosmic::iced::keyboard::key::{Code, Physical};

    use super::*;
    use crate::browser::{
        BrowserInput, BrowserKeyLocation, BrowserModifiers, BrowserMouseButton, ButtonState,
        DevicePoint, ImeInput,
    };

    #[test]
    fn only_the_web_pdf_an_agent_s_pane_shows_is_shown_for_it() {
        let shown = Url::parse("https://example.com/doc.pdf").unwrap();
        assert_eq!(
            agent_pdf("https://example.com/doc.pdf", &shown),
            Some(shown.clone())
        );
        // A page of it, whichever the pane last reported.
        let page = Url::parse("https://example.com/doc.pdf#page=2").unwrap();
        assert_eq!(
            agent_pdf("https://example.com/doc.pdf#page=2", &shown),
            Some(page.clone())
        );
        assert_eq!(
            agent_pdf("https://example.com/doc.pdf", &page),
            Some(shown.clone())
        );
        // Another address than the pane's, or not the web's.
        assert_eq!(agent_pdf("https://example.com/other.pdf", &shown), None);
        let file = Url::parse("file:///home/doc.pdf").unwrap();
        assert_eq!(agent_pdf("file:///home/doc.pdf", &file), None);
        // One the host cut short, even where it reads as the pane's.
        let long = format!("https://example.com/{}", "a".repeat(wire::MAX_URL));
        let Event::Pdf { url: clipped, .. } = (Event::Pdf {
            pane: wire::PaneId(1),
            url: long,
            content_type: "application/pdf".into(),
            user_agent: String::new(),
        })
        .bounded() else {
            unreachable!()
        };
        let current = Url::parse(&clipped).unwrap();
        assert_eq!(agent_pdf(&clipped, &current), None);
    }

    #[test]
    fn a_profile_is_released_once_when_its_last_card_closes() {
        let profile = |key: &str| Profile::new(key).unwrap();
        let (a, b, c) = (profile("a"), profile("b"), profile("c"));
        let cards = [
            // Two of a's cards close at once: one release.
            (true, Some(&a)),
            (true, Some(&a)),
            // b's other card stays open: b stays.
            (true, Some(&b)),
            (false, Some(&b)),
            // c runs on untouched, and the person's cards hold no profile.
            (false, Some(&c)),
            (true, None),
            (false, None),
        ];
        assert_eq!(released_profiles(cards.into_iter()), [a]);
        assert!(released_profiles(std::iter::empty()).is_empty());
    }

    #[test]
    fn long_text_is_attached_and_short_text_is_not() {
        let (text, fds) = attach("short".into()).unwrap();
        assert_eq!((text.as_str(), fds.len()), ("short", 0));
        let long = "x".repeat(wire::MAX_INLINE_TEXT + 1);
        let (text, fds) = attach(long.clone()).unwrap();
        assert!(text.is_empty());
        assert_eq!(
            cagents_browser::transport::attached_text(&fds[0], wire::MAX_CLIPBOARD_TEXT).unwrap(),
            long
        );
    }

    fn pending_import() -> (Import, Receiver<Result<ImportReport, String>>) {
        let (result, answer) = crossbeam_channel::bounded(1);
        let import = Import {
            job: 7,
            cancel: Arc::default(),
            cancelled: None,
            result,
        };
        (import, answer)
    }

    #[test]
    fn a_cancelled_import_ends_even_when_the_host_never_answers() {
        let (mut import, answer) = pending_import();
        let start = Instant::now();
        assert!(matches!(import.watch(start), (None, false)));
        assert_eq!(import.wake_within(start), None);
        import.cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            import.watch(start),
            (Some(Request::CancelImport { job: 7 }), false)
        ));
        // Asked once, then waited for.
        let later = start + CANCEL_DEADLINE / 2;
        assert!(matches!(import.watch(later), (None, false)));
        assert_eq!(import.wake_within(later), Some(CANCEL_DEADLINE / 2));
        assert!(answer.try_recv().is_err());
        assert!(matches!(
            import.watch(start + CANCEL_DEADLINE),
            (None, true)
        ));
        assert_eq!(answer.try_recv().unwrap().unwrap_err(), CANCEL_UNCONFIRMED);
    }

    #[test]
    fn an_import_fails_when_the_host_goes_and_a_late_answer_is_ignored() {
        let mut client = Client {
            registrations: None,
            windows: popup::Windows::new(Arc::new(Wake::new().unwrap())),
            wake: Arc::new(Wake::new().unwrap()),
            cards: Vec::new(),
            host: None,
            handoff: devtools::Handoff::default(),
            presenter: None,
            checking_frames: false,
            panes: 0,
            software: false,
            import: None,
            imports: 7,
            offer: None,
            unsandboxed: None,
            cookies_without_keyring: false,
            downloads_bridge: DownloadBridge::new(),
            downloads: Vec::new(),
            retired_panes: HashSet::new(),
            next_retry: 0,
            pending_retries: Vec::new(),
        };
        let (import, answer) = pending_import();
        client.import = Some(import);
        client.host_gone(HOST_GONE.to_owned());
        assert!(client.import.is_none());
        let error = answer.try_recv().unwrap().unwrap_err();
        assert!(error.contains("stopped during the import"), "{error}");

        // The answer to an import no longer waited for changes nothing.
        let (import, answer) = pending_import();
        client.import = Some(Import { job: 8, ..import });
        client.host_event(
            Event::CookiesImported {
                job: 7,
                outcome: ImportOutcome::Imported {
                    accepted: 1,
                    skipped: 0,
                    sites: 1,
                    cancelled: false,
                },
            },
            Vec::new(),
        );
        assert!(answer.try_recv().is_err());
        assert!(client.import.is_some());
    }

    #[test]
    fn visible_pane_keeps_loading_indicator_until_loaded_and_painted() {
        let mut indicator = LoadingIndicator::default();
        // Opening a visible pane turns the indicator on immediately, including
        // while the host's startup GPU-frame check holds Request::Open.
        assert_eq!(indicator.opened(true), Some("Started"));
        // Chromium starts and finishes loading before any frame arrives: the
        // indicator stays up instead of showing an idle blank pane.
        assert_eq!(indicator.set_loading(true), None);
        assert_eq!(indicator.set_loading(false), None);
        // First presented frame completes the load.
        assert_eq!(indicator.set_painted(), Some("Complete"));
        // Subsequent navigations follow Chromium's loading state directly.
        assert_eq!(indicator.set_loading(true), Some("Started"));
        assert_eq!(indicator.set_loading(false), Some("Complete"));
    }

    #[test]
    fn software_reopen_keeps_loading_indicator_continuous() {
        let mut indicator = LoadingIndicator::default();
        assert_eq!(indicator.opened(true), Some("Started"));
        assert_eq!(indicator.set_loading(true), None);
        assert_eq!(indicator.set_loading(false), None);
        // Watchdog or compositor refusal reopens the pane in software: no
        // "Complete" flicker between the two loads.
        indicator.reopening();
        assert_eq!(indicator.opened(true), None);
        assert_eq!(indicator.set_loading(true), None);
        assert_eq!(indicator.set_painted(), None);
        assert_eq!(indicator.set_loading(false), Some("Complete"));
    }

    #[test]
    fn normal_paint_before_load_end_completes_on_load_end() {
        let mut indicator = LoadingIndicator::default();
        assert_eq!(indicator.opened(true), Some("Started"));
        assert_eq!(indicator.set_loading(true), None);
        assert_eq!(indicator.set_painted(), None);
        assert_eq!(indicator.set_loading(false), Some("Complete"));
    }

    #[test]
    fn hidden_pane_never_waits_on_frames_and_already_painted_pane_does_not_reflash() {
        let mut indicator = LoadingIndicator::default();
        assert_eq!(indicator.opened(false), None);
        assert_eq!(indicator.set_loading(true), Some("Started"));
        assert_eq!(indicator.set_loading(false), Some("Complete"));
        // Showing an unpainted pane shows loading until its first frame lands.
        assert_eq!(indicator.set_visible(true), Some("Started"));
        assert_eq!(indicator.set_painted(), Some("Complete"));
        // Hiding and showing an already-painted pane does not flash loading.
        assert_eq!(indicator.set_visible(false), None);
        assert_eq!(indicator.set_visible(true), None);
    }

    #[test]
    fn frame_mode_diagnostic_formats_gpu_and_software_reasons() {
        assert_eq!(
            format_frame_mode(&wire::FrameMode::Gpu {
                device: "AMD Radeon RX 7700S".into(),
            }),
            "GPU (AMD Radeon RX 7700S)"
        );
        assert_eq!(
            format_frame_mode(&wire::FrameMode::Gpu {
                device: String::new(),
            }),
            "GPU"
        );
        assert_eq!(
            format_frame_mode(&wire::FrameMode::Software {
                reason: "Chromium drew no frame on the GPU".into(),
            }),
            "software (Chromium drew no frame on the GPU)"
        );
        assert_eq!(
            format_frame_mode(&wire::FrameMode::Software {
                reason: String::new(),
            }),
            "software"
        );
    }

    fn test_card(pane: PaneId) -> (Card, Receiver<()>) {
        let (teardown_tx, teardown_rx) = crossbeam_channel::bounded(0);
        let restore = BrowserRestoreState {
            url: Url::parse("https://example.test/").unwrap(),
            history: vec![Url::parse("https://example.test/").unwrap()],
            history_index: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            scale_factor: 1.0,
            viewport: PhysicalViewport::new(800, 600),
        };
        let card = Card {
            mailbox: CommandMailbox::new(),
            events: EventBus::new(),
            factory: None,
            lifecycle: LifecycleMachine::new(true),
            residency: true,
            presentation: true,
            visible: true,
            focused: false,
            placement: SurfacePlacement::unclipped(restore.viewport, restore.scale_factor),
            restore,
            profile: None,
            browser: None,
            connected: false,
            waiting: false,
            elsewhere: false,
            driven: false,
            hibernation_deferred: false,
            field_focused: false,
            typed: None,
            used: false,
            pane: Some(pane),
            opener: None,
            parted: None,
            closed_by_page: false,
            history: navigation::PaneHistory::default(),
            requests: HashMap::new(),
            surface: None,
            software: false,
            loading: LoadingIndicator::default(),
            pdf_fetch: None,
            _teardown: teardown_tx,
            closed: false,
        };
        (card, teardown_rx)
    }

    fn test_client_with_card(pane: PaneId, keep_alive: bool) -> (Client, Receiver<()>) {
        let (reg_tx, reg_rx) = crossbeam_channel::unbounded();
        if !keep_alive {
            drop(reg_tx);
        } else {
            std::mem::forget(reg_tx);
        }
        let (card, teardown_rx) = test_card(pane);
        let client = Client {
            registrations: keep_alive.then_some(reg_rx),
            windows: popup::Windows::new(Arc::new(Wake::new().unwrap())),
            wake: Arc::new(Wake::new().unwrap()),
            cards: vec![card],
            host: None,
            handoff: devtools::Handoff::default(),
            presenter: None,
            checking_frames: false,
            panes: pane.0,
            software: false,
            import: None,
            imports: 0,
            offer: None,
            unsandboxed: None,
            cookies_without_keyring: false,
            downloads_bridge: DownloadBridge::new(),
            downloads: Vec::new(),
            retired_panes: HashSet::new(),
            next_retry: 0,
            pending_retries: Vec::new(),
        };
        (client, teardown_rx)
    }

    /// A pane on a page, served as the window's panes are, whose host says
    /// what a test gives it.
    pub(crate) struct HostedPage {
        client: Client,
        _teardown: Receiver<()>,
    }

    impl HostedPage {
        pub(crate) const PANE: PaneId = PaneId(1);

        /// A pane that reopens on `url`.
        pub(crate) fn open(url: &str) -> Self {
            let (mut client, teardown) = test_client_with_card(Self::PANE, true);
            let card = &mut client.cards[0];
            card.restore.url = Url::parse(url).unwrap();
            card.restore.history = vec![card.restore.url.clone()];
            card.history.open(&mut card.restore);
            Self {
                client,
                _teardown: teardown,
            }
        }

        /// What the window is told once the host sends `event`, cut to fit
        /// one message as the host cuts it.
        pub(crate) fn host_sends(&mut self, event: Event) -> Vec<BrowserEvent> {
            self.client.host_event(event.bounded(), Vec::new());
            let events = &self.client.cards[0].events;
            std::iter::from_fn(|| events.try_recv().ok()).collect()
        }

        pub(crate) fn address(url: &str) -> Event {
            Event::Address {
                pane: Self::PANE,
                url: url.to_owned(),
            }
        }

        pub(crate) fn document() -> Event {
            Event::Document {
                pane: Self::PANE,
                arrival: wire::Arrival::Other,
                unverified: false,
                posted: false,
            }
        }

        pub(crate) fn history(urls: &[&str], current: usize) -> Event {
            Event::History {
                pane: Self::PANE,
                entries: urls.iter().map(|url| (*url).to_owned()).collect(),
                current,
                first: 0,
            }
        }

        /// The address the pane shows and reopens on, which its history
        /// agrees with.
        fn shown(&self) -> &str {
            let restore = &self.client.cards[0].restore;
            assert_eq!(restore.history[restore.history_index], restore.url);
            restore.url.as_str()
        }
    }

    const FIRST: &str = "https://example.test/";

    /// `start`, made longer than the host passes whole.
    fn long(start: &str) -> String {
        format!("{start}{}", "a".repeat(wire::MAX_URL))
    }

    /// The last address the window is told among `events`.
    fn told(events: &[BrowserEvent]) -> Option<&str> {
        events.iter().rev().find_map(|event| match event {
            BrowserEvent::UrlChanged(url) => Some(url.as_str()),
            _ => None,
        })
    }

    /// A pane on [`FIRST`] whose page is followed by the one at `url`: the
    /// pane once the host said so, whichever of the page's address and its
    /// history it said first.
    fn followed(url: &str) -> [HostedPage; 2] {
        let address = || HostedPage::address(url);
        let history = || HostedPage::history(&[FIRST, url], 1);
        [
            [address(), HostedPage::document(), history()],
            [HostedPage::document(), history(), address()],
        ]
        .map(|events| {
            let mut page = HostedPage::open(FIRST);
            page.host_sends(HostedPage::address(FIRST));
            page.host_sends(HostedPage::history(&[FIRST], 0));
            let mut last = None;
            for event in events {
                if let Some(url) = told(&page.host_sends(event)) {
                    last = Some(url.to_owned());
                }
            }
            assert_eq!(
                last.as_deref(),
                Some(page.client.cards[0].restore.url.as_str())
            );
            // Once more when it has loaded.
            page.host_sends(history());
            page
        })
    }

    #[test]
    fn a_page_with_a_very_long_address_shows_its_site() {
        for (start, site) in [
            ("https://other.example/?q=", "https://other.example/"),
            ("http://other.example:8080/#", "http://other.example:8080/"),
            ("https://name:pass@other.example/", "https://other.example/"),
        ] {
            for page in followed(&long(start)) {
                assert_eq!(page.shown(), site, "{start}");
            }
        }
    }

    #[test]
    fn a_page_whose_site_cannot_be_told_shows_none() {
        for url in [
            // Its host is past what the host process passes.
            format!("{}@other.example/", long("https://name:")),
            long("data:text/html,"),
            // Not an address the window can read.
            "https://exa mple/".to_owned(),
        ] {
            for page in followed(&url) {
                assert_eq!(page.shown(), "about:blank", "{url:.40}");
            }
        }
        // One that starts as the pane's own does, but not as far as the host.
        let name = long("https://name:");
        let mut page = HostedPage::open(&format!("{name}@example.test/"));
        page.host_sends(HostedPage::address(&format!("{name}@other.example/")));
        assert_eq!(page.client.cards[0].restore.url.as_str(), "about:blank");
    }

    #[test]
    fn a_long_address_the_pane_opened_stays_whole_and_returns_whole() {
        for opened in [long("https://example.test/?q="), long("data:text/html,")] {
            let mut page = HostedPage::open(&opened);
            page.host_sends(HostedPage::address(&opened));
            page.host_sends(HostedPage::document());
            page.host_sends(HostedPage::history(&[&opened], 0));
            assert_eq!(page.shown(), opened);

            let next = "https://other.example/";
            page.host_sends(HostedPage::address(next));
            page.host_sends(HostedPage::history(&[&opened, next], 1));
            assert_eq!(page.shown(), next);
            // The page's own script goes back.
            page.host_sends(HostedPage::address(&opened));
            page.host_sends(HostedPage::history(&[&opened, next], 0));
            assert_eq!(page.shown(), opened);
        }
    }

    #[test]
    fn a_long_typed_address_stays_whole_when_the_page_left_renames_itself() {
        let typed = long("https://other.example/?q=");
        let renamed = "https://example.test/#renamed";
        let address = || HostedPage::address(&typed);
        let history = || HostedPage::history(&[renamed, &typed], 1);
        for events in [
            [address(), HostedPage::document(), history()],
            [HostedPage::document(), history(), address()],
        ] {
            let mut page = HostedPage::open(FIRST);
            page.host_sends(HostedPage::address(FIRST));
            page.host_sends(HostedPage::history(&[FIRST], 0));
            let card = &mut page.client.cards[0];
            let load = Url::parse(&typed).unwrap();
            assert!(card.history.navigate(&mut card.restore, load));
            // The page still shown takes another address before the load ends.
            page.host_sends(HostedPage::address(renamed));
            page.host_sends(HostedPage::history(&[renamed], 0));
            for event in events {
                page.host_sends(event);
            }
            page.host_sends(history());
            assert_eq!(page.shown(), typed);
        }
    }

    #[test]
    fn a_window_opened_at_a_very_long_address_is_asked_for_at_its_site() {
        for (url, asked) in [
            (
                long("https://other.example/?q="),
                Some("https://other.example/"),
            ),
            (long("https://name:"), None),
        ] {
            let mut page = HostedPage::open(FIRST);
            let events = page.host_sends(Event::Popup {
                pane: HostedPage::PANE,
                url: Some(url),
                background: false,
                opened: None,
            });
            let [BrowserEvent::Delegate(DelegateRequest::NewWindow { url, .. })] = &events[..]
            else {
                panic!("expected one window, got {} events", events.len());
            };
            assert_eq!(url.as_ref().map(Url::as_str), asked);
        }
    }

    #[test]
    fn a_web_page_with_a_very_long_address_offers_no_file_from_its_menu() {
        let mut page = HostedPage::open("file:///home/page.html");
        page.host_sends(HostedPage::address(&long("https://other.example/?q=")));
        let events = page.host_sends(Event::ContextMenu {
            pane: HostedPage::PANE,
            id: 1,
            x: 0,
            y: 0,
            link: Some("file:///home/other.html".into()),
            image: None,
            selection: false,
            editable: false,
            edit: wire::EditFlags::default(),
        });
        let [BrowserEvent::ContextMenu(menu)] = &events[..] else {
            panic!("expected one menu, got {} events", events.len());
        };
        assert_eq!(menu.link, None);
    }

    #[test]
    fn closing_a_card_with_active_download_retires_pane_releases_teardown_and_routes_updates() {
        let pane = PaneId(10);
        let (mut client, teardown_rx) = test_client_with_card(pane, true);

        // Start a download on the live card.
        client.host_event(
            Event::Download {
                pane,
                id: 7,
                state: wire::DownloadState::Started {
                    name: "archive.zip".into(),
                    url: "https://example.test/archive.zip".into(),
                    mime: "application/zip".into(),
                    total: Some(100),
                    unasked: false,
                },
            },
            Vec::new(),
        );
        let started = client.downloads_bridge.events().try_recv().unwrap();
        let download_id = started.id;
        assert!(matches!(started.update, DownloadUpdate::Started { .. }));

        // Closing the card retires the pane instead of failing the download,
        // and immediately reaps the card so BrowserHandle::shutdown returns.
        client.cards[0].mailbox.request_shutdown();
        client.reap();
        assert!(client.cards.is_empty());
        assert!(
            teardown_rx.recv().is_err(),
            "card teardown barrier must release immediately on reap"
        );
        assert!(client.retired_panes.contains(&pane));
        assert!(client.downloads_bridge.events().try_recv().is_err());

        // Subsequent progress and completion for the retired pane still reach
        // the window download bridge.
        client.host_event(
            Event::Download {
                pane,
                id: 7,
                state: wire::DownloadState::Progress {
                    received: 50,
                    total: Some(100),
                },
            },
            Vec::new(),
        );
        client.host_event(
            Event::Download {
                pane,
                id: 7,
                state: wire::DownloadState::Done {
                    path: "/cache/archive.zip".into(),
                    bytes: 100,
                },
            },
            Vec::new(),
        );
        let progress = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(progress.id, download_id);
        assert!(matches!(
            progress.update,
            DownloadUpdate::Progress { received: 50, .. }
        ));
        let done = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(done.id, download_id);
        assert!(matches!(
            done.update,
            DownloadUpdate::Finished { bytes: 100, .. }
        ));

        // When the retired pane then reports Closed, it is removed cleanly with
        // no spurious failure event.
        client.host_event(Event::Closed { pane }, Vec::new());
        assert!(!client.retired_panes.contains(&pane));
        assert!(client.downloads_bridge.events().try_recv().is_err());
    }

    #[test]
    fn retired_pane_termination_shutdown_cancel_all_and_retry_unavailable() {
        let pane = PaneId(11);
        let (mut client, _teardown) = test_client_with_card(pane, true);
        client.host_event(
            Event::Download {
                pane,
                id: 1,
                state: wire::DownloadState::Started {
                    name: "a.bin".into(),
                    url: "https://example.test/a.bin".into(),
                    mime: "application/octet-stream".into(),
                    total: None,
                    unasked: false,
                },
            },
            Vec::new(),
        );
        let id = client.downloads_bridge.events().try_recv().unwrap().id;
        client.cards[0].mailbox.request_shutdown();
        client.reap();
        assert!(client.retired_panes.contains(&pane));

        // A late Started arriving for a retired pane is ignored rather than
        // added to `client.downloads`.
        client.host_event(
            Event::Download {
                pane,
                id: 2,
                state: wire::DownloadState::Started {
                    name: "late.bin".into(),
                    url: "https://example.test/late.bin".into(),
                    mime: "application/octet-stream".into(),
                    total: None,
                    unasked: false,
                },
            },
            Vec::new(),
        );
        assert_eq!(client.downloads.len(), 1);
        assert!(client.downloads_bridge.events().try_recv().is_err());

        // Unexpected termination of a retired pane fails its active download
        // and clears `retired_panes`.
        client.host_event(
            Event::Terminated {
                pane,
                reason: "crashed".into(),
            },
            Vec::new(),
        );
        assert!(!client.retired_panes.contains(&pane));
        let failed = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(failed.id, id);
        assert!(matches!(failed.update, DownloadUpdate::Failed { .. }));

        // Retrying when no live person pane exists emits RetryUnavailable
        // instead of silently dropping the request.
        client.downloads_bridge.send(DownloadCommand::Retry {
            id,
            url: "https://example.test/a.bin".into(),
        });
        client.serve_downloads();
        let unavailable = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(unavailable.id, id);
        assert_eq!(unavailable.update, DownloadUpdate::RetryUnavailable);

        // CancelAll clears both active downloads and retired panes.
        client
            .downloads
            .push((DownloadId::fixture(99), PaneId(20), 5));
        client.retired_panes.insert(PaneId(20));
        client.downloads_bridge.send(DownloadCommand::CancelAll);
        client.serve_downloads();
        assert!(client.downloads.is_empty());
        assert!(client.retired_panes.is_empty());

        // Process shutdown (`registrations == None`) fails remaining retired
        // downloads and clears `retired_panes`.
        client.registrations = None;
        client
            .downloads
            .push((DownloadId::fixture(100), PaneId(21), 6));
        client.retired_panes.insert(PaneId(21));
        client.reap();
        assert!(client.downloads.is_empty());
        assert!(client.retired_panes.is_empty());
        let shutdown_fail = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(shutdown_fail.id, DownloadId::fixture(100));
        assert!(matches!(
            shutdown_fail.update,
            DownloadUpdate::Failed { .. }
        ));
    }

    #[test]
    fn download_retry_waits_for_host_acceptance_handles_refusal_host_loss_and_reopen() {
        let pane = PaneId(10);
        let (mut client, _teardown) = test_client_with_card(pane, true);
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);

        let first = DownloadId::fixture(1);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: first,
            url: "https://example.test/report.zip".into(),
        });
        client.serve_downloads();
        client.flush();

        // Must NOT emit RetryStarted before the host confirms acceptance.
        assert!(
            client.downloads_bridge.events().try_recv().is_err(),
            "failed row must stay until host confirms DownloadRetry"
        );
        let sent: Request = peer.try_recv().unwrap().unwrap().message;
        let Request::StartDownload {
            pane: sent_pane,
            retry: retry1,
            url: sent_url,
        } = sent
        else {
            panic!("expected StartDownload, got {sent:?}");
        };
        assert_eq!(sent_pane, pane);
        assert_eq!(sent_url, "https://example.test/report.zip");

        // Host acceptance emits RetryStarted.
        client.host_event(
            Event::DownloadRetry {
                pane,
                retry: retry1,
                started: true,
            },
            Vec::new(),
        );
        let confirmed = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(confirmed.id, first);
        assert_eq!(confirmed.update, DownloadUpdate::RetryStarted);

        // Host refusal emits RetryUnavailable so the failed row is restored.
        let second = DownloadId::fixture(2);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: second,
            url: "https://example.test/second.zip".into(),
        });
        client.serve_downloads();
        client.flush();
        let Request::StartDownload { retry: retry2, .. } =
            peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected second StartDownload");
        };
        client.host_event(
            Event::DownloadRetry {
                pane,
                retry: retry2,
                started: false,
            },
            Vec::new(),
        );
        let refused = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(refused.id, second);
        assert_eq!(refused.update, DownloadUpdate::RetryUnavailable);

        // Immediate reopen reroute: if a retry is in flight on `pane` when a
        // replacement pane `pane2` opens, a `started: false` from `pane`
        // reroutes once to `pane2`, and `started: true` from `pane2` confirms.
        let third = DownloadId::fixture(3);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: third,
            url: "https://example.test/reopen.zip".into(),
        });
        client.serve_downloads();
        client.flush();
        let Request::StartDownload { retry: retry3, .. } =
            peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected third StartDownload");
        };
        let pane2 = PaneId(11);
        client.cards[0].pane = Some(pane2);
        for entry in &mut client.pending_retries {
            if entry.pane == pane {
                entry.reroute_pane = Some(pane2);
            }
        }
        client.host_event(
            Event::DownloadRetry {
                pane,
                retry: retry3,
                started: false,
            },
            Vec::new(),
        );
        client.flush();
        assert!(
            client.downloads_bridge.events().try_recv().is_err(),
            "rerouted retry must stay pending until replacement pane answers"
        );
        let Request::StartDownload {
            pane: rerouted_pane,
            retry: retry3_rerouted,
            url: rerouted_url,
        } = peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected rerouted StartDownload");
        };
        assert_eq!(rerouted_pane, pane2);
        assert_eq!(rerouted_url, "https://example.test/reopen.zip");
        client.host_event(
            Event::DownloadRetry {
                pane: pane2,
                retry: retry3_rerouted,
                started: true,
            },
            Vec::new(),
        );
        let rerouted_ok = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(rerouted_ok.id, third);
        assert_eq!(rerouted_ok.update, DownloadUpdate::RetryStarted);

        // Host loss clears any in-flight retries with RetryUnavailable.
        let fourth = DownloadId::fixture(4);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: fourth,
            url: "https://example.test/crash.zip".into(),
        });
        client.serve_downloads();
        client.host_gone("host crashed".into());
        let lost = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(lost.id, fourth);
        assert_eq!(lost.update, DownloadUpdate::RetryUnavailable);
        assert!(client.pending_retries.is_empty());
    }

    #[test]
    fn a_host_that_closed_before_a_request_still_says_why_it_did_not_start() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let (mut host, peer) = host::Host::fixture();
        host.ready = false;
        host.send(Request::Ping { serial: 1 });
        client.host = Some(host);
        client.flush();
        peer.send(
            &Event::Failed {
                pane: None,
                message: "the profile is in use".into(),
            },
            &[],
        )
        .unwrap();
        // Closed for good, also while a program another test starts still has a
        // copy of it.
        peer.shutdown().unwrap();
        drop(peer);

        client.read_host();
        assert!(client.host.is_none());
        let reason =
            std::iter::from_fn(|| client.cards[0].events.try_recv().ok()).find_map(|event| {
                match event {
                    BrowserEvent::Unreached { reason } => Some(reason),
                    _ => None,
                }
            });
        assert_eq!(
            reason.as_deref(),
            Some("The browser couldn't start: the profile is in use.")
        );
    }

    /// A window of another version has the browser, however this one learns it:
    /// from the host it started, or from that window's own.
    #[test]
    fn a_page_waits_while_another_versions_window_has_the_browser() {
        let ready = Event::Ready {
            protocol: wire::PROTOCOL_VERSION + 1,
            engine: String::new(),
            sandbox: wire::Sandbox::On,
            frames: None,
        };
        for (event, connected) in [(Event::ProfileInUse, false), (ready, true)] {
            let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
            let (mut host, _peer) = host::Host::fixture();
            host.ready = false;
            if connected {
                host.connected();
            }
            client.host = Some(host);
            client.host_event(event, Vec::new());
            let host = client.host.as_ref().expect("it waits for its end");
            assert!(host.starts_over());
            assert!(client.cards[0].waiting && !client.cards[0].closed);
            let said: Vec<_> =
                std::iter::from_fn(|| client.cards[0].events.try_recv().ok()).collect();
            assert!(
                said.iter()
                    .any(|event| matches!(event, BrowserEvent::Waiting(true))),
                "{said:?}"
            );
            assert!(
                !said.iter().any(|event| matches!(
                    event,
                    BrowserEvent::Crashed { .. } | BrowserEvent::Unreached { .. }
                )),
                "{said:?}"
            );
        }
    }

    /// One that never answers served nothing, so nothing stopped: the pane says
    /// what is in the way.
    #[test]
    fn a_page_says_why_the_shared_browser_never_answered() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let (mut host, _peer) = host::Host::fixture();
        host.ready = false;
        host.connected();
        client.host = Some(host);
        client.give_up_on_host(Instant::now());
        assert!(client.host.is_some(), "it may still answer");
        client.give_up_on_host(Instant::now() + Duration::from_secs(60));
        client.give_up_on_host(Instant::now() + Duration::from_secs(70));
        assert!(client.host.is_none());
        let said: Vec<_> = std::iter::from_fn(|| client.cards[0].events.try_recv().ok()).collect();
        assert!(
            said.iter().any(|event| matches!(
                event,
                BrowserEvent::Unreached { reason } if reason.contains(host::UNANSWERED)
            )),
            "{said:?}"
        );
    }

    /// A host that served the window and then hangs leaves its pages frozen, which
    /// only the window can say.
    #[test]
    fn a_page_says_that_the_browser_hangs_once_a_request_goes_unanswered() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        client.give_up_on_host(later(600));
        assert!(client.host.is_some(), "it was asked nothing");

        let pinged = |client: &mut Client, now| {
            client
                .host
                .as_mut()
                .unwrap()
                .send(Request::Stop { pane: PaneId(1) });
            client.give_up_on_host(now);
            client.flush();
            loop {
                match peer.recv::<Request>().unwrap().unwrap().message {
                    Request::Ping { serial } => return serial,
                    request => assert_eq!(request, Request::Stop { pane: PaneId(1) }),
                }
            }
        };
        let serial = pinged(&mut client, later(600));
        // The window was held up, not the host, whose answer is read in time.
        client.give_up_on_host(later(700));
        assert!(client.host.is_some(), "it looks once more");
        peer.send(&Event::Pong { serial }, &[]).unwrap();
        client.read_host();
        client.give_up_on_host(later(710));
        assert!(client.host.is_some(), "it answered");

        pinged(&mut client, later(800));
        client.give_up_on_host(later(810));
        assert!(client.host.is_some(), "it may still answer");
        client.give_up_on_host(later(840));
        client.give_up_on_host(later(842));
        assert!(client.host.is_none());
        let said: Vec<_> = std::iter::from_fn(|| client.cards[0].events.try_recv().ok()).collect();
        assert!(
            said.iter().any(|event| matches!(
                event,
                BrowserEvent::Hung { reason } if reason == wire::HUNG
            )),
            "{said:?}"
        );
    }

    /// Another window noticed the hang, and the host says so as it ends.
    #[test]
    fn a_page_whose_window_asked_nothing_hears_that_the_browser_hung() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let (mut host, peer) = host::Host::fixture();
        host.serves();
        client.host = Some(host);
        peer.send(
            &Event::Failed {
                pane: None,
                message: wire::HUNG.into(),
            },
            &[],
        )
        .unwrap();
        drop(peer);
        client.read_host();
        assert!(client.host.is_none());
        let ends: Vec<_> = std::iter::from_fn(|| client.cards[0].events.try_recv().ok())
            .filter(|event| {
                matches!(
                    event,
                    BrowserEvent::Hung { .. }
                        | BrowserEvent::Crashed { .. }
                        | BrowserEvent::Unreached { .. }
                )
            })
            .collect();
        assert!(
            matches!(&ends[..], [BrowserEvent::Hung { reason }] if reason == wire::HUNG),
            "{ends:?}"
        );
    }

    /// Another window went on with the tab. A pane that hibernated opens where
    /// it went, and one whose page is open keeps it.
    #[test]
    fn a_pane_without_a_page_follows_its_tab() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let before = client.cards[0].restore.url.clone();
        let next: Url = "https://next.test/".parse().unwrap();
        let follow = || Command::Follow {
            url: next.clone(),
            history: vec![before.clone(), next.clone()],
            current: 1,
        };
        let followed = |client: &Client| {
            std::iter::from_fn(|| client.cards[0].events.try_recv().ok())
                .any(|event| matches!(event, BrowserEvent::Followed))
        };
        client.command(0, follow());
        assert_eq!(client.cards[0].restore.url, before);
        assert!(!followed(&client));

        client.close_browser(0, false, "hibernated");
        client.command(0, follow());
        let restore = &client.cards[0].restore;
        assert_eq!(restore.url, next);
        assert_eq!(restore.history, [before.clone(), next.clone()]);
        assert_eq!(restore.history_index, 1);
        assert!(followed(&client));
    }

    /// What was known of the page goes with it, and it comes with its own
    /// history, not after the one this window kept.
    #[test]
    fn a_page_that_moves_takes_what_it_waits_on_and_brings_its_history() {
        let pane = PaneId(1);
        let (mut client, _teardown) = test_client_with_card(pane, true);
        client.cards[0].typed = Some(Instant::now());
        client.cards[0].set_connected(true);
        client.host_event(
            Event::Elsewhere {
                pane,
                elsewhere: true,
            },
            Vec::new(),
        );
        let card = &client.cards[0];
        assert!(card.elsewhere && !card.connected && card.typed.is_none());
        client.host_event(
            Event::Elsewhere {
                pane,
                elsewhere: false,
            },
            Vec::new(),
        );
        client.host_event(
            Event::History {
                pane,
                entries: vec!["https://one.test/".into(), "https://two.test/".into()],
                current: 1,
                first: 0,
            },
            Vec::new(),
        );
        let card = &client.cards[0];
        assert!(!card.elsewhere && card.typed.is_some());
        let history: Vec<_> = card.restore.history.iter().map(Url::as_str).collect();
        assert_eq!(history, ["https://one.test/", "https://two.test/"]);
        assert_eq!(card.restore.history_index, 1);
        let said: Vec<_> = std::iter::from_fn(|| card.events.try_recv().ok()).collect();
        assert!(
            said.iter()
                .any(|event| matches!(event, BrowserEvent::Elsewhere(false))),
            "{said:?}"
        );
    }

    /// An agent's page goes on in the window that has it, so this one opens it
    /// where it went. Once it is here, it says where it is itself.
    #[test]
    fn a_page_in_another_window_is_followed_until_it_comes_here() {
        let pane = PaneId(1);
        let (mut client, _teardown) = test_client_with_card(pane, true);
        let next: Url = "https://next.test/".parse().unwrap();
        let later: Url = "https://later.test/".parse().unwrap();
        let follow = |url: &Url| Command::Follow {
            url: url.clone(),
            history: vec![url.clone()],
            current: 0,
        };
        let elsewhere = |elsewhere| Event::Elsewhere { pane, elsewhere };
        client.host_event(elsewhere(true), Vec::new());
        client.command(0, follow(&next));
        assert_eq!(client.cards[0].restore.url, next);
        assert!(
            std::iter::from_fn(|| client.cards[0].events.try_recv().ok())
                .any(|event| matches!(event, BrowserEvent::Followed))
        );
        client.host_event(elsewhere(false), Vec::new());
        client.command(0, follow(&later));
        let card = &mut client.cards[0];
        card.history.close(&mut card.restore);
        assert_eq!(card.restore.url, next);
    }

    /// A page and the window it opened, both off screen, and what the host is
    /// asked.
    fn page_with_window() -> (
        Client,
        cagents_browser::transport::Channel,
        [Receiver<()>; 2],
    ) {
        let (page, window) = (PaneId(1), PaneId::opened(1));
        let (mut client, page_teardown) = test_client_with_card(page, true);
        let (mut card, window_teardown) = test_card(window);
        card.opener = Some(page);
        client.cards.push(card);
        for card in &mut client.cards {
            card.visible = false;
        }
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);
        (client, peer, [page_teardown, window_teardown])
    }

    #[test]
    fn a_page_and_its_window_stay_open_together_and_the_page_a_while_after() {
        let (mut client, _peer, _teardown) = page_with_window();
        let (page, window) = (PaneId(1), PaneId::opened(1));
        client.hibernate(0);
        client.hibernate(1);
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[0].pane, Some(page));
        assert_eq!(client.cards[1].pane, Some(window));

        // The window answered its page, which has yet to act on it.
        client.host_event(Event::Closed { pane: window }, Vec::new());
        let closed = client.cards[0].parted.expect("its window closed");
        client.hibernate_deferred(closed + PARTED_GRACE / 2);
        assert_eq!(client.cards[0].pane, Some(page));
        client.hibernate_deferred(closed + PARTED_GRACE);
        assert_eq!(client.cards[0].pane, None);
    }

    fn key(key: &str) -> Command {
        Command::Input(BrowserInput::Key {
            state: ButtonState::Pressed,
            key: key.into(),
            physical_key: Physical::Code(Code::KeyA),
            location: BrowserKeyLocation::Standard,
            modifiers: BrowserModifiers::default(),
            repeat: false,
            composing: false,
        })
    }

    fn focus_field(client: &mut Client, pane: PaneId) {
        client.host_event(
            Event::TextInput {
                pane,
                caret: Some(wire::Rect {
                    x: 1,
                    y: 1,
                    width: 1,
                    height: 16,
                }),
                secure: false,
            },
            Vec::new(),
        );
    }

    fn hide_and_hibernate(client: &mut Client, index: usize) {
        client.cards[index].visible = false;
        client.command(index, Command::Hibernate);
        client.hibernate_deferred(Instant::now());
    }

    /// A pane on screen whose page has a text field focused.
    fn page_with_field() -> (Client, cagents_browser::transport::Channel, Receiver<()>) {
        let pane = PaneId(1);
        let (mut client, teardown) = test_client_with_card(pane, true);
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);
        focus_field(&mut client, pane);
        (client, peer, teardown)
    }

    #[test]
    fn a_page_typed_in_stays_open_until_another_document_replaces_it() {
        let (mut client, _peer, _teardown) = page_with_field();
        let pane = PaneId(1);
        client.command(0, key("a"));
        hide_and_hibernate(&mut client, 0);
        assert_eq!(client.cards[0].pane, Some(pane));

        // An anchor, or a route of the page's own script.
        client.host_event(
            Event::Address {
                pane,
                url: "https://example.test/#reply".into(),
            },
            Vec::new(),
        );
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[0].pane, Some(pane));

        client.host_event(
            Event::Document {
                pane,
                arrival: wire::Arrival::Other,
                unverified: false,
                posted: false,
            },
            Vec::new(),
        );
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[0].pane, None);
    }

    #[test]
    fn a_page_pasted_into_stays_open() {
        let (mut client, _peer, _teardown) = page_with_field();
        let pane = PaneId(1);
        client.host_event(
            Event::ClipboardRead {
                pane,
                id: 5,
                primary: false,
            },
            Vec::new(),
        );
        let id = *client.cards[0].requests.keys().next().unwrap();
        client.command(
            0,
            Command::ClipboardText {
                id,
                result: Ok("a long comment".into()),
            },
        );
        hide_and_hibernate(&mut client, 0);
        assert_eq!(client.cards[0].pane, Some(pane));
    }

    #[test]
    fn a_page_whose_keys_went_to_no_field_hibernates() {
        let (mut client, _peer, _teardown) = page_with_field();
        client.host_event(
            Event::TextInput {
                pane: PaneId(1),
                caret: None,
                secure: false,
            },
            Vec::new(),
        );
        client.command(0, key("j"));
        hide_and_hibernate(&mut client, 0);
        assert_eq!(client.cards[0].pane, None);
    }

    #[test]
    fn a_page_opens_anew_only_if_nobody_used_it() {
        let press = Command::Input(BrowserInput::MouseButton {
            state: ButtonState::Pressed,
            button: BrowserMouseButton::Left,
            point: DevicePoint { x: 1.0, y: 1.0 },
        });
        // What opening a window's menu, settings or another pane sends the page.
        let left = Command::Input(BrowserInput::Ime(ImeInput::Closed));
        let answer = |accept| Command::AnswerDialog {
            id: 1,
            accept,
            text: accept.then(|| "what they typed".to_owned()),
            silence: false,
        };
        for (input, expected) in [
            (key("a"), true),
            (key("Enter"), true),
            (press, true),
            (answer(true), true),
            (answer(false), false),
            (key("Control"), false),
            (left, false),
        ] {
            let (mut client, _peer, _teardown) = page_with_field();
            client.command(0, input);
            let (kept, left) = crossbeam_channel::unbounded();
            client.command(0, Command::OpenAnew { kept });
            assert_eq!(left.iter().count(), usize::from(expected));
            assert_eq!(client.cards[0].pane.is_some(), expected);

            // What answers a form they sent is theirs too, as is a page they
            // went back to, whose fields are filled again. Any other document
            // has nothing of theirs in it.
            for (arrival, posted, theirs) in [
                (wire::Arrival::Other, true, true),
                (wire::Arrival::History, false, true),
                (wire::Arrival::Other, false, false),
            ]
            .into_iter()
            .filter(|_| expected)
            {
                client.host_event(
                    Event::Document {
                        pane: PaneId(1),
                        arrival,
                        unverified: false,
                        posted,
                    },
                    Vec::new(),
                );
                let (kept, left) = crossbeam_channel::unbounded();
                client.command(0, Command::OpenAnew { kept });
                assert_eq!(left.iter().count(), usize::from(theirs));
                assert_eq!(client.cards[0].pane.is_some(), theirs);
            }
        }
    }

    #[test]
    fn only_so_many_typed_pages_stay_open_and_the_latest_do() {
        let (mut client, _peer, _teardown) = page_with_field();
        let mut teardowns = Vec::new();
        for id in 2..=MAX_TYPED_PAGES as u64 + 1 {
            let (card, teardown) = test_card(PaneId(id));
            client.cards.push(card);
            teardowns.push(teardown);
        }
        // The first pane is the one typed in last.
        let start = Instant::now();
        for (index, card) in client.cards.iter_mut().enumerate() {
            let after = if index == 0 { 60 } else { index as u64 };
            card.typed = Some(start + Duration::from_secs(after));
        }
        for index in 0..client.cards.len() {
            hide_and_hibernate(&mut client, index);
        }
        let closed: Vec<usize> = (0..client.cards.len())
            .filter(|&index| client.cards[index].pane.is_none())
            .collect();
        assert_eq!(closed, [1]);
    }

    #[test]
    fn a_kept_page_the_camera_crosses_still_counts() {
        let (mut client, _peer, _teardown) = page_with_field();
        client.command(0, key("a"));
        hide_and_hibernate(&mut client, 0);
        for presented in [true, false] {
            client.apply_coalesced(
                0,
                CoalescedCommands {
                    residency: Some(true),
                    presented: Some(presented),
                    ..CoalescedCommands::default()
                },
            );
        }
        assert!(client.cards[0].hibernation_deferred);
        assert_eq!(client.cards[0].pane, Some(PaneId(1)));
    }

    #[test]
    fn a_page_that_stayed_open_ends_the_windows_wait_when_it_is_shown_again() {
        let (mut client, _peer, _teardown) = page_with_field();
        client.command(0, key("a"));
        hide_and_hibernate(&mut client, 0);
        while client.cards[0].events.try_recv().is_ok() {}
        client.command(0, Command::Restore);
        assert!(matches!(
            client.cards[0].events.try_recv(),
            Ok(BrowserEvent::Ready { .. })
        ));
        assert!(!client.cards[0].hibernation_deferred);
    }

    #[test]
    fn a_page_stays_open_while_its_window_waits_for_a_card() {
        let (mut client, _peer, _teardown) = page_with_window();
        client.close_browser(1, false, DOWNLOAD_CLOSED);
        client.cards[0].parted = None;
        let page = PaneId(1);
        let waiting = PaneId::opened(2);
        let opened = wire::Opened {
            pane: waiting,
            window: true,
        };
        client.windows.opened(page, opened, false);
        let handle = client.windows.handle(waiting);
        client.hibernate(0);
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[0].pane, Some(page));
        drop(handle);
        client.close_abandoned_windows();
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[0].pane, None);
    }

    #[test]
    fn a_window_outlives_its_page_no_longer_than_any_pane() {
        let (mut client, _peer, _teardown) = page_with_window();
        client.hibernate(1);
        assert!(client.cards[1].pane.is_some());
        client.close_browser(0, false, DOWNLOAD_CLOSED);
        client.hibernate_deferred(Instant::now());
        assert_eq!(client.cards[1].pane, None);
    }

    #[test]
    fn a_page_that_closed_itself_does_not_open_again_as_a_dialog_uncovers_it() {
        let (mut client, _peer, _teardown) = page_with_window();
        client.host_event(
            Event::Closed {
                pane: PaneId::opened(1),
            },
            Vec::new(),
        );
        for presented in [true, false, true] {
            client.cards[1]
                .mailbox
                .update_coalesced(|state| state.presented = Some(presented))
                .unwrap();
            client.serve_cards();
            assert_eq!(client.cards[1].visible, presented);
        }
        assert!(client.cards[1].pane.is_none());
        // The fixture has no presenter, so opening one would have failed it.
        assert!(!client.cards[1].closed, "it tried to open a browser");
    }

    /// A PDF in the page's place leaves the pane on screen, and the host is told
    /// once the pane leaves it, though the page was hidden already.
    #[test]
    fn the_host_hears_whether_a_hidden_page_is_only_covered() {
        let (mut client, _teardown) = test_client_with_card(PaneId(1), true);
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);
        client.cards[0].presentation = true;
        for (residency, presented, said) in [
            (true, false, (true, true)),
            (false, false, (true, false)),
            (true, false, (true, true)),
            (true, true, (false, false)),
        ] {
            client.cards[0]
                .mailbox
                .update_coalesced(|state| {
                    state.residency = Some(residency);
                    state.presented = Some(presented);
                })
                .unwrap();
            client.serve_cards();
            client.flush();
            let hears: Vec<_> = std::iter::from_fn(|| peer.try_recv::<Request>().ok().flatten())
                .filter_map(|received| match received.message {
                    Request::SetHidden {
                        hidden, covered, ..
                    } => Some((hidden, covered)),
                    _ => None,
                })
                .collect();
            assert_eq!(hears, [said], "on screen {residency}, bare {presented}");
        }
    }

    #[test]
    fn a_window_whose_page_has_no_card_closes() {
        let (mut client, peer, _teardown) = page_with_window();
        let window = PaneId::opened(7);
        client.host_event(
            Event::Popup {
                pane: PaneId(99),
                url: None,
                background: false,
                opened: Some(wire::Opened {
                    pane: window,
                    window: true,
                }),
            },
            Vec::new(),
        );
        client.flush();
        let request: Request = peer.try_recv().unwrap().unwrap().message;
        assert!(matches!(request, Request::Close { pane } if pane == window));
        assert!(!client.windows.waits(window));
    }

    #[test]
    fn download_retry_handles_replaced_pane_started_ack_one_shot_reroute_hibernation_and_close() {
        let pane1 = PaneId(20);
        let (mut client, _teardown) = test_client_with_card(pane1, true);
        client.cards[0].visible = false;
        let (host, peer) = host::Host::fixture();
        client.host = Some(host);

        // Oversized URL is refused immediately instead of being dropped silently
        // by Host::flush on InvalidInput.
        let oversized = DownloadId::fixture(10);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: oversized,
            url: "a".repeat(wire::MAX_MESSAGE),
        });
        client.serve_downloads();
        let rejected = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(rejected.id, oversized);
        assert_eq!(rejected.update, DownloadUpdate::RetryUnavailable);
        assert!(client.pending_retries.is_empty());

        // Hibernation defers while a retry is in flight on an offscreen card,
        // and runs once the retry resolves as failed.
        let fifth = DownloadId::fixture(11);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: fifth,
            url: "https://example.test/hibernate.zip".into(),
        });
        client.serve_downloads();
        client.flush();
        let Request::StartDownload {
            retry: retry_hib, ..
        } = peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected StartDownload for hibernate test");
        };
        client.hibernate(0);
        assert_eq!(
            client.cards[0].pane,
            Some(pane1),
            "hibernate must defer while a retry is pending on the pane"
        );
        assert!(client.cards[0].hibernation_deferred);
        client.host_event(
            Event::DownloadRetry {
                pane: pane1,
                retry: retry_hib,
                started: false,
            },
            Vec::new(),
        );
        let hib_failed = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(hib_failed.id, fifth);
        assert_eq!(hib_failed.update, DownloadUpdate::RetryUnavailable);
        assert_eq!(
            client.cards[0].pane, None,
            "deferred hibernation must run once pending retries clear"
        );
        client.flush();
        let close_req: Request = peer.try_recv().unwrap().unwrap().message;
        assert!(matches!(close_req, Request::Close { pane } if pane == pane1));

        // Even if the old pane races a `started: true` after reopen replaced it,
        // the client must NOT delete the failed row; it reroutes once to the
        // replacement pane, and a second refusal terminates with RetryUnavailable.
        let pane2 = PaneId(21);
        let pane3 = PaneId(22);
        client.cards[0].pane = Some(pane2);
        client.cards[0].visible = true;
        let sixth = DownloadId::fixture(12);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: sixth,
            url: "https://example.test/race.zip".into(),
        });
        client.serve_downloads();
        client.flush();
        let Request::StartDownload {
            retry: retry_race, ..
        } = peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected StartDownload for race test");
        };
        client.cards[0].pane = Some(pane3);
        for entry in &mut client.pending_retries {
            if entry.pane == pane2 {
                entry.reroute_pane = Some(pane3);
            }
        }
        client.host_event(
            Event::DownloadRetry {
                pane: pane2,
                retry: retry_race,
                started: true,
            },
            Vec::new(),
        );
        client.flush();
        assert!(
            client.downloads_bridge.events().try_recv().is_err(),
            "stale started: true on replaced pane must reroute, not emit RetryStarted"
        );
        let Request::StartDownload {
            pane: rerouted_pane,
            retry: retry_race2,
            ..
        } = peer.try_recv().unwrap().unwrap().message
        else {
            panic!("expected rerouted StartDownload on pane3");
        };
        assert_eq!(rerouted_pane, pane3);
        // Second refusal ends the one-shot reroute with RetryUnavailable.
        client.host_event(
            Event::DownloadRetry {
                pane: pane3,
                retry: retry_race2,
                started: false,
            },
            Vec::new(),
        );
        let gave_up = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(gave_up.id, sixth);
        assert_eq!(gave_up.update, DownloadUpdate::RetryUnavailable);

        // Non-retired Closed/Terminated for a detached pane still resolves any
        // stranded PendingRetry rather than leaving the row stuck.
        let seventh = DownloadId::fixture(13);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: seventh,
            url: "https://example.test/detached.zip".into(),
        });
        client.serve_downloads();
        client.cards[0].pane = None;
        client.host_event(Event::Closed { pane: pane3 }, Vec::new());
        let detached_lost = client.downloads_bridge.events().try_recv().unwrap();
        assert_eq!(detached_lost.id, seventh);
        assert_eq!(detached_lost.update, DownloadUpdate::RetryUnavailable);
        assert!(client.pending_retries.is_empty());

        // cancel_all_downloads clears pending retries without panicking.
        let pane4 = PaneId(23);
        client.cards[0].pane = Some(pane4);
        client.downloads_bridge.send(DownloadCommand::Retry {
            id: DownloadId::fixture(14),
            url: "https://example.test/cancel.zip".into(),
        });
        client.serve_downloads();
        assert_eq!(client.pending_retries.len(), 1);
        client.cancel_all_downloads();
        assert!(client.pending_retries.is_empty());
    }
}
