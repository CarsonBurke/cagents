//! The panes and their browsers, owned by CEF's message loop thread.
//!
//! CEF calls back into this module synchronously from some of the calls it
//! makes, such as `was_resized` asking for the view's size, so no borrow of
//! the state is held across a call into CEF.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    os::fd::OwnedFd,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_browser::{
    agent::{self, Due, Profile, Releases, navigation_allowed, page_origin},
    blitter_state::{BlitterRecovery, ReopenAction},
    certificates::{Exceptions, Place},
    clients::{ClientId, Left},
    clipboard::{self, PRESS_FOCUSES},
    drag::{self, Drag},
    frames::{Frames, POOL_BUFFERS, Pixels},
    keys::{self, KeyKind},
    protocol::{self as wire, Event, MenuCommand, MouseButton, PaneId, Pointer, Request, Touch},
    touch::{Finger, Fingers, Heard},
    transport, zoom,
};
use cagents_ids::BrowserId;
use cagents_os::browser_devtools::Notice;
use cef::*;

use crate::{client, links, shm, vk};
use moving::Apart;

mod moving;

pub use crate::links::send;

/// The CEF and Chromium versions, for the UI's diagnostics. The executable
/// links exactly the distribution these headers came from.
/// Whether this host's pages run in Chromium's sandbox, as `main` decided
/// before CEF started.
static SANDBOX: OnceLock<wire::Sandbox> = OnceLock::new();

/// Records whether the pages run sandboxed, for [`Event::Ready`] to say.
pub fn set_sandbox(sandbox: wire::Sandbox) {
    let _ = SANDBOX.set(sandbox);
}

/// As [`set_sandbox`] recorded it. Only the first window is asked to tell the
/// person.
fn sandbox() -> wire::Sandbox {
    static TOLD: AtomicBool = AtomicBool::new(false);
    match SANDBOX.get().copied().unwrap_or_default() {
        wire::Sandbox::Off { why, notify: true } => wire::Sandbox::Off {
            why,
            notify: !TOLD.swap(true, Ordering::Relaxed),
        },
        sandbox => sandbox,
    }
}

pub fn engine_version() -> String {
    let version = sys::CEF_VERSION
        .strip_suffix(b"\0")
        .unwrap_or(sys::CEF_VERSION);
    format!("CEF {}", String::from_utf8_lossy(version))
}

struct Pane {
    browser: Option<Browser>,
    size: wire::Size,
    scale: f32,
    /// Its window shows it.
    shown: bool,
    /// Its window has it on screen behind something of its own.
    covered: bool,
    /// It runs as hidden: not shown, and no agent drives it.
    hidden: bool,
    focused: bool,
    /// A navigation asked for before the browser existed.
    pending_url: Option<String>,
    /// Where to scroll the page it opened on once that commits, unless the
    /// UI moves it elsewhere first.
    restore_scroll: Option<wire::Scroll>,
    /// Where its document was last scrolled to.
    scroll: Option<wire::Scroll>,
    /// What was said of its document, if that is a PDF the pane can't show.
    pdf: Option<Event>,
    closing: bool,
    /// Retired from its UI card while active downloads finish; hidden, muted,
    /// navigated to `about:blank`, and closed automatically once its last
    /// active download ends or is cancelled (#8120).
    retiring: bool,
    frames: Frames,
    /// Chromium draws its frames in software and the host shares them in
    /// memory, in `buffers`; otherwise the GPU draws them and the host
    /// copies them into `targets`.
    software: bool,
    targets: Vec<vk::Target>,
    buffers: Vec<shm::Buffer>,
    /// A GPU frame arrived for it.
    painted: bool,
    /// The latest check that one did: see [`watch_frames`].
    frames_check: u64,
    /// Its main frame committed a document, after which a GPU frame is due.
    /// Until then the browser's list holds at most Chromium's initial empty
    /// entry, which the next commit replaces, so it isn't reported as
    /// history.
    committed: bool,
    /// Its main frame finished loading, after which one is due soon.
    loaded: bool,
    /// It is loading, and the title its page wrote, as last reported.
    loading: bool,
    title: Option<String>,
    /// Its frames can't be shown; the UI was told once, with
    /// [`Event::Terminated`] or [`Event::SoftwareNeeded`].
    stopped: bool,
    /// Frame copies that failed in a row.
    copy_failures: u8,
    /// Waiting for a replacement Vulkan blitter to open after GPU loss; repainted
    /// once recovery succeeds.
    waiting_for_gpu: bool,
    input: Input,
    popup: Popup,
    /// The pointer shape last reported; none before the first, which is
    /// always sent.
    cursor: Option<wire::Cursor>,
    /// What the UI was last told of the focused text field: its caret and
    /// whether it takes a password.
    text_input: Option<(wire::Rect, bool)>,
    /// Pastes waiting for the system clipboard, by request.
    pastes: HashMap<u64, PendingPaste>,
    /// The page's read of the clipboard waiting for the person's answer.
    read: Option<PendingRead>,
    /// Input since a paste began, which waits for its text.
    held: Option<Held>,
    /// When each paste key not yet followed by a paste was pressed. A
    /// renderer pastes only after one.
    paste_keys: VecDeque<Instant>,
    /// When the person's middle click ended, until a paste follows.
    middle_click: Option<Instant>,
    /// When the person last pressed a button or key in the pane. A click
    /// reaches the page before the UI says the pane has focus.
    last_press: Option<Instant>,
    /// When the person last pressed a key, or pressed or let go of the left
    /// button, which select text.
    last_select: Option<Instant>,
    /// When the person last pressed a button, or a key other than a
    /// modifier or clipboard key, which may have moved the page's focus.
    last_focus_input: Option<Instant>,
    /// When the page last started a download, when the person last asked for
    /// one from the UI, and explicit retry URLs requested recently: see
    /// [`download_unasked`].
    last_download: Option<Instant>,
    download_asked: Option<Instant>,
    pending_asked_downloads: VecDeque<(String, Instant)>,
    /// The address the person had the pane load, until the pane arrives
    /// somewhere, a download answers it, or they go elsewhere or stop: a
    /// download at it is theirs, not a page's.
    asked_address: Option<String>,
    /// Files from outside the pane are being dragged over the page.
    files_over: bool,
    /// Files let go of over the page, which it is hearing of first: where,
    /// and how many more moves it hears there.
    dropping: Option<(MouseEvent, u8)>,
    /// The person dropped files on the page and hasn't pressed anything since.
    files_dropped: bool,
    /// Download retries requested before CEF created `browser`, drained in
    /// [`created`] (or refused on close/retire/failure).
    pending_downloads: Vec<(u64, String)>,
    /// The text field each frame reports focused, by frame identifier.
    fields: HashMap<String, Field>,
    /// The frame whose field has the page's focus.
    field_frame: Option<String>,
    /// The frames running the clipboard script, by identifier. Those that
    /// run no scripts have their copies and pastes done here instead.
    guarded: HashSet<String>,
    /// The agent profile it runs in; `None` for the person's.
    profile: Option<Profile>,
    /// An agent drives it: see [`Request::SetDriven`].
    driven: bool,
    /// The agent's pane it is to the daemon: see [`Request::Open`].
    id: Option<BrowserId>,
    /// Its DevTools target, once known.
    target: Option<String>,
    /// An agent's DevTools connection has a session on it. While one has and
    /// the pane is driven, a page's `alert`, `confirm`, `prompt` or
    /// `beforeunload` waits, with nothing shown, for the agent to answer it
    /// with `Page.handleJavaScriptDialog`. One still waiting when the agent
    /// goes or the person takes over is dismissed, as it is in a pane no agent
    /// is connected to: a `beforeunload` lets the page go and the others
    /// answer as cancelled.
    connected: bool,
    /// The page's JavaScript dialog waiting for the agent or the person to
    /// answer it.
    dialog: Option<HeldDialog>,
    /// The server of the person's page, if they let its certificate stand.
    stands_at: Option<Place>,
    /// Chromium no longer takes it: see [`tell_cut_off`].
    cut_off: bool,
    /// The dialogs its other frames asked while the person has `dialog`, in
    /// order: see [`next_dialog`].
    waiting: VecDeque<Question>,
    /// The person went elsewhere while the page waited on a dialog, so it
    /// asks nothing more until then, or until its next document, or until
    /// they stop, stay or use it again.
    leaving: Option<Instant>,
    /// The person has been asked by the page's document before.
    asked: bool,
    /// They want no more of its dialogs.
    silenced: bool,
    /// Where servers asked who the person is, and were refused, latest last.
    /// Anything a page loads can be among them: see [`challenged`].
    challenges: VecDeque<String>,
    /// What they sign in with, until the server that asked asks again.
    signing_in: Option<SignIn>,
    /// The address that was given an answer, until its page opens.
    tried: Option<String>,
    /// The origin they signed in to by HTTP's own means, while its pages
    /// show: see [`sign_in`].
    signed_in: Option<String>,
    /// Keeps the observer that hears which DevTools target the pane is,
    /// until it has.
    devtools: Option<Registration>,
    /// A fresh load waiting for its origin's service workers to be
    /// forgotten: see [`crate::devtools::forget_workers`].
    forgetting: Option<crate::devtools::Forgetting>,
    /// Keeps the observer that has the frames and workers of an agent's
    /// pane load past service workers while the person has it: see
    /// [`crate::devtools::guard_workers`].
    workers: Option<Registration>,
    /// The drag under way in it, from a press of the person's.
    drag: Option<Dragging>,
    /// The text selected where it has focus, as Chromium reports it: for
    /// Chromium's PDF viewer, whose selection no frame's script can read.
    selection: Option<String>,
    /// The person made that selection, and it isn't the desktop's primary
    /// selection yet.
    selection_new: bool,
    /// A drag was let go of by Escape while the button that began it is
    /// still down: until that button is released,
    /// the page hears no more of the pointer than it would at a drag's end.
    let_go: bool,
    /// The context menu the UI shows for it, until the person chooses from
    /// it, a newer one replaces it or its frame or page has a new document.
    menu: Option<Menu>,
    /// The page that opened it, until CEF has created its browser.
    opening: Option<Opening>,
    /// While its page is searched, the match last found and how many there
    /// are.
    found: Option<(u32, u32)>,
    /// How large its page shows, as last reported; none before the first
    /// report, as the UI may hold what an earlier pane of its card said.
    zoom: Option<u32>,
}

/// A window a page opened, whose browser CEF is creating.
struct Opening {
    opener: PaneId,
    /// CEF's number for it among its opener's.
    popup: i32,
    url: Option<String>,
    window: bool,
    background: bool,
}

impl Pane {
    /// Whether what is held down may still change the selection: a drag, or
    /// Shift, with which keys and clicks grow it.
    fn selecting(&self) -> bool {
        self.input.buttons.contains(&MouseButton::Left) || self.input.modifiers.shift
    }

    /// What an agent selects isn't the person's selection, nor is what a page
    /// selects unless they had just used what selects text: Chromium doesn't
    /// say who made it.
    fn selected(&mut self, text: Option<String>) {
        let recent = self
            .last_select
            .is_some_and(|input| input.elapsed() < PRESS_FOCUSES);
        self.selection_new =
            text.is_some() && !self.driven && !self.in_password() && (self.selecting() || recent);
        self.selection = text;
    }

    fn in_password(&self) -> bool {
        self.input.field.as_ref().is_some_and(|field| field.secure)
    }

    /// The selection the person made and has finished making, once.
    fn finished_selection(&mut self) -> Option<String> {
        if self.selecting() || !std::mem::take(&mut self.selection_new) {
            return None;
        }
        // The field is reported apart from its selection, perhaps after it.
        if self.driven || self.in_password() {
            return None;
        }
        self.selection.clone()
    }

    /// The person's pane, shown and drawn on the GPU, whose browser CEF has
    /// yet to create.
    fn new(size: wire::Size, scale: f32) -> Self {
        Self {
            browser: None,
            size,
            scale,
            shown: true,
            covered: false,
            hidden: false,
            focused: false,
            pending_url: None,
            restore_scroll: None,
            scroll: None,
            pdf: None,
            closing: false,
            retiring: false,
            frames: Frames::default(),
            software: false,
            targets: Vec::new(),
            buffers: Vec::new(),
            painted: false,
            frames_check: 0,
            committed: false,
            loaded: false,
            loading: false,
            title: None,
            stopped: false,
            copy_failures: 0,
            waiting_for_gpu: false,
            input: Input::default(),
            popup: Popup::default(),
            cursor: None,
            text_input: None,
            pastes: HashMap::new(),
            read: None,
            held: None,
            paste_keys: VecDeque::new(),
            middle_click: None,
            last_press: None,
            last_select: None,
            last_focus_input: None,
            last_download: None,
            download_asked: None,
            asked_address: None,
            files_over: false,
            dropping: None,
            files_dropped: false,
            pending_asked_downloads: VecDeque::new(),
            pending_downloads: Vec::new(),
            fields: HashMap::new(),
            field_frame: None,
            guarded: HashSet::new(),
            profile: None,
            driven: false,
            id: None,
            target: None,
            connected: false,
            dialog: None,
            stands_at: None,
            cut_off: false,
            challenges: VecDeque::new(),
            signing_in: None,
            tried: None,
            signed_in: None,
            waiting: VecDeque::new(),
            leaving: None,
            asked: false,
            silenced: false,
            devtools: None,
            forgetting: None,
            workers: None,
            drag: None,
            selection: None,
            selection_new: false,
            let_go: false,
            menu: None,
            opening: None,
            found: None,
            zoom: None,
        }
    }
}

/// A drag in a pane, which the host plays back into that pane's browser
/// only: see [`cagents_browser::drag`].
struct Dragging {
    drag: Drag,
    /// What its page put in it, which only the drag's own browser is given.
    data: DragData,
    /// The pointer shape the page last asked for, which shows again once the
    /// drag ends. The drag's own shows meanwhile.
    page_cursor: Option<wire::Cursor>,
}

/// A context menu the UI shows for a pane: which [`Event::ContextMenu`]
/// asked for it, and the frame its commands act in.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Menu {
    id: u64,
    frame: String,
}

/// What the person signs in with, at an address without a fragment.
struct SignIn {
    url: String,
    name: wire::Secret,
    password: wire::Secret,
}

/// The most addresses kept in [`Pane::challenges`].
const MAX_CHALLENGES: usize = 64;

/// A page's JavaScript dialog that waits for the person, whom the UI asks,
/// or, with nothing shown, for the agent's `Page.handleJavaScriptDialog`.
/// CEF hears an agent's answer itself and then resets the dialog state,
/// which lets this go.
struct HeldDialog {
    question: Question,
    /// The UI shows it under this number.
    shown: Option<u64>,
}

/// Who a question's answer goes to.
#[derive(Clone)]
enum Reply {
    /// The page's script.
    Script(JsdialogCallback),
    /// The navigation that waits on its server's certificate.
    Certificate {
        callback: Callback,
        place: Place,
        certificate: Vec<u8>,
    },
    /// The page at this address, which the server refused to open to someone
    /// it doesn't know. Nothing waits: signed in, it is loaded again.
    SignIn(String),
}

impl Reply {
    fn give(self, accept: bool, text: Option<&CefString>) {
        match self {
            Self::Script(callback) => callback.cont(accept.into(), text),
            // Answered by `sign_in`. Refused, the server's page stays.
            Self::SignIn(_) => {}
            Self::Certificate { callback, .. } if !accept => callback.cancel(),
            Self::Certificate {
                callback,
                place,
                certificate,
            } => {
                let_stand(place, certificate, &callback);
            }
        }
    }
}

/// A JavaScript dialog a page asks for, or a question about the page.
struct Question {
    reply: Reply,
    /// A prompt's holds the text it offers whole, however much of it the UI
    /// is shown.
    kind: wire::DialogKind,
    origin: Option<String>,
    embedder: Option<String>,
    message: String,
    /// Whether the page had asked before, once the UI has shown it.
    again: Option<bool>,
}

impl Question {
    /// It asks whether to leave the page, which letting go of it allows.
    fn unload(&self) -> bool {
        matches!(self.kind, wire::DialogKind::Leave { .. })
    }

    /// The browser asks it, not the page, which can't be told to stop.
    fn browsers(&self) -> bool {
        self.unload() || self.certificate() || matches!(self.reply, Reply::SignIn(_))
    }

    /// A navigation waits on it for its server's certificate.
    fn certificate(&self) -> bool {
        matches!(self.reply, Reply::Certificate { .. })
    }
}

/// Input held while a paste finishes: the paste's text arrives from the
/// system clipboard after a round trip, and keys typed meanwhile, such as
/// Enter to send what was pasted, belong after it. Clicks wait too, so a
/// click can't move the caret or focus before the paste and the keys land.
struct Held {
    keys: Vec<Request>,
    /// The hold's last extension: a release posted for an earlier one is
    /// stale.
    generation: u64,
    /// Until when it waits for the page's focus to settle, which a paste
    /// finishing meanwhile doesn't cut short.
    settles: Option<Instant>,
}

/// How long keys wait for the page to start pasting after the paste key,
/// and then for the paste to finish. A page that cancels the key starts
/// no paste, and its keys wait only the first.
const PASTE_START_WAIT_MS: i64 = 250;
const PASTE_FINISH_WAIT_MS: i64 = 1000;

/// How long after a paste key a renderer may start a paste.
const PASTE_KEY_VALID: Duration = Duration::from_secs(2);

/// How long the page takes to say which frame a key or click focused. A
/// clipboard key waits that long after one, so it is done for the frame
/// that has the focus rather than for the one that had it. This is a
/// time, not a confirmation: a renderer slower than this to report the
/// focus, or a page's script moving it without a key or click, leaves the
/// key decided by the focus the browser last heard of.
const FOCUS_SETTLES_MS: i64 = 150;
const FOCUS_SETTLES: Duration = Duration::from_millis(FOCUS_SETTLES_MS as u64);

/// A paste a frame started, which its renderer finishes with the text, or,
/// without a token, one done here for a frame without the clipboard script.
struct PendingPaste {
    frame: String,
    token: Option<i32>,
}

/// A frame's `navigator.clipboard` read, which the UI asks the person
/// about: request `id`, which the frame's renderer answers as `token`, from
/// a frame at `origin`.
struct PendingRead {
    id: u64,
    frame: String,
    token: i32,
    origin: String,
}

/// The text field that has a page's focus.
#[derive(Clone, Debug)]
pub struct Field {
    /// It takes a password.
    pub secure: bool,
    /// Where it is in the view, in physical pixels, when the page's own
    /// frame holds it: a subframe's are its own.
    pub bounds: Option<Rect>,
}

/// What the host keeps of a pane's input to complete each event: CEF wants
/// the held buttons and modifiers with every one, and a click count.
#[derive(Default)]
struct Input {
    modifiers: wire::Modifiers,
    buttons: Vec<MouseButton>,
    /// The fingers on the pane now.
    fingers: Fingers,
    click: Option<Click>,
    /// Where the pointer last went down, in DIPs: about where a text field's
    /// caret is, until the page says.
    pressed_at: Option<(f32, f32)>,
    /// The text field that has the page's focus, with its bounds in DIPs.
    field: Option<Field>,
    /// The caret's place, in DIPs, from the last composition.
    caret: Option<Rect>,
    composing: bool,
    /// The input method emptied its preedit: the composition ends without
    /// text unless a commit follows.
    emptied: bool,
}

impl Input {
    /// Forgets the held buttons and modifiers: their releases go elsewhere
    /// once the pane loses focus or is hidden.
    fn forget_held(&mut self) {
        self.modifiers = wire::Modifiers::default();
        self.buttons.clear();
        self.click = None;
    }
}

/// The last press, which the next one may continue as a double click.
#[derive(Clone, Copy)]
struct Click {
    button: MouseButton,
    at: Instant,
    x: f32,
    y: f32,
    count: i32,
}

/// How soon, and how near in DIPs, a press must follow the last to count as
/// the same click sequence, as GTK's defaults have it.
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(400);
const DOUBLE_CLICK_DISTANCE: f32 = 5.0;

/// A popup widget, such as a select's list, which CEF paints apart from the
/// view and the host copies over it.
#[derive(Default)]
struct Popup {
    shown: bool,
    /// Where CEF placed it, in DIPs.
    requested: Option<Rect>,
    /// Where it is in the view, in DIPs, moved to fit inside it.
    rect: Option<Rect>,
    /// How far it was moved to fit: input over it goes back by as much.
    shift: (i32, i32),
    /// Its last frame, on the GPU.
    image: Option<vk::Target>,
    /// Its last frame, in memory, for a pane drawn in software.
    pixels: Option<shm::Image>,
}

#[derive(Default)]
struct Host {
    display: Option<wire::Display>,
    /// Opened with the first request, unless every frame is drawn in
    /// software. Dropped after `VK_ERROR_DEVICE_LOST` once all of its targets
    /// are freed, and reopened lazily on the next paint or retry tick.
    blitter: Option<vk::Blitter>,
    /// Backoff and flap guard for reopening `blitter` after GPU loss.
    blitter_recovery: BlitterRecovery,
    /// Whether a delayed `reopen_blitter_task` is already queued on the UI thread.
    reopen_posted: bool,
    /// Why every pane's frames are drawn in software, if they are: the
    /// GPU path is unavailable, or [`wire::FRAMES_ENV`] asks for this.
    software: Option<String>,
    /// A GPU frame arrived for some pane, so Chromium's GPU process makes
    /// them.
    accelerated: bool,
    panes: HashMap<PaneId, Pane>,
    /// The panes that wait for an agent's page another window has.
    apart: HashMap<PaneId, Apart>,
    /// Each agent profile's request context, created with its first pane and
    /// kept until [`Releases::GRACE_MS`] after the UI releases the profile,
    /// so the lineage's later panes, and a pane retried after a crash, share
    /// its cookies and storage. A hibernated pane holds no browser, so the
    /// UI releases its profile once no other pane runs in it, and a pane
    /// woken after the grace starts signed out. See [`crate::profiles`].
    contexts: HashMap<Profile, RequestContext>,
    /// The profiles the UI released, which go once their grace ends.
    releases: Releases,
    /// The pane whose DevTools target the daemon knows each agent's pane by. Two
    /// windows may each have a page for one: the agent keeps the first, until
    /// that goes.
    targets: HashMap<BrowserId, PaneId>,
    /// The agents' panes an agent is connected to, as the daemon last said.
    connected: HashSet<BrowserId>,
    /// The last id given a paste the UI answers.
    last_request: u64,
    /// The last window closed its end: close every browser, then quit the
    /// loop.
    quitting: bool,
    /// How frames are drawn was decided, or is being checked, for the first
    /// window's compositor.
    frames_chosen: bool,
    /// The windows on another compositor than that: theirs are drawn in
    /// software.
    frames_apart: HashSet<ClientId>,
    /// Checking, before any pane opens, whether GPU frames work here.
    check: Option<FrameCheck>,
    /// The browser that checks GPU frames, until it has closed.
    checker: Option<Checker>,
}

/// While the host checks, before any pane opens, whether GPU frames work
/// here: Chromium draws a frame of a blank page on the GPU, the host copies
/// it as it would a pane's, and the compositor imports the copy. The UI's
/// requests wait meanwhile, so each pane opens with the frames that work,
/// rather than reopening once its GPU frames have failed (issue #8089).
#[derive(Default)]
struct FrameCheck {
    /// The windows' requests since the check began, handled once it ends.
    held: Vec<(ClientId, Request)>,
    /// The checking page loaded.
    loaded: bool,
    /// The copy of Chromium's frame a window was asked to import.
    target: Option<vk::Target>,
    /// Its size.
    size: wire::Size,
    /// The window asked.
    asked: Option<ClientId>,
}

enum Checker {
    Creating,
    Created(Browser),
}

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

/// Runs a request of `client`'s, or the end of its requests, on the message
/// loop.
pub fn post(client: ClientId, request: Option<Request>) {
    let mut task = client::task(client, request);
    post_task(ThreadId::UI, Some(&mut task));
}

/// Releases what the panes hold once the loop has stopped.
pub fn stop() {
    clear_exceptions_on_stop();
    // Released outside the borrow: a held dialog's callback calls back into
    // its handler.
    let dialogs: Vec<_> = with_host(|host| {
        host.panes
            .values_mut()
            .map(|pane| (pane.dialog.take(), std::mem::take(&mut pane.waiting)))
            .collect()
    });
    drop(dialogs);
    crate::downloads::stop();
    crate::pdf_fetch::stop();
    HOST.with(|host| {
        let mut host = host.borrow_mut();
        let panes: Vec<_> = host.panes.drain().collect();
        for (_, mut pane) in panes {
            release_targets(&mut host, &mut pane);
        }
        if let Some(check) = host.check.take()
            && let (Some(target), Some(blitter)) = (check.target, host.blitter.as_mut())
        {
            blitter.destroy_target(target);
        }
        host.checker = None;
        host.blitter = None;
        // CEF must not outlive a context reference into its shutdown.
        host.contexts.clear();
        host.releases = Releases::default();
    });
}

fn with_host<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    HOST.with(|host| f(&mut host.borrow_mut()))
}

pub fn browser_host(pane: PaneId) -> Option<BrowserHost> {
    with_host(|host| host.panes.get(&pane)?.browser.as_ref()?.host())
}

/// The [`RequestContext`] of an agent pane, or `None` for the person's panes
/// or a closed pane.
pub fn agent_request_context(pane: PaneId) -> Option<RequestContext> {
    with_host(|host| {
        let profile = host.panes.get(&pane)?.profile.as_ref()?;
        host.contexts.get(profile).cloned()
    })
}

pub fn browser(pane: PaneId) -> Option<Browser> {
    with_host(|host| host.panes.get(&pane)?.browser.clone())
}

/// Notes whether `pane`'s window has it on screen behind something of its own.
fn set_covered(pane: PaneId, covered: bool) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.covered = covered;
        }
    });
}

/// The window that has the oldest of the person's pages, if one has any.
pub fn persons_window() -> Option<ClientId> {
    let mut pages: Vec<_> = with_host(|host| {
        let persons = host
            .panes
            .iter()
            .filter(|(_, state)| state.profile.is_none() && !state.closing && !state.retiring);
        persons.map(|(pane, _)| *pane).collect()
    });
    pages.sort_unstable();
    pages.into_iter().find_map(links::client_of)
}

/// Whether `pane` has been retired from its UI card while its downloads finish.
pub fn is_retiring(pane: PaneId) -> bool {
    with_host(|host| host.panes.get(&pane).is_some_and(|state| state.retiring))
}

/// Handles one of `client`'s requests, which names panes as that window does,
/// on the message loop. `None` is the window closing its end.
pub fn received(client: ClientId, request: Option<Request>) {
    match request {
        Some(request) => {
            if let Some(request) = links::received(client, request) {
                handle(client, request);
            }
        }
        None => left(client),
    }
}

/// `client` closed its end: its panes close, and nobody else's. The host ends
/// with the last window.
fn left(client: ClientId) {
    moving::leaving(client);
    let Some(Left { panes, profiles }) = links::leave(client) else {
        return;
    };
    crate::devtools::left(client);
    crate::import::left(client);
    if end_if_idle() {
        return;
    }
    let asked = with_host(|host| {
        host.frames_apart.remove(&client);
        let Some(check) = &mut host.check else {
            return false;
        };
        check.held.retain(|(from, _)| *from != client);
        check.asked.take_if(|asked| *asked == client).is_some()
    });
    if asked {
        ask_to_check();
    }
    for pane in panes {
        close(pane);
    }
    for profile in &profiles {
        release_profile(profile);
    }
}

/// Ends the host if no window has the browser or is about to, taking no more.
/// Whether it did.
fn end_if_idle() -> bool {
    if !links::close_if_idle() {
        return false;
    }
    // A window may be waiting for the profile.
    crate::end_if(crate::END_TIMEOUT, || true);
    quit();
    true
}

/// Handles one of `client`'s requests, which names panes by the host's
/// numbers.
fn handle(client: ClientId, request: Request) {
    let Some(request) = hold_while_checking(client, request) else {
        return;
    };
    let Some(request) = moving::received(request) else {
        return;
    };
    let Some(request) = hold_during_paste(request) else {
        return;
    };
    // A retired pane exists solely to keep its active CEF downloads alive;
    // ignore late UI, navigation, input, or PDF requests for it.
    match &request {
        Request::Navigate { pane, .. }
        | Request::Back { pane }
        | Request::Forward { pane }
        | Request::Reload { pane, .. }
        | Request::Stop { pane }
        | Request::Find { pane, .. }
        | Request::StopFinding { pane }
        | Request::Zoom { pane, .. }
        | Request::Resize { pane, .. }
        | Request::SetHidden { pane, .. }
        | Request::SetFocus { pane, .. }
        | Request::Pointer { pane, .. }
        | Request::Touch { pane, .. }
        | Request::DragFiles { pane, .. }
        | Request::DropFiles { pane, .. }
        | Request::Wheel { pane, .. }
        | Request::Key { pane, .. }
        | Request::Ime { pane, .. }
        | Request::Paste { pane, .. }
        | Request::ContextMenu { pane, .. }
        | Request::AnswerDialog { pane, .. }
        | Request::SignIn { pane, .. }
        | Request::SetDriven { pane, .. }
        | Request::FetchPdf { pane, .. }
        | Request::CancelPdfFetch { pane, .. }
            if is_retiring(*pane) =>
        {
            return;
        }
        _ => {}
    }
    // Input meant for a page that waits on the person's answer would reach it
    // all at once after. What ends an earlier press still goes.
    if let Request::Pointer {
        pane,
        action: Pointer::Press { .. },
        ..
    }
    | Request::Touch {
        pane,
        action: Touch::Press,
        ..
    }
    | Request::DragFiles { pane, at: Some(_) }
    | Request::DropFiles { pane, .. }
    | Request::Wheel { pane, .. }
    | Request::Key {
        pane,
        pressed: true,
        ..
    }
    | Request::Ime { pane, .. } = &request
        && asks_person(*pane)
    {
        return;
    }
    // Someone who goes on using the page isn't leaving it.
    if let Request::Pointer {
        pane,
        action: Pointer::Press { .. },
        ..
    }
    | Request::Touch {
        pane,
        action: Touch::Press,
        ..
    }
    | Request::DropFiles { pane, .. }
    | Request::Key {
        pane,
        pressed: true,
        ..
    } = &request
    {
        with_host(|host| {
            if let Some(state) = host.panes.get_mut(pane) {
                state.leaving = None;
                state.files_dropped = false;
            }
        });
    }
    // Chromium loads nothing in a page that waits on its dialog, so going
    // elsewhere refuses it. The question before leaving asks about just that.
    if let Request::Navigate { pane, .. }
    | Request::Back { pane }
    | Request::Forward { pane }
    | Request::Reload { pane, .. } = &request
    {
        refuse_dialog(*pane);
    }
    // An input method empties its preedit just before it commits; anything
    // else after the empty preedit ends the composition without text.
    match &request {
        Request::Ime {
            ime: wire::Ime::Commit { .. } | wire::Ime::Preedit { .. },
            ..
        } => {}
        Request::Pointer { pane, .. }
        | Request::Touch { pane, .. }
        | Request::Wheel { pane, .. }
        | Request::Key { pane, .. }
        | Request::Ime { pane, .. }
        | Request::SetFocus { pane, .. }
        | Request::SetHidden { pane, .. } => end_emptied_composition(*pane),
        _ => {}
    }
    // The page the pane opened on is the only one its saved offset is for,
    // and only the latest navigation can be answered by a download.
    if let Request::Navigate { pane, .. }
    | Request::Back { pane }
    | Request::Forward { pane }
    | Request::Reload { pane, .. }
    | Request::Stop { pane } = &request
    {
        with_host(|host| {
            if let Some(state) = host.panes.get_mut(pane) {
                state.restore_scroll = None;
                if matches!(request, Request::Stop { .. }) {
                    state.leaving = None;
                }
                state.asked_address = match &request {
                    Request::Navigate { url, .. } => Some(url.clone()),
                    _ => None,
                };
            }
        });
    }
    match request {
        Request::Hello {
            protocol,
            display,
            relays,
        } => {
            let serves = protocol == wire::PROTOCOL_VERSION;
            if !links::greeted(client, serves) {
                return;
            }
            // Every version answers Hello with Ready, so a window can tell
            // which protocol this host speaks. One it can't serve waits for it
            // to end, and is told so by its socket closing.
            let (frames, check) = if serves {
                frames_for(client, display)
            } else {
                (None, false)
            };
            links::tell(
                client,
                Event::Ready {
                    protocol: wire::PROTOCOL_VERSION,
                    engine: engine_version(),
                    // As little as can be, for any version to read.
                    sandbox: if serves { sandbox() } else { wire::Sandbox::On },
                    frames,
                },
                Vec::new(),
            );
            if !serves {
                end_if_idle();
                return;
            }
            if relays {
                crate::devtools::joined(client);
            }
            if check {
                check_frames_here();
            } else {
                // The window asked before may have left.
                ask_to_check();
            }
        }
        Request::Open {
            pane,
            url,
            size,
            scale,
            hidden,
            covered,
            focused,
            profile,
            browser,
            driven,
            software,
            scroll,
        } => {
            match &profile {
                Some(profile) => links::hold(client, profile),
                // The person's: the window where their first page opens makes
                // the offer.
                None => crate::import::offer(client),
            }
            let software = software || with_host(|host| host.frames_apart.contains(&client));
            let (profile, url) = match (profile, browser) {
                (Some(profile), Some(id)) => {
                    let apart = Apart {
                        id,
                        profile,
                        url,
                        size,
                        scale,
                        shown: !hidden,
                        covered,
                        focused,
                        driven,
                        software,
                    };
                    match moving::join(pane, apart) {
                        Ok(()) => return,
                        Err(Apart { profile, url, .. }) => (Some(profile), url),
                    }
                }
                (profile, _) => (profile, url),
            };
            open(
                pane, url, size, scale, !hidden, focused, profile, browser, driven, software,
                scroll,
            );
            set_covered(pane, covered);
        }
        Request::Navigate { pane, url, fresh } => {
            let frame = browser(pane).and_then(|browser| browser.main_frame());
            // The address bar's navigation is no gesture CEF sees, so its
            // refusal is said here, where the person asked for it.
            let agents = with_host(|host| {
                host.panes
                    .get(&pane)
                    .is_some_and(|pane| pane.profile.is_some())
            });
            let current = frame
                .as_ref()
                .map(|frame| CefString::from(&frame.url()).to_string());
            if agents && !navigation_allowed(&url, true, current.as_deref()) {
                send(
                    Event::Refused {
                        pane,
                        scheme: wire::scheme(&url),
                        popup: false,
                    },
                    Vec::new(),
                );
                return;
            }
            match frame {
                Some(frame) if fresh => {
                    let leaving = page_origin(&CefString::from(&frame.url()).to_string());
                    let origins = leaving.into_iter().chain(page_origin(&url));
                    crate::devtools::forget_workers(
                        pane,
                        origins,
                        crate::devtools::Then::Load(url),
                    );
                }
                Some(frame) => frame.load_url(Some(&CefString::from(url.as_str()))),
                None => with_host(|host| {
                    if let Some(state) = host.panes.get_mut(&pane) {
                        state.pending_url = Some(url);
                    }
                }),
            }
        }
        Request::ImportCookies { job } => crate::import::start(client, job),
        Request::CancelImport { job } => crate::import::cancel(client, job),
        Request::ImportOffered => crate::import::offered(client),
        Request::Back { pane } => {
            if let Some(browser) = browser(pane) {
                browser.go_back();
            }
        }
        Request::Forward { pane } => {
            if let Some(browser) = browser(pane) {
                browser.go_forward();
            }
        }
        Request::Reload {
            pane,
            fresh: false,
            past_cache,
        } => reload(pane, past_cache),
        Request::Reload {
            pane, fresh: true, ..
        } => {
            let origin = browser(pane)
                .and_then(|browser| browser.main_frame())
                .and_then(|frame| page_origin(&CefString::from(&frame.url()).to_string()));
            crate::devtools::forget_workers(pane, origin, crate::devtools::Then::Reload);
        }
        Request::Stop { pane } => {
            if let Some(browser) = browser(pane) {
                browser.stop_load();
            }
        }
        Request::Find {
            pane,
            text,
            match_case,
            forward,
            next,
        } => {
            with_host(|host| {
                if let Some(state) = host.panes.get_mut(&pane)
                    && !(next && state.found.is_some())
                {
                    state.found = Some((0, 0));
                }
            });
            if let Some(browser) = browser_host(pane) {
                // Chromium itself starts over for another text or case, or
                // once stopped. What CEF calls finding the next match is
                // selecting one at all rather than only counting them.
                browser.find(
                    Some(&CefString::from(text.as_str())),
                    forward.into(),
                    match_case.into(),
                    1,
                );
            }
        }
        Request::StopFinding { pane } => stop_finding(pane),
        Request::Zoom { pane, step } => {
            if let Some(browser) = browser_host(pane) {
                let percent = zoom::step(zoom::percent(browser.zoom_level()), step);
                browser.set_zoom_level(zoom::level(percent));
                report_zoom();
            }
        }
        Request::Resize { pane, size, scale } => {
            let changed = with_host(|host| {
                let state = host.panes.get_mut(&pane)?;
                let scaled = state.scale != scale;
                let resized = state.size != size;
                state.size = size;
                state.scale = scale;
                Some((scaled, resized))
            });
            if changed.is_some() {
                refit_popup(pane);
            }
            if let (Some((scaled, resized)), Some(browser)) = (changed, browser_host(pane)) {
                if scaled {
                    browser.notify_screen_info_changed();
                }
                if scaled || resized {
                    browser.was_resized();
                }
            }
        }
        Request::SetHidden {
            pane,
            hidden,
            covered,
        } => {
            let Some((hidden, id)) = with_host(|host| {
                let state = host.panes.get_mut(&pane)?;
                state.shown = !hidden;
                state.covered = covered;
                Some((hidden && !state.driven, state.id))
            }) else {
                return;
            };
            if hidden {
                cancel_drag(pane, false);
                drag_files(pane, None);
                stop_dropping(pane);
                cancel_touches(pane);
            }
            set_hidden(pane, hidden);
            if let Some(id) = id {
                moving::settle(id);
            }
        }
        // It is here already.
        Request::Take { .. } => {}
        Request::SetFocus { pane, focused } => {
            // The button that holds a drag is released elsewhere.
            if !focused {
                cancel_drag(pane, false);
                cancel_touches(pane);
            }
            with_host(|host| {
                if let Some(state) = host.panes.get_mut(&pane) {
                    state.focused = focused;
                    if !focused {
                        state.input.forget_held();
                        state.last_press = None;
                    }
                }
            });
            publish_selection(pane);
            if let Some(browser) = browser_host(pane) {
                browser.set_focus(focused.into());
            }
        }
        Request::Released { pane, pool, index } => {
            let repaint = with_host(|host| {
                host.panes
                    .get_mut(&pane)
                    .is_some_and(|state| state.frames.release(pool, index as usize))
            });
            if repaint && let Some(browser) = browser_host(pane) {
                browser.invalidate(PaintElementType::VIEW);
            }
        }
        Request::Close { pane } => {
            if !moving::hand_over(pane) {
                close(pane);
            }
        }
        Request::Retire { pane } => {
            if !moving::hand_over(pane) {
                retire(pane);
            }
        }
        Request::ReleaseProfile { profile } => {
            if links::release(client, &profile) {
                release_profile(&profile);
            }
        }
        Request::Ping { serial } => {
            links::tell(client, Event::Pong { serial }, Vec::new());
        }
        Request::FrameChecked { imported } => frame_checked(client, imported),
        Request::Pointer { pane, x, y, action } => pointer(pane, x, y, action),
        Request::Touch {
            pane,
            id,
            x,
            y,
            action,
        } => touch(pane, id, x, y, action),
        Request::DragFiles { pane, at } => drag_files(pane, at),
        Request::DropFiles { pane, x, y, paths } => drop_files(pane, x, y, &paths),
        Request::Wheel { pane, x, y, dx, dy } => wheel(pane, x, y, dx, dy),
        Request::Key {
            pane,
            pressed,
            key,
            code,
            location,
            modifiers,
            repeat,
        } => {
            // Escape lets go of a drag, as it does in any browser, and goes
            // no further.
            if pressed && key == "Escape" && cancel_drag(pane, true) {
                return;
            }
            let Some((translated, asked_again)) = with_host(|host| {
                let state = host.panes.get_mut(&pane)?;
                if pressed {
                    let now = Instant::now();
                    state.last_press = Some(now);
                    state.last_select = Some(now);
                    state.download_asked = Some(now);
                }
                let input = &mut state.input;
                let modifiers = keys::held_after(&key, pressed, modifiers);
                let changed = input.modifiers != modifiers;
                input.modifiers = modifiers;
                let translated = keys::translate(
                    pressed,
                    &key,
                    &code,
                    location,
                    modifiers,
                    repeat,
                    input.composing,
                );
                let asked_again = state
                    .drag
                    .as_ref()
                    .filter(|_| changed)
                    .and_then(|dragging| dragging.drag.modifiers_changed());
                Some((translated, asked_again))
            }) else {
                return;
            };
            if let Some(step) = asked_again {
                play_drag(pane, &[step]);
            }
            publish_selection(pane);
            let Some(browser) = browser_host(pane) else {
                return;
            };
            let clipboard_key = pressed
                .then(|| clipboard_key(&translated.events, modifiers))
                .flatten();
            let settling = pressed
                && with_host(|host| {
                    let state = host.panes.get_mut(&pane)?;
                    let settling = state
                        .last_focus_input
                        .is_some_and(|at| at.elapsed() < FOCUS_SETTLES);
                    if clipboard_key.is_none() && !modifier(&translated.events) {
                        state.last_focus_input = Some(Instant::now());
                    }
                    Some(settling)
                })
                .unwrap_or(false);
            if clipboard_key.is_some() && settling {
                hold(pane, FOCUS_SETTLES_MS, false);
                with_host(|host| {
                    if let Some(held) = host
                        .panes
                        .get_mut(&pane)
                        .and_then(|state| state.held.as_mut())
                    {
                        held.settles = Some(Instant::now() + FOCUS_SETTLES);
                    }
                });
                handle(
                    client,
                    Request::Key {
                        pane,
                        pressed,
                        key,
                        code,
                        location,
                        modifiers,
                        repeat,
                    },
                );
                return;
            }
            // A frame without the clipboard script would copy into, and paste
            // from, Chromium's own clipboard, which every page shares.
            if let Some((key, _)) = clipboard_key
                && let Some(frame) = unguarded_focus(pane)
            {
                unguarded_clipboard(pane, &frame, key);
                return;
            }
            // Chromium pastes on the chords alone, not on the Paste key.
            let paste_key = clipboard_key == Some((ClipboardKey::Paste, false));
            for event in translated.events {
                browser.send_keyboard_event(Some(&keyboard_event(event)));
            }
            if let Some(text) = translated.commit {
                browser.ime_commit_text(Some(&CefString::from(text.as_str())), Some(&NO_RANGE), 0);
            }
            if paste_key {
                with_host(|host| {
                    if let Some(state) = host.panes.get_mut(&pane) {
                        forget_old_paste_keys(&mut state.paste_keys);
                        state.paste_keys.push_back(Instant::now());
                    }
                });
                hold(pane, PASTE_START_WAIT_MS, false);
            }
        }
        Request::Ime { pane, ime } => input_method(pane, ime),
        Request::Paste { pane, id, text } => paste(pane, id, text),
        Request::ContextMenu { pane, id, command } => context_menu_command(pane, id, command),
        Request::AnswerDialog {
            pane,
            id,
            accept,
            text,
            silence,
        } => answer_dialog(pane, id, accept, text, silence),
        Request::SignIn {
            pane,
            id,
            name,
            password,
        } => sign_in(pane, id, name, password),
        Request::SetDriven { pane, driven } => {
            set_driven(pane, driven);
            let hidden = with_host(|host| {
                let state = host.panes.get(&pane)?;
                let hidden = !state.shown && !state.driven;
                (state.hidden != hidden).then_some(hidden)
            });
            if let Some(hidden) = hidden {
                set_hidden(pane, hidden);
            }
        }
        Request::DownloadDecision { pane, id, decision } => {
            crate::downloads::decide(pane, id, decision);
        }
        Request::StartDownload { pane, retry, url } => {
            enum RetryAction {
                StartNow(BrowserHost),
                Queued,
                Refused,
            }
            let action = with_host(|host| {
                let Some(state) = host.panes.get_mut(&pane) else {
                    return RetryAction::Refused;
                };
                if state.closing || state.retiring || state.stopped {
                    return RetryAction::Refused;
                }
                match state.browser.as_ref() {
                    Some(browser) => match browser.host() {
                        Some(browser_host) => {
                            record_asked_download(state, &url);
                            RetryAction::StartNow(browser_host)
                        }
                        None => RetryAction::Refused,
                    },
                    None => {
                        state.pending_downloads.push((retry, url.clone()));
                        RetryAction::Queued
                    }
                }
            });
            match action {
                RetryAction::StartNow(browser) => {
                    browser.start_download(Some(&CefString::from(url.as_str())));
                    send(
                        Event::DownloadRetry {
                            pane,
                            retry,
                            started: true,
                        },
                        Vec::new(),
                    );
                }
                RetryAction::Queued => {}
                RetryAction::Refused => {
                    send(
                        Event::DownloadRetry {
                            pane,
                            retry,
                            started: false,
                        },
                        Vec::new(),
                    );
                }
            }
        }
        Request::FetchPdf {
            pane,
            job,
            url,
            user_agent,
            path,
            max_bytes,
        } => {
            crate::pdf_fetch::start(pane, job, url, user_agent, path, max_bytes);
        }
        Request::CancelPdfFetch { pane, job } => {
            crate::pdf_fetch::cancel(pane, job);
        }
        // Its socket is taken as it is read: see `main::with_attachment`.
        Request::Relay => {}
        // Only the snapshot host draws pages offscreen; see `snapshot`.
        Request::Snapshot { job, .. } => links::tell(
            client,
            Event::Snapshot {
                job,
                outcome: wire::SnapshotOutcome::Failed {
                    reason: "This browser host draws no snapshots".into(),
                    page: false,
                },
            },
            Vec::new(),
        ),
    }
}

/// Has `pane`, if it runs in an agent's profile, load past every service
/// worker while the person has it, so none the agent registered there, on
/// any origin and at any time, sees what the person does; its agent's pages
/// keep theirs.
fn guard_workers(pane: PaneId) {
    let Some((guarded, browser)) = with_host(|host| {
        let state = host.panes.get(&pane)?;
        state.profile.as_ref()?;
        Some((!state.driven, state.browser.as_ref()?.host()?))
    }) else {
        return;
    };
    let workers = crate::devtools::guard_workers(pane, &browser, guarded);
    // Dropped outside the borrow: unregistering calls into CEF.
    let replaced =
        with_host(|host| std::mem::replace(&mut host.panes.get_mut(&pane)?.workers, workers));
    drop(replaced);
}

/// How long an explicit UI download retry stays eligible to match its
/// Chromium `on_before_download` callback by URL.
const ASKED_DOWNLOAD_WINDOW: Duration = Duration::from_secs(30);
const MAX_ASKED_DOWNLOADS: usize = 32;

fn record_asked_download(state: &mut Pane, url: &str) {
    let now = Instant::now();
    state.download_asked = Some(now);
    state
        .pending_asked_downloads
        .retain(|(_, at)| now.saturating_duration_since(*at) <= ASKED_DOWNLOAD_WINDOW);
    while state.pending_asked_downloads.len() >= MAX_ASKED_DOWNLOADS {
        state.pending_asked_downloads.pop_front();
    }
    state
        .pending_asked_downloads
        .push_back((url.to_owned(), now));
}

/// Whether the page in `pane` starts a download the person should be asked
/// about first, which it notes as its latest. As in Chrome, a page's first
/// download goes ahead, and so does one after the person pressed a button or
/// key in the pane, or asked for one, since its last; a page starting several
/// at once, or more later by itself, is asked about. A download at the very
/// address the person had the pane load is one they asked for; one that
/// address redirects to, or its page starts, isn't.
pub fn download_unasked(pane: PaneId, original_url: &str, url: &str) -> bool {
    with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let now = Instant::now();
        let latest = state.last_download.replace(now);
        state
            .pending_asked_downloads
            .retain(|(_, at)| now.saturating_duration_since(*at) <= ASKED_DOWNLOAD_WINDOW);
        if let Some(pos) = state
            .pending_asked_downloads
            .iter()
            .position(|(asked_url, _)| asked_url == original_url || asked_url == url)
        {
            state.pending_asked_downloads.remove(pos);
            return Some(false);
        }
        if state
            .asked_address
            .take_if(|asked| *asked == original_url)
            .is_some()
            && original_url == url
        {
            return Some(false);
        }
        let asked = state.last_press.max(state.download_asked);
        Some(latest.is_some_and(|latest| asked.is_none_or(|asked| asked < latest)))
    })
    .unwrap_or(true)
}

/// Whether an agent drives `pane`: see [`Request::SetDriven`].
pub fn driven(pane: PaneId) -> bool {
    with_host(|host| host.panes.get(&pane).is_some_and(|state| state.driven))
}

/// Keeps a page's JavaScript dialog waiting for its answer, from the person,
/// whom the UI asks, or from the agent that drives `pane` and is connected
/// to it now. When there is no one to answer, CEF dismisses it, as it does
/// any dialog in a windowless browser.
///
/// An agent that attached without enabling the `Page` domain never hears of
/// the dialog, so the page waits until it goes or the person takes over, as
/// it would in any browser an agent drives over DevTools.
pub fn hold_dialog(
    pane: PaneId,
    callback: &JsdialogCallback,
    kind: wire::DialogKind,
    origin: Option<String>,
    message: String,
) -> bool {
    // The person reads whose words they are, and an embedded page's aren't
    // those of the page around it.
    let embedder = browser(pane)
        .and_then(|browser| browser.main_frame())
        .and_then(|main| page_origin(&CefString::from(&main.url()).to_string()))
        .filter(|main| Some(main) != origin.as_ref())
        .filter(|_| !matches!(kind, wire::DialogKind::Leave { .. }));
    ask(
        pane,
        Question {
            reply: Reply::Script(callback.clone()),
            kind,
            origin,
            embedder,
            message,
            again: None,
        },
    )
}

/// Holds `question` for its answer, or behind the one the person has now;
/// `false` if no one answers it.
///
/// Chromium gives a page half a second to say whether it minds being left,
/// then leaves it. It stops that clock while its question before leaving
/// waits for an answer, but starts it again when a dialog of any of the
/// page's frames ends. So nothing of the page's ends while that question is
/// up: another's dialog isn't refused but waits, and one already shown goes
/// behind it.
fn ask(pane: PaneId, mut question: Question) -> bool {
    let (hold, earlier, dialog) = with_host(|host| {
        let id = next_request(host);
        let Some(state) = host.panes.get_mut(&pane) else {
            return (false, None, None);
        };
        if let Some(shown) = state.dialog.take_if(|dialog| dialog.shown.is_some()) {
            if shown.question.unload() || !question.unload() {
                state.dialog = Some(shown);
                state.waiting.push_back(question);
                return (true, None, None);
            }
            state.waiting.push_front(shown.question);
        }
        // An agent's DevTools answers only the latest dialog, which takes
        // the earlier one's place in CEF, so neither could be answered: both
        // are dismissed.
        if let Some(earlier) = state.dialog.take() {
            return (false, Some(earlier), None);
        }
        let browsers = question.browsers();
        let hold = !state.closing
            && if state.driven {
                state.connected
            } else {
                let leaving = state.leaving.is_some_and(|until| Instant::now() < until);
                browsers || !(state.silenced || leaving)
            };
        if !hold {
            return (false, None, None);
        }
        let dialog = (!state.driven).then(|| wire::Dialog {
            id,
            kind: question.kind.clone(),
            origin: question.origin.clone(),
            embedder: question.embedder.clone(),
            message: question.message.clone(),
            again: *question
                .again
                .get_or_insert_with(|| !browsers && std::mem::replace(&mut state.asked, true)),
        });
        state.dialog = Some(HeldDialog {
            question,
            shown: dialog.is_some().then_some(id),
        });
        (true, None, dialog)
    });
    if let Some(earlier) = earlier {
        dismiss(pane, earlier, false);
    }
    if dialog.is_some() {
        send(Event::Dialog { pane, dialog }, Vec::new());
    }
    hold
}

/// Asks the person what another frame asked while they had the dialog that
/// has just ended, or refuses it if no one answers it any more.
fn next_dialog(pane: PaneId) {
    while let Some(question) = with_host(|host| host.panes.get_mut(&pane)?.waiting.pop_front()) {
        let reply = question.reply.clone();
        if ask(pane, question) {
            return;
        }
        reply.give(false, None);
    }
}

/// Whether the page in `pane` waits on a dialog the UI shows.
fn asks_person(pane: PaneId) -> bool {
    with_host(|host| {
        host.panes
            .get(&pane)
            .and_then(|state| state.dialog.as_ref())
            .is_some_and(|dialog| dialog.shown.is_some())
    })
}

/// How long a page the person is leaving asks nothing more, if nothing else
/// loads meanwhile: it may have nowhere to go, as back from its first page.
const LEAVING: Duration = Duration::from_secs(5);

/// Refuses the dialog the UI shows for `pane`, except the question before
/// leaving its page, and those that would follow it: the page's script goes
/// on, and may ask again, before the page goes.
fn refuse_dialog(pane: PaneId) {
    let dialog = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let dialog = state
            .dialog
            .take_if(|dialog| dialog.shown.is_some() && !dialog.question.unload())?;
        state.leaving = Some(Instant::now() + LEAVING);
        Some(dialog)
    });
    if let Some(dialog) = dialog {
        dismiss(pane, dialog, false);
        next_dialog(pane);
    }
}

/// Answers the dialog the UI shows as `id`, if the page still waits on it.
fn answer_dialog(pane: PaneId, id: u64, accept: bool, text: Option<String>, silence: bool) {
    // Taken outside the borrow: answering calls back into the handler.
    let dialog = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let dialog = state.dialog.take_if(|dialog| dialog.shown == Some(id))?;
        state.silenced |= silence;
        if dialog.question.unload() {
            state.leaving = accept.then(|| Instant::now() + LEAVING);
            if !accept {
                state.asked_address = None;
            }
        }
        Some(dialog)
    });
    if let Some(dialog) = dialog {
        if !accept && matches!(dialog.question.reply, Reply::SignIn(_)) {
            forget_sign_in(pane);
        }
        let Question { reply, kind, .. } = dialog.question;
        // Accepted untouched, a prompt gives back all it offered.
        let text = text.or(match kind {
            wire::DialogKind::Prompt { text } => Some(text),
            _ => None,
        });
        let text = text.map(|text| CefString::from(text.as_str()));
        reply.give(accept, text.as_ref());
        watch_frames(pane);
        next_dialog(pane);
    }
}

/// Forgets the pane's held dialog once CEF has closed or reset it: the
/// agent answered it, or the page went, and with it what its other frames
/// asked. CEF tells of one dialog at a time, so it says nothing of the end
/// of one that waited for another's; the page's own going lets go of it.
pub fn dialog_gone(pane: PaneId) {
    // Released outside the borrow: releasing a callback CEF hasn't run
    // runs it, which calls back into the dialog handler.
    // An answer given here takes the dialog first, so what waits on that
    // answer isn't let go of when CEF then tells of its end.
    let gone = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        Some((state.dialog.take()?, std::mem::take(&mut state.waiting)))
    });
    let Some((dialog, waiting)) = gone else {
        return;
    };
    if dialog.shown.is_some() {
        send(Event::Dialog { pane, dialog: None }, Vec::new());
    }
    drop((dialog, waiting));
    watch_frames(pane);
}

/// Dismisses the pane's held dialog, and those waiting behind it: see
/// [`dismiss`].
fn dismiss_dialog(pane: PaneId, closing: bool) {
    // Taken outside the borrow: answering calls back into the handler.
    let held = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        Some((state.dialog.take()?, std::mem::take(&mut state.waiting)))
    });
    if let Some((dialog, waiting)) = held {
        dismiss(pane, dialog, closing);
        for question in waiting {
            let leaves = closing && question.unload();
            question.reply.give(leaves, None);
        }
    }
}

/// Cancels `dialog`, except a `beforeunload`, which lets the page go where
/// CEF would have, had nobody held it. The person who was asked whether to
/// leave hasn't said so, and stays unless the pane is `closing`.
fn dismiss(pane: PaneId, dialog: HeldDialog, closing: bool) {
    let asked = dialog.shown.is_some();
    if asked {
        send(Event::Dialog { pane, dialog: None }, Vec::new());
    }
    let leaves = dialog.question.unload() && (closing || !asked);
    dialog.question.reply.give(leaves, None);
    if !closing {
        watch_frames(pane);
    }
}

/// What the person let stand of the certificates of servers on this
/// computer, together with callbacks waiting for Chromium to finish forgetting
/// its own host-wide exceptions. Read on CEF's IO thread too.
#[derive(Default)]
struct ExceptionState {
    exceptions: Exceptions,
    waiters: Vec<ClearWaiter>,
}

enum ClearWaiter {
    Request {
        url: String,
        callback: Callback,
    },
    Allow {
        place: Place,
        certificate: Vec<u8>,
        callback: Callback,
    },
    Reload {
        browser: Browser,
        url: String,
    },
}

static EXCEPTIONS: LazyLock<Mutex<ExceptionState>> = LazyLock::new(Default::default);

fn exception_state() -> std::sync::MutexGuard<'static, ExceptionState> {
    EXCEPTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ClearGuardInner(AtomicBool);

impl Drop for ClearGuardInner {
    fn drop(&mut self) {
        if !self.0.swap(true, Ordering::AcqRel) {
            finish_clear(true);
        }
    }
}

#[derive(Clone)]
struct ClearGuard(Arc<ClearGuardInner>);

impl ClearGuard {
    fn new() -> Self {
        Self(Arc::new(ClearGuardInner(AtomicBool::new(false))))
    }

    fn take(&self) -> bool {
        !self.0.0.swap(true, Ordering::AcqRel)
    }
}

wrap_completion_callback! {
    struct ClearedBuilder {
        guard: ClearGuard,
    }

    impl CompletionCallback {
        fn on_complete(&self) {
            if self.guard.take() {
                finish_clear(false);
            }
        }
    }
}

wrap_task! {
    struct StartClearBuilder {
        guard: ClearGuard,
    }

    impl Task {
        fn execute(&self) {
            if self.guard.take() {
                dispatch_clear();
            }
        }
    }
}

fn dispatch_clear() {
    if let Some(context) = request_context_get_global_context() {
        context.clear_certificate_exceptions(Some(&mut ClearedBuilder::new(ClearGuard::new())));
    } else {
        finish_clear(false);
    }
}

fn cancel_waiters(waiters: Vec<ClearWaiter>) {
    for waiter in waiters {
        match waiter {
            ClearWaiter::Request { callback, .. } | ClearWaiter::Allow { callback, .. } => {
                callback.cancel();
            }
            ClearWaiter::Reload { .. } => {}
        }
    }
}

fn finish_clear(cancelled: bool) {
    let waiters = {
        let mut state = exception_state();
        if !state.exceptions.finish_clear() {
            return;
        }
        std::mem::take(&mut state.waiters)
    };
    if cancelled {
        cancel_waiters(waiters);
        return;
    }
    let mut allows = VecDeque::new();
    let mut requests = Vec::new();
    let mut reloads = Vec::new();
    for waiter in waiters {
        match waiter {
            ClearWaiter::Allow {
                place,
                certificate,
                callback,
            } => allows.push_back((place, certificate, callback)),
            ClearWaiter::Request { url, callback } => requests.push((url, callback)),
            ClearWaiter::Reload { browser, url } => reloads.push((browser, url)),
        }
    }
    let mut allowed = Vec::new();
    let mut restart_clear = false;
    if !allows.is_empty() {
        let mut state = exception_state();
        while let Some((place, certificate, callback)) = allows.pop_front() {
            if state.exceptions.crowds(&place, &certificate) {
                state.exceptions.begin_clear();
                state.waiters.push(ClearWaiter::Allow {
                    place,
                    certificate,
                    callback,
                });
                for (place, certificate, callback) in allows {
                    state.waiters.push(ClearWaiter::Allow {
                        place,
                        certificate,
                        callback,
                    });
                }
                for (url, callback) in requests.drain(..) {
                    state.waiters.push(ClearWaiter::Request { url, callback });
                }
                for (browser, url) in reloads.drain(..) {
                    state.waiters.push(ClearWaiter::Reload { browser, url });
                }
                restart_clear = true;
                break;
            }
            state.exceptions.allow(place, certificate);
            allowed.push(callback);
        }
    }
    for callback in &allowed {
        callback.cont();
    }
    if !allowed.is_empty() {
        tell_cut_off();
    }
    let mut ready_requests = Vec::new();
    let mut ready_reloads = Vec::new();
    if !requests.is_empty() || !reloads.is_empty() {
        let mut state = exception_state();
        let mut blocked_requests = Vec::new();
        for (url, callback) in requests {
            if state.exceptions.waits_for_clear(&url) {
                blocked_requests.push((url, callback));
            } else {
                ready_requests.push(callback);
            }
        }
        let mut blocked_reloads = Vec::new();
        for (browser, url) in reloads {
            if state.exceptions.waits_for_clear(&url) {
                blocked_reloads.push((browser, url));
            } else {
                ready_reloads.push((browser, url));
            }
        }
        if !blocked_requests.is_empty() || !blocked_reloads.is_empty() {
            if !state.exceptions.clearing() {
                state.exceptions.begin_clear();
                restart_clear = true;
            }
            for (url, callback) in blocked_requests {
                state.waiters.push(ClearWaiter::Request { url, callback });
            }
            for (browser, url) in blocked_reloads {
                state.waiters.push(ClearWaiter::Reload { browser, url });
            }
        }
    }
    if restart_clear {
        dispatch_clear();
    }
    for callback in ready_requests {
        callback.cont();
    }
    for (browser, url) in ready_reloads {
        load_anew_url(&browser, url);
    }
}

/// Has Chromium forget the exceptions it keeps itself, which are for any
/// port and outlive the host. The person's own decide without them; a page
/// open under one still loads more on the connections it has, and asks no
/// one when it is reloaded.
pub fn clear_exceptions() {
    exception_state().exceptions.begin_clear();
    dispatch_clear();
}

/// Best-effort clear once CEF's message loop has stopped and no completion
/// callback will run.
fn clear_exceptions_on_stop() {
    let (should_clear, waiters) = {
        let mut state = exception_state();
        let should_clear = state.exceptions.recorded() || state.exceptions.clearing();
        state.exceptions.cleared();
        (should_clear, std::mem::take(&mut state.waiters))
    };
    cancel_waiters(waiters);
    if should_clear && let Some(context) = request_context_get_global_context() {
        context.clear_certificate_exceptions(None);
    }
}

/// The navigation that waits on `callback` goes on to `place`, whose
/// `certificate` the person let stand. Agents' profiles are kept from it
/// first, as they would inherit it.
fn let_stand(place: Place, certificate: Vec<u8>, callback: &Callback) {
    let agents: Vec<_> = with_host(|host| host.contexts.values().cloned().collect());
    if !agents
        .iter()
        .all(|context| crate::profiles::keep_exception_out(context, place.name()))
    {
        eprintln!("cagents-browser: couldn't keep a certificate from agents, so it isn't used");
        callback.cancel();
        return;
    }
    let start_clear = {
        let mut state = exception_state();
        let crowds = state.exceptions.crowds(&place, &certificate);
        if state.exceptions.clearing() || crowds {
            if crowds {
                state.exceptions.begin_clear();
            }
            state.waiters.push(ClearWaiter::Allow {
                place,
                certificate,
                callback: callback.clone(),
            });
            Some(crowds)
        } else {
            state.exceptions.allow(place, certificate);
            None
        }
    };
    match start_clear {
        Some(true) => dispatch_clear(),
        Some(false) => {}
        None => {
            callback.cont();
            tell_cut_off();
        }
    }
}

/// The names of servers an agent's new profile must refuse for itself.
pub fn excepted_names() -> Vec<String> {
    exception_state()
        .exceptions
        .names()
        .map(str::to_owned)
        .collect()
}

/// Tells the UI of each of the person's pages whose server Chromium no longer
/// takes the certificate of, once, and of those that can load more again.
/// While a navigation waits on a certificate, that isn't settled.
pub fn tell_cut_off() {
    let changed = with_host(|host| {
        let unsettled = host.panes.values().any(|state| {
            state
                .dialog
                .iter()
                .map(|dialog| &dialog.question)
                .chain(&state.waiting)
                .any(Question::certificate)
        });
        if unsettled || host.quitting {
            return Vec::new();
        }
        let state_guard = exception_state();
        host.panes
            .iter_mut()
            .filter_map(|(pane, state)| {
                let place = state.stands_at.as_ref()?;
                let cut_off = !state_guard.exceptions.reaches(place);
                let told = std::mem::replace(&mut state.cut_off, cut_off);
                (told != cut_off).then_some((*pane, cut_off))
            })
            .collect()
    });
    for (pane, cut_off) in changed {
        send(Event::CutOff { pane, cut_off }, Vec::new());
    }
}

/// Whether Chromium has an exception for a server on this computer.
pub fn has_exceptions() -> bool {
    exception_state().exceptions.recorded()
}

/// Whether Chromium might load `url` from a server with a certificate the
/// person let stand only at another port of its name.
pub fn overreaching(url: &str) -> bool {
    exception_state().exceptions.overreach(url)
}

/// Whether a main-frame navigation to `url` must wait for Chromium to finish
/// clearing certificate exceptions before the request goes out.
pub fn waits_for_clear(url: &str) -> bool {
    exception_state().exceptions.waits_for_clear(url)
}

/// Holds a main-frame loopback navigation on CEF's IO thread until Chromium's
/// `clear_certificate_exceptions` completion callback has run.
pub fn wait_for_clear(url: String, callback: &Callback) -> ReturnValue {
    let start = {
        let mut state = exception_state();
        if !state.exceptions.waits_for_clear(&url) {
            return ReturnValue::CONTINUE;
        }
        let start = !state.exceptions.clearing() || state.exceptions.has_uncleared();
        if start {
            state.exceptions.begin_clear();
        }
        state.waiters.push(ClearWaiter::Request {
            url,
            callback: callback.clone(),
        });
        start
    };
    if start {
        let mut task = StartClearBuilder::new(ClearGuard::new());
        post_task(ThreadId::UI, Some(&mut task));
    }
    ReturnValue::CONTINUE_ASYNC
}

/// Whether the person's page may go to `url`, in its main frame or another.
/// Only a main frame can ask about a certificate, which Chromium does once
/// it has forgotten the exceptions it would take to cover it.
pub fn may_browse(url: &str, main: bool) -> bool {
    let (overreaching, start) = {
        let mut state = exception_state();
        let overreaching = state.exceptions.overreach(url);
        let start = overreaching
            && main
            && (!state.exceptions.clearing() || state.exceptions.has_uncleared());
        if start {
            state.exceptions.begin_clear();
        }
        (overreaching, start)
    };
    if start {
        dispatch_clear();
    }
    main || !overreaching
}

/// `certificate` as its server sent it.
pub fn der(certificate: &X509Certificate) -> Option<Vec<u8>> {
    let encoded = certificate.derencoded()?;
    let mut bytes = vec![0; encoded.size()];
    let read = encoded.data(Some(&mut bytes), 0);
    (read > 0 && read == bytes.len()).then_some(bytes)
}

/// The server of `url`, which the person's `pane` is going to, sent a
/// `certificate` that can't be verified. Whether the navigation waits on
/// `callback`: for the person, whom the UI asks, or only until it goes on,
/// if they let that certificate stand there before.
pub fn certificate_refused(
    pane: PaneId,
    error: Errorcode,
    url: &str,
    certificate: Vec<u8>,
    callback: &Callback,
) -> bool {
    let problem = match error {
        Errorcode::CERT_AUTHORITY_INVALID
        | Errorcode::CERT_NON_UNIQUE_NAME
        | Errorcode::CERT_VALIDITY_TOO_LONG
        | Errorcode::CERT_SELF_SIGNED_LOCAL_NETWORK => wire::CertificateProblem::Issuer,
        Errorcode::CERT_COMMON_NAME_INVALID => wire::CertificateProblem::Name,
        Errorcode::CERT_DATE_INVALID => wire::CertificateProblem::Date,
        // Revoked, broken or weak: no development server's.
        _ => return false,
    };
    let Some(place) = Place::of(url) else {
        return false;
    };
    // An agent's pane stays its profile's, whoever drives it.
    let persons = with_host(|host| {
        host.panes
            .get(&pane)
            .is_some_and(|state| state.profile.is_none() && !state.driven && !state.closing)
    });
    if !persons {
        return false;
    }
    let (allowed, changed) = {
        let mut state = exception_state();
        state.exceptions.asks(&place);
        if state.exceptions.allows(&place, &certificate) {
            (true, false)
        } else {
            (false, state.exceptions.changed(&place, &certificate))
        }
    };
    if allowed {
        let_stand(place, certificate, callback);
        return true;
    }
    ask(
        pane,
        Question {
            reply: Reply::Certificate {
                callback: callback.clone(),
                place,
                certificate,
            },
            kind: wire::DialogKind::Certificate { problem, changed },
            origin: page_origin(url),
            embedder: None,
            message: String::new(),
            again: None,
        },
    )
}

/// Nothing loads in `pane` any more, so no navigation waits on a
/// certificate: it was stopped, or went elsewhere.
pub fn certificate_gone(pane: PaneId) {
    let asks = Question::certificate;
    // Released outside the borrow: that cancels the navigation.
    let gone = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let shown = state.dialog.take_if(|dialog| asks(&dialog.question));
        let (gone, waiting): (VecDeque<_>, VecDeque<_>) = state.waiting.drain(..).partition(asks);
        state.waiting = waiting;
        (shown.is_some() || !gone.is_empty()).then_some((shown, gone))
    });
    let Some((shown, gone)) = gone else {
        return;
    };
    drop(gone);
    if let Some(dialog) = shown {
        dismiss(pane, dialog, false);
        next_dialog(pane);
    }
}

/// `url` as a server is asked for it.
fn without_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(url, _)| url)
}

/// The server at `url` asks who the person is, of something their `pane`
/// loads: the page, or anything in it, which CEF doesn't tell apart. So it
/// gets the answer they gave for that address, or none, and the person is
/// asked once the page itself comes back refused: see [`answered`].
pub fn challenged(pane: PaneId, url: &str, callback: &AuthCallback) {
    let url = without_fragment(url);
    let answer = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let answer = state.signing_in.take_if(|answer| answer.url == url);
        if answer.is_some() {
            state.tried = Some(url.to_owned());
        } else {
            state.challenges.retain(|asked| asked != url);
            if state.challenges.len() == MAX_CHALLENGES {
                state.challenges.pop_front();
            }
            state.challenges.push_back(url.to_owned());
        }
        answer
    });
    match answer {
        Some(SignIn { name, password, .. }) => callback.cont(
            Some(&CefString::from(name.as_str())),
            Some(&CefString::from(password.as_str())),
        ),
        None => callback.cancel(),
    }
}

/// The person's `pane` opened the page at `url`, or its server's refusal to
/// open it to someone it doesn't know. They are asked then, if it asked by
/// HTTP's own means and loading the page again sends no form twice.
pub fn answered(pane: PaneId, browser: &Browser, url: &str, refused: bool) {
    let asked = without_fragment(url);
    let told = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let tried = state.tried.take_if(|tried| tried == asked).is_some();
        let before = state.challenges.len();
        state.challenges.retain(|challenge| challenge != asked);
        let asks = state.challenges.len() < before
            && state.profile.is_none()
            && !state.driven
            && !state.closing;
        Some((tried, asks))
    });
    let Some((tried, asks)) = told.filter(|_| refused) else {
        return;
    };
    // Whether or not it asks again.
    if tried {
        forget_sign_in(pane);
    }
    let Some(origin) = page_origin(url).filter(|_| asks) else {
        return;
    };
    let posted = browser
        .host()
        .and_then(|host| host.visible_navigation_entry())
        .is_some_and(|entry| entry.has_post_data() == 1);
    if posted {
        return;
    }
    ask(
        pane,
        Question {
            reply: Reply::SignIn(asked.to_owned()),
            kind: wire::DialogKind::SignIn {
                encrypted: origin.starts_with("https://"),
                refused: tried,
            },
            origin: Some(origin),
            embedder: None,
            message: String::new(),
            again: None,
        },
    );
}

/// The person signs in as the dialog `id` asked: the page loads again, and
/// its server gets the answer when it asks. Chromium keeps that in memory
/// from then on, for the origin; [`forget_sign_in`] has it forget.
fn sign_in(pane: PaneId, id: u64, name: wire::Secret, password: wire::Secret) {
    let question = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let dialog = state.dialog.take_if(|dialog| {
            dialog.shown == Some(id) && matches!(dialog.question.reply, Reply::SignIn(_))
        })?;
        Some(dialog.question)
    });
    let Some(Question {
        reply: Reply::SignIn(url),
        origin,
        ..
    }) = question
    else {
        return;
    };
    // First, since it ends what the pane was loading, and with that any
    // answer it held.
    reload(pane, false);
    with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.signing_in = Some(SignIn {
            url,
            name,
            password,
        });
        state.signed_in = origin;
        Some(())
    });
    next_dialog(pane);
}

wrap_completion_callback! {
    struct SignInsForgottenBuilder;

    impl CompletionCallback {
        fn on_complete(&self) {}
    }
}

/// Has Chromium forget everything the person signed in with, which it can only
/// do at once, so another pane is asked again. CEF takes the callback for
/// granted.
fn forget_sign_ins() {
    if let Some(context) = request_context_get_global_context() {
        context.clear_http_auth_credentials(Some(&mut SignInsForgottenBuilder::new()));
    }
}

/// The page `pane` opened isn't a refusal, so its server took what the person
/// may have signed in with for it. Stopping the rest of it changes nothing.
pub fn sign_in_taken(pane: PaneId) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.tried = None;
        }
    });
}

/// `pane`'s main frame goes to `url`. An answer is for the address it was
/// asked at, and for nothing the page goes to instead.
pub fn sign_in_goes(pane: PaneId, url: Option<&str>) {
    let url = url.map(without_fragment);
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state
                .signing_in
                .take_if(|answer| Some(answer.url.as_str()) != url);
        }
    });
}

/// `pane`'s main frame opened a page, or failed to. An answer its server
/// didn't ask for is dropped, and what the person signed in with is forgotten
/// once another origin shows.
fn settle_sign_in(pane: PaneId) {
    let shown = browser(pane)
        .and_then(|browser| browser.main_frame())
        .and_then(|main| page_origin(&CefString::from(&main.url()).to_string()));
    let left = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.signing_in = None;
        Some(state.signed_in.is_some() && state.signed_in != shown)
    });
    if left == Some(true) {
        forget_sign_in(pane);
    }
}

/// Drops the question who the person is, when Chromium's page for an address
/// that failed takes the place of the one that led to it.
pub fn sign_in_question_gone(pane: PaneId) {
    let asked = with_host(|host| {
        let dialog = host.panes.get(&pane)?.dialog.as_ref()?;
        Some(matches!(dialog.question.reply, Reply::SignIn(_)))
    });
    if asked == Some(true) {
        dialog_gone(pane);
    }
}

/// `pane`'s main frame opened no page at `url`: that failed, was stopped or
/// became a download. Signed in for just that, the person is so no more.
pub fn load_failed(pane: PaneId, url: &str) {
    let url = without_fragment(url);
    let given = with_host(|host| {
        let state = host.panes.get(&pane)?;
        let waiting = state.signing_in.as_ref().map(|answer| answer.url.as_str());
        Some(waiting == Some(url) || state.tried.as_deref() == Some(url))
    });
    if given == Some(true) {
        forget_sign_in(pane);
    } else {
        settle_sign_in(pane);
    }
}

/// Forgets what the person signed in with in `pane`: they left, cancelled or
/// closed it, its server refused that, or loading its page failed.
pub fn forget_sign_in(pane: PaneId) {
    let signed_in = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.signing_in = None;
        state.tried = None;
        state.signed_in.take()
    });
    if signed_in.is_some() {
        forget_sign_ins();
    }
}

/// Whether the page `browser` has just opened in the person's `pane` is one
/// whose certificate can't be verified. One that passed without the person
/// having let it stand there is loaded again, to ask.
pub fn unverified(pane: PaneId, browser: &Browser) -> bool {
    let Some(url) = browser
        .main_frame()
        .map(|frame| CefString::from(&frame.url()).to_string())
    else {
        return false;
    };
    let Some(place) = Place::of(&url) else {
        return false;
    };
    // The visible entry is another page's while the person has just asked
    // for that one.
    let certificate = browser
        .host()
        .and_then(|host| host.visible_navigation_entry())
        .filter(|entry| CefString::from(&entry.url()).to_string() == url)
        .and_then(|entry| der(&entry.sslstatus()?.x509_certificate()?));
    let Some(certificate) = certificate else {
        return exception_state().exceptions.known(&place);
    };
    let slipped = {
        let mut state = exception_state();
        if !state.exceptions.slipped(&place, &certificate) {
            let allowed = state.exceptions.allows(&place, &certificate);
            drop(state);
            if allowed {
                with_host(|host| {
                    if let Some(state) = host.panes.get_mut(&pane) {
                        state.stands_at = Some(place);
                    }
                });
            }
            return allowed;
        }
        state.exceptions.ask_again(&place)
    };
    if !slipped {
        return true;
    }
    eprintln!("cagents-browser: pane {pane:?} loads again to ask about its certificate");
    let start = {
        let mut state = exception_state();
        let start = !state.exceptions.clearing() || state.exceptions.has_uncleared();
        if start {
            state.exceptions.begin_clear();
        }
        state.waiters.push(ClearWaiter::Reload {
            browser: browser.clone(),
            url,
        });
        start
    };
    if start {
        dispatch_clear();
    }
    true
}

/// Loads the page `pane` shows again, over new connections if it was cut off.
fn reload(pane: PaneId, past_cache: bool) {
    let cut_off = with_host(|host| Some(host.panes.get(&pane)?.cut_off)) == Some(true);
    if let Some(browser) = browser(pane) {
        if cut_off {
            load_anew(&browser);
        } else if past_cache {
            browser.reload_ignore_cache();
        } else {
            browser.reload();
        }
    }
}

/// Loads the page of the person's `browser` again over new connections, as
/// one that is already open has its server's certificate looked at no more.
fn load_anew(browser: &Browser) {
    if let Some(url) = browser
        .main_frame()
        .map(|frame| CefString::from(&frame.url()).to_string())
    {
        load_anew_url(browser, url);
    }
}

fn load_anew_url(browser: &Browser, url: String) {
    if let Some(context) = request_context_get_global_context() {
        context.close_all_connections(Some(&mut AskAgainBuilder::new(browser.clone(), url)));
    }
}

wrap_completion_callback! {
    struct AskAgainBuilder {
        browser: Browser,
        url: String,
    }

    // Loads `url` again, if `browser` still shows it and is going nowhere else.
    impl CompletionCallback {
        fn on_complete(&self) {
            let shows = self
                .browser
                .main_frame()
                .is_some_and(|frame| CefString::from(&frame.url()).to_string() == self.url);
            let stays = self
                .browser
                .host()
                .and_then(|host| host.visible_navigation_entry())
                .is_some_and(|entry| CefString::from(&entry.url()).to_string() == self.url);
            if shows && stays {
                self.browser.reload_ignore_cache();
            }
        }
    }
}

/// The pane's DevTools target is `target`, or couldn't be told. The daemon
/// learns it, and its page keeps it across navigations.
pub fn target_known(pane: PaneId, target: Option<String>) {
    let (registration, browser) = with_host(|host| {
        let Some(state) = host.panes.get_mut(&pane) else {
            return (None, None);
        };
        let browser = state
            .id
            .filter(|_| target.is_some() && !state.closing && !state.retiring);
        state.target.clone_from(&target);
        let registration = state.devtools.take();
        let browser = browser.filter(|browser| !host.targets.contains_key(browser));
        if let Some(browser) = browser {
            host.targets.insert(browser, pane);
        }
        (registration, browser)
    });
    // Dropped outside the borrow: unregistering calls into CEF.
    drop(registration);
    if let (Some(browser), Some(target)) = (browser, target) {
        crate::devtools::notice(Notice::Target { browser, target });
        settle_connected();
    }
}

/// `pane` is on its way out: if the daemon knows an agent's pane by it, that has
/// no browser any more, or the one another window has for it.
fn target_gone(pane: PaneId) {
    let gone = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.target = None;
        let browser = state.id?;
        if host.targets.get(&browser) != Some(&pane) {
            return None;
        }
        host.targets.remove(&browser);
        let next = host
            .panes
            .iter()
            .filter(|(_, state)| state.id == Some(browser) && !state.closing && !state.retiring)
            .filter_map(|(pane, state)| Some((*pane, state.target.clone()?)))
            .min_by_key(|(pane, _)| *pane);
        if let Some((pane, _)) = &next {
            host.targets.insert(browser, *pane);
        }
        Some((browser, next))
    });
    let Some((browser, next)) = gone else { return };
    crate::devtools::notice(Notice::Gone { browser });
    if let Some((_, target)) = next {
        crate::devtools::notice(Notice::Target { browser, target });
    }
    settle_connected();
}

/// Has the message loop take the panes an agent is connected to.
pub fn post_connected(browsers: Vec<BrowserId>) {
    let mut task = client::connected_task(browsers);
    post_task(ThreadId::UI, Some(&mut task));
}

/// Agents are connected to `browsers` and no other pane, as the daemon says.
pub fn set_connected(browsers: &[BrowserId]) {
    with_host(|host| host.connected = browsers.iter().copied().collect());
    settle_connected();
}

/// Tells the panes whose agent connected, or is no longer connected, since.
fn settle_connected() {
    let changed: Vec<_> = with_host(|host| {
        let (connected, targets) = (&host.connected, &host.targets);
        host.panes
            .iter_mut()
            .filter_map(|(pane, state)| {
                // Of a page two windows have, the one its agent has.
                let now = state.id.is_some_and(|id| {
                    connected.contains(&id) && targets.get(&id).is_none_or(|its| its == pane)
                });
                (std::mem::replace(&mut state.connected, now) != now).then_some((*pane, now))
            })
            .collect()
    });
    for (pane, connected) in changed {
        send(Event::Connected { pane, connected }, Vec::new());
        // The person answers a pane its agent doesn't drive.
        if !connected && driven(pane) {
            dismiss_dialog(pane, false);
        }
    }
}

/// Keeps `forgetting`, the latest fresh load asked of `pane`, in place of
/// any it waited on, which is then never done.
pub fn forgetting(pane: PaneId, forgetting: crate::devtools::Forgetting) {
    let replaced = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.forgetting.replace(forgetting)
    });
    // Dropped outside the borrow: unregistering calls into CEF.
    drop(replaced);
}

/// Pane `pane`'s origin's service workers are forgotten, or couldn't be,
/// for the fresh load `id` names: it loads, if it's still the latest.
pub fn forgot(pane: PaneId, id: i32) {
    let waiting = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if state.forgetting.as_ref()?.id() != id {
            return None;
        }
        state.forgetting.take()
    });
    if let Some(waiting) = waiting {
        waiting.finish(pane);
    }
}

/// What a key press asks of the clipboard, on Linux as Chromium reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardKey {
    Copy,
    Cut,
    Paste,
}

/// The clipboard command a key press is to Chromium on Linux: Ctrl+C or
/// Ctrl+Insert copies, Ctrl+X or Shift+Delete cuts, Ctrl+V (with Shift for
/// plain text) or Shift+Insert pastes, and so, named `true`, do the Copy,
/// Cut and Paste keys. Chromium decides by the key code it is sent, which
/// follows the layout, not the key's place.
fn clipboard_key(
    events: &[keys::KeyboardEvent],
    modifiers: wire::Modifiers,
) -> Option<(ClipboardKey, bool)> {
    const VKEY_C: i32 = 0x43;
    const VKEY_V: i32 = 0x56;
    const VKEY_X: i32 = 0x58;
    const VKEY_INSERT: i32 = 0x2D;
    const VKEY_DELETE: i32 = 0x2E;
    let wire::Modifiers {
        shift,
        control,
        alt,
        meta,
        ..
    } = modifiers;
    let down = events
        .iter()
        .find(|event| event.kind == KeyKind::RawKeyDown)?;
    let named = |key: sys::cef_dom_key_t| down.dom_key == key as u32;
    for (key, command) in [
        (sys::cef_dom_key_t::CEF_DOM_KEY_COPY, ClipboardKey::Copy),
        (sys::cef_dom_key_t::CEF_DOM_KEY_CUT, ClipboardKey::Cut),
        (sys::cef_dom_key_t::CEF_DOM_KEY_PASTE, ClipboardKey::Paste),
    ] {
        if named(key) {
            return Some((command, true));
        }
    }
    if alt || meta {
        return None;
    }
    let command = match (control, shift, down.windows_key_code) {
        (true, _, VKEY_V) | (false, true, VKEY_INSERT) => ClipboardKey::Paste,
        (true, false, VKEY_C) | (true, false, VKEY_INSERT) => ClipboardKey::Copy,
        (true, false, VKEY_X) | (false, true, VKEY_DELETE) => ClipboardKey::Cut,
        _ => return None,
    };
    Some((command, false))
}

/// Whether a key press is a modifier's, which moves no focus.
fn modifier(events: &[keys::KeyboardEvent]) -> bool {
    const SHIFT: i32 = 0x10;
    const CONTROL: i32 = 0x11;
    const ALT: i32 = 0x12;
    const CAPS_LOCK: i32 = 0x14;
    const LEFT_META: i32 = 0x5B;
    const RIGHT_META: i32 = 0x5C;
    const LEFT_SHIFT: i32 = 0xA0;
    const RIGHT_ALT: i32 = 0xA5;
    const NUM_LOCK: i32 = 0x90;
    const SCROLL_LOCK: i32 = 0x91;
    const ALT_GRAPH: i32 = 0xE1;
    events
        .iter()
        .find(|event| event.kind == KeyKind::RawKeyDown)
        .is_some_and(|down| {
            matches!(
                down.windows_key_code,
                SHIFT | CONTROL | ALT | CAPS_LOCK | LEFT_META | RIGHT_META | LEFT_SHIFT
                    ..=RIGHT_ALT | NUM_LOCK | SCROLL_LOCK | ALT_GRAPH
            )
        })
}

/// The focused frame of `pane`, if it runs no clipboard script.
fn unguarded_focus(pane: PaneId) -> Option<Frame> {
    // Without a focused frame, keys go to the main frame, as copies are
    // judged by in `frame_focused`.
    let browser = browser(pane)?;
    let frame = browser.focused_frame().or_else(|| browser.main_frame())?;
    let identifier = CefString::from(&frame.identifier()).to_string();
    let guarded = with_host(|host| {
        host.panes
            .get(&pane)
            .is_none_or(|state| state.guarded.contains(&identifier))
    });
    (!guarded).then_some(frame)
}

/// Does a clipboard key's work for a frame without the clipboard script: its
/// renderer copies the selection to the system clipboard, and a paste
/// types the system clipboard's text into its focused field. Chromium's own
/// clipboard is never read or written.
fn unguarded_clipboard(pane: PaneId, frame: &Frame, key: ClipboardKey) {
    // An agent's pane is no place for the person's clipboard.
    if driven(pane) {
        return;
    }
    let identifier = CefString::from(&frame.identifier()).to_string();
    match key {
        // The viewer's text is drawn by its plugin, whose selection only
        // Chromium sees; a cut there copies, as nothing in it is edited.
        ClipboardKey::Copy | ClipboardKey::Cut if in_pdf_viewer(frame) => {
            let selection = with_host(|host| host.panes.get(&pane)?.selection.clone());
            if let Some(text) = selection {
                copied(pane, frame, text);
            }
        }
        ClipboardKey::Copy | ClipboardKey::Cut => {
            let Some(mut message) = process_message_create(Some(&CefString::from(
                crate::render::COPY_SELECTION_MESSAGE,
            ))) else {
                return;
            };
            if let Some(arguments) = message.argument_list() {
                arguments.set_bool(0, (key == ClipboardKey::Cut).into());
            }
            frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
        }
        ClipboardKey::Paste => {
            // Typed into what has the focus, which takes it only if it is
            // a field.
            let id = with_host(|host| {
                let id = next_request(host);
                let state = host.panes.get_mut(&pane)?;
                state.pastes.insert(
                    id,
                    PendingPaste {
                        frame: identifier,
                        token: None,
                    },
                );
                Some(id)
            });
            if let Some(id) = id {
                hold(pane, PASTE_FINISH_WAIT_MS, false);
                send(
                    Event::ClipboardRead {
                        pane,
                        id,
                        primary: false,
                    },
                    Vec::new(),
                );
            }
        }
    }
}

/// Whether `frame` is Chromium's PDF viewer or a frame of its.
fn in_pdf_viewer(frame: &Frame) -> bool {
    let mut frame = Some(frame.clone());
    while let Some(current) = frame {
        if agent::pdf_viewer(&CefString::from(&current.url()).to_string()) {
            return true;
        }
        frame = current.parent();
    }
    false
}

/// What Chromium says is selected where `pane` has focus.
pub fn selection_changed(pane: PaneId, text: Option<String>) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.selected(text);
        }
    });
    publish_selection(pane);
}

/// Makes what the person selected in `pane` the desktop's primary selection,
/// which a middle click pastes, once they have finished selecting it.
fn publish_selection(pane: PaneId) {
    let text = with_host(|host| host.panes.get_mut(&pane)?.finished_selection());
    if let Some(text) = text {
        write_clipboard(pane, text, true);
    }
}

/// Whether a frame of `pane` runs the clipboard script, as its renderer
/// says.
pub fn guarded(pane: PaneId, frame: String, guarded: bool) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            if guarded {
                state.guarded.insert(frame);
            } else {
                state.guarded.remove(&frame);
            }
        }
    });
}

fn forget_old_paste_keys(keys: &mut VecDeque<Instant>) {
    while keys
        .front()
        .is_some_and(|pressed| pressed.elapsed() > PASTE_KEY_VALID)
    {
        keys.pop_front();
    }
}

/// Keeps an input request for a pane whose paste is under way, to run once
/// it finishes, in order.
fn hold_during_paste(request: Request) -> Option<Request> {
    let (Request::Key { pane, .. }
    | Request::Ime { pane, .. }
    | Request::Pointer { pane, .. }
    | Request::Touch { pane, .. }
    | Request::DragFiles { pane, .. }
    | Request::DropFiles { pane, .. }
    | Request::Wheel { pane, .. }) = &request
    else {
        return Some(request);
    };
    let pane = *pane;
    with_host(|host| {
        match host
            .panes
            .get_mut(&pane)
            .and_then(|state| state.held.as_mut())
        {
            Some(held) => {
                held.keys.push(request);
                None
            }
            None => Some(request),
        }
    })
}

/// Holds the pane's keys for up to `wait_ms` more. `extend` only lengthens
/// a hold already begun.
fn hold(pane: PaneId, wait_ms: i64, extend: bool) {
    let generation = with_host(|host| {
        let generation = next_request(host);
        let state = host.panes.get_mut(&pane)?;
        match &mut state.held {
            Some(held) => held.generation = generation,
            None if extend => return None,
            None => {
                state.held = Some(Held {
                    keys: Vec::new(),
                    generation,
                    settles: None,
                });
            }
        }
        Some(generation)
    });
    if let Some(generation) = generation {
        let mut task = client::release_task(pane, generation);
        post_delayed_task(ThreadId::UI, Some(&mut task), wait_ms);
    }
}

/// Runs the keys held for a paste, now that it finished or the wait for it
/// ran out. `generation` names the hold a timed release was posted for.
pub fn release_held(pane: PaneId, generation: Option<u64>) {
    let held = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        match (&state.held, generation) {
            (Some(held), Some(generation)) if held.generation != generation => None,
            // A paste finished while a key waits for the focus to settle:
            // the rest waits that out.
            (Some(held), None) if held.settles.is_some_and(|settles| Instant::now() < settles) => {
                let left = held.settles?.saturating_duration_since(Instant::now());
                let mut task = client::release_task(pane, held.generation);
                post_delayed_task(ThreadId::UI, Some(&mut task), left.as_millis() as i64 + 1);
                None
            }
            _ => state.held.take(),
        }
    });
    // Its window may have left meanwhile.
    let (Some(held), Some(client)) = (held, links::client_of(pane)) else {
        return;
    };
    // A held key may begin another paste, which holds the rest again.
    for request in held.keys {
        handle(client, request);
    }
    // A held key pressed before the pane lost focus is let go of elsewhere.
    with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if !state.focused {
            state.input.modifiers = wire::Modifiers::default();
        }
        Some(())
    });
}

/// A frame finished a paste. Input waits on while another paste is pending.
pub fn pasted(pane: PaneId) {
    let pending = with_host(|host| {
        host.panes
            .get(&pane)
            .is_some_and(|state| !state.pastes.is_empty())
    });
    if !pending {
        release_held(pane, None);
    }
}

/// CEF's "no range", for an input method's replacement range: its default,
/// zero to zero, would replace at the start of the field.
const NO_RANGE: Range = Range {
    from: u32::MAX,
    to: u32::MAX,
};

fn keyboard_event(event: keys::KeyboardEvent) -> KeyboardInputEvent {
    KeyboardInputEvent {
        type_: match event.kind {
            KeyKind::RawKeyDown => KeyEventType::RAWKEYDOWN,
            KeyKind::KeyUp => KeyEventType::KEYUP,
            KeyKind::Char => KeyEventType::CHAR,
        },
        modifiers: event.modifiers,
        dom_code: event.dom_code,
        dom_key: event.dom_key,
        windows_key_code: event.windows_key_code,
        text: event.text,
        unmodified_text: event.unmodified_text,
        ..Default::default()
    }
}

fn mouse_button(button: MouseButton) -> MouseButtonType {
    match button {
        MouseButton::Left => MouseButtonType::LEFT,
        MouseButton::Middle => MouseButtonType::MIDDLE,
        MouseButton::Right => MouseButtonType::RIGHT,
        MouseButton::Back => MouseButtonType::BACK,
        MouseButton::Forward => MouseButtonType::FORWARD,
    }
}

/// A position in physical pixels as DIPs in the view, moved back by as much
/// as a popup under it was moved to fit.
fn view_point(state: &Pane, x: f32, y: f32) -> (f32, f32) {
    let scale = scale_of(state);
    let (x, y) = (x / scale, y / scale);
    match &state.popup.rect {
        Some(rect)
            if state.popup.shown
                && x >= rect.x as f32
                && y >= rect.y as f32
                && x < (rect.x + rect.width) as f32
                && y < (rect.y + rect.height) as f32 =>
        {
            (
                x - state.popup.shift.0 as f32,
                y - state.popup.shift.1 as f32,
            )
        }
        _ => (x, y),
    }
}

fn pointer(pane: PaneId, x: f32, y: f32, action: Pointer) {
    if drag_pointer(pane, x, y, action) {
        return;
    }
    let Some(event) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if matches!(action, Pointer::Press { .. }) {
            let now = Instant::now();
            state.last_press = Some(now);
            state.last_focus_input = state.last_press;
            state.download_asked = Some(now);
        }
        let (x, y) = view_point(state, x, y);
        let input = &mut state.input;
        let (type_, button, click_count) = match action {
            Pointer::Move => (
                MouseInputEventType::MOVE,
                input
                    .buttons
                    .first()
                    .copied()
                    .map_or(MouseButtonType::NONE, mouse_button),
                0,
            ),
            Pointer::Leave => (MouseInputEventType::LEAVE, MouseButtonType::NONE, 0),
            Pointer::Press { button } => {
                let now = Instant::now();
                let count = match input.click {
                    Some(last)
                        if last.button == button
                            && now.duration_since(last.at) <= DOUBLE_CLICK_TIME
                            && (last.x - x).abs() <= DOUBLE_CLICK_DISTANCE
                            && (last.y - y).abs() <= DOUBLE_CLICK_DISTANCE =>
                    {
                        last.count + 1
                    }
                    _ => 1,
                };
                input.click = Some(Click {
                    button,
                    at: now,
                    x,
                    y,
                    count,
                });
                if !input.buttons.contains(&button) {
                    input.buttons.push(button);
                }
                input.pressed_at = Some((x, y));
                if button == MouseButton::Left {
                    state.last_select = Some(now);
                }
                (MouseInputEventType::DOWN, mouse_button(button), count)
            }
            Pointer::Release { button } => {
                input.buttons.retain(|held| *held != button);
                match button {
                    MouseButton::Left => state.last_select = Some(Instant::now()),
                    MouseButton::Middle => state.middle_click = Some(Instant::now()),
                    _ => {}
                }
                let count = input
                    .click
                    .filter(|last| last.button == button)
                    .map_or(1, |last| last.count);
                (MouseInputEventType::UP, mouse_button(button), count)
            }
        };
        Some(MouseInputEvent {
            type_,
            modifiers: keys::flags(input.modifiers, &input.buttons),
            x,
            y,
            screen_x: x,
            screen_y: y,
            button,
            click_count,
            pointer_type: PointerType::MOUSE,
            // Blink's id for the ordinary mouse pointer.
            pointer_id: i32::MAX,
            pressure: f32::NAN,
            device_id: -1,
            ..Default::default()
        })
    }) else {
        return;
    };
    if let Some(browser) = browser_host(pane) {
        browser.send_mouse_event(Some(&event));
    }
    if matches!(
        action,
        Pointer::Release {
            button: MouseButton::Left
        }
    ) {
        publish_selection(pane);
    }
    // As after a paste key, what follows waits for the page to paste, or for
    // its script to say it didn't. A frame without the script pastes nothing.
    if matches!(
        action,
        Pointer::Release {
            button: MouseButton::Middle
        }
    ) && unguarded_focus(pane).is_none()
    {
        hold(pane, PASTE_START_WAIT_MS, false);
    }
}

/// A finger's press, move, lift or cancel. A press is the person's
/// gesture, as a click is: it lets the page's copy reach the clipboard and
/// places the input method's window until the page says where its field is.
fn touch(pane: PaneId, id: i32, x: f32, y: f32, action: Touch) {
    let Some(events) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let (x, y) = view_point(state, x, y);
        let modifiers = keys::flags(state.input.modifiers, &[]);
        let forgotten = match state.input.fingers.apply(id, x, y, action) {
            Heard::Nothing => return None,
            Heard::Event => None,
            Heard::AfterCancelling(Finger { id, x, y }) => {
                Some(touch_event(id, x, y, TouchEventType::CANCELLED, modifiers))
            }
        };
        if action == Touch::Press {
            let now = Instant::now();
            state.input.pressed_at = Some((x, y));
            state.last_press = Some(now);
            state.last_focus_input = state.last_press;
            state.download_asked = Some(now);
        }
        let event = touch_event(
            id,
            x,
            y,
            match action {
                Touch::Press => TouchEventType::PRESSED,
                Touch::Move => TouchEventType::MOVED,
                Touch::Release => TouchEventType::RELEASED,
                Touch::Cancel => TouchEventType::CANCELLED,
            },
            modifiers,
        );
        Some(forgotten.into_iter().chain([event]))
    }) else {
        return;
    };
    if let Some(browser) = browser_host(pane) {
        for event in events {
            browser.send_touch_event(Some(&event));
        }
    }
}

/// Ends every finger on the pane for the page, as the compositor does when
/// it takes a touch: they lift elsewhere once the pane loses focus or is
/// hidden.
fn cancel_touches(pane: PaneId) {
    let Some((fingers, modifiers)) = with_host(|host| {
        let input = &mut host.panes.get_mut(&pane)?.input;
        Some((input.fingers.take(), keys::flags(input.modifiers, &[])))
    }) else {
        return;
    };
    let Some(browser) = browser_host(pane).filter(|_| !fingers.is_empty()) else {
        return;
    };
    for Finger { id, x, y } in fingers {
        let event = touch_event(id, x, y, TouchEventType::CANCELLED, modifiers);
        browser.send_touch_event(Some(&event));
    }
}

fn touch_event(id: i32, x: f32, y: f32, type_: TouchEventType, modifiers: u32) -> TouchEvent {
    TouchEvent {
        id,
        x,
        y,
        // Zero radii and pressure: the compositor reports neither, and
        // Chromium gives such a contact its default size.
        radius_x: 0.0,
        radius_y: 0.0,
        rotation_angle: 0.0,
        pressure: 0.0,
        type_,
        modifiers,
        pointer_type: PointerType::TOUCH,
    }
}

/// The scroll distance of one wheel notch, in pixels, matching the UI's.
const WHEEL_NOTCH: f32 = 76.0;

fn wheel(pane: PaneId, x: f32, y: f32, dx: f32, dy: f32) {
    let Some(event) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let scale = scale_of(state);
        let (x, y) = view_point(state, x, y);
        Some(WheelInputEvent {
            modifiers: keys::flags(state.input.modifiers, &state.input.buttons),
            x,
            y,
            screen_x: x,
            screen_y: y,
            delta_x: dx / scale,
            delta_y: dy / scale,
            wheel_ticks_x: dx / WHEEL_NOTCH,
            wheel_ticks_y: dy / WHEEL_NOTCH,
            delta_units: GestureScrollUnits::PRECISE_PIXEL,
            ..Default::default()
        })
    }) else {
        return;
    };
    if let Some(browser) = browser_host(pane) {
        browser.send_wheel_event(Some(&event));
    }
}

fn end_emptied_composition(pane: PaneId) {
    let emptied = with_host(|host| {
        host.panes
            .get_mut(&pane)
            .is_some_and(|state| std::mem::take(&mut state.input.emptied))
    });
    if emptied && let Some(browser) = browser_host(pane) {
        browser.ime_cancel_composition();
    }
}

fn input_method(pane: PaneId, ime: wire::Ime) {
    let Some(was_composing) = with_host(|host| {
        let input = &mut host.panes.get_mut(&pane)?.input;
        let was = input.composing || input.emptied;
        input.composing = matches!(&ime, wire::Ime::Preedit { text, .. } if !text.is_empty());
        input.emptied = was && matches!(&ime, wire::Ime::Preedit { text, .. } if text.is_empty());
        Some(was)
    }) else {
        return;
    };
    let Some(browser) = browser_host(pane) else {
        return;
    };
    match ime {
        wire::Ime::Preedit { text, selection } if !text.is_empty() => {
            let length = text.encode_utf16().count() as u32;
            let underline = CompositionUnderline {
                range: Range {
                    from: 0,
                    to: length,
                },
                // Transparent takes the text's color.
                color: 0,
                background_color: 0,
                thick: 0,
                style: CompositionUnderlineStyle::SOLID,
                ..Default::default()
            };
            let (from, to) = selection.unwrap_or((length, length));
            browser.ime_set_composition(
                Some(&CefString::from(text.as_str())),
                Some(&[underline]),
                Some(&NO_RANGE),
                Some(&Range {
                    from: from.min(length),
                    to: to.min(length),
                }),
            );
        }
        wire::Ime::Commit { text } => {
            browser.ime_commit_text(Some(&CefString::from(text.as_str())), Some(&NO_RANGE), 0);
        }
        // Kept until the next request shows whether a commit follows.
        wire::Ime::Preedit { .. } => {}
        wire::Ime::Cancel if was_composing => browser.ime_cancel_composition(),
        wire::Ime::Cancel => {}
    }
}

/// No window holds a pane in agent profile `profile` any more: its context
/// goes after [`Releases::GRACE_MS`], unless a pane opens in it first.
fn release_profile(profile: &Profile) {
    let generation = with_host(|host| host.releases.release(profile));
    forget_later(profile, generation);
}

fn forget_later(profile: &Profile, generation: u64) {
    let mut task = client::forget_task(profile.clone(), generation);
    post_delayed_task(ThreadId::UI, Some(&mut task), Releases::GRACE_MS);
}

/// Lets agent profile `profile`'s request context go, if the release at
/// `generation` is still the latest and no pane opened in it since. One
/// that still runs a pane, rather than closing it, waits another grace: the
/// UI releases a profile only once it holds no pane there, so that pane is
/// on its way out. A closing browser keeps its own reference until CEF
/// destroys it, and the context's memory goes with the last.
pub fn forget_profile(profile: &Profile, generation: u64) {
    let due = with_host(|host| {
        let in_use = host
            .panes
            .values()
            .any(|pane| !pane.closing && pane.profile.as_ref() == Some(profile));
        let due = host.releases.due(profile, generation, in_use);
        if due == Due::Forget {
            host.contexts.remove(profile);
        }
        due
    });
    if due == Due::Again {
        forget_later(profile, generation);
    }
}

/// The request context for an agent profile, created the first time a pane
/// opens in it.
fn context(profile: &Profile) -> Option<RequestContext> {
    // A pane in it again: it stays.
    with_host(|host| host.releases.reopened(profile));
    if let Some(context) = with_host(|host| host.contexts.get(profile).cloned()) {
        return Some(context);
    }
    let context = crate::profiles::create(profile)?;
    with_host(|host| host.contexts.insert(profile.clone(), context.clone()));
    Some(context)
}

// The fields of `Request::Open`, one for one.
#[allow(clippy::too_many_arguments)]
fn open(
    pane: PaneId,
    url: String,
    size: wire::Size,
    scale: f32,
    shown: bool,
    focused: bool,
    profile: Option<Profile>,
    id: Option<BrowserId>,
    driven: bool,
    software: bool,
    scroll: Option<wire::Scroll>,
) {
    // Only a pane in an agent's profile is ever an agent's.
    let id = id.filter(|_| profile.is_some());
    let opened = with_host(|host| {
        if host.quitting || host.panes.contains_key(&pane) {
            return None;
        }
        let software = software || host.software.is_some();
        let connected =
            id.is_some_and(|id| host.connected.contains(&id) && !host.targets.contains_key(&id));
        host.panes.insert(
            pane,
            Pane {
                shown,
                hidden: !shown && !(driven && profile.is_some()),
                focused,
                restore_scroll: scroll.filter(|scroll| !scroll.is_origin()),
                software,
                driven: driven && profile.is_some(),
                id,
                connected,
                profile: profile.clone(),
                ..Pane::new(size, scale)
            },
        );
        Some((software, connected))
    });
    let Some((software, connected)) = opened else {
        return;
    };
    if connected {
        send(Event::Connected { pane, connected }, Vec::new());
    }
    let fail = |message: &str| {
        let pending_downloads = with_host(|host| {
            host.panes
                .remove(&pane)
                .map(|state| state.pending_downloads)
                .unwrap_or_default()
        });
        for (retry, _) in pending_downloads {
            send(
                Event::DownloadRetry {
                    pane,
                    retry,
                    started: false,
                },
                Vec::new(),
            );
        }
        send(
            Event::Failed {
                pane: Some(pane),
                message: message.into(),
            },
            Vec::new(),
        );
        send(Event::Closed { pane }, Vec::new());
    };
    // An agent's pane never falls back to the person's profile.
    let mut context = match &profile {
        Some(profile) => match context(profile) {
            Some(context) => Some(context),
            None => return fail("CEF could not create the agent's browser profile"),
        },
        None => None,
    };
    // An agent's page may open nothing but web pages and local files, from
    // the first.
    let url = match &profile {
        Some(_) if !navigation_allowed(&url, true, None) => "about:blank".into(),
        _ => url,
    };
    let mut window = WindowInfo::default();
    let mut settings = BrowserSettings::default();
    configure(&mut window, &mut settings, software);
    let mut client = client::client(pane, profile.is_some());
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut client),
        Some(&CefString::from(url.as_str())),
        Some(&settings),
        None,
        context.as_mut(),
    );
    if created != 1 {
        fail("CEF could not create the browser");
    }
}

/// Sets how a pane's browser draws: into the host's frames, not a window.
fn configure(window: &mut WindowInfo, settings: &mut BrowserSettings, software: bool) {
    window.windowless_rendering_enabled = 1;
    window.shared_texture_enabled = i32::from(!software);
    settings.windowless_frame_rate = 60;
    settings.background_color = 0xffff_ffff;
}

/// Gives the window a page in the person's pane `opener` asks to open a pane
/// of its own, so the two pages keep reaching each other: a sign-in's popup
/// answers the page that opened it. It stays hidden until the UI shows it.
/// `popup` is CEF's number for it, and `is_window` whether the page asked for
/// a small window rather than a tab. `None` when none may open.
pub fn popup_opening(
    opener: PaneId,
    popup: i32,
    url: Option<String>,
    (is_window, background): (bool, bool),
    window: &mut WindowInfo,
    settings: &mut BrowserSettings,
) -> Option<Client> {
    let (pane, software) = with_host(|host| {
        let state = host.panes.get(&opener)?;
        if host.quitting || state.closing || state.retiring || state.stopped {
            return None;
        }
        let (size, scale, software) = (state.size, state.scale, state.software);
        let pane = links::open_from(opener)?;
        host.panes.insert(
            pane,
            Pane {
                shown: false,
                hidden: true,
                software,
                opening: Some(Opening {
                    opener,
                    popup,
                    url,
                    window: is_window,
                    background,
                }),
                ..Pane::new(size, scale)
            },
        );
        Some((pane, software))
    })?;
    configure(window, settings, software);
    Some(client::client(pane, false))
}

/// CEF gave up on the window `popup` of `opener`, so its pane goes too.
pub fn popup_aborted(opener: PaneId, popup: i32) {
    let pane = with_host(|host| {
        host.panes.iter().find_map(|(pane, state)| {
            let opening = state.opening.as_ref()?;
            (opening.opener == opener && opening.popup == popup).then_some(*pane)
        })
    });
    if let Some(pane) = pane {
        closed(pane);
    }
}

/// Whether `pane`'s agent drives it, as the window it is in says.
fn set_driven(pane: PaneId, driven: bool) {
    let changed = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let driven = driven && state.profile.is_some();
        (state.driven != driven).then(|| state.driven = driven)
    });
    if changed.is_some() {
        // Whoever it waited for no longer answers it.
        dismiss_dialog(pane, false);
        guard_workers(pane);
    }
}

fn set_hidden(pane: PaneId, hidden: bool) {
    let retired = with_host(|host| {
        let mut state = host.panes.remove(&pane)?;
        state.hidden = hidden;
        if hidden {
            state.input.forget_held();
        }
        let popup = state.popup.shown;
        // A hidden pane paints nothing, so its buffers would only hold
        // memory; it allocates new ones when it is shown.
        let retired = if hidden {
            release_targets(host, &mut state)
        } else {
            None
        };
        host.panes.insert(pane, state);
        Some((retired, popup))
    });
    let Some((retired, popup)) = retired else {
        return;
    };
    if let Some(pool) = retired {
        send(Event::PoolRetired { pane, pool }, Vec::new());
    }
    if !hidden {
        watch_frames(pane);
    }
    if let Some(browser) = browser_host(pane) {
        browser.was_hidden(hidden.into());
        if !hidden {
            // Hiding gave up the popup's image too.
            if popup {
                browser.invalidate(PaintElementType::POPUP);
            }
            browser.invalidate(PaintElementType::VIEW);
        }
    }
}

/// Closes `browser` from the loop, by force. A windowless browser is destroyed
/// as it is closed, so closing it within one of its own callbacks, such as the
/// one that says it was created, leaves CEF using a browser that is gone, which
/// crashes the host.
fn close_browser(browser: Browser) {
    let mut task = client::close_task(browser);
    post_task(ThreadId::UI, Some(&mut task));
}

pub fn close(pane: PaneId) {
    target_gone(pane);
    cancel_drag(pane, false);
    stop_dropping(pane);
    let (browser, pending_downloads) = with_host(|host| match host.panes.get_mut(&pane) {
        Some(state) => {
            state.closing = true;
            let pending = std::mem::take(&mut state.pending_downloads);
            (state.browser.clone(), pending)
        }
        None => (None, Vec::new()),
    });
    for (retry, _) in pending_downloads {
        send(
            Event::DownloadRetry {
                pane,
                retry,
                started: false,
            },
            Vec::new(),
        );
    }
    // A held `beforeunload` must not keep the pane open.
    dismiss_dialog(pane, true);
    // A browser not created yet closes once it is: see [`created`].
    if let Some(browser) = browser {
        close_browser(browser);
    }
}

/// Retires `pane` so its active downloads can finish after its UI card closes,
/// or closes it immediately if no downloads remain under way (#8120).
fn retire(pane: PaneId) {
    if !crate::downloads::has_active(pane) {
        close(pane);
        return;
    }
    target_gone(pane);
    cancel_drag(pane, false);
    stop_dropping(pane);
    crate::pdf_fetch::pane_closing(pane);
    let retired = with_host(|host| {
        let mut state = host.panes.remove(&pane)?;
        if state.closing || state.retiring {
            host.panes.insert(pane, state);
            return None;
        }
        state.retiring = true;
        state.hidden = true;
        state.focused = false;
        state.pending_url = None;
        let pending_downloads = std::mem::take(&mut state.pending_downloads);
        state.restore_scroll = None;
        state.menu = None;
        state.held = None;
        state.pastes.clear();
        state.read = None;
        state.input = Input::default();
        let pool = release_targets(host, &mut state);
        let browser = state.browser.clone();
        host.panes.insert(pane, state);
        Some((pool, browser, pending_downloads))
    });
    let Some((pool, browser, pending_downloads)) = retired else {
        return;
    };
    for (retry, _) in pending_downloads {
        send(
            Event::DownloadRetry {
                pane,
                retry,
                started: false,
            },
            Vec::new(),
        );
    }
    if let Some(pool) = pool {
        send(Event::PoolRetired { pane, pool }, Vec::new());
    }
    dismiss_dialog(pane, true);
    if let Some(browser) = browser {
        if let Some(host) = browser.host() {
            host.set_audio_muted(1);
            host.set_focus(0);
            host.was_hidden(1);
        }
        if let Some(frame) = browser.main_frame() {
            frame.load_url(Some(&CefString::from("about:blank")));
        }
    }
    // What it saves goes on without its page.
    let id = with_host(|host| host.panes.get(&pane)?.id);
    if let Some(id) = id {
        moving::gone(id);
    }
}

fn quit() {
    let (open, checker) = with_host(|host| {
        host.quitting = true;
        if let Some(check) = host.check.take()
            && let (Some(target), Some(blitter)) = (check.target, host.blitter.as_mut())
        {
            blitter.destroy_target(target);
        }
        let checker = match &host.checker {
            None => None,
            Some(Checker::Creating) => Some(None),
            Some(Checker::Created(browser)) => Some(Some(browser.clone())),
        };
        (host.panes.keys().copied().collect::<Vec<_>>(), checker)
    });
    if open.is_empty() && checker.is_none() {
        quit_message_loop();
        return;
    }
    // A checking browser still being created closes once it is.
    if let Some(Some(browser)) = checker {
        close_browser(browser);
    }
    for pane in open {
        close(pane);
    }
    // A browser that never finishes closing must not keep the host alive.
    let mut task = client::quit_task();
    post_delayed_task(ThreadId::UI, Some(&mut task), 3000);
}

/// Drops a lost blitter once every target, retired image, and cached import
/// belonging to its Vulkan device has been destroyed.
fn maybe_reclaim_lost_blitter(host: &mut Host) {
    if host.blitter.as_ref().is_some_and(vk::Blitter::can_reclaim) {
        host.blitter = None;
    }
}

/// Destroys a pane's buffers and returns the pool they formed.
fn release_targets(host: &mut Host, pane: &mut Pane) -> Option<u32> {
    let retired = pane.frames.retire();
    if let Some(blitter) = host.blitter.as_mut() {
        for target in pane.targets.drain(..).chain(pane.popup.image.take()) {
            blitter.destroy_target(target);
        }
    }
    maybe_reclaim_lost_blitter(host);
    pane.buffers.clear();
    pane.popup.pixels = None;
    retired
}

/// Retires GPU targets across the active pane (temporarily removed from
/// `host.panes`), every remaining pane in `host.panes`, and any in-flight
/// startup check, then drops the lost blitter once all of its targets are gone.
fn retire_all_gpu_targets(
    host: &mut Host,
    active: Option<(PaneId, &mut Pane)>,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    let mut blitter = host.blitter.take();
    let mut release_one = |pane: PaneId, state: &mut Pane| {
        if state.software {
            return;
        }
        let retired = state.frames.retire();
        if let Some(blitter) = blitter.as_mut() {
            for target in state.targets.drain(..).chain(state.popup.image.take()) {
                blitter.destroy_target(target);
            }
        }
        if let Some(pool) = retired {
            outgoing.push((Event::PoolRetired { pane, pool }, Vec::new()));
        }
        if !state.stopped && !state.closing && !state.retiring {
            state.waiting_for_gpu = true;
        }
    };
    if let Some((pane, state)) = active {
        release_one(pane, state);
    }
    for (&pane, state) in &mut host.panes {
        release_one(pane, state);
    }
    if let Some(check) = host.check.as_mut()
        && let Some(target) = check.target.take()
        && let Some(blitter) = blitter.as_mut()
    {
        blitter.destroy_target(target);
    }
    host.blitter = blitter;
    maybe_reclaim_lost_blitter(host);
}

fn schedule_blitter_reopen(host: &mut Host, delay: Duration) -> Option<i64> {
    if host.reopen_posted || host.quitting || host.software.is_some() || host.display.is_none() {
        return None;
    }
    host.reopen_posted = true;
    Some((delay.as_millis() as i64).max(1))
}

struct Repaint {
    pane: PaneId,
    view: bool,
    popup: bool,
}

fn collect_waiting_repaints(host: &mut Host) -> Vec<Repaint> {
    let mut repaints = Vec::new();
    for (&pane, state) in &mut host.panes {
        if state.waiting_for_gpu {
            state.waiting_for_gpu = false;
            if !state.software
                && !state.hidden
                && !state.closing
                && !state.stopped
                && !state.retiring
            {
                repaints.push(Repaint {
                    pane,
                    view: true,
                    popup: state.popup.shown,
                });
            }
        }
    }
    repaints
}

fn give_up_all_gpu_panes(
    host: &mut Host,
    mut active: Option<(PaneId, &mut Pane)>,
    reason: &str,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    retire_all_gpu_targets(
        host,
        active.as_mut().map(|(pane, state)| (*pane, &mut **state)),
        outgoing,
    );
    if host.software.is_none() {
        host.software = Some(reason.to_owned());
        outgoing.push((
            Event::FrameMode {
                mode: wire::FrameMode::Software {
                    reason: reason.to_owned(),
                },
            },
            Vec::new(),
        ));
    }
    host.blitter = None;
    if let Some((pane, state)) = active {
        state.waiting_for_gpu = false;
        if !state.software && !state.closing && !state.retiring {
            give_up(pane, state, reason.to_owned(), outgoing);
        }
    }
    for (&pane, state) in &mut host.panes {
        state.waiting_for_gpu = false;
        if !state.software && !state.closing && !state.retiring {
            give_up(pane, state, reason.to_owned(), outgoing);
        }
    }
}

fn handle_device_lost(
    host: &mut Host,
    mut active: Option<(PaneId, &mut Pane)>,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) -> Option<i64> {
    eprintln!("cagents-browser: the GPU was lost; retiring buffers and reopening the blitter");
    retire_all_gpu_targets(
        host,
        active.as_mut().map(|(pane, state)| (*pane, &mut **state)),
        outgoing,
    );
    let now = Instant::now();
    match host.blitter_recovery.on_device_lost(now) {
        ReopenAction::TryNow => schedule_blitter_reopen(host, BlitterRecovery::INITIAL_RETRY_DELAY),
        ReopenAction::WaitUntil(at) => {
            schedule_blitter_reopen(host, at.saturating_duration_since(now))
        }
        ReopenAction::Exhausted(reason) => {
            give_up_all_gpu_panes(
                host,
                active,
                &format!("The browser stopped copying its frames: {reason}"),
                outgoing,
            );
            None
        }
    }
}

enum EnsureBlitter {
    /// A live `host.blitter` is ready (bool is true when it was just reopened).
    Ready(bool),
    /// Waiting on backoff before attempting to reopen; optional delay to post.
    RetryAfter(Option<i64>),
    /// GPU recovery was already exhausted and `give_up_all_gpu_panes` has run.
    Exhausted,
}

fn ensure_blitter(
    host: &mut Host,
    mut active: Option<(PaneId, &mut Pane)>,
    now: Instant,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) -> EnsureBlitter {
    if host.blitter.as_ref().is_some_and(|b| !b.is_lost()) {
        return EnsureBlitter::Ready(false);
    }
    if host.blitter.as_ref().is_some_and(vk::Blitter::is_lost) {
        // The blitter transitioned to lost outside `handle_device_lost` (for
        // example, during `release_targets` or `popup_shown(false)` while
        // another pane still held targets). Retire every GPU target now so the
        // lost device is reclaimed instead of spinning forever.
        let delay = handle_device_lost(
            host,
            active.as_mut().map(|(pane, state)| (*pane, &mut **state)),
            outgoing,
        );
        if host.blitter_recovery.is_exhausted() {
            return EnsureBlitter::Exhausted;
        }
        if host.software.is_some() || host.display.is_none() {
            let reason = host.software.clone().unwrap_or_else(|| {
                "The browser can't copy its frames on this computer's GPU.".into()
            });
            give_up_all_gpu_panes(host, active, &reason, outgoing);
            return EnsureBlitter::Exhausted;
        }
        return EnsureBlitter::RetryAfter(delay);
    }
    if host.software.is_some() || host.display.is_none() {
        let reason = host
            .software
            .clone()
            .unwrap_or_else(|| "The browser can't copy its frames on this computer's GPU.".into());
        give_up_all_gpu_panes(host, active, &reason, outgoing);
        return EnsureBlitter::Exhausted;
    }
    match host.blitter_recovery.check(now) {
        ReopenAction::WaitUntil(at) => EnsureBlitter::RetryAfter(schedule_blitter_reopen(
            host,
            at.saturating_duration_since(now),
        )),
        ReopenAction::Exhausted(reason) => {
            give_up_all_gpu_panes(
                host,
                active,
                &format!("The browser stopped copying its frames: {reason}"),
                outgoing,
            );
            EnsureBlitter::Exhausted
        }
        ReopenAction::TryNow => {
            let display = host.display.as_ref().expect("checked above");
            let opened = vk::Blitter::new(display.main_device).and_then(|blitter| {
                if shared_modifiers(display, &blitter).is_empty() {
                    Err(format!(
                        "the desktop imports no frame layout {} writes",
                        blitter.name
                    ))
                } else {
                    Ok(blitter)
                }
            });
            match opened {
                Ok(blitter) => {
                    eprintln!(
                        "cagents-browser: reopened frame blitter on {}",
                        blitter.name
                    );
                    host.blitter = Some(blitter);
                    host.blitter_recovery.on_reopen_succeeded();
                    EnsureBlitter::Ready(true)
                }
                Err(reason) => {
                    eprintln!("cagents-browser: couldn't reopen frame blitter: {reason}");
                    match host.blitter_recovery.on_reopen_failed(now, reason) {
                        ReopenAction::WaitUntil(at) => EnsureBlitter::RetryAfter(
                            schedule_blitter_reopen(host, at.saturating_duration_since(now)),
                        ),
                        ReopenAction::TryNow => EnsureBlitter::RetryAfter(schedule_blitter_reopen(
                            host,
                            BlitterRecovery::INITIAL_RETRY_DELAY,
                        )),
                        ReopenAction::Exhausted(reason) => {
                            give_up_all_gpu_panes(
                                host,
                                active,
                                &format!("The browser stopped copying its frames: {reason}"),
                                outgoing,
                            );
                            EnsureBlitter::Exhausted
                        }
                    }
                }
            }
        }
    }
}

fn dispatch_gpu_followups(
    outgoing: Vec<(Event, Vec<OwnedFd>)>,
    retry_delay: Option<i64>,
    repaints: Vec<Repaint>,
) {
    for (event, fds) in outgoing {
        send(event, fds);
    }
    if let Some(delay) = retry_delay {
        let mut task = client::reopen_blitter_task();
        post_delayed_task(ThreadId::UI, Some(&mut task), delay);
    }
    for repaint in repaints {
        if let Some(browser) = browser_host(repaint.pane) {
            if repaint.view {
                browser.invalidate(PaintElementType::VIEW);
            }
            if repaint.popup {
                browser.invalidate(PaintElementType::POPUP);
            }
        }
    }
}

/// Delayed retry callback that attempts to reopen a fresh Vulkan blitter after
/// `VK_ERROR_DEVICE_LOST` and invalidates any waiting visible GPU panes.
pub fn try_reopen_blitter() {
    let mut outgoing = Vec::new();
    let (retry_delay, repaints) = with_host(|host| {
        host.reopen_posted = false;
        if host.quitting || host.software.is_some() || host.display.is_none() {
            return (None, Vec::new());
        }
        match ensure_blitter(host, None, Instant::now(), &mut outgoing) {
            EnsureBlitter::Ready(_) => (None, collect_waiting_repaints(host)),
            EnsureBlitter::RetryAfter(delay) => (delay, Vec::new()),
            EnsureBlitter::Exhausted => (None, Vec::new()),
        }
    });
    dispatch_gpu_followups(outgoing, retry_delay, repaints);
}

/// Physical pixels per DIP.
fn scale_of(state: &Pane) -> f32 {
    if state.scale.is_finite() && state.scale > 0.0 {
        state.scale
    } else {
        1.0
    }
}

// CEF callbacks, on the message loop.

pub fn cursor_changed(pane: PaneId, cursor: wire::Cursor) {
    // A drag shows its own shape: the page's waits for it to end.
    let dragging = with_host(|host| {
        let dragging = host.panes.get_mut(&pane)?.drag.as_mut()?;
        dragging.page_cursor = Some(cursor);
        Some(())
    });
    if dragging.is_none() {
        show_cursor(pane, cursor);
    }
}

fn show_cursor(pane: PaneId, cursor: wire::Cursor) {
    let changed = with_host(|host| {
        host.panes
            .get_mut(&pane)
            .is_some_and(|state| state.cursor.replace(cursor) != Some(cursor))
    });
    if changed {
        send(Event::Cursor { pane, cursor }, Vec::new());
    }
}

/// A frame's renderer says which text field it has focused, if any. Each
/// renderer reports on its own, in no order with the others', so the host
/// keeps each frame's report: the field that has the page's focus is the
/// one a frame just focused, or after a frame's field lost focus, the one
/// in the frame Chromium says is focused.
pub fn focused_field(pane: PaneId, frame: String, field: Option<Field>) {
    let focused_frame = field.is_none().then(|| {
        browser(pane)
            .and_then(|browser| browser.focused_frame())
            .map(|frame| CefString::from(&frame.identifier()).to_string())
    });
    with_host(|host| {
        let Some(state) = host.panes.get_mut(&pane) else {
            return;
        };
        let scale = scale_of(state);
        let dip = |value: i32| (value as f32 / scale).round() as i32;
        let reported = field.is_some();
        let (frame, field) = match field {
            Some(field) => {
                let field = Field {
                    bounds: field.bounds.map(|bounds| Rect {
                        x: dip(bounds.x),
                        y: dip(bounds.y),
                        width: dip(bounds.width),
                        height: dip(bounds.height),
                    }),
                    ..field
                };
                state.fields.insert(frame.clone(), field.clone());
                (Some(frame), Some(field))
            }
            None => {
                state.fields.remove(&frame);
                let frame = focused_frame.flatten();
                let field = frame
                    .as_ref()
                    .and_then(|frame| state.fields.get(frame))
                    .cloned();
                (frame.filter(|_| field.is_some()), field)
            }
        };
        // Another field's caret and composition aren't this one's. A frame
        // reporting a field focused a new one; one losing its field leaves
        // the same one focused only when that is in another frame.
        if reported || state.field_frame != frame {
            state.input.caret = None;
            state.input.composing = false;
            state.input.emptied = false;
        }
        state.field_frame = frame;
        state.input.field = field;
    });
    report_text_input(pane);
}

/// The composition's characters moved: the caret follows the last.
pub fn composition_bounds(pane: PaneId, bounds: &[Rect]) {
    let Some(last) = bounds.last() else { return };
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.input.caret = Some(Rect {
                x: last.x + last.width,
                width: 1,
                ..last.clone()
            });
        }
    });
    report_text_input(pane);
}

/// Tells the UI where the focused text field's caret is, in physical
/// pixels, when that changed.
fn report_text_input(pane: PaneId) {
    let changed = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let scale = scale_of(state);
        let input = &state.input;
        let reported = input.field.as_ref().map(|field| {
            let caret = input
                .caret
                .clone()
                .unwrap_or_else(|| field_caret(field.bounds.as_ref(), input.pressed_at));
            let physical = |value: i32| (value.max(0) as f32 * scale).round() as u32;
            let caret = wire::Rect {
                x: physical(caret.x),
                y: physical(caret.y),
                width: physical(caret.width).max(1),
                height: physical(caret.height).max(1),
            };
            (caret, field.secure)
        });
        (state.text_input != reported).then(|| {
            state.text_input = reported;
            reported
        })
    });
    if let Some(reported) = changed {
        let (caret, secure) =
            reported.map_or((None, false), |(caret, secure)| (Some(caret), secure));
        send(
            Event::TextInput {
                pane,
                caret,
                secure,
            },
            Vec::new(),
        );
    }
}

/// About where a field's caret is, in DIPs, until a composition places it:
/// where the field was clicked, a line high, or else its start.
fn field_caret(bounds: Option<&Rect>, pressed_at: Option<(f32, f32)>) -> Rect {
    let line = |x: f32, y: f32| Rect {
        x: x as i32,
        y: y as i32 - 8,
        width: 1,
        height: 16,
    };
    match (bounds, pressed_at) {
        (Some(bounds), Some((x, y)))
            if (bounds.x..=bounds.x + bounds.width).contains(&(x as i32))
                && (bounds.y..=bounds.y + bounds.height).contains(&(y as i32)) =>
        {
            line(x, y)
        }
        (Some(bounds), _) => Rect {
            x: bounds.x,
            y: bounds.y,
            width: 1,
            height: bounds.height.clamp(1, 24),
        },
        (None, Some((x, y))) => line(x, y),
        (None, None) => line(0.0, 8.0),
    }
}

// The clipboard.

fn next_request(host: &mut Host) -> u64 {
    host.last_request += 1;
    host.last_request
}

/// Whether `frame` is the one in its browser with focus: the main frame
/// when Chromium names none.
fn frame_focused(pane: PaneId, frame: &Frame) -> bool {
    let identifier = |frame: &Frame| CefString::from(&frame.identifier()).to_string();
    match browser(pane).and_then(|browser| browser.focused_frame()) {
        Some(focused) => identifier(&focused) == identifier(frame),
        None => frame.is_main() == 1,
    }
}

/// A frame went away: its field, if it had one, no longer has focus.
pub fn frame_detached(pane: PaneId, frame: &Frame) {
    let identifier = CefString::from(&frame.identifier()).to_string();
    let had_field = with_host(|host| {
        // A frame kept for going back keeps its script, so it stays
        // guarded: its context, released when it goes for good, says so.
        host.panes
            .get(&pane)
            .is_some_and(|state| state.fields.contains_key(&identifier))
    });
    if had_field {
        focused_field(pane, identifier, None);
    }
}

/// The page copied or cut text. Only the focused frame of the focused pane
/// writes: a page can't bypass its own script's checks to write from the
/// background.
pub fn copied(pane: PaneId, frame: &Frame, text: String) {
    let focused = with_host(|host| {
        host.panes.get(&pane).is_some_and(|state| {
            state.focused
                || state
                    .last_press
                    .is_some_and(|pressed| pressed.elapsed() < PRESS_FOCUSES)
        })
    });
    if !focused || !frame_focused(pane, frame) {
        eprintln!("cagents-browser: ignored a copy from a frame without focus");
        return;
    }
    // An agent's copy is no copy of the person's, even with their focus
    // still in the pane.
    if driven(pane) {
        eprintln!("cagents-browser: ignored a copy in a pane an agent drives");
        return;
    }
    write_clipboard(pane, text, false);
}

/// Puts `text` on the system clipboard, or makes it the primary selection.
fn write_clipboard(pane: PaneId, text: String, primary: bool) {
    if text.len() > wire::MAX_CLIPBOARD_TEXT {
        eprintln!(
            "cagents-browser: did not copy {} bytes, over the {} MB the clipboard takes",
            text.len(),
            wire::MAX_CLIPBOARD_TEXT / (1024 * 1024)
        );
        return;
    }
    if text.len() <= wire::MAX_INLINE_TEXT {
        send(
            Event::ClipboardWrite {
                pane,
                text,
                primary,
            },
            Vec::new(),
        );
        return;
    }
    match transport::sealed_text(&text) {
        Ok(fd) => send(
            Event::ClipboardWrite {
                pane,
                text: String::new(),
                primary,
            },
            vec![fd],
        ),
        Err(error) => eprintln!("cagents-browser: could not pass on copied text: {error}"),
    }
}

/// A frame is pasting: the UI is asked for the system clipboard's text, or
/// with `primary` the primary selection's, which goes back to the frame's
/// renderer as `token`.
pub fn paste_requested(pane: PaneId, frame: String, token: i32, primary: bool) {
    let id = with_host(|host| {
        let id = next_request(host);
        let state = host.panes.get_mut(&pane)?;
        // Only a paste the person asked for reads the clipboard.
        let asked = if primary {
            state
                .middle_click
                .take()
                .is_some_and(|clicked| clicked.elapsed() <= PASTE_KEY_VALID)
        } else {
            forget_old_paste_keys(&mut state.paste_keys);
            state.paste_keys.pop_front().is_some()
        };
        if !asked {
            eprintln!("cagents-browser: ignored a paste the person didn't ask for");
            return None;
        }
        state.pastes.insert(
            id,
            PendingPaste {
                frame,
                token: Some(token),
            },
        );
        Some(id)
    });
    if let Some(id) = id {
        hold(pane, PASTE_FINISH_WAIT_MS, true);
        send(Event::ClipboardRead { pane, id, primary }, Vec::new());
    }
}

/// The name of the process message that carries a paste's text to the
/// renderer: its token, then the text or null.
pub const PASTE_MESSAGE: &str = "cagents.paste";

/// The name of the process message that carries a read's token to the
/// browser, and back to the renderer, its token and then the text or null.
pub const READ_MESSAGE: &str = "cagents.read";

/// The focused frame of `pane` asks to read the clipboard, as its read
/// `token`. Unless [`clipboard::admit`] refuses it outright, the UI asks the
/// person and answers with [`Request::Paste`]; a refusal answers at once.
pub fn read_requested(pane: PaneId, frame: &Frame, token: i32) {
    let identifier = CefString::from(&frame.identifier()).to_string();
    let origin = page_origin(&CefString::from(&frame.url()).to_string());
    let frame_focused = frame_focused(pane, frame);
    let embedder = (frame.is_main() != 1)
        .then(|| browser(pane)?.main_frame())
        .flatten()
        .and_then(|main| page_origin(&CefString::from(&main.url()).to_string()))
        .filter(|embedder| Some(embedder) != origin.as_ref());
    let asked = with_host(|host| {
        let id = next_request(host);
        let Some(state) = host.panes.get_mut(&pane) else {
            return Err(clipboard::Refusal::Background);
        };
        clipboard::admit(clipboard::Asker {
            pane_focused: state.focused,
            since_press: state.last_press.map(|pressed| pressed.elapsed()),
            frame_focused,
            agent_profile: state.profile.is_some(),
            driven: state.driven,
            waiting: state.read.is_some(),
        })?;
        let origin = origin.ok_or(clipboard::Refusal::NoOrigin)?;
        state.read = Some(PendingRead {
            id,
            frame: identifier,
            token,
            origin: origin.clone(),
        });
        Ok((id, origin))
    });
    match asked {
        Ok((id, origin)) => send(
            Event::ClipboardPermission {
                pane,
                id,
                origin,
                embedder,
            },
            Vec::new(),
        ),
        Err(refusal) => {
            eprintln!(
                "cagents-browser: refused a clipboard read: {}",
                refusal.describe()
            );
            answer_read(frame, token, None);
        }
    }
}

/// Gives a frame's renderer the answer to its read `token`: the text, or
/// null for a refusal.
fn answer_read(frame: &Frame, token: i32, text: Option<&str>) {
    let Some(mut message) = process_message_create(Some(&CefString::from(READ_MESSAGE))) else {
        return;
    };
    if let Some(arguments) = message.argument_list() {
        arguments.set_int(0, token);
        match text {
            Some(text) => arguments.set_string(1, Some(&CefString::from(text))),
            None => arguments.set_null(1),
        };
    }
    frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
}

/// The person answered read `pending` with the system clipboard's `text`,
/// or refused it with none. The frame gets it only while it still shows the
/// origin they were asked about, and no agent has taken the pane since.
fn finish_read(pane: PaneId, pending: PendingRead, text: Option<String>) {
    let Some(frame) = browser(pane).and_then(|browser| {
        browser.frame_by_identifier(Some(&CefString::from(pending.frame.as_str())))
    }) else {
        return;
    };
    let same_origin = page_origin(&CefString::from(&frame.url()).to_string())
        .is_some_and(|origin| origin == pending.origin);
    let text = text.filter(|_| same_origin && !driven(pane));
    answer_read(&frame, pending.token, text.as_deref());
}

fn paste(pane: PaneId, id: u64, text: Option<String>) {
    let read = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.read.take_if(|read| read.id == id)
    });
    if let Some(read) = read {
        finish_read(pane, read, text);
        return;
    }
    let Some(pending) = with_host(|host| host.panes.get_mut(&pane)?.pastes.remove(&id)) else {
        return;
    };
    // An agent took the pane back while the text was on its way.
    let text = text.filter(|_| !driven(pane));
    let Some(token) = pending.token else {
        // Typed where the paste began, if the focus is still there.
        let focused = browser(pane)
            .and_then(|browser| browser.focused_frame())
            .is_some_and(|frame| CefString::from(&frame.identifier()).to_string() == pending.frame);
        if let (true, Some(text), Some(host)) = (focused, text, browser_host(pane)) {
            host.ime_commit_text(Some(&CefString::from(text.as_str())), Some(&NO_RANGE), 0);
        }
        pasted(pane);
        return;
    };
    let frame = browser(pane).and_then(|browser| {
        browser.frame_by_identifier(Some(&CefString::from(pending.frame.as_str())))
    });
    let (Some(frame), Some(mut message)) = (
        frame,
        process_message_create(Some(&CefString::from(PASTE_MESSAGE))),
    ) else {
        return;
    };
    if let Some(arguments) = message.argument_list() {
        arguments.set_int(0, token);
        match text {
            Some(text) => arguments.set_string(1, Some(&CefString::from(text.as_str()))),
            None => arguments.set_null(1),
        };
    }
    frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
}

// The context menu.

/// The person asked for a context menu in `frame`, which its page did not
/// cancel. The UI shows its own: Chromium's would run its commands on its
/// own clipboard, not the system's.
pub fn context_menu(pane: PaneId, frame: &Frame, params: &ContextMenuParams) {
    // Nothing the person could choose belongs in an agent's pane.
    if driven(pane) {
        return;
    }
    let text = |text: CefStringUserfree| Some(CefString::from(&text).to_string());
    let address = |text: Option<String>| text.filter(|text| !text.is_empty());
    let flags = params.type_flags().as_ref().0;
    let has = |flag: sys::cef_context_menu_type_flags_t| flags & flag.0 != 0;
    let edit = params.edit_state_flags().as_ref().0;
    let can = |flag: sys::cef_context_menu_edit_state_flags_t| edit & flag.0 != 0;
    let link = address(text(params.link_url()));
    let image = (params.media_type() == ContextMenuMediaType::IMAGE)
        .then(|| address(text(params.source_url())))
        .flatten();
    let (x, y) = (params.xcoord(), params.ycoord());
    let frame = CefString::from(&frame.identifier()).to_string();
    let placed = with_host(|host| {
        let id = next_request(host);
        let state = host.panes.get_mut(&pane)?;
        let scale = scale_of(state);
        let physical = |value: i32| (value.max(0) as f32 * scale).round() as u32;
        state.menu = Some(Menu { id, frame });
        Some((id, physical(x), physical(y)))
    });
    let Some((id, x, y)) = placed else { return };
    use sys::cef_context_menu_edit_state_flags_t as Edit;
    use sys::cef_context_menu_type_flags_t as Type;
    send(
        Event::ContextMenu {
            pane,
            id,
            x,
            y,
            link: has(Type::CM_TYPEFLAG_LINK).then_some(link).flatten(),
            image,
            selection: has(Type::CM_TYPEFLAG_SELECTION),
            editable: params.is_editable() == 1,
            edit: wire::EditFlags {
                cut: can(Edit::CM_EDITFLAG_CAN_CUT),
                copy: can(Edit::CM_EDITFLAG_CAN_COPY),
                paste: can(Edit::CM_EDITFLAG_CAN_PASTE),
                select_all: can(Edit::CM_EDITFLAG_CAN_SELECT_ALL),
            },
        },
        Vec::new(),
    );
}

/// A new document came to `frame`, or to the whole page with its `main` one:
/// a context menu asked over the document it replaced has nothing left to act
/// on, and the UI is told to close it. A frame can keep its identifier from
/// one document to the next, so the menu would act on the new one.
pub fn forget_menu(pane: PaneId, frame: &str, main: bool) {
    let gone = with_host(|host| {
        let menu = &mut host.panes.get_mut(&pane)?.menu;
        menu.take_if(|menu| main || menu.frame == frame)
    });
    if let Some(Menu { id, .. }) = gone {
        send(Event::ContextMenuGone { pane, id }, Vec::new());
    }
}

/// What a context menu's command comes to in the frame it was asked over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuWork {
    /// Nothing: the menu closed, or the command is stale or not the
    /// person's to give.
    Nothing,
    /// The clipboard key's work, through the frame's clipboard script,
    /// which hears it as the person's copy, cut or paste.
    Guarded(ClipboardKey),
    /// The clipboard key's work, done here for a frame without the script.
    Unguarded(ClipboardKey),
    SelectAll,
}

/// The work `command` asks of menu `id`, given the pane's current `menu`:
/// none for a menu since replaced or forgotten, and no clipboard in a pane
/// an agent drives. A menu takes one command.
fn menu_work(
    menu: &mut Option<Menu>,
    id: u64,
    command: MenuCommand,
    driven: bool,
    guarded: impl FnOnce(&str) -> bool,
) -> (MenuWork, Option<String>) {
    if menu.as_ref().is_none_or(|menu| menu.id != id) {
        return (MenuWork::Nothing, None);
    }
    let Some(Menu { frame, .. }) = menu.take() else {
        return (MenuWork::Nothing, None);
    };
    // An agent's pane does nothing the person chose from a menu: it offers
    // none, and one opened before the agent took it over is spent.
    if driven {
        return (MenuWork::Nothing, None);
    }
    let key = match command {
        MenuCommand::Dismiss => return (MenuWork::Nothing, None),
        MenuCommand::SelectAll => return (MenuWork::SelectAll, Some(frame)),
        MenuCommand::Copy => ClipboardKey::Copy,
        MenuCommand::Cut => ClipboardKey::Cut,
        MenuCommand::Paste => ClipboardKey::Paste,
    };
    let work = if guarded(&frame) {
        MenuWork::Guarded(key)
    } else {
        MenuWork::Unguarded(key)
    };
    (work, Some(frame))
}

/// Does what the person chose from menu `id` in the frame it was asked
/// over. Copies, cuts and pastes take the paths the keys for them take, so
/// they reach the system clipboard and never Chromium's own.
fn context_menu_command(pane: PaneId, id: u64, command: MenuCommand) {
    let work = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let guarded = &state.guarded;
        let (work, frame) = menu_work(&mut state.menu, id, command, state.driven, |frame| {
            guarded.contains(frame)
        });
        Some((work, frame?))
    });
    let Some((work, frame)) = work.filter(|(work, _)| *work != MenuWork::Nothing) else {
        return;
    };
    let Some(frame) = browser(pane)
        .and_then(|browser| browser.frame_by_identifier(Some(&CefString::from(frame.as_str()))))
    else {
        return;
    };
    // Choosing from the menu is the person's press in the pane, and a paste
    // chosen from it is a paste key the renderer pastes after; neither is
    // left behind for a frame that is gone.
    with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if work == MenuWork::Guarded(ClipboardKey::Paste) {
            forget_old_paste_keys(&mut state.paste_keys);
            state.paste_keys.push_back(Instant::now());
        }
        let now = Instant::now();
        state.last_press = Some(now);
        state.last_select = Some(now);
        state.download_asked = Some(now);
        Some(())
    });
    match work {
        MenuWork::Nothing => {}
        MenuWork::SelectAll => frame.select_all(),
        MenuWork::Guarded(ClipboardKey::Copy) => frame.copy(),
        MenuWork::Guarded(ClipboardKey::Cut) => frame.cut(),
        MenuWork::Guarded(ClipboardKey::Paste) => {
            hold(pane, PASTE_START_WAIT_MS, false);
            frame.paste();
        }
        MenuWork::Unguarded(key) => unguarded_clipboard(pane, &frame, key),
    }
}

pub fn popup_shown(pane: PaneId, shown: bool) {
    let released = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        state.popup.shown = shown;
        if shown {
            return None;
        }
        state.popup.requested = None;
        state.popup.rect = None;
        state.popup.shift = (0, 0);
        let image = state.popup.image.take();
        state.popup.pixels = None;
        if let (Some(image), Some(blitter)) = (image, host.blitter.as_mut()) {
            blitter.destroy_target(image);
        }
        maybe_reclaim_lost_blitter(host);
        Some(())
    });
    // The view repaints without it.
    if released.is_some()
        && let Some(browser) = browser_host(pane)
    {
        browser.invalidate(PaintElementType::VIEW);
    }
}

/// Where the popup is, in DIPs, moved to fit inside the view, as CEF's own
/// windowless sample does: a list that would open past the view's bottom
/// would otherwise be cut off.
pub fn popup_rect(pane: PaneId, rect: &Rect) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.popup.requested = Some(rect.clone());
        }
    });
    refit_popup(pane);
}

/// Fits the popup inside the view again, as placed or since resized.
fn refit_popup(pane: PaneId) {
    with_host(|host| {
        let Some(state) = host.panes.get_mut(&pane) else {
            return;
        };
        let Some(rect) = state.popup.requested.clone() else {
            return;
        };
        let scale = scale_of(state);
        let view = |extent: u32| (extent as f32 / scale).floor() as i32;
        let (width, height) = (view(state.size.width), view(state.size.height));
        let fit = |start: i32, extent: i32, room: i32| start.min(room - extent).max(0);
        let x = fit(rect.x, rect.width, width);
        let y = fit(rect.y, rect.height, height);
        state.popup.shift = (x - rect.x, y - rect.y);
        state.popup.rect = Some(Rect {
            x,
            y,
            ..rect.clone()
        });
    });
}

/// The view's size in device-independent pixels. Rounding up makes CEF's
/// frames at least the pane's physical size; the UI crops the excess.
pub fn view_size(pane: PaneId) -> (i32, i32, f32) {
    with_host(|host| {
        host.panes.get(&pane).map_or((1, 1, 1.0), |state| {
            let scale = scale_of(state);
            let dip = |extent: u32| ((extent.max(1) as f32 / scale).ceil() as i32).max(1);
            (dip(state.size.width), dip(state.size.height), scale)
        })
    })
}

pub fn created(pane: PaneId, created: Browser) {
    let opening = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        // A closing one is never shown.
        state.opening.take().filter(|_| !state.closing)
    });
    if let Some(Opening {
        opener,
        url,
        window,
        background,
        ..
    }) = opening
    {
        send(
            Event::Popup {
                pane: opener,
                url,
                background,
                opened: Some(wire::Opened { pane, window }),
            },
            Vec::new(),
        );
    }
    let (closing, retiring, stopped, url, hidden, focused, pending_downloads) =
        with_host(|host| match host.panes.get_mut(&pane) {
            Some(state) => {
                state.browser = Some(created.clone());
                let pending_downloads = std::mem::take(&mut state.pending_downloads);
                (
                    state.closing,
                    state.retiring,
                    state.stopped,
                    state.pending_url.take(),
                    state.hidden,
                    state.focused,
                    pending_downloads,
                )
            }
            None => (true, false, true, None, false, false, Vec::new()),
        });
    let refuse_pending = |pending: Vec<(u64, String)>| {
        for (retry, _) in pending {
            send(
                Event::DownloadRetry {
                    pane,
                    retry,
                    started: false,
                },
                Vec::new(),
            );
        }
    };
    let Some(browser) = created.host() else {
        refuse_pending(pending_downloads);
        return;
    };
    if closing {
        refuse_pending(pending_downloads);
        close_browser(created);
        return;
    }
    if hidden {
        browser.was_hidden(1);
    }
    if focused {
        browser.set_focus(1);
    }
    // An agent's pane says which DevTools target it is, for the pipe.
    let agents = with_host(|host| {
        host.panes
            .get(&pane)
            .is_some_and(|state| state.profile.is_some())
    });
    if agents && crate::devtools::served() {
        match crate::devtools::ask_target(pane, &browser) {
            Some(registration) => with_host(|host| {
                if let Some(state) = host.panes.get_mut(&pane) {
                    state.devtools = Some(registration);
                }
            }),
            None => eprintln!(
                "cagents-browser: could not ask which DevTools target pane {} is",
                pane.0
            ),
        }
    }
    // CEF holds the first page, which a popup the person opened loads at
    // once, until this returns.
    if !driven(pane) {
        guard_workers(pane);
    }
    if let (Some(url), Some(frame)) = (url, created.main_frame()) {
        frame.load_url(Some(&CefString::from(url.as_str())));
    }
    if retiring || stopped {
        refuse_pending(pending_downloads);
    } else if !pending_downloads.is_empty() {
        let can_start = with_host(|host| {
            let Some(state) = host.panes.get_mut(&pane) else {
                return false;
            };
            if state.closing || state.retiring || state.stopped {
                return false;
            }
            for (_, download_url) in &pending_downloads {
                record_asked_download(state, download_url);
            }
            true
        });
        if !can_start {
            refuse_pending(pending_downloads);
        } else {
            for (retry, download_url) in pending_downloads {
                browser.start_download(Some(&CefString::from(download_url.as_str())));
                send(
                    Event::DownloadRetry {
                        pane,
                        retry,
                        started: true,
                    },
                    Vec::new(),
                );
            }
        }
    }
}

/// The pane's main frame committed a new document. The first one the pane
/// opened on scrolls back to where the person left it: the renderer's
/// script does so as the page grows, until it can or the person moves it.
pub fn restore_scroll(pane: PaneId, frame: &Frame) {
    if CefString::from(&frame.url()).to_string() == "about:blank" {
        return;
    }
    let Some(scroll) = with_host(|host| {
        host.panes
            .get_mut(&pane)
            .and_then(|state| state.restore_scroll.take())
    }) else {
        return;
    };
    let Some(mut message) =
        process_message_create(Some(&CefString::from(crate::render::SCROLL_TO_MESSAGE)))
    else {
        return;
    };
    if let Some(arguments) = message.argument_list() {
        arguments.set_double(0, scroll.x);
        arguments.set_double(1, scroll.y);
    }
    frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
}

/// Whether the pane's main frame committed a document yet.
pub fn has_committed(pane: PaneId) -> bool {
    with_host(|host| host.panes.get(&pane).is_some_and(|state| state.committed))
}

/// The document of `pane` is a PDF the pane can't show, as `event` says.
pub fn found_pdf(pane: PaneId, event: Event) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.pdf = Some(event.clone());
        }
    });
    send(event, Vec::new());
}

/// The page's main frame says where it is scrolled to now.
pub fn scrolled(pane: PaneId, scroll: wire::Scroll) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.scroll = Some(scroll);
        }
    });
    send(Event::Scrolled { pane, scroll }, Vec::new());
}

pub fn closed(pane: PaneId) {
    // CEF says it gave up on a window only while the page that opened it
    // lives. `created` closes one whose browser comes after all.
    let opening = with_host(|host| {
        host.panes
            .iter()
            .filter(|(_, state)| {
                state
                    .opening
                    .as_ref()
                    .is_some_and(|opening| opening.opener == pane)
            })
            .map(|(pane, _)| *pane)
            .collect::<Vec<_>>()
    });
    for pane in opening {
        closed(pane);
    }
    target_gone(pane);
    dialog_gone(pane);
    forget_sign_in(pane);
    let (last, id, retired, pending_downloads) = with_host(|host| {
        let (id, retired, pending_downloads) = match host.panes.remove(&pane) {
            Some(mut state) => {
                let pending = std::mem::take(&mut state.pending_downloads);
                // One that closed itself, or that its agent closed, is over
                // for the windows that wait for it too.
                let id = state
                    .id
                    .filter(|_| state.closing || state.stopped || state.retiring);
                (id, release_targets(host, &mut state), pending)
            }
            None => (None, None, Vec::new()),
        };
        (
            host.quitting && host.panes.is_empty() && host.checker.is_none(),
            id,
            retired,
            pending_downloads,
        )
    });
    for (retry, _) in pending_downloads {
        send(
            Event::DownloadRetry {
                pane,
                retry,
                started: false,
            },
            Vec::new(),
        );
    }
    if let Some(pool) = retired {
        send(Event::PoolRetired { pane, pool }, Vec::new());
    }
    send(Event::Closed { pane }, Vec::new());
    if let Some(id) = id {
        moving::gone(id);
    }
    if last {
        quit_message_loop();
    }
}

/// The size of the frame Chromium drew on the GPU, its planes' offsets and
/// strides, and the DMA-BUF they lie in, or `None` for a frame without one.
fn accelerated_frame(
    info: &AcceleratedPaintInfo,
) -> Option<(wire::Size, Vec<(u64, u32)>, std::os::fd::BorrowedFd<'_>)> {
    let coded = wire::Size::new(
        info.extra.coded_size.width.max(0) as u32,
        info.extra.coded_size.height.max(0) as u32,
    );
    if coded.width == 0 || coded.height == 0 {
        return None;
    }
    let plane_count = (info.plane_count.max(0) as usize).min(info.planes.len());
    let planes: Vec<(u64, u32)> = info.planes[..plane_count]
        .iter()
        .map(|plane| (plane.offset, plane.stride))
        .collect();
    if planes.is_empty() || info.planes[0].fd < 0 {
        return None;
    }
    // SAFETY: CEF keeps the descriptor open for the length of the callback,
    // which `info`'s borrow spans.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(info.planes[0].fd) };
    Some((coded, planes, fd))
}

/// Copies a painted frame into a free buffer of the pane's pool and tells
/// the UI to present it, or keeps a popup's frame to copy over the view's.
pub fn painted(pane: PaneId, popup: bool, dirty: &[Rect], info: &AcceleratedPaintInfo) {
    let software = with_host(|host| {
        host.accelerated = true;
        let state = host.panes.get_mut(&pane)?;
        if state.retiring {
            return None;
        }
        state.painted = true;
        Some(state.software)
    });
    if software != Some(false) {
        return;
    }
    let Some((coded, planes, fd)) = accelerated_frame(info) else {
        return;
    };
    let dirty: Vec<wire::Rect> = dirty
        .iter()
        .map(|rect| wire::Rect {
            x: rect.x.max(0) as u32,
            y: rect.y.max(0) as u32,
            width: rect.width.max(0) as u32,
            height: rect.height.max(0) as u32,
        })
        .collect();
    let source = vk::Source {
        fd,
        planes: &planes,
        modifier: info.modifier,
        width: coded.width,
        height: coded.height,
    };

    if popup {
        let mut outgoing = Vec::new();
        let outcome = with_host(|host| {
            let mut state = host.panes.remove(&pane)?;
            let outcome = keep_popup(host, pane, &mut state, coded, &source, &mut outgoing);
            host.panes.insert(pane, state);
            Some(outcome)
        });
        if let Some((kept, retry_delay, repaints)) = outcome {
            dispatch_gpu_followups(outgoing, retry_delay, repaints);
            // The view repaints with it.
            if kept && let Some(browser) = browser_host(pane) {
                browser.invalidate(PaintElementType::VIEW);
            }
        }
        return;
    }

    let mut outgoing = Vec::new();
    let (retry_delay, repaints) = with_host(|host| {
        let Some(mut state) = host.panes.remove(&pane) else {
            return (None, Vec::new());
        };
        let followups = if !state.hidden && !state.closing && !state.stopped {
            paint(
                host,
                pane,
                &mut state,
                coded,
                &dirty,
                &source,
                &mut outgoing,
            )
        } else {
            (None, Vec::new())
        };
        host.panes.insert(pane, state);
        followups
    });
    dispatch_gpu_followups(outgoing, retry_delay, repaints);
}

/// Copies a popup's frame into an image of the host's own, which every
/// view frame then has copied over it. Whether it was kept, plus any GPU
/// recovery follow-ups.
fn keep_popup(
    host: &mut Host,
    pane: PaneId,
    state: &mut Pane,
    coded: wire::Size,
    source: &vk::Source<'_>,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) -> (bool, Option<i64>, Vec<Repaint>) {
    if !state.popup.shown || state.hidden || state.closing || state.stopped {
        return (false, None, Vec::new());
    }
    let (reopened, mut repaints) =
        match ensure_blitter(host, Some((pane, state)), Instant::now(), outgoing) {
            EnsureBlitter::Ready(reopened) => {
                state.waiting_for_gpu = false;
                (
                    reopened,
                    if reopened {
                        collect_waiting_repaints(host)
                    } else {
                        Vec::new()
                    },
                )
            }
            EnsureBlitter::RetryAfter(delay) => {
                state.waiting_for_gpu = true;
                return (false, delay, Vec::new());
            }
            EnsureBlitter::Exhausted => return (false, None, Vec::new()),
        };
    let (Some(display), Some(blitter)) = (host.display.as_ref(), host.blitter.as_mut()) else {
        return (false, None, repaints);
    };
    let fits = state
        .popup
        .image
        .as_ref()
        .is_some_and(|image| image.width == coded.width && image.height == coded.height);
    if !fits {
        if let Some(image) = state.popup.image.take() {
            blitter.destroy_target(image);
        }
        let modifiers = shared_modifiers(display, blitter);
        match blitter.create_target(coded.width, coded.height, &modifiers) {
            Ok(image) => state.popup.image = Some(image),
            Err(error) => {
                if error.is_lost() || blitter.is_lost() {
                    let delay = handle_device_lost(host, Some((pane, state)), outgoing);
                    return (false, delay, Vec::new());
                }
                if reopened && state.frames.generation().is_none() {
                    repaints.push(Repaint {
                        pane,
                        view: true,
                        popup: false,
                    });
                }
                eprintln!("cagents-browser: can't keep a popup's frame: {error}");
                return (false, None, repaints);
            }
        }
    }
    let Some(image) = state.popup.image.as_mut() else {
        return (false, None, repaints);
    };
    let whole = [wire::Rect {
        x: 0,
        y: 0,
        width: coded.width,
        height: coded.height,
    }];
    match blitter.copy(source, image, &whole, None) {
        Ok(()) => (true, None, repaints),
        Err(error) => {
            // An image never copied into holds nothing to show.
            if let Some(image) = state.popup.image.take() {
                blitter.destroy_target(image);
            }
            if error.is_lost() || blitter.is_lost() {
                let delay = handle_device_lost(host, Some((pane, state)), outgoing);
                return (false, delay, Vec::new());
            }
            if reopened && state.frames.generation().is_none() {
                repaints.push(Repaint {
                    pane,
                    view: true,
                    popup: false,
                });
            }
            eprintln!("cagents-browser: can't copy a popup's frame: {error}");
            (false, None, repaints)
        }
    }
}

/// Where the popup goes in a view frame, in physical pixels.
fn popup_placement(state: &Pane) -> Option<wire::Rect> {
    let rect = state.popup.rect.as_ref().filter(|_| state.popup.shown)?;
    let image = match (&state.popup.image, &state.popup.pixels) {
        (Some(image), _) => wire::Size::new(image.width, image.height),
        (None, Some(pixels)) => pixels.size,
        (None, None) => return None,
    };
    let scale = scale_of(state);
    let physical = |value: i32| (value.max(0) as f32 * scale).round() as u32;
    // The frame may be padded past the popup's own size: only that shows.
    Some(wire::Rect {
        x: physical(rect.x),
        y: physical(rect.y),
        width: image.width.min(physical(rect.width).max(1)),
        height: image.height.min(physical(rect.height).max(1)),
    })
}

fn paint(
    host: &mut Host,
    pane: PaneId,
    state: &mut Pane,
    coded: wire::Size,
    dirty: &[wire::Rect],
    source: &vk::Source<'_>,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) -> (Option<i64>, Vec<Repaint>) {
    let now = Instant::now();
    let repaints = match ensure_blitter(host, Some((pane, state)), now, outgoing) {
        EnsureBlitter::Ready(reopened) => {
            state.waiting_for_gpu = false;
            let mut repaints = if reopened {
                collect_waiting_repaints(host)
            } else {
                Vec::new()
            };
            if reopened && state.popup.shown && state.popup.image.is_none() {
                repaints.push(Repaint {
                    pane,
                    view: false,
                    popup: true,
                });
            }
            repaints
        }
        EnsureBlitter::RetryAfter(delay) => {
            state.waiting_for_gpu = true;
            return (delay, Vec::new());
        }
        EnsureBlitter::Exhausted => return (None, Vec::new()),
    };
    let (Some(display), Some(blitter)) = (host.display.as_ref(), host.blitter.as_mut()) else {
        // A pane opened before the host chose software frames for all.
        give_up(
            pane,
            state,
            "The browser can't copy its frames on this computer's GPU.".into(),
            outgoing,
        );
        return (None, repaints);
    };

    if let Some(size) = state.frames.needs_pool(coded) {
        let modifiers = shared_modifiers(display, blitter);
        let mut targets = Vec::with_capacity(POOL_BUFFERS);
        for _ in 0..POOL_BUFFERS {
            match blitter.create_target(size.width, size.height, &modifiers) {
                Ok(target) => targets.push(target),
                Err(error) => {
                    for target in targets {
                        blitter.destroy_target(target);
                    }
                    if error.is_lost() || blitter.is_lost() {
                        let delay = handle_device_lost(host, Some((pane, state)), outgoing);
                        return (delay, Vec::new());
                    }
                    give_up(
                        pane,
                        state,
                        format!("The browser couldn't allocate frame buffers: {error}"),
                        outgoing,
                    );
                    return (None, repaints);
                }
            }
        }
        for target in state.targets.drain(..) {
            blitter.destroy_target(target);
        }
        blitter.forget_imports();
        let (pool, retired) = state.frames.replace_pool(size);
        if let Some(retired) = retired {
            outgoing.push((
                Event::PoolRetired {
                    pane,
                    pool: retired,
                },
                Vec::new(),
            ));
        }
        let mut buffers = Vec::with_capacity(targets.len());
        for (index, target) in targets.iter().enumerate() {
            let fds: Result<Vec<OwnedFd>, _> = target
                .planes
                .iter()
                .map(|_| target.fd.try_clone())
                .collect();
            let Ok(fds) = fds else {
                for target in targets {
                    blitter.destroy_target(target);
                }
                give_up(
                    pane,
                    state,
                    "The browser couldn't share its frame buffers with cagents.".into(),
                    outgoing,
                );
                return (None, repaints);
            };
            buffers.push((
                Event::Buffer {
                    pane,
                    pool,
                    index: index as u32,
                    size,
                    fourcc: wire::DRM_FORMAT_ARGB8888,
                    memory: wire::Memory::Dmabuf {
                        modifier: target.modifier,
                        planes: target.planes.clone(),
                    },
                },
                fds,
            ));
        }
        outgoing.extend(buffers);
        state.targets = targets;
    }

    // While a popup is open each frame repaints what it covers, so every
    // buffer has it; once it closes, the whole view repaints.
    let popup = popup_placement(state);
    let mut dirty = dirty.to_vec();
    dirty.extend(popup);
    let dirty = cagents_browser::frames::clip(&dirty, coded);
    let Some(copy) = state.frames.paint(coded, &dirty) else {
        return (None, repaints);
    };
    let Some(pool) = state.frames.generation() else {
        return (None, repaints);
    };
    let overlay = popup.and_then(|at| {
        Some(vk::Overlay {
            image: state.popup.image.as_ref()?,
            at,
        })
    });
    let started = Instant::now();
    let copied = blitter.copy(
        source,
        &mut state.targets[copy.index],
        &copy.regions,
        overlay,
    );
    count_frame("gpu", started, &copy.regions);
    match copied {
        Ok(()) => {
            host.blitter_recovery.on_healthy_frame(Instant::now());
            state.copy_failures = 0;
            outgoing.push((
                Event::Frame {
                    pane,
                    pool,
                    index: copy.index as u32,
                    content: coded,
                    damage: copy.damage,
                },
                Vec::new(),
            ));
            (None, repaints)
        }
        Err(error) => {
            state.frames.abandon(copy.index, copy.damage);
            if error.is_lost() {
                let delay = handle_device_lost(host, Some((pane, state)), outgoing);
                return (delay, Vec::new());
            }
            state.copy_failures = state.copy_failures.saturating_add(1);
            // One failed copy may be a passing hiccup, as is one that timed
            // out but has finished since. A copy the GPU is still running,
            // or copies that keep failing, mean its frames can't be relied
            // on: the pane goes on in software.
            match blitter.ready() {
                Err(vk::CopyError::Lost) => {
                    let delay = handle_device_lost(host, Some((pane, state)), outgoing);
                    (delay, Vec::new())
                }
                Err(_) => {
                    give_up(
                        pane,
                        state,
                        format!("The browser stopped copying its frames: {error}"),
                        outgoing,
                    );
                    (None, repaints)
                }
                Ok(()) if state.copy_failures >= MAX_COPY_FAILURES => {
                    give_up(
                        pane,
                        state,
                        format!("The browser stopped copying its frames: {error}"),
                        outgoing,
                    );
                    (None, repaints)
                }
                Ok(()) => {
                    outgoing.push((
                        Event::Failed {
                            pane: Some(pane),
                            message: error.to_string(),
                        },
                        Vec::new(),
                    ));
                    (None, repaints)
                }
            }
        }
    }
}

/// Set to have the host report, every few seconds, how many frames it
/// copied on each path and how long the copies took: for measuring them.
const FRAME_STATS_ENV: &str = "CAGENTS_BROWSER_FRAME_STATS";

/// Frames copied since the last report, when [`FRAME_STATS_ENV`] asks.
struct FrameStats {
    since: Instant,
    /// Per path: frames, pixels copied, total and longest copy.
    paths: HashMap<&'static str, (u32, u64, Duration, Duration)>,
}

thread_local! {
    static FRAME_STATS: RefCell<Option<FrameStats>> = RefCell::new(
        std::env::var_os(FRAME_STATS_ENV).map(|_| FrameStats {
            since: Instant::now(),
            paths: HashMap::new(),
        }),
    );
}

/// Counts a frame copied on `path` since `started`, and reports the counts
/// every five seconds.
fn count_frame(path: &'static str, started: Instant, regions: &[wire::Rect]) {
    FRAME_STATS.with(|stats| {
        let mut stats = stats.borrow_mut();
        let Some(stats) = stats.as_mut() else {
            return;
        };
        let took = started.elapsed();
        let pixels: u64 = regions
            .iter()
            .map(|rect| u64::from(rect.width) * u64::from(rect.height))
            .sum();
        let entry = stats.paths.entry(path).or_default();
        entry.0 += 1;
        entry.1 += pixels;
        entry.2 += took;
        entry.3 = entry.3.max(took);
        let elapsed = stats.since.elapsed();
        if elapsed < Duration::from_secs(5) {
            return;
        }
        for (path, (frames, pixels, total, longest)) in stats.paths.drain() {
            eprintln!(
                "cagents-browser: {path} frames: {:.1}/s, {:.1} Mpx/s copied, copy mean {:.2} ms, longest {:.2} ms",
                f64::from(frames) / elapsed.as_secs_f64(),
                pixels as f64 / 1e6 / elapsed.as_secs_f64(),
                total.as_secs_f64() * 1e3 / f64::from(frames),
                longest.as_secs_f64() * 1e3,
            );
        }
        stats.since = Instant::now();
    });
}

/// Frame copies that may fail in a row before the pane stops.
const MAX_COPY_FAILURES: u8 = 3;

/// Tells the UI, once, that the pane's frames can't be shown, and paints it
/// no more: a pane the GPU draws is reopened with software frames, and one
/// drawn in software ends.
fn give_up(
    pane: PaneId,
    state: &mut Pane,
    reason: String,
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    if !std::mem::replace(&mut state.stopped, true) {
        eprintln!("cagents-browser: {reason}");
        let event = if state.software {
            Event::Terminated { pane, reason }
        } else {
            Event::SoftwareNeeded { pane, reason }
        };
        outgoing.push((event, Vec::new()));
    }
    // Emit `DownloadRetry { started: false }` after `SoftwareNeeded` /
    // `Terminated` so the UI can set `reroute_pane` when reopening in software
    // before resolving the refused retry.
    for (retry, _) in std::mem::take(&mut state.pending_downloads) {
        outgoing.push((
            Event::DownloadRetry {
                pane,
                retry,
                started: false,
            },
            Vec::new(),
        ));
    }
}

/// Whether two windows' compositors take the same frames.
fn same_display(one: &wire::Display, other: &wire::Display) -> bool {
    let formats = |display: &wire::Display| -> HashSet<(u32, u64)> {
        display
            .formats
            .iter()
            .map(|format| (format.fourcc, format.modifier))
            .collect()
    };
    one.main_device == other.main_device && formats(one) == formats(other)
}

/// How `client`'s frames are drawn, if that is known, and whether to check that
/// first. The first window decides for the host, and a window whose compositor
/// takes other frames has its own drawn in software.
fn frames_for(client: ClientId, display: Option<wire::Display>) -> (Option<wire::FrameMode>, bool) {
    if !with_host(|host| std::mem::replace(&mut host.frames_chosen, true)) {
        let software = choose_frames(display);
        if let Some(reason) = &software {
            eprintln!("cagents-browser: drawing frames in software: {reason}");
        }
        let check = software.is_none();
        with_host(|host| host.software.clone_from(&software));
        return (
            software.map(|reason| wire::FrameMode::Software { reason }),
            check,
        );
    }
    let frames = with_host(|host| {
        if let Some(reason) = &host.software {
            return Some(wire::FrameMode::Software {
                reason: reason.clone(),
            });
        }
        let same = match (&display, &host.display) {
            (Some(one), Some(other)) => same_display(one, other),
            _ => false,
        };
        if !same {
            host.frames_apart.insert(client);
            return Some(wire::FrameMode::Software {
                reason: "another window's desktop takes other frames".to_owned(),
            });
        }
        // Every window hears how the check ends.
        host.check.is_none().then(|| wire::FrameMode::Gpu {
            device: host
                .blitter
                .as_ref()
                .map(|blitter| blitter.name.clone())
                .unwrap_or_default(),
        })
    });
    (frames, false)
}

/// Whether every pane's frames are drawn in software, and why: when
/// [`wire::FRAMES_ENV`] asks, the compositor imports no DMA-BUFs, or the
/// GPU it composites on can't write any it imports. Otherwise opens the
/// Vulkan device that copies GPU frames.
fn choose_frames(display: Option<wire::Display>) -> Option<String> {
    if std::env::var_os(wire::FRAMES_ENV).is_some_and(|value| value == wire::SOFTWARE_FRAMES) {
        return Some(format!(
            "{}={} asks for it",
            wire::FRAMES_ENV,
            wire::SOFTWARE_FRAMES
        ));
    }
    let Some(display) = display else {
        return Some("the desktop imports no DMA-BUF frames".into());
    };
    let blitter = match vk::Blitter::new(display.main_device) {
        Ok(blitter) => blitter,
        Err(message) => return Some(format!("can't copy frames on the GPU: {message}")),
    };
    if shared_modifiers(&display, &blitter).is_empty() {
        return Some(format!(
            "the desktop imports no frame layout {} writes",
            blitter.name
        ));
    }
    eprintln!("cagents-browser: copying frames on {}", blitter.name);
    with_host(|host| {
        host.display = Some(display);
        host.blitter = Some(blitter);
    });
    None
}

/// The layouts the blitter writes that the compositor imports, for frames
/// it shares.
fn shared_modifiers(display: &wire::Display, blitter: &vk::Blitter) -> Vec<u64> {
    let compositor: Vec<u64> = display
        .formats
        .iter()
        .filter(|format| format.fourcc == wire::DRM_FORMAT_ARGB8888)
        .map(|format| format.modifier)
        .collect();
    blitter.shared_modifiers(&compositor)
}

/// How long the check of GPU frames may take in all, for a page that
/// never loads.
const CHECK_MS: i64 = 8000;

/// How long after its blank page loads the check waits for Chromium's
/// first GPU frame. One that works draws it within a few frames' time.
const CHECK_LOADED_MS: i64 = 2000;

/// Begins the check of GPU frames: see [`FrameCheck`].
fn check_frames_here() {
    with_host(|host| {
        host.check = Some(FrameCheck::default());
        host.checker = Some(Checker::Creating);
    });
    let window = WindowInfo {
        windowless_rendering_enabled: 1,
        shared_texture_enabled: 1,
        ..Default::default()
    };
    let settings = BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xffff_ffff,
        ..Default::default()
    };
    let mut client = client::check_client();
    let created = browser_host_create_browser(
        Some(&window),
        Some(&mut client),
        Some(&CefString::from("about:blank")),
        Some(&settings),
        None,
        None,
    );
    if created != 1 {
        with_host(|host| host.checker = None);
        end_check(Some(
            "CEF could not create the browser that checks GPU frames".into(),
        ));
        return;
    }
    let mut task = client::check_task();
    post_delayed_task(ThreadId::UI, Some(&mut task), CHECK_MS);
}

/// Keeps a request for after the check of GPU frames, while it runs, except
/// a greeting, the answer it waits for and cookie imports that open no pane.
fn hold_while_checking(client: ClientId, request: Request) -> Option<Request> {
    with_host(|host| match &mut host.check {
        Some(check)
            if !matches!(
                request,
                Request::Hello { .. }
                    | Request::FrameChecked { .. }
                    | Request::ImportCookies { .. }
                    | Request::CancelImport { .. }
                    | Request::ImportOffered
            ) =>
        {
            check.held.push((client, request));
            None
        }
        Some(_) | None => Some(request),
    })
}

pub fn check_created(browser: Browser) {
    let ended = with_host(|host| {
        host.checker = Some(Checker::Created(browser.clone()));
        host.check.is_none()
    });
    // Over, or the host is quitting: it has nothing more to check.
    if ended {
        close_browser(browser);
    }
}

pub fn check_closed() {
    let last = with_host(|host| {
        host.checker = None;
        host.quitting && host.panes.is_empty()
    });
    if last {
        quit_message_loop();
    }
}

pub fn check_loaded() {
    let first = with_host(|host| {
        host.check
            .as_mut()
            .is_some_and(|check| !std::mem::replace(&mut check.loaded, true))
    });
    if first {
        let mut task = client::check_task();
        post_delayed_task(ThreadId::UI, Some(&mut task), CHECK_LOADED_MS);
    }
}

/// Chromium drew the checking page on the GPU: the host copies the frame
/// and asks the UI whether the compositor imports the copy.
pub fn check_drew(info: &AcceleratedPaintInfo) {
    let Some((coded, planes, fd)) = accelerated_frame(info) else {
        return;
    };
    let source = vk::Source {
        fd,
        planes: &planes,
        modifier: info.modifier,
        width: coded.width,
        height: coded.height,
    };
    let checked = with_host(|host| {
        let check = host.check.as_mut().filter(|check| check.target.is_none())?;
        let (Some(display), Some(blitter)) = (host.display.as_ref(), host.blitter.as_mut()) else {
            return Some(Err("the host has no GPU to copy frames on".to_owned()));
        };
        let modifiers = shared_modifiers(display, blitter);
        let mut target = match blitter.create_target(coded.width, coded.height, &modifiers) {
            Ok(target) => target,
            Err(message) => return Some(Err(format!("can't allocate a frame buffer: {message}"))),
        };
        let whole = [wire::Rect {
            x: 0,
            y: 0,
            width: coded.width,
            height: coded.height,
        }];
        if let Err(message) = blitter.copy(&source, &mut target, &whole, None) {
            blitter.destroy_target(target);
            return Some(Err(format!("can't copy Chromium's frames: {message}")));
        }
        check.target = Some(target);
        check.size = coded;
        Some(Ok(()))
    });
    match checked {
        Some(Ok(())) => ask_to_check(),
        Some(Err(reason)) => end_check(Some(reason)),
        None => {}
    }
}

/// Asks a window whether its compositor imports the copy of Chromium's frame,
/// once there is one and no other was asked. With no window to ask, the next
/// that comes is, until [`check_overdue`].
fn ask_to_check() {
    let question = with_host(|host| {
        let check = host.check.as_mut().filter(|check| check.asked.is_none())?;
        let target = check.target.as_ref()?;
        let client = links::served()
            .into_iter()
            .find(|client| !host.frames_apart.contains(client))?;
        let fds = target
            .planes
            .iter()
            .map(|_| target.fd.try_clone())
            .collect::<Result<Vec<OwnedFd>, _>>();
        let fds = match fds {
            Ok(fds) => fds,
            Err(error) => return Some(Err(format!("can't share a frame buffer: {error}"))),
        };
        check.asked = Some(client);
        let event = Event::FrameCheck {
            size: check.size,
            fourcc: wire::DRM_FORMAT_ARGB8888,
            memory: wire::Memory::Dmabuf {
                modifier: target.modifier,
                planes: target.planes.clone(),
            },
        };
        Some(Ok((client, event, fds)))
    });
    match question {
        Some(Ok((client, event, fds))) => links::tell(client, event, fds),
        Some(Err(reason)) => end_check(Some(reason)),
        None => {}
    }
}

/// Chromium drew the checking page in software, though it asked for GPU
/// frames: its GPU compositing is off here.
pub fn check_drew_in_memory() {
    if with_host(|host| host.check.is_some()) {
        end_check(Some("Chromium composites without the GPU here".into()));
    }
}

/// `client` said whether the compositor imported the checking frame.
fn frame_checked(client: ClientId, imported: bool) {
    if !with_host(|host| {
        host.check
            .as_ref()
            .is_some_and(|check| check.asked == Some(client))
    }) {
        return;
    }
    end_check((!imported).then(|| "the desktop refused the GPU's frames".to_owned()));
}

/// The check of GPU frames took too long: the frames that would come too
/// late, or not at all, are drawn in software instead.
pub fn check_overdue() {
    let reason = with_host(|host| {
        let check = host.check.as_ref()?;
        Some(if check.target.is_some() {
            "the desktop didn't say whether it imports the GPU's frames"
        } else if check.loaded {
            "Chromium drew no frame on the GPU"
        } else {
            "the page that checks GPU frames didn't load"
        })
    });
    if let Some(reason) = reason {
        end_check(Some(reason.into()));
    }
}

/// Ends the check of GPU frames with every pane's frames drawn on the GPU,
/// or in software for `software`'s reason, then handles the requests it
/// held.
fn end_check(software: Option<String>) {
    let ended = with_host(|host| {
        let check = host.check.take()?;
        if let (Some(target), Some(blitter)) = (check.target, host.blitter.as_mut()) {
            blitter.destroy_target(target);
        }
        maybe_reclaim_lost_blitter(host);
        let device = host
            .blitter
            .as_ref()
            .map(|blitter| blitter.name.clone())
            .unwrap_or_default();
        if software.is_some() {
            host.software.clone_from(&software);
            // Nothing will be copied on the GPU.
            host.blitter = None;
            host.display = None;
        }
        let checker = match &host.checker {
            Some(Checker::Created(browser)) => Some(browser.clone()),
            _ => None,
        };
        Some((check.held, checker, device))
    });
    let Some((held, checker, device)) = ended else {
        return;
    };
    let mode = match &software {
        Some(reason) => {
            eprintln!("cagents-browser: drawing frames in software: {reason}");
            wire::FrameMode::Software {
                reason: reason.clone(),
            }
        }
        None => {
            eprintln!("cagents-browser: the desktop shows Chromium's GPU frames");
            wire::FrameMode::Gpu { device }
        }
    };
    let apart = with_host(|host| host.frames_apart.clone());
    for client in links::served() {
        // Told already that its own are drawn in software.
        if !apart.contains(&client) {
            links::tell(client, Event::FrameMode { mode: mode.clone() }, Vec::new());
        }
    }
    if let Some(checker) = checker {
        close_browser(checker);
    }
    for (client, request) in held {
        handle(client, request);
    }
}

/// How long after a pane's page loads its first GPU frame may take before
/// the host takes Chromium's GPU process to make none.
const LOADED_FRAME_MS: i64 = 3000;

/// As [`LOADED_FRAME_MS`], from the document's commit, for a page that
/// keeps loading: its first paint may wait for a slow stylesheet or script.
const COMMITTED_FRAME_MS: i64 = 10_000;

/// Chromium found `total` matches in the pane's page so far, and selected the
/// one numbered `current`. It says less than one for either it doesn't know
/// yet, and that there are none before it has searched every frame, which only
/// a `last` report of the search has.
pub fn found(pane: PaneId, current: i32, total: i32, last: bool) {
    let found = with_host(|host| {
        let found = host.panes.get_mut(&pane)?.found.as_mut()?;
        if let Ok(total) = u32::try_from(total) {
            found.1 = total;
        }
        match u32::try_from(current) {
            // No match is selected once there are none.
            _ if found.1 == 0 => found.0 = 0,
            Ok(current) if current > 0 => found.0 = current,
            _ => {}
        }
        (last || found.1 > 0).then_some(*found)
    });
    if let Some((current, total)) = found {
        send(
            Event::Found {
                pane,
                current,
                total,
            },
            Vec::new(),
        );
    }
}

/// Ends the search of the pane's page, if there is one, leaving its match
/// selected.
fn stop_finding(pane: PaneId) {
    let searched = with_host(|host| host.panes.get_mut(&pane)?.found.take()).is_some();
    if searched && let Some(browser) = browser_host(pane) {
        browser.stop_finding(0);
    }
}

/// Reports every pane whose page shows at another size than it last did:
/// Chromium keeps one for each site, which its panes share.
pub fn report_zoom() {
    let open: Vec<_> = with_host(|host| {
        host.panes
            .iter()
            .filter_map(|(pane, state)| Some((*pane, state.browser.clone()?)))
            .collect()
    });
    for (pane, browser) in open {
        let Some(browser) = browser.host() else {
            continue;
        };
        let percent = zoom::percent(browser.zoom_level());
        let changed = with_host(|host| {
            host.panes
                .get_mut(&pane)
                .is_some_and(|state| state.zoom.replace(percent) != Some(percent))
        });
        if changed {
            send(Event::Zoomed { pane, percent }, Vec::new());
        }
    }
}

/// The pane's main frame shows `url`. An address that names a place in the
/// page already open commits no document, so arriving there is noted here.
pub fn address_changed(pane: PaneId, url: &str) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.asked_address.take_if(|asked| *asked == url);
            if let Some(id) = state.id {
                moving::at(host, id, url);
            }
        }
    });
}

/// Reports that `pane` is loading, or that it finished.
pub fn loading(pane: PaneId, loading: bool) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.loading = loading;
        }
    });
    send(Event::Loading { pane, loading }, Vec::new());
}

/// Reports the title `pane`'s page wrote.
pub fn titled(pane: PaneId, title: Option<String>) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.title.clone_from(&title);
        }
    });
    send(Event::Title { pane, title }, Vec::new());
}

/// The process that showed `pane`'s page ended, and the page with it.
pub fn crashed(pane: PaneId, reason: String) {
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.stopped = true;
        }
    });
    send(Event::Terminated { pane, reason }, Vec::new());
}

/// The pane's main frame committed a document.
pub fn committed(pane: PaneId) {
    // Chromium would carry the last page's search on in this one, whose
    // matches it hasn't counted.
    stop_finding(pane);
    stop_dropping(pane);
    // The page that was cut off is gone.
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.stands_at = None;
            state.cut_off = false;
            state.scroll = None;
            state.pdf = None;
        }
    });
    // As is the document that asked.
    dialog_gone(pane);
    settle_sign_in(pane);
    report_zoom();
    let first = with_host(|host| {
        host.panes.get_mut(&pane).is_some_and(|state| {
            // A new page has asked nothing yet.
            state.asked = false;
            state.silenced = false;
            state.leaving = None;
            state.asked_address = None;
            !std::mem::replace(&mut state.committed, true)
        })
    });
    if first {
        watch_frames(pane);
    }
}

/// The pane's main frame finished loading.
pub fn loaded(pane: PaneId) {
    let first = with_host(|host| {
        host.panes
            .get_mut(&pane)
            .is_some_and(|state| !std::mem::replace(&mut state.loaded, true))
    });
    if first {
        watch_frames(pane);
    }
}

/// Checks, a while from now, that a GPU frame arrived for a pane that has a
/// document and shows, until any pane has had one. A check still waiting
/// from an earlier call is dropped.
fn watch_frames(pane: PaneId) {
    let check = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if host.accelerated || state.software || state.hidden || state.closing {
            return None;
        }
        let delay = match (state.loaded, state.committed) {
            (true, _) => LOADED_FRAME_MS,
            (false, true) => COMMITTED_FRAME_MS,
            (false, false) => return None,
        };
        state.frames_check += 1;
        Some((state.frames_check, delay))
    });
    if let Some((check, delay)) = check {
        let mut task = client::frames_task(pane, check);
        post_delayed_task(ThreadId::UI, Some(&mut task), delay);
    }
}

/// A pane showed its document for a while without one GPU frame, and no
/// other pane has had one either: Chromium's GPU process makes none here,
/// as where it can't allocate the buffers it shares (issue #7844). The UI
/// reopens the pane, and the panes it opens later, with software frames.
pub fn check_frames(pane: PaneId, check: u64) {
    let mut outgoing = Vec::new();
    with_host(|host| {
        if host.accelerated {
            return;
        }
        let Some(state) = host.panes.get_mut(&pane) else {
            return;
        };
        if state.frames_check != check
            || state.software
            || state.painted
            || state.hidden
            || state.closing
        {
            return;
        }
        // A page that waits on a dialog draws nothing; its answer starts
        // the wait again.
        if state.dialog.is_some() {
            return;
        }
        give_up(
            pane,
            state,
            "no GPU frame arrived from Chromium after its page appeared".into(),
            &mut outgoing,
        );
    });
    for (event, fds) in outgoing {
        send(event, fds);
    }
}

/// Copies a frame Chromium drew in software into a free buffer of the
/// pane's pool in shared memory and tells the UI to present it, or keeps a
/// popup's frame to copy over the view's.
pub fn painted_in_memory(pane: PaneId, popup: bool, dirty: &[Rect], frame: &Pixels<'_>) {
    let mut outgoing = Vec::new();
    let dirty: Vec<wire::Rect> = dirty.iter().map(wire_rect).collect();
    let repaint = with_host(|host| {
        let mut state = host.panes.remove(&pane)?;
        if state.retiring {
            host.panes.insert(pane, state);
            return None;
        }
        // Chromium paints in software a browser that asked for GPU frames
        // when its GPU compositing is off: the pane goes on in memory, from
        // whichever of its widgets paints first.
        if !state.software && !state.stopped {
            eprintln!(
                "cagents-browser: Chromium paints pane {} in software",
                pane.0
            );
            if let Some(retired) = release_targets(host, &mut state) {
                outgoing.push((
                    Event::PoolRetired {
                        pane,
                        pool: retired,
                    },
                    Vec::new(),
                ));
            }
            if host.software.is_none() {
                let reason = "Chromium composites without the GPU here".to_owned();
                host.software = Some(reason.clone());
                outgoing.push((
                    Event::FrameMode {
                        mode: wire::FrameMode::Software { reason },
                    },
                    Vec::new(),
                ));
            }
            state.software = true;
        }
        host.panes.insert(pane, state);
        let state = host.panes.get_mut(&pane)?;
        if state.hidden || state.closing || state.stopped {
            return None;
        }
        if !popup {
            paint_in_memory(pane, state, frame, &dirty, &mut outgoing);
            return None;
        }
        if !state.popup.shown {
            return None;
        }
        state.popup.pixels = Some(shm::Image {
            bytes: frame.bytes.to_vec(),
            size: frame.size,
        });
        Some(())
    });
    for (event, fds) in outgoing {
        send(event, fds);
    }
    // The view repaints with the popup's new frame over it.
    if repaint.is_some()
        && let Some(browser) = browser_host(pane)
    {
        browser.invalidate(PaintElementType::VIEW);
    }
}

fn wire_rect(rect: &Rect) -> wire::Rect {
    wire::Rect {
        x: rect.x.max(0) as u32,
        y: rect.y.max(0) as u32,
        width: rect.width.max(0) as u32,
        height: rect.height.max(0) as u32,
    }
}

fn paint_in_memory(
    pane: PaneId,
    state: &mut Pane,
    frame: &Pixels<'_>,
    dirty: &[wire::Rect],
    outgoing: &mut Vec<(Event, Vec<OwnedFd>)>,
) {
    let coded = frame.size;
    if let Some(size) = state.frames.needs_pool(coded) {
        let buffers: Result<Vec<_>, String> =
            (0..POOL_BUFFERS).map(|_| shm::Buffer::new(size)).collect();
        let shared = buffers.and_then(|buffers| {
            let fds = buffers
                .iter()
                .map(shm::Buffer::share)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| format!("share a frame buffer: {error}"))?;
            Ok((buffers, fds))
        });
        let (buffers, fds) = match shared {
            Ok(shared) => shared,
            Err(message) => {
                give_up(
                    pane,
                    state,
                    format!("The browser couldn't allocate frame buffers: {message}"),
                    outgoing,
                );
                return;
            }
        };
        let (pool, retired) = state.frames.replace_pool(size);
        if let Some(retired) = retired {
            outgoing.push((
                Event::PoolRetired {
                    pane,
                    pool: retired,
                },
                Vec::new(),
            ));
        }
        for (index, (buffer, fd)) in buffers.iter().zip(fds).enumerate() {
            outgoing.push((
                Event::Buffer {
                    pane,
                    pool,
                    index: index as u32,
                    size,
                    fourcc: wire::DRM_FORMAT_ARGB8888,
                    memory: wire::Memory::Shm {
                        stride: buffer.stride,
                    },
                },
                vec![fd],
            ));
        }
        state.buffers = buffers;
    }
    // As on the GPU, each frame repaints what an open popup covers.
    let popup = popup_placement(state);
    let mut dirty = dirty.to_vec();
    dirty.extend(popup);
    let dirty = cagents_browser::frames::clip(&dirty, coded);
    let Some(copy) = state.frames.paint(coded, &dirty) else {
        return;
    };
    let Some(pool) = state.frames.generation() else {
        return;
    };
    let pixels = state.popup.pixels.as_ref().map(shm::Image::pixels);
    let overlay = popup.zip(pixels.as_ref()).map(|(at, image)| (image, at));
    let started = Instant::now();
    let copied = state.buffers[copy.index].copy(frame, &copy.regions, overlay);
    count_frame("software", started, &copy.regions);
    match copied {
        Ok(()) => outgoing.push((
            Event::Frame {
                pane,
                pool,
                index: copy.index as u32,
                content: coded,
                damage: copy.damage,
            },
            Vec::new(),
        )),
        Err(message) => {
            state.frames.abandon(copy.index, copy.damage);
            give_up(pane, state, message, outgoing);
        }
    }
}

// Drags within a pane.

fn drag_mask(mask: DragOperationsMask) -> u32 {
    sys::cef_drag_operations_mask_t::from(mask).0
}

/// CEF's `start_dragging`: whether the pane takes the drag its page began at
/// `x`, `y` in DIPs. Only a drag of the person's own, while their button
/// is down in the pane, is taken: one an agent began over DevTools, with
/// nobody's button down, is refused as it starts.
pub fn start_drag(
    pane: PaneId,
    data: &DragData,
    allowed: DragOperationsMask,
    x: i32,
    y: i32,
) -> bool {
    let Some(data) = ImplDragData::clone(data) else {
        return false;
    };
    // Refusing hands the drag back to CEF, which ends it at once. A second
    // drag while one is under way would end the first in CEF as well, but a
    // pane's page starts one drag at a time, from the one press.
    let started = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if state.drag.is_some() {
            return Some(Err("a second drag while one is under way"));
        }
        if state.hidden || state.closing {
            return Some(Err("a drag in a pane that is hidden or closing"));
        }
        if state.dropping.is_some() {
            return Some(Err("a drag while files are dropped on the page"));
        }
        if !state.input.buttons.contains(&MouseButton::Left) {
            return Some(Err("a drag that no press of the person's began"));
        }
        let (drag, step) = Drag::start(drag_mask(allowed), x as f32, y as f32);
        state.drag = Some(Dragging {
            drag,
            data,
            page_cursor: state.cursor,
        });
        Some(Ok(step))
    });
    let step = match started {
        Some(Ok(step)) => step,
        Some(Err(refused)) => {
            eprintln!("cagents-browser: refused {refused}");
            return false;
        }
        None => return false,
    };
    play_drag(pane, &[step]);
    true
}

/// CEF's `update_drag_cursor`: what a drop where the pointer is would do.
pub fn drag_operation(pane: PaneId, operation: DragOperationsMask) {
    let operation = drag_mask(operation);
    let shown = with_host(|host| {
        let dragging = host.panes.get_mut(&pane)?.drag.as_mut()?;
        dragging.drag.set_operation(operation);
        Some(dragging.drag.operation())
    });
    if let Some(operation) = shown {
        show_cursor(pane, drag_cursor(operation));
    }
}

/// The pointer shape for a drag that would do `operation` if dropped.
fn drag_cursor(operation: u32) -> wire::Cursor {
    use sys::cef_drag_operations_mask_t as Mask;
    match operation {
        drag::NONE => wire::Cursor::NoDrop,
        operation if operation & Mask::DRAG_OPERATION_MOVE.0 != 0 => wire::Cursor::Grabbing,
        operation if operation & Mask::DRAG_OPERATION_COPY.0 != 0 => wire::Cursor::Copy,
        operation if operation & Mask::DRAG_OPERATION_LINK.0 != 0 => wire::Cursor::Alias,
        _ => wire::Cursor::Grabbing,
    }
}

/// Pointer input during a drag, which goes to the drag rather than to the
/// page as mouse events, as a desktop's drag takes the pointer over, and
/// after one is let go of, until its button is released. Whether it took
/// the input.
fn drag_pointer(pane: PaneId, x: f32, y: f32, action: Pointer) -> bool {
    let Some((steps, ended, taken)) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        if state.drag.is_none() {
            return let_go_pointer(state, action).then(|| (Vec::new(), None, true));
        }
        let scale = scale_of(state);
        let (x, y) = view_point(state, x, y);
        let over = x >= 0.0
            && y >= 0.0
            && x < state.size.width as f32 / scale
            && y < state.size.height as f32 / scale;
        if let Pointer::Release { button } = action {
            state.input.buttons.retain(|held| *held != button);
        }
        match action {
            Pointer::Release {
                button: MouseButton::Left,
            } => {
                let dragging = state.drag.take()?;
                let steps = dragging.drag.clone().released(x, y, over);
                Some((steps, Some(dragging), true))
            }
            // The release of the drag's button never came, as when the
            // pane was covered while it was held: the drag is over, with no
            // drop, and the press is the page's.
            Pointer::Press {
                button: MouseButton::Left,
            } => {
                let dragging = state.drag.take()?;
                let steps = dragging.drag.clone().cancelled();
                state
                    .input
                    .buttons
                    .retain(|held| *held != MouseButton::Left);
                Some((steps, Some(dragging), false))
            }
            Pointer::Move => {
                let drag = &mut state.drag.as_mut()?.drag;
                Some((drag.moved(x, y, over).into_iter().collect(), None, true))
            }
            Pointer::Leave => {
                let drag = &mut state.drag.as_mut()?.drag;
                Some((drag.left().into_iter().collect(), None, true))
            }
            Pointer::Press { .. } | Pointer::Release { .. } => Some((Vec::new(), None, true)),
        }
    }) else {
        return false;
    };
    match ended {
        Some(dragging) => end_drag(pane, dragging, &steps),
        None => play_drag(pane, &steps),
    }
    taken
}

/// Whether the pane, its drag let go of while its button is held, keeps
/// `action` from the page: moves with the button held and its release,
/// which would carry on a selection or reach the page as a stray mouseup.
fn let_go_pointer(state: &mut Pane, action: Pointer) -> bool {
    if !state.let_go {
        return false;
    }
    match action {
        Pointer::Release {
            button: MouseButton::Left,
        } => {
            state.let_go = false;
            state
                .input
                .buttons
                .retain(|held| *held != MouseButton::Left);
            true
        }
        // A press is a new gesture, whatever became of the old one's
        // release.
        Pointer::Press { .. } => {
            state.let_go = false;
            state
                .input
                .buttons
                .retain(|held| *held != MouseButton::Left);
            false
        }
        Pointer::Leave => false,
        Pointer::Move | Pointer::Release { .. } => {
            if let Pointer::Release { button } = action {
                state.input.buttons.retain(|held| *held != button);
            }
            true
        }
    }
}

/// Ends the pane's drag without a drop. Whether one was under way. With
/// `held`, the button that began it is still down, and what it does until
/// its release is kept from the page; otherwise the pane's held input is
/// forgotten anyway, as when it loses focus.
fn cancel_drag(pane: PaneId, held: bool) -> bool {
    let Some(dragging) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let dragging = state.drag.take();
        // A second Escape, the button still down, leaves the first's
        // let-go as it was.
        if dragging.is_some() || !held {
            state.let_go =
                dragging.is_some() && held && state.input.buttons.contains(&MouseButton::Left);
        }
        dragging
    }) else {
        return false;
    };
    let steps = dragging.drag.clone().cancelled();
    end_drag(pane, dragging, &steps);
    true
}

/// Plays a drag's last steps, taken out of the pane, and shows the page's
/// own pointer shape again.
fn end_drag(pane: PaneId, dragging: Dragging, steps: &[drag::Step]) {
    apply_drag(pane, &dragging, steps);
    show_cursor(pane, dragging.page_cursor.unwrap_or_default());
}

/// Plays steps of the pane's drag under way.
fn play_drag(pane: PaneId, steps: &[drag::Step]) {
    if steps.is_empty() {
        return;
    }
    // Kept out of the borrow: the calls go into CEF, which may call back.
    let Some(dragging) = with_host(|host| {
        let dragging = host.panes.get(&pane)?.drag.as_ref()?;
        Some(Dragging {
            drag: dragging.drag.clone(),
            data: Clone::clone(&dragging.data),
            page_cursor: None,
        })
    }) else {
        return;
    };
    apply_drag(pane, &dragging, steps);
}

/// Where files dragged from outside the pane are, in the page's own units, or
/// `None` if its page gets none: an agent's page doesn't, even one the person
/// took over, as the agent goes on reading it.
fn files_at(state: &mut Pane, x: f32, y: f32) -> Option<MouseEvent> {
    if state.profile.is_some()
        || state.hidden
        || state.closing
        || state.dialog.is_some()
        || state.drag.is_some()
        || state.dropping.is_some()
    {
        return None;
    }
    let (x, y) = view_point(state, x, y);
    Some(MouseEvent {
        x: x.round() as i32,
        y: y.round() as i32,
        modifiers: 0,
    })
}

/// What a drop of files may do: the page gets a copy, and the originals stay.
fn copies() -> DragOperationsMask {
    DragOperationsMask::from(sys::cef_drag_operations_mask_t::DRAG_OPERATION_COPY)
}

/// Shows the page that files are dragged over it, so that it can show where it
/// takes them. The window reads which they are once they are dropped, so the
/// page hears of a file that stands for them until then.
fn drag_files(pane: PaneId, at: Option<(f32, f32)>) {
    let Some((event, entered)) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let event = at.and_then(|(x, y)| files_at(state, x, y));
        let before = std::mem::replace(&mut state.files_over, event.is_some());
        (before || event.is_some()).then_some((event, !before))
    }) else {
        return;
    };
    let Some(browser) = browser_host(pane) else {
        return;
    };
    let Some(event) = event else {
        browser.drag_target_drag_leave();
        return;
    };
    if entered && let Some(mut data) = drag_data_create() {
        data.add_file(Some(&CefString::from("/dev/null")), None);
        browser.drag_target_drag_enter(Some(&mut data), Some(&event), copies());
    }
    browser.drag_target_drag_over(Some(&event), copies());
}

/// How long the page has between the moves it hears of before a drop: a few
/// frames, for a page that draws where it takes files once it hears of them.
/// Chromium's answer to a move doesn't tell whether the page takes files
/// there: where none does, it answers that it would open them.
const DROP_MOVE_MS: i64 = 40;

/// Drops files of the person's on their page at `x`, `y` physical pixels,
/// which gets them as from any drag: with their contents, once it takes the
/// drop. The drag enters anew with the files, whose kinds the page can now
/// tell, and stays a moment as a hand would.
fn drop_files(pane: PaneId, x: f32, y: f32, paths: &str) {
    let Some(event) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let event = files_at(state, x, y)?;
        state.files_over = false;
        Some(event)
    }) else {
        return;
    };
    let Some(mut data) = drag_data_create() else {
        return;
    };
    for path in paths.split('\0').filter(|path| path.starts_with('/')) {
        let name = path.trim_end_matches('/').rsplit('/').next();
        data.add_file(
            Some(&CefString::from(path)),
            name.map(CefString::from).as_ref(),
        );
    }
    let Some(browser) = browser_host(pane) else {
        return;
    };
    browser.drag_target_drag_enter(Some(&mut data), Some(&event), copies());
    with_host(|host| {
        if let Some(state) = host.panes.get_mut(&pane) {
            state.dropping = Some((event, 3));
        }
    });
    go_on_dropping(pane);
}

/// Moves the files being dropped on the page once more, or drops them. A page
/// that shows where it takes files only once it hears of some hears the next
/// move there.
pub fn go_on_dropping(pane: PaneId) {
    // A page that waits for an answer hears nothing until it has one.
    if with_host(|host| Some(host.panes.get(&pane)?.dialog.is_some())) == Some(true) {
        stop_dropping(pane);
        return;
    }
    let Some((at, last)) = with_host(|host| {
        let state = host.panes.get_mut(&pane)?;
        let (at, moves) = state.dropping.as_mut()?;
        let at = at.clone();
        let last = *moves == 0;
        if last {
            state.dropping = None;
            state.files_dropped = true;
        } else {
            *moves -= 1;
        }
        Some((at, last))
    }) else {
        return;
    };
    let Some(browser) = browser_host(pane) else {
        return;
    };
    if last {
        browser.drag_target_drop(Some(&at));
    } else {
        browser.drag_target_drag_over(Some(&at), copies());
        let mut task = client::drop_task(pane);
        post_delayed_task(ThreadId::UI, Some(&mut task), DROP_MOVE_MS);
    }
}

/// The page's process is gone, and with it the files it was hearing of.
pub fn drop_gone(pane: PaneId) {
    with_host(|host| host.panes.get_mut(&pane)?.dropping.take());
}

/// Takes back files the page hasn't got yet: it is hidden, closing or behind
/// a dialog, or another document is in its place, which they weren't dropped
/// on.
fn stop_dropping(pane: PaneId) {
    let dropping = with_host(|host| host.panes.get_mut(&pane)?.dropping.take());
    if dropping.is_some()
        && let Some(browser) = browser_host(pane)
    {
        browser.drag_target_drag_leave();
    }
}

/// Whether `pane`, showing `page`, would open `url` because a file was dropped
/// where the page takes none. Chromium opens such a file in a new tab, which
/// here is the pane itself, so a near miss would lose what the person was
/// doing there. No web page can open a file, so there it is always a drop's;
/// a file's own page can, but only from a press after it.
pub fn opened_by_drop(pane: PaneId, url: &str, page: &str) -> bool {
    url.starts_with("file:")
        && (!page.starts_with("file:")
            || with_host(|host| {
                host.panes
                    .get(&pane)
                    .is_some_and(|state| state.files_dropped)
            }))
}

/// Tells the pane's own browser, and only it, what its drag did.
fn apply_drag(pane: PaneId, dragging: &Dragging, steps: &[drag::Step]) {
    let Some(browser) = browser_host(pane) else {
        return;
    };
    let modifiers = with_host(|host| {
        host.panes.get(&pane).map_or(0, |state| {
            keys::flags(state.input.modifiers, &state.input.buttons)
        })
    });
    let event = |x: f32, y: f32| MouseEvent {
        x: x.round() as i32,
        y: y.round() as i32,
        modifiers,
    };
    let allowed = DragOperationsMask::from(sys::cef_drag_operations_mask_t(dragging.drag.allowed));
    for step in steps {
        match *step {
            drag::Step::Enter { x, y } => {
                // Each entry gets a copy, as a desktop's drag would bring
                // its data anew; the pane's own stays as the page left it.
                let Some(mut data) = ImplDragData::clone(&dragging.data) else {
                    continue;
                };
                browser.drag_target_drag_enter(Some(&mut data), Some(&event(x, y)), allowed);
            }
            drag::Step::Over { x, y } => browser.drag_target_drag_over(Some(&event(x, y)), allowed),
            drag::Step::Leave => browser.drag_target_drag_leave(),
            drag::Step::Drop { x, y } => browser.drag_target_drop(Some(&event(x, y))),
            drag::Step::End { x, y, operation } => {
                browser.drag_source_ended_at(
                    x.round() as i32,
                    y.round() as i32,
                    DragOperationsMask::from(sys::cef_drag_operations_mask_t(operation)),
                );
                browser.drag_source_system_drag_ended();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(id: u64) -> Option<Menu> {
        Some(Menu {
            id,
            frame: "frame".into(),
        })
    }

    /// Closing a pane whose browser CEF has yet to create, which only here is
    /// sure to come before the creation: a running host's may land between any
    /// two requests.
    #[test]
    fn closing_a_pane_refuses_the_download_retries_waiting_for_its_browser() {
        let (ours, theirs) = transport::Channel::pair().unwrap();
        let client = links::join(theirs, |_, _| {}).unwrap();
        assert!(links::greeted(client, true));
        let (pane, unknown) = (PaneId(1), PaneId(2));
        let size = wire::Size::new(400, 300);
        let opened = links::received(
            client,
            Request::Open {
                pane,
                url: "about:blank".into(),
                size,
                scale: 1.0,
                hidden: false,
                covered: false,
                focused: false,
                profile: None,
                browser: None,
                driven: false,
                software: false,
                scroll: None,
            },
        );
        let Some(Request::Open { pane: known, .. }) = opened else {
            panic!("{opened:?}");
        };
        with_host(|host| host.panes.insert(known, Pane::new(size, 1.0)));
        let retry = |pane, retry| {
            received(
                client,
                Some(Request::StartDownload {
                    pane,
                    retry,
                    url: "https://example.test/report.zip".into(),
                }),
            );
        };
        retry(pane, 1);
        retry(pane, 2);
        // Answered at once, so its answer comes before those of retries that
        // wait.
        retry(unknown, 3);
        received(client, Some(Request::Close { pane }));
        retry(pane, 4);
        links::finish();

        let mut answers = Vec::new();
        while let Ok(Some(received)) = ours.try_recv::<Event>() {
            // Another test's events go to the same writer.
            if let Event::DownloadRetry {
                pane,
                retry,
                started,
            } = received.message
            {
                answers.push((pane, retry, started));
            }
        }
        assert_eq!(
            answers,
            [
                (unknown, 3, false),
                (pane, 1, false),
                (pane, 2, false),
                (pane, 4, false),
            ]
        );
    }

    #[test]
    fn only_a_selection_the_person_made_is_published_and_once_it_is_done() {
        let mut pane = Pane::new(wire::Size::new(400, 300), 1.0);
        let text = |text: &str| Some(text.to_owned());
        // The page's own, which a click elsewhere in it doesn't publish.
        pane.selected(text("the page's"));
        pane.last_select = Some(Instant::now());
        assert_eq!(pane.finished_selection(), None);

        // A drag grows it until the button is let go.
        pane.input.buttons.push(MouseButton::Left);
        pane.selected(text("a"));
        assert_eq!(pane.finished_selection(), None);
        pane.selected(text("a word"));
        pane.input.buttons.clear();
        assert_eq!(pane.finished_selection(), text("a word"));
        assert_eq!(pane.finished_selection(), None, "once");

        // Shift and the arrows grow it until Shift is.
        pane.input.modifiers.shift = true;
        pane.selected(text("a line"));
        assert_eq!(pane.finished_selection(), None);
        pane.input.modifiers.shift = false;
        assert_eq!(pane.finished_selection(), text("a line"));

        // A password, and what an agent selects.
        pane.input.field = Some(Field {
            secure: true,
            bounds: None,
        });
        pane.selected(text("a password"));
        assert_eq!(pane.finished_selection(), None);
        // The page may say it is a password's field only after.
        let field = pane.input.field.take();
        pane.selected(text("a password"));
        pane.input.field = field;
        assert_eq!(pane.finished_selection(), None);
        pane.input.field = None;
        pane.driven = true;
        pane.selected(text("the agent's"));
        pane.driven = false;
        assert_eq!(pane.finished_selection(), None);
    }

    #[test]
    fn a_menu_command_acts_once_in_the_frame_the_menu_was_asked_over() {
        let mut current = menu(4);
        let work = menu_work(&mut current, 4, MenuCommand::Copy, false, |_| true);
        assert_eq!(
            work,
            (MenuWork::Guarded(ClipboardKey::Copy), Some("frame".into()))
        );
        assert_eq!(current, None, "a menu takes one command");
        let again = menu_work(&mut current, 4, MenuCommand::Copy, false, |_| true);
        assert_eq!(again, (MenuWork::Nothing, None));
    }

    #[test]
    fn a_frame_without_the_clipboard_script_has_its_clipboard_done_here() {
        for (command, key) in [
            (MenuCommand::Copy, ClipboardKey::Copy),
            (MenuCommand::Cut, ClipboardKey::Cut),
            (MenuCommand::Paste, ClipboardKey::Paste),
        ] {
            let mut current = menu(1);
            let (work, _) = menu_work(&mut current, 1, command, false, |_| false);
            assert_eq!(work, MenuWork::Unguarded(key));
        }
        let mut current = menu(1);
        let (work, _) = menu_work(&mut current, 1, MenuCommand::SelectAll, false, |_| false);
        assert_eq!(work, MenuWork::SelectAll);
    }

    #[test]
    fn a_stale_or_dismissed_menu_does_nothing() {
        // A newer menu replaced menu 3.
        let mut current = menu(5);
        assert_eq!(
            menu_work(&mut current, 3, MenuCommand::Paste, false, |_| true),
            (MenuWork::Nothing, None)
        );
        assert_eq!(current, menu(5), "the newer menu stays");
        // A navigation forgot it.
        let mut current = None;
        assert_eq!(
            menu_work(&mut current, 5, MenuCommand::Copy, false, |_| true),
            (MenuWork::Nothing, None)
        );
        let mut current = menu(5);
        assert_eq!(
            menu_work(&mut current, 5, MenuCommand::Dismiss, false, |_| true),
            (MenuWork::Nothing, None)
        );
        assert_eq!(current, None, "dismissing forgets the menu");
    }

    #[test]
    fn a_menu_is_forgotten_once_its_own_frame_or_the_page_has_a_new_document() {
        let pane = PaneId(1);
        let after = |frame, main| {
            with_host(|host| {
                let mut state = Pane::new(wire::Size::new(400, 300), 1.0);
                state.menu = menu(3);
                host.panes.insert(pane, state);
            });
            forget_menu(pane, frame, main);
            with_host(|host| host.panes[&pane].menu.clone())
        };
        assert_eq!(after("frame", false), None);
        assert_eq!(after("page", true), None);
        assert_eq!(after("other", false), menu(3), "another frame's leaves it");
    }

    #[test]
    fn a_driven_pane_does_nothing_chosen_from_a_menu() {
        for command in [
            MenuCommand::Copy,
            MenuCommand::Cut,
            MenuCommand::Paste,
            MenuCommand::SelectAll,
        ] {
            for guarded in [true, false] {
                let mut current = menu(2);
                let work = menu_work(&mut current, 2, command, true, |_| guarded);
                assert_eq!(work, (MenuWork::Nothing, None), "{command:?}");
                assert!(current.is_none(), "the menu is spent");
            }
        }
    }
}
