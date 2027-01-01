//! Messages between the UI and the browser host.
//!
//! Each message is one JSON document in one `SOCK_SEQPACKET` datagram, with
//! the file descriptors it carries attached as `SCM_RIGHTS`. [`Event::Buffer`]
//! carries one per DMA-BUF plane, in plane order, or one sealed memfd for a
//! buffer in shared memory. Text too long for a message travels
//! in a sealed memfd, with the field that would hold it left empty: an
//! address longer than [`MAX_URL`] in [`Request::Open`] and
//! [`Request::Navigate`], and clipboard text longer than [`MAX_INLINE_TEXT`]
//! in [`Event::ClipboardWrite`] and [`Request::Paste`]. A page to snapshot
//! always travels in one, as does the image [`Event::Snapshot`] returns.
//!
//! Panes are named by the UI and never reused within a host's life, so a
//! message about a pane that has closed is recognizably stale. Buffers are
//! named by pane, pool generation and index: the host replaces a pane's pool
//! when the frame size outgrows it or the pane is hidden, and the UI keeps a
//! retired pool's buffers only until the compositor releases them.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use cagents_ids::BrowserId;

/// Bumped with every incompatible change, and with every update of CEF, so that
/// a window of the new version waits for the old engine to end rather than keep
/// it running. The UI and the host it starts are built together; a mismatch
/// means that an update left an older or newer one of either running.
pub const PROTOCOL_VERSION: u32 = 32;

/// What a pane says once the host that served its window hangs: the window
/// noticed, or the host said so in an [`Event::Failed`] before it ended.
pub const HUNG: &str =
    "The browser stopped responding. Retry, or open the page in your system browser.";

/// The environment variable naming the host's end of the socket pair, as a
/// file descriptor number the host inherits.
pub const SOCKET_ENV: &str = "CAGENTS_BROWSER_SOCKET";

/// Set to [`SNAPSHOT_ROLE`] when the UI starts the host to draw page
/// snapshots rather than to show panes; see [`Request::Snapshot`].
pub const ROLE_ENV: &str = "CAGENTS_BROWSER_ROLE";

/// [`ROLE_ENV`]'s value for a snapshot host.
pub const SNAPSHOT_ROLE: &str = "snapshots";

/// Set to [`SOFTWARE_FRAMES`] to have the pane host draw every frame in
/// software and share it in memory, as it does on its own where the GPU
/// path is unavailable: for tests and native evidence of that path. The host
/// inherits it from the UI.
pub const FRAMES_ENV: &str = "CAGENTS_BROWSER_FRAMES";

/// [`FRAMES_ENV`]'s value that forces software frames.
pub const SOFTWARE_FRAMES: &str = "software";

/// Set to [`SANDBOX_OFF`] to have the pane host run its pages outside
/// Chromium's sandbox even where it could run them inside, as it does on its
/// own where the sandbox can't run: for tests and native evidence of that
/// state. The snapshot host never runs without it. The host inherits it
/// from the UI.
pub const SANDBOX_ENV: &str = "CAGENTS_BROWSER_SANDBOX";

/// [`SANDBOX_ENV`]'s value that turns the pane host's sandbox off.
pub const SANDBOX_OFF: &str = "off";

/// Set when the UI started the host with a DevTools pipe on file descriptors 3
/// (Chromium reads) and 4 (Chromium writes), for agents to drive their panes
/// through. It names the pipe's other ends, which the host relays to the
/// daemon: the descriptor numbers to read from and to write to, as `10,11`. See
/// `cagents_os::browser_devtools`.
pub const DEVTOOLS_ENV: &str = "CAGENTS_BROWSER_DEVTOOLS";

/// Set by a window that knows [`Event::Shared`] on the host it starts. A window
/// of a version that starts a host of its own and shares none doesn't, and is
/// told [`Event::ProfileInUse`] instead.
pub const SHARES_ENV: &str = "CAGENTS_BROWSER_SHARES";

/// Set, for tests only, to run the pane host with no compositor and no GPU:
/// its panes load pages and paint nothing.
pub const HEADLESS_ENV: &str = "CAGENTS_BROWSER_HEADLESS";

/// The largest message either side sends or accepts.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// The longest address a message carries. A page can make its address
/// megabytes long, with a `data:` URL or `history.pushState`; a longer one is
/// cut short, and the UI shows its site alone.
pub const MAX_URL: usize = 16 * 1024;

/// The longest link or image address an [`Event::ContextMenu`] carries, so
/// that both fit one message.
pub const MAX_MENU_URL: usize = MAX_URL / 2;

/// The longest address a request carries in an attached memfd: Chromium's
/// own limit, beyond which it opens nothing.
pub const MAX_ATTACHED_URL: usize = 2 * 1024 * 1024;

/// The longest title, reason or message a message carries.
pub const MAX_TEXT: usize = 2 * 1024;

/// The longest origin a dialog names.
const MAX_ORIGIN: usize = 512;

/// The most bytes of addresses, as JSON, an [`Event::History`] carries. The
/// entries farthest from the current one are left out first.
pub const MAX_HISTORY: usize = 40 * 1024;

/// The longest DOM key or code name a [`Request::Key`] carries.
pub const MAX_KEY_NAME: usize = 64;

/// The most text one [`Request::Ime`] carries: room for it to fit one
/// message even when every character is escaped six bytes long.
pub const MAX_IME_TEXT: usize = 8 * 1024;

/// The longest name or password a [`Request::SignIn`] carries: both fit one
/// message even when every character is escaped six bytes long. Whoever asks
/// for them takes no longer one, as cut short it would be another.
pub const MAX_SECRET: usize = 4 * 1024;

/// The most clipboard text a message carries itself; more goes in an
/// attached memfd.
pub const MAX_INLINE_TEXT: usize = 8 * 1024;

/// The most clipboard text either side passes on, in an attached memfd.
pub const MAX_CLIPBOARD_TEXT: usize = 32 * 1024 * 1024;

/// The most descriptors one message carries: one per DMA-BUF plane.
pub const MAX_FDS: usize = 4;

/// The most bytes of a page [`Request::Snapshot`] takes: the most the daemon
/// keeps of a page an agent shows.
pub const MAX_SNAPSHOT_PAGE: usize = 1024 * 1024;

/// The most bytes of the PNG image [`Event::Snapshot`] returns.
pub const MAX_SNAPSHOT_IMAGE: usize = 32 * 1024 * 1024;

/// The most downloads the person's panes may have under way at once across the
/// host (including retired panes finishing their downloads); starting more has
/// them refused, with [`DownloadState::Refused`].
pub const MAX_DOWNLOADS: usize = 16;

/// DRM fourcc codes for the formats frames use. CEF paints BGRA in memory
/// order, which DRM calls ARGB8888 (little-endian, alpha in the high byte).
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PaneId(pub u64);

impl PaneId {
    /// The `number`th pane the host opened for a page. The UI numbers its
    /// own from one, and never gets this far.
    pub const fn opened(number: u64) -> Self {
        Self(1 << 63 | number)
    }

    /// Whether the host gave this number: see [`Self::opened`].
    pub const fn is_opened(self) -> bool {
        self.0 >> 63 == 1
    }
}

/// A pane the host opened for a page: see [`Event::Popup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opened {
    pub pane: PaneId,
    /// The page asked for a window of its own rather than a tab, as sign-ins
    /// do, and most likely waits for its answer.
    pub window: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

/// How far a page is scrolled, in CSS pixels from its start.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Scroll {
    pub x: f64,
    pub y: f64,
}

impl Scroll {
    /// The farthest offset either side takes: far past any page's length,
    /// which Chromium caps much nearer.
    pub const MAX: f64 = 1e8;

    /// The offset, with anything that isn't a finite number as zero and
    /// either coordinate kept within [`Scroll::MAX`].
    pub fn bounded(self) -> Self {
        let bound = |value: f64| {
            if value.is_finite() {
                value.clamp(-Self::MAX, Self::MAX)
            } else {
                0.0
            }
        };
        Self {
            x: bound(self.x),
            y: bound(self.y),
        }
    }

    /// Whether the page is at its start, where every page opens anyway.
    pub fn is_origin(self) -> bool {
        self.x == 0.0 && self.y == 0.0
    }
}

/// A rectangle in buffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A format and modifier the compositor imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Format {
    pub fourcc: u32,
    pub modifier: u64,
}

/// What the UI's compositor accepts, from its linux-dmabuf feedback: the
/// device it composites on, as a `dev_t`, and the formats it imports there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub main_device: u64,
    pub formats: Vec<Format>,
}

/// Where an [`Event::Buffer`]'s pixels are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Memory {
    /// A DMA-BUF of `modifier`'s layout, with a descriptor per plane.
    Dmabuf { modifier: u64, planes: Vec<Plane> },
    /// Shared memory: one memfd, sealed against shrinking, of rows
    /// `stride` bytes apart from its start.
    Shm { stride: u32 },
}

/// Where one plane of a DMA-BUF lies within its descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plane {
    pub offset: u32,
    pub stride: u32,
}

/// Keyboard modifiers held during an input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    /// The Super, Windows or Command key.
    pub meta: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

/// What the pointer did, at a request's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pointer {
    Move,
    /// It left the pane.
    Leave,
    Press {
        button: MouseButton,
    },
    Release {
        button: MouseButton,
    },
}

/// What one finger on a touchscreen did, at a request's position. A finger
/// goes down once, may move, and ends lifted or cancelled, as when the
/// compositor took the touch for a gesture of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Touch {
    Press,
    Move,
    Release,
    Cancel,
}

/// Which of a pair of keys, such as the left or right Shift, or the numeric
/// keypad's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyLocation {
    #[default]
    Standard,
    Left,
    Right,
    Numpad,
}

/// What an input method did. Offsets count UTF-16 code units, as the page's
/// text does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ime {
    /// Text being composed, not yet part of the page's text, with the
    /// selection or caret within it.
    Preedit {
        text: String,
        selection: Option<(u32, u32)>,
    },
    /// Text the input method finished, replacing any being composed.
    Commit { text: String },
    /// The composition ended without text.
    Cancel,
}

/// The pointer's shape over the page, as CSS names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cursor {
    #[default]
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    AllScroll,
    ColResize,
    RowResize,
    /// East-west and its one-sided forms.
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

/// What the UI asks of the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// The first message: the protocol version and where frames go.
    /// Without a display, the compositor imports no DMA-BUF the host could
    /// write, and every frame comes in shared memory.
    Hello {
        protocol: u32,
        display: Option<Display>,
        /// Whether this window can answer [`Event::RelayWanted`].
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relays: bool,
    },
    /// A socket whose other end the window handed the daemon, attached, for
    /// the host's DevTools relay: see [`Event::RelayWanted`].
    Relay,
    /// Opens a browser for a pane at `url`, `size` physical pixels at
    /// `scale` physical pixels per CSS pixel.
    Open {
        pane: PaneId,
        url: String,
        size: Size,
        scale: f32,
        hidden: bool,
        /// As in [`Request::SetHidden`]. An agent's page that several windows have
        /// open stays in this one for it. A host that doesn't know this field
        /// learns it from that request, which another window's may come before.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        covered: bool,
        focused: bool,
        /// The agent profile the browser runs in, or `None` for the
        /// person's. See [`crate::agent`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<crate::agent::Profile>,
        /// The agent's pane it is to the daemon, which confines each agent to
        /// its own; `None` for the person's, and for one the daemon of
        /// another device knows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        browser: Option<BrowserId>,
        /// Whether its agent drives it from the start, as
        /// [`Request::SetDriven`] says later; only a pane in an agent's
        /// profile is. Known before the browser exists, so its first page
        /// loads as the one who has it should see it.
        driven: bool,
        /// Draw its frames in software and share them in memory, as the UI
        /// asks once the desktop refused a pane's DMA-BUFs or the host said
        /// with [`Event::SoftwareNeeded`] that its GPU frames failed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        software: bool,
        /// Where the person left `url` scrolled when its pane last showed
        /// it, to scroll back to once it loads. The UI keeps the pane's
        /// back and forward history itself: the browser starts on `url`
        /// alone, and an entry it doesn't hold loads as a new page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scroll: Option<Scroll>,
    },
    Navigate {
        pane: PaneId,
        url: String,
        /// As a fresh [`Request::Reload`] is, but the workers forgotten are the
        /// new address's origin's.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fresh: bool,
    },
    Back {
        pane: PaneId,
    },
    Forward {
        pane: PaneId,
    },
    Reload {
        pane: PaneId,
        /// Forget the page's origin's service workers first, and load past
        /// the cache: an agent's page the person took over may have left
        /// one there to serve the page again as the agent chose.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fresh: bool,
        /// Load past the cache, as the person asked.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        past_cache: bool,
    },
    Stop {
        pane: PaneId,
    },
    /// Finds `text` in the page and selects its first match, answered with
    /// [`Event::Found`].
    Find {
        pane: PaneId,
        text: String,
        match_case: bool,
        forward: bool,
        /// Go to the match after the selected one, or before it, rather than
        /// search anew.
        next: bool,
    },
    /// Forgets what [`Request::Find`] found, leaving the match selected.
    StopFinding {
        pane: PaneId,
    },
    /// Shows the page one step larger (`1`) or smaller (`-1`), or at its own
    /// size (`0`), answered with [`Event::Zoomed`].
    Zoom {
        pane: PaneId,
        step: i8,
    },
    Resize {
        pane: PaneId,
        size: Size,
        scale: f32,
    },
    /// Whether the window shows the pane. One it doesn't show paints nothing
    /// and gives up its buffers, unless an agent drives it.
    SetHidden {
        pane: PaneId,
        hidden: bool,
        /// It is hidden only behind something of the window's own, such as a
        /// PDF shown in its place: the person still has the pane there, so an
        /// agent's page stays.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        covered: bool,
    },
    /// Bring the pane's page here from the window that has it: see
    /// [`Event::Elsewhere`].
    Take {
        pane: PaneId,
    },
    SetFocus {
        pane: PaneId,
        focused: bool,
    },
    /// Whether the compositor imported the buffer of [`Event::FrameCheck`].
    FrameChecked {
        imported: bool,
    },
    /// The compositor released a buffer, so the host may paint into it again.
    Released {
        pane: PaneId,
        pool: u32,
        index: u32,
    },
    /// Closes a pane's browser; the host answers with [`Event::Closed`].
    Close {
        pane: PaneId,
    },
    /// Retires a pane's browser when its card closes while downloads are under
    /// way: hides and mutes it, drops its frame buffers, navigates to
    /// `about:blank`, refuses new downloads/popups, and keeps routing
    /// [`Event::Download`] and [`Request::DownloadDecision`] until its last
    /// active download ends or is cancelled, at which point the host closes it
    /// and sends [`Event::Closed`]. If the pane has no active downloads, it
    /// closes immediately.
    Retire {
        pane: PaneId,
    },
    /// The UI runs no browser in agent profile `profile` any more. A
    /// hibernated pane runs none either, so this follows its hibernation
    /// when it was the profile's last. Unless a pane opens in it within a
    /// few minutes, the host lets its request context go, and with it the
    /// profile's cookies and storage; a pane opened or woken in it after
    /// that starts signed out.
    ReleaseProfile {
        profile: crate::agent::Profile,
    },
    /// Answered with [`Event::Pong`], so the UI can tell a hung host.
    Ping {
        serial: u64,
    },
    /// The pointer at `x`, `y` physical pixels from the pane's top left.
    Pointer {
        pane: PaneId,
        x: f32,
        y: f32,
        action: Pointer,
    },
    /// Finger `id` on a touchscreen at `x`, `y` physical pixels from the
    /// pane's top left. `id` names the finger from its press to its release
    /// or cancel, and may name another finger after that.
    Touch {
        pane: PaneId,
        id: i32,
        x: f32,
        y: f32,
        action: Touch,
    },
    /// The person is dragging files from outside the pane over it, at physical
    /// pixels from its top left, or no longer is.
    DragFiles {
        pane: PaneId,
        at: Option<(f32, f32)>,
    },
    /// The person dropped files from outside the pane at `x`, `y` physical
    /// pixels from its top left. `paths` are absolute, with a NUL between
    /// each; empty with a memfd attached when longer than
    /// [`MAX_INLINE_TEXT`].
    DropFiles {
        pane: PaneId,
        x: f32,
        y: f32,
        paths: String,
    },
    /// A scroll of `dx`, `dy` physical pixels with the pointer at `x`, `y`.
    /// Positive values scroll up and to the left, the way the wheel turned.
    Wheel {
        pane: PaneId,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    /// A key went down or up. `key` and `code` are the DOM's names for what
    /// the key means in the current layout, such as `"a"` or `"Enter"`, and
    /// where it is on the keyboard, such as `"KeyA"`.
    Key {
        pane: PaneId,
        pressed: bool,
        key: String,
        code: String,
        location: KeyLocation,
        modifiers: Modifiers,
        repeat: bool,
    },
    Ime {
        pane: PaneId,
        ime: Ime,
    },
    /// Whether an agent drives the pane, which runs in its profile: the
    /// person hasn't taken it over and its agent hasn't ended. A driven
    /// pane cancels file dialogs, denies permission prompts and never
    /// writes the system clipboard, so nothing an agent does in it reaches
    /// the person's desktop.
    SetDriven {
        pane: PaneId,
        driven: bool,
    },
    /// The system clipboard's text, answering [`Event::ClipboardRead`] or,
    /// once the person allows it, [`Event::ClipboardPermission`]; `None`
    /// when it holds none or the person refused. Empty with a memfd attached when longer
    /// than [`MAX_INLINE_TEXT`].
    Paste {
        pane: PaneId,
        id: u64,
        text: Option<String>,
    },
    /// What the person chose from the menu [`Event::ContextMenu`] `id`
    /// asked for. A command for a menu the pane has since forgotten, after
    /// a newer menu or a navigation, does nothing.
    ContextMenu {
        pane: PaneId,
        id: u64,
        command: MenuCommand,
    },
    /// The person's answer to the dialog [`Event::Dialog`] named `id`. One the
    /// page no longer waits on is ignored.
    AnswerDialog {
        pane: PaneId,
        id: u64,
        accept: bool,
        /// What they typed for [`DialogKind::Prompt`], or none to give back
        /// the text it offered.
        text: Option<String>,
        /// Dismiss the page's later dialogs unseen, until it has a new
        /// document. Whether to leave it is still asked.
        silence: bool,
    },
    /// The person signs in as [`DialogKind::SignIn`] asked, in the dialog
    /// [`Event::Dialog`] named `id`. They cancel as they do any other.
    SignIn {
        pane: PaneId,
        id: u64,
        name: Secret,
        password: Secret,
    },
    /// Draws the page attached, in a sealed memfd of at most
    /// [`MAX_SNAPSHOT_PAGE`] bytes, offscreen and once, and answers with
    /// [`Event::Snapshot`] for `job`. Only a snapshot host takes it: a host
    /// started for this alone, which greets with an empty [`Display`] and
    /// opens no pane. The page is untrusted: it runs sandboxed, at an opaque
    /// origin, with no network, and can't navigate, open windows or ask for
    /// anything. Jobs are drawn one at a time, in order.
    Snapshot {
        job: u64,
        view: SnapshotView,
    },
    /// Sets the cookies attached, in a sealed memfd laid out as
    /// [`crate::cookies`] describes, in the person's profile, never an
    /// agent's, and answers with [`Event::CookiesImported`] for `job`. They
    /// persist with the profile. One import runs at a time; another asked
    /// for meanwhile fails.
    ImportCookies {
        job: u64,
    },
    /// Stops import `job` after the cookies already set. Its answer says it
    /// was cancelled.
    CancelImport {
        job: u64,
    },
    /// The person was offered the import [`Event::OfferImport`] asked for,
    /// so the profile doesn't ask again until its password store changes.
    ImportOffered,
    /// Where download `id` of the person's pane goes, answering its
    /// [`DownloadState::Started`], or that it stops: one not yet answered is
    /// cancelled before it writes anything, one under way is cancelled and
    /// its partial file removed. A decision for a download the pane no
    /// longer has does nothing.
    DownloadDecision {
        pane: PaneId,
        id: u32,
        decision: DownloadDecision,
    },
    /// Downloads `url` in the person's pane, as the person asked to try a
    /// download again. It starts like any other, with
    /// [`DownloadState::Started`], and counts as the person's own request.
    /// The host answers with [`Event::DownloadRetry`] once it has started
    /// Chromium's download (waiting for pane creation if needed) or refused it.
    StartDownload {
        pane: PaneId,
        #[serde(default)]
        retry: u64,
        url: String,
    },
    /// Fetches an agent pane's PDF at `url` inside the host, in that pane's
    /// own request context so its cookies and redirects apply, writing it to
    /// `path` (in a private directory the UI made for it). Answers with
    /// [`Event::PdfFetch`] for `job`. Starting another for `pane` cancels
    /// any previous one.
    FetchPdf {
        pane: PaneId,
        job: u64,
        url: String,
        /// The navigation request's `User-Agent` header, when set.
        user_agent: String,
        /// Absolute path inside the UI's reserved private cache directory.
        path: String,
        /// Maximum bytes to write for preview; `None` when saving or opening.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
    /// Cancels an active [`Request::FetchPdf`] `job` for `pane`.
    CancelPdfFetch {
        pane: PaneId,
        job: u64,
    },
}

/// How an agent pane's host-side PDF fetch is getting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PdfFetchState {
    /// `received` bytes written so far, of `total` when the server said.
    Progress { received: u64, total: Option<u64> },
    /// The whole PDF is at `path`, `bytes` long.
    Done { path: String, bytes: u64 },
    /// Exceeded `max_bytes` for an in-pane preview.
    TooLarge,
    /// Stopped without a valid PDF. `reason` is for the person.
    Failed { reason: String },
}

/// How an import went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ImportOutcome {
    /// `accepted` cookies, for `sites` distinct hosts, were set; Chromium
    /// refused `skipped`, as for a prefix or public-suffix rule. A
    /// cancelled import set only some.
    Imported {
        accepted: u32,
        skipped: u32,
        sites: u32,
        cancelled: bool,
    },
    /// Nothing was set; `reason` is for the person using the app.
    Failed { reason: String },
}

/// Why the pane host asks the UI to offer the person an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportOffer {
    /// The profile has never offered one.
    New,
    /// The profile's cookies were encrypted with the desktop keyring, which
    /// can't be used now, so they can't be read until it can.
    KeyringLost,
}

/// What the UI decides for a download of the person's pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DownloadDecision {
    /// Write it at `path`, an absolute path in a private directory the UI
    /// made for it alone, from which it moves the finished file.
    Accept {
        path: String,
    },
    /// Go on with one [`DownloadState::Interrupted`].
    Resume,
    Cancel,
}

/// How a download of the person's pane is getting on. Chromium makes it, in
/// the person's own browser context, so it carries their cookies and
/// follows redirects and form posts as the page's own requests do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DownloadState {
    /// The page started a download, which waits for a
    /// [`Request::DownloadDecision`].
    Started {
        /// The file's name, as Chromium suggests it from the server's
        /// `Content-Disposition`, the address and the type.
        name: String,
        url: String,
        mime: String,
        /// Its size, when the server said.
        total: Option<u64>,
        /// The page started it without the person pressing anything in the
        /// pane since its last download, so the person is asked first.
        unasked: bool,
    },
    /// `received` bytes so far, of `total` when the server said. Sent at
    /// most a few times a second, and at once when one interrupted goes on.
    Progress { received: u64, total: Option<u64> },
    /// It stopped part way and keeps what it has. Chromium may go on with
    /// it by itself, which [`DownloadState::Progress`] then reports, and
    /// [`DownloadDecision::Resume`] asks it to.
    Interrupted { reason: String },
    /// The whole file is at `path`, `bytes` long.
    Done { path: String, bytes: u64 },
    /// It stopped and left no file. `reason` is for the person.
    Failed { reason: String },
    /// The page started a download beyond [`MAX_DOWNLOADS`] under way at
    /// once, which never began. It has no decision to wait for.
    Refused { name: String },
}

/// How a snapshot lays its page out and how much of it the image holds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SnapshotView {
    /// The width the page is laid out at, in CSS pixels.
    pub width: u32,
    /// The most of the page's height the image shows, in CSS pixels; a
    /// shorter page gives a shorter image.
    pub max_height: u32,
    /// Image pixels per CSS pixel.
    pub scale: f32,
    /// The page is told the person prefers a dark color scheme.
    pub dark: bool,
}

impl SnapshotView {
    /// The narrowest and widest layouts a snapshot takes, in CSS pixels.
    pub const WIDTHS: (u32, u32) = (240, 2048);
    /// The least and most of a page's height an image shows, in CSS pixels.
    pub const HEIGHTS: (u32, u32) = (120, 4096);
    /// The least and most image pixels per CSS pixel.
    pub const SCALES: (f32, f32) = (0.5, 3.0);

    /// The view with each of its measures within the bounds above.
    pub fn bounded(self) -> Self {
        let scale = if self.scale.is_finite() {
            self.scale.clamp(Self::SCALES.0, Self::SCALES.1)
        } else {
            1.0
        };
        Self {
            width: self.width.clamp(Self::WIDTHS.0, Self::WIDTHS.1),
            max_height: self.max_height.clamp(Self::HEIGHTS.0, Self::HEIGHTS.1),
            scale,
            dark: self.dark,
        }
    }
}

/// How a snapshot went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum SnapshotOutcome {
    /// The PNG image of the page is attached, `size` image pixels.
    Drawn { size: Size },
    /// Nothing was drawn; `reason` is for the person using the app. `page`
    /// says the page itself is why, so drawing it again would fail again;
    /// otherwise the host was, and another try may draw it.
    Failed {
        reason: String,
        #[serde(default)]
        page: bool,
    },
}

/// What the person chose from a page's context menu that the page itself
/// does. The rest of the menu, such as going back or copying a link's
/// address, the UI does alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuCommand {
    Copy,
    Cut,
    Paste,
    SelectAll,
    /// The menu closed with nothing chosen.
    Dismiss,
}

/// Which editing commands a context menu's target allows, as Chromium
/// judges them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditFlags {
    pub cut: bool,
    pub copy: bool,
    pub paste: bool,
    pub select_all: bool,
}

/// A dialog a page's script opened, or a question about the page itself,
/// which the page waits on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dialog {
    pub id: u64,
    pub kind: DialogKind,
    /// The origin of the frame that asks, if it has one.
    pub origin: Option<String>,
    /// The page around the frame that asks, where its origin is another.
    pub embedder: Option<String>,
    /// What the page says, clipped to [`MAX_TEXT`]; empty for
    /// [`DialogKind::Leave`], where Chromium lets no page say anything.
    pub message: String,
    /// The page's document has opened one before, besides the question
    /// before leaving it.
    pub again: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DialogKind {
    Alert,
    Confirm,
    /// Asks for text, offering `text` to begin with, clipped to
    /// [`MAX_IME_TEXT`].
    Prompt {
        text: String,
    },
    /// Whether to leave the page, or `reload` it, and lose what it holds.
    Leave {
        reload: bool,
    },
    /// Whether to open the page though its server's certificate can't be
    /// verified. Asked only of the person, and only of a server on this
    /// computer.
    Certificate {
        problem: CertificateProblem,
        /// They let another certificate of this server's stand before.
        changed: bool,
    },
    /// The server of the page that shows refused to open it to someone it
    /// doesn't know, and asks who they are by HTTP's own means. Answered with [`Request::SignIn`].
    SignIn {
        /// What they answer travels encrypted.
        encrypted: bool,
        /// The server refused what they answered before.
        refused: bool,
    },
}

/// What the person signs in with: printed by nothing, and zeroed when
/// dropped.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(text: String) -> Self {
        Self(Zeroizing::new(text))
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// Why a certificate can't be verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CertificateProblem {
    /// No authority this computer trusts issued it.
    Issuer,
    /// It is for another name.
    Name,
    /// It has expired, or isn't valid yet.
    Date,
}

/// How a new document came to a pane's main frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arrival {
    /// A reload.
    Reload,
    /// An address given to the browser, as [`Request::Navigate`] gives one.
    Typed,
    /// Back or forward, which may bring back a document from before.
    History,
    /// Anything else: a link, a form, a page's script.
    Other,
}

/// Whether the host's pages run inside Chromium's sandbox, where a page
/// that exploits a flaw in Chromium is held in its renderer process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Sandbox {
    #[default]
    On,
    /// The pages run as the person does, with their files in reach.
    Off {
        why: Unsandboxed,
        /// The person hasn't been told yet: the profile has never run
        /// without the sandbox for this reason, or it ran inside it since.
        notify: bool,
    },
}

/// Why the pane host runs its pages outside Chromium's sandbox. The sandbox
/// needs to make unprivileged user namespaces, without a setuid helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unsandboxed {
    /// AppArmor lets only the programs its profiles allow make user
    /// namespaces (`kernel.apparmor_restrict_unprivileged_userns`), as
    /// Ubuntu 24.04 and later do, and none allows the host.
    AppArmor,
    /// `kernel.unprivileged_userns_clone` is 0.
    UsernsCloneOff,
    /// `user.max_user_namespaces` is 0.
    NoUserNamespaces,
    /// The system refused user namespaces for another reason, as a
    /// container's or Flatpak's seccomp filter does.
    Refused,
    /// The host runs as root, where Chromium can't sandbox pages.
    Root,
    /// [`SANDBOX_ENV`] turned it off.
    TurnedOff,
}

impl Unsandboxed {
    /// What it is, for the host's log and its errors. The UI words its
    /// own notice.
    pub fn describe(self) -> &'static str {
        match self {
            Self::AppArmor => {
                "AppArmor restricts unprivileged user namespaces (kernel.apparmor_restrict_unprivileged_userns)"
            }
            Self::UsernsCloneOff => "kernel.unprivileged_userns_clone is 0",
            Self::NoUserNamespaces => "user.max_user_namespaces is 0",
            Self::Refused => "the system refused unprivileged user namespaces",
            Self::Root => "it runs as root",
            Self::TurnedOff => "CAGENTS_BROWSER_SANDBOX=off turned it off",
        }
    }
}

/// How the pane host draws browser frames, for the UI's About/diagnostics
/// surface (issue #8090).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FrameMode {
    /// Frames are drawn on the GPU and copied into DMA-BUFs on `device`.
    Gpu { device: String },
    /// Frames are drawn in software and shared in memory, for `reason`.
    Software { reason: String },
}

impl FrameMode {
    fn bound(&mut self) {
        match self {
            Self::Gpu { device } => clip(device, MAX_TEXT),
            Self::Software { reason } => clip(reason, MAX_TEXT),
        }
    }
}

/// What the host tells the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The answer to [`Request::Hello`].
    Ready {
        protocol: u32,
        /// The CEF and Chromium versions, for diagnostics.
        engine: String,
        /// Whether the host's pages run inside Chromium's sandbox. Absent
        /// from a host of another version, which the UI refuses anyway.
        #[serde(default)]
        sandbox: Sandbox,
        /// How frames are drawn, if already decided at connect time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frames: Option<FrameMode>,
    },
    /// The host's DevTools relay has no socket to the daemon, as at first and
    /// after the daemon restarts. A window hands the daemon one end of a new
    /// pair and answers with [`Request::Relay`] and the other; the host asks
    /// again, perhaps another window, if none comes.
    RelayWanted,
    /// How the pane host draws frames, sent once decided after the startup
    /// GPU check or if Chromium switches to software frames in place.
    FrameMode {
        mode: FrameMode,
    },
    /// One buffer of a pane's pool, with its descriptors attached. The
    /// pool's buffers all precede its first [`Event::Frame`].
    Buffer {
        pane: PaneId,
        pool: u32,
        index: u32,
        size: Size,
        fourcc: u32,
        memory: Memory,
    },
    /// A frame Chromium drew on the GPU and the host copied, as it would a
    /// pane's, with its descriptors attached, for the UI to import once and
    /// answer with [`Request::FrameChecked`]. Until the host has its answer,
    /// and knows whether Chromium draws such frames at all, it opens no
    /// pane: each opens with the frames that work here.
    FrameCheck {
        size: Size,
        fourcc: u32,
        memory: Memory,
    },
    /// The pane no longer paints into this pool. The UI destroys its buffers
    /// as the compositor releases them.
    PoolRetired {
        pane: PaneId,
        pool: u32,
    },
    /// A frame is ready in a buffer. `content` is the painted part, from the
    /// buffer's origin; `damage` is what changed since the last frame the host
    /// sent for this pane.
    Frame {
        pane: PaneId,
        pool: u32,
        index: u32,
        content: Size,
        damage: Vec<Rect>,
    },
    Address {
        pane: PaneId,
        url: String,
    },
    /// The title the page wrote, with each document and each change; `None`
    /// for a page without one, which the engine would name by its address.
    Title {
        pane: PaneId,
        title: Option<String>,
    },
    /// Match `current` of `total` is selected in the page, counted from one;
    /// none has been until `current` is. Counts grow as a long page is
    /// searched.
    Found {
        pane: PaneId,
        current: u32,
        total: u32,
    },
    /// The page now shows at `percent` of its own size. Chromium keeps a size
    /// for each site, so zooming one pane says so for every pane on the site,
    /// and a pane that goes to another site may change size.
    Zoomed {
        pane: PaneId,
        percent: u32,
    },
    Loading {
        pane: PaneId,
        loading: bool,
    },
    /// The main frame began loading a new document, which ends the scripts
    /// of the one before it. A navigation within the document is none.
    Document {
        pane: PaneId,
        arrival: Arrival,
        /// Its server's certificate can't be verified, and the person let it
        /// stand.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unverified: bool,
    },
    /// Whether the page can't load more: the person went to another server on
    /// this computer since, and Chromium no longer takes the certificate they
    /// let stand for this one. A [`Request::Reload`] opens it again, and a new
    /// [`Event::Document`] isn't cut off.
    CutOff {
        pane: PaneId,
        cut_off: bool,
    },
    /// The pane's session history. `first` is the index in the browser's
    /// list of the first entry carried: a list too long for a message
    /// leaves out its oldest entries.
    History {
        pane: PaneId,
        entries: Vec<String>,
        current: usize,
        #[serde(default, skip_serializing_if = "is_zero")]
        first: usize,
    },
    /// The page's main frame was scrolled to `scroll`, said once the
    /// scrolling pauses.
    Scrolled {
        pane: PaneId,
        scroll: Scroll,
    },
    /// The pointer's shape over the page changed.
    Cursor {
        pane: PaneId,
        cursor: Cursor,
    },
    /// Whether a text field has the page's focus, and where its caret is in
    /// physical pixels, for an input method to place its window beside.
    /// A `secure` field takes a password, which no input method should
    /// compose or remember.
    TextInput {
        pane: PaneId,
        caret: Option<Rect>,
        secure: bool,
    },
    /// The page copied or cut text, for the system clipboard, or with
    /// `primary` the person selected it, for the primary selection. Empty
    /// with a memfd attached when longer than [`MAX_INLINE_TEXT`].
    ClipboardWrite {
        pane: PaneId,
        text: String,
        primary: bool,
    },
    /// The page is pasting the system clipboard, or with `primary`, after a
    /// middle click, the primary selection: the UI answers with
    /// [`Request::Paste`].
    ClipboardRead {
        pane: PaneId,
        id: u64,
        primary: bool,
    },
    /// The focused frame of the pane, just clicked or typed in, asks to
    /// read the clipboard with `navigator.clipboard.read` or `readText`.
    /// The UI asks the person whether `origin` may, and answers with
    /// [`Request::Paste`]: the system clipboard's text if they allow it,
    /// `None` if not. `embedder` is the page's own origin when the frame
    /// asking is embedded from another.
    ClipboardPermission {
        pane: PaneId,
        id: u64,
        origin: String,
        embedder: Option<String>,
    },
    /// The page waits on this dialog, or on none any more. Each replaces the
    /// one before; the UI shows it and answers with
    /// [`Request::AnswerDialog`]. An agent answers the dialogs of a pane it
    /// drives over DevTools instead, and the UI hears of none.
    Dialog {
        pane: PaneId,
        dialog: Option<Dialog>,
    },
    /// The person asked for a context menu over the page, which the page
    /// did not cancel: the UI shows its own and answers with
    /// [`Request::ContextMenu`]. `x` and `y` are where, in physical pixels
    /// from the view's origin; `link` and `image` are the addresses under
    /// it, if any, clipped to [`MAX_MENU_URL`]. An agent's driven pane asks for
    /// none.
    ContextMenu {
        pane: PaneId,
        id: u64,
        x: u32,
        y: u32,
        link: Option<String>,
        image: Option<String>,
        /// The page has a selection there.
        selection: bool,
        /// It is in a text field.
        editable: bool,
        edit: EditFlags,
    },
    /// The document the menu [`Event::ContextMenu`] `id` was asked over is
    /// gone, in the page or in the frame that held it, so the menu closes.
    ContextMenuGone {
        pane: PaneId,
        id: u64,
    },
    /// The page asked to open a window. The person's page has it open
    /// already, in a pane the host named with [`PaneId::opened`]: hidden,
    /// with the opener's size, scale and frames, and reaching its opener as
    /// `window.opener`. The UI shows that pane or closes it. An agent's page
    /// has nothing open; its agent's daemon decides.
    Popup {
        pane: PaneId,
        url: Option<String>,
        /// The person asked for it behind the page, as a middle click on a
        /// link does, and goes on reading there.
        background: bool,
        opened: Option<Opened>,
    },
    /// The person asked an agent's pane to go to, or open a window at, an
    /// address of `scheme` that it may not: by the address bar, or a press
    /// or key in the page. A page's own attempts are refused unannounced,
    /// so a page can't repeat them at the person.
    Refused {
        pane: PaneId,
        /// As [`scheme`] gives it; empty when the address has none.
        scheme: String,
        /// It would have opened a window.
        popup: bool,
    },
    /// An agent's pane loaded the PDF at `url`, which Chromium would show in
    /// its viewer, an extension page an agent's pane doesn't load: the UI
    /// shows the document itself.
    Pdf {
        pane: PaneId,
        url: String,
        /// The type its server sent it as.
        content_type: String,
        /// The user agent a fetch of it should give, the pane's own.
        user_agent: String,
    },
    /// Whether an agent's DevTools connection has a session on the pane, when
    /// that changed. A new pane has none.
    Connected {
        pane: PaneId,
        connected: bool,
    },
    /// Whether the pane's page, an agent's, is in another window, when that
    /// changed. It runs in one window at a time, and a pane without it hears
    /// nothing else of it. A new pane has its own.
    Elsewhere {
        pane: PaneId,
        elsewhere: bool,
    },
    /// The pane can't go on: its page's process ended, or its frames can't
    /// be shown. `reason` is for the person using the app.
    Terminated {
        pane: PaneId,
        reason: String,
    },
    /// The pane's frames can't be shown through the GPU: no frame arrived
    /// from Chromium's GPU process, or the host couldn't copy one. The UI
    /// reopens the pane, and those it opens later, with
    /// [`Request::Open`]'s `software`. `reason` is for the log.
    SoftwareNeeded {
        pane: PaneId,
        reason: String,
    },
    /// The pane's browser is gone, after [`Request::Close`] or by itself.
    Closed {
        pane: PaneId,
    },
    Pong {
        serial: u64,
    },
    /// Something failed, for one pane or for the host.
    Failed {
        pane: Option<PaneId>,
        message: String,
    },
    /// Sent instead of [`Event::Ready`]: a host that shares its browser with
    /// nobody, as those of earlier versions do, runs with this one's profile,
    /// which Chromium allows only one process. This one closes its end once that
    /// one is gone, for the window to start over.
    ProfileInUse,
    /// Sent instead of [`Event::Ready`], before the host exits: another host
    /// serves this profile's windows, and the window is to connect to it.
    Shared,
    /// The answer to [`Request::Snapshot`] `job`.
    Snapshot {
        job: u64,
        outcome: SnapshotOutcome,
    },
    /// The answer to [`Request::ImportCookies`] `job`.
    CookiesImported {
        job: u64,
        outcome: ImportOutcome,
    },
    /// Sent once by a pane host whose profile should offer the person an import
    /// of their sign-ins from another browser, to the window where the first
    /// page of theirs opens, until it says it did with
    /// [`Request::ImportOffered`].
    OfferImport {
        reason: ImportOffer,
    },
    /// Sent once by a pane host whose profile stores cookies without the system
    /// keyring (`basic`) and has not yet told the person, to the window
    /// [`Event::OfferImport`] goes to. Never sent by the snapshot host or for
    /// agents' in-memory profiles.
    CookiesWithoutKeyring,
    /// Download `id` of the person's pane, by Chromium's numbering, which no
    /// other download of the host's life shares.
    Download {
        pane: PaneId,
        id: u32,
        state: DownloadState,
    },
    /// The host's acceptance or refusal of [`Request::StartDownload`] `retry`.
    DownloadRetry {
        pane: PaneId,
        retry: u64,
        started: bool,
    },
    /// Progress or outcome of [`Request::FetchPdf`] `job` for an agent pane.
    PdfFetch {
        pane: PaneId,
        job: u64,
        state: PdfFetchState,
    },
}

/// The longest scheme [`Event::Refused`] carries.
const MAX_SCHEME: usize = 32;

/// The scheme of address `url`, in lower case, for the person to read:
/// empty unless it is one a URL may have, letters first, then letters,
/// digits, `+`, `-` and `.`.
pub fn scheme(url: &str) -> String {
    let Some((scheme, _)) = url.split_once(':') else {
        return String::new();
    };
    let valid = scheme.len() <= MAX_SCHEME
        && scheme.starts_with(|first: char| first.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if valid {
        scheme.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// Cuts `text` to at most `max` bytes, on a character boundary, ending it
/// with an ellipsis when it was longer.
pub fn clip(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
}

/// Whether `clip` cut `text`. Addresses mark it unambiguously: a URL spells
/// non-ASCII characters in percent escapes, never as an ellipsis.
pub fn clipped(text: &str, max: usize) -> bool {
    text.len() > max.saturating_sub('…'.len_utf8() + 4) && text.ends_with('…')
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Clips each entry to [`MAX_URL`] and leaves out the entries farthest from
/// `current` until the rest fit [`MAX_HISTORY`], keeping `current` on the
/// same entry and counting in `first` those left out before it.
fn bound_history(entries: &mut Vec<String>, current: &mut usize, first: &mut usize) {
    for entry in entries.iter_mut() {
        clip(entry, MAX_URL);
    }
    *current = (*current).min(entries.len().saturating_sub(1));
    // JSON escapes can double an entry's size, so count them.
    let encoded =
        |entry: &String| serde_json::to_string(entry).map_or(entry.len() * 6, |json| json.len());
    let mut total: usize = entries.iter().map(encoded).sum();
    while total > MAX_HISTORY && entries.len() > 1 {
        let behind = *current;
        let ahead = entries.len() - 1 - *current;
        let left_out = if behind >= ahead {
            *current -= 1;
            *first += 1;
            entries.remove(0)
        } else {
            entries.pop().unwrap_or_default()
        };
        total -= encoded(&left_out);
    }
}

/// The pane a [`Request`] names, if any, borrowed as `$request` is.
macro_rules! request_pane {
    ($request:expr) => {
        match $request {
            Request::Open { pane, .. }
            | Request::Navigate { pane, .. }
            | Request::Back { pane, .. }
            | Request::Forward { pane, .. }
            | Request::Reload { pane, .. }
            | Request::Stop { pane, .. }
            | Request::Find { pane, .. }
            | Request::StopFinding { pane, .. }
            | Request::Zoom { pane, .. }
            | Request::Resize { pane, .. }
            | Request::SetHidden { pane, .. }
            | Request::Take { pane, .. }
            | Request::SetFocus { pane, .. }
            | Request::Released { pane, .. }
            | Request::Close { pane, .. }
            | Request::Retire { pane, .. }
            | Request::Pointer { pane, .. }
            | Request::Touch { pane, .. }
            | Request::DragFiles { pane, .. }
            | Request::DropFiles { pane, .. }
            | Request::Wheel { pane, .. }
            | Request::Key { pane, .. }
            | Request::Ime { pane, .. }
            | Request::SetDriven { pane, .. }
            | Request::Paste { pane, .. }
            | Request::ContextMenu { pane, .. }
            | Request::AnswerDialog { pane, .. }
            | Request::SignIn { pane, .. }
            | Request::DownloadDecision { pane, .. }
            | Request::StartDownload { pane, .. }
            | Request::FetchPdf { pane, .. }
            | Request::CancelPdfFetch { pane, .. } => Some(pane),
            Request::Hello { .. }
            | Request::Relay
            | Request::FrameChecked { .. }
            | Request::ReleaseProfile { .. }
            | Request::Ping { .. }
            | Request::Snapshot { .. }
            | Request::ImportCookies { .. }
            | Request::CancelImport { .. }
            | Request::ImportOffered => None,
        }
    };
}

impl Request {
    /// The request with its text cut to fit one message.
    pub fn bounded(mut self) -> Self {
        match &mut self {
            Self::Open { url, scroll, .. } => {
                clip(url, MAX_URL);
                *scroll = scroll.map(Scroll::bounded);
            }
            Self::Navigate { url, .. } | Self::StartDownload { url, .. } => clip(url, MAX_URL),
            Self::FetchPdf {
                url, user_agent, ..
            } => {
                clip(url, MAX_URL);
                clip(user_agent, MAX_TEXT);
            }
            Self::Key { key, code, .. } => {
                // DOM key and code names are short; anything longer is no
                // key the host knows.
                clip(key, MAX_KEY_NAME);
                clip(code, MAX_KEY_NAME);
            }
            Self::Find { text, .. } => clip(text, MAX_TEXT),
            Self::AnswerDialog {
                text: Some(text), ..
            } => clip(text, MAX_IME_TEXT),
            Self::Ime {
                ime: Ime::Preedit { text, .. } | Ime::Commit { text },
                ..
            } => clip(text, MAX_IME_TEXT),
            Self::SignIn { name, password, .. } => {
                clip(&mut name.0, MAX_SECRET);
                clip(&mut password.0, MAX_SECRET);
            }
            // Longer text travels attached; cutting it would change it.
            Self::Paste {
                text: Some(text), ..
            } if text.len() > MAX_INLINE_TEXT => text.clear(),
            Self::DropFiles { paths, .. } if paths.len() > MAX_INLINE_TEXT => paths.clear(),
            Self::Snapshot { view, .. } => *view = view.bounded(),
            _ => {}
        }
        self
    }

    /// The pane this request names, if any.
    pub fn pane(&self) -> Option<PaneId> {
        request_pane!(self).copied()
    }

    /// As [`Self::pane`], to rename it.
    #[cfg(any(feature = "engine", test))]
    pub(crate) fn pane_mut(&mut self) -> Option<&mut PaneId> {
        request_pane!(self)
    }

    /// The same request of `pane`, if it names one at all.
    #[cfg(any(feature = "engine", test))]
    #[must_use]
    pub fn of_pane(mut self, pane: PaneId) -> Self {
        if let Some(named) = self.pane_mut() {
            *named = pane;
        }
        self
    }

    /// Whether it is what the person does in a page, which means nothing to a
    /// page they haven't seen.
    pub fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Pointer { .. }
                | Self::Touch { .. }
                | Self::DragFiles { .. }
                | Self::DropFiles { .. }
                | Self::Wheel { .. }
                | Self::Key { .. }
                | Self::Ime { .. }
                | Self::Paste { .. }
        )
    }
}

/// The pane an [`Event`] concerns, if any, borrowed as `$event` is.
macro_rules! event_pane {
    ($event:expr, $as:ident) => {
        match $event {
            Event::Buffer { pane, .. }
            | Event::PoolRetired { pane, .. }
            | Event::Frame { pane, .. }
            | Event::Address { pane, .. }
            | Event::Title { pane, .. }
            | Event::Found { pane, .. }
            | Event::Zoomed { pane, .. }
            | Event::Loading { pane, .. }
            | Event::Document { pane, .. }
            | Event::CutOff { pane, .. }
            | Event::History { pane, .. }
            | Event::Scrolled { pane, .. }
            | Event::Popup { pane, .. }
            | Event::ContextMenu { pane, .. }
            | Event::ContextMenuGone { pane, .. }
            | Event::Refused { pane, .. }
            | Event::Pdf { pane, .. }
            | Event::Cursor { pane, .. }
            | Event::TextInput { pane, .. }
            | Event::ClipboardWrite { pane, .. }
            | Event::ClipboardRead { pane, .. }
            | Event::ClipboardPermission { pane, .. }
            | Event::Dialog { pane, .. }
            | Event::Connected { pane, .. }
            | Event::Elsewhere { pane, .. }
            | Event::Terminated { pane, .. }
            | Event::SoftwareNeeded { pane, .. }
            | Event::Download { pane, .. }
            | Event::DownloadRetry { pane, .. }
            | Event::PdfFetch { pane, .. }
            | Event::Closed { pane } => Some(pane),
            Event::Failed { pane, .. } => pane.$as(),
            Event::Ready { .. }
            | Event::RelayWanted
            | Event::FrameMode { .. }
            | Event::FrameCheck { .. }
            | Event::Pong { .. }
            | Event::ProfileInUse
            | Event::Shared
            | Event::Snapshot { .. }
            | Event::CookiesImported { .. }
            | Event::OfferImport { .. }
            | Event::CookiesWithoutKeyring => None,
        }
    };
}

impl Event {
    /// The event with its text cut to fit one message.
    pub fn bounded(mut self) -> Self {
        match &mut self {
            Self::Ready { engine, frames, .. } => {
                clip(engine, MAX_TEXT);
                if let Some(mode) = frames {
                    mode.bound();
                }
            }
            Self::FrameMode { mode } => mode.bound(),
            Self::Title {
                title: Some(text), ..
            }
            | Self::Terminated { reason: text, .. }
            | Self::SoftwareNeeded { reason: text, .. }
            | Self::Failed { message: text, .. }
            | Self::Snapshot {
                outcome: SnapshotOutcome::Failed { reason: text, .. },
                ..
            }
            | Self::CookiesImported {
                outcome: ImportOutcome::Failed { reason: text },
                ..
            }
            | Self::PdfFetch {
                state: PdfFetchState::Failed { reason: text },
                ..
            } => clip(text, MAX_TEXT),
            Self::Address { url, .. } | Self::Popup { url: Some(url), .. } => clip(url, MAX_URL),
            Self::ContextMenu { link, image, .. } => {
                for url in [link, image].into_iter().flatten() {
                    clip(url, MAX_MENU_URL);
                }
            }
            Self::Pdf {
                url,
                content_type,
                user_agent,
                ..
            } => {
                clip(url, MAX_URL);
                clip(content_type, MAX_TEXT);
                clip(user_agent, MAX_TEXT);
            }
            Self::History {
                entries,
                current,
                first,
                ..
            } => bound_history(entries, current, first),
            Self::Scrolled { scroll, .. } => *scroll = scroll.bounded(),
            Self::ClipboardWrite { text, .. } if text.len() > MAX_INLINE_TEXT => text.clear(),
            Self::ClipboardPermission {
                origin, embedder, ..
            } => {
                for text in std::iter::once(origin).chain(embedder) {
                    clip(text, MAX_TEXT);
                }
            }
            Self::Dialog {
                dialog: Some(dialog),
                ..
            } => {
                clip(&mut dialog.message, MAX_TEXT);
                for origin in [&mut dialog.origin, &mut dialog.embedder]
                    .into_iter()
                    .flatten()
                {
                    clip(origin, MAX_ORIGIN);
                }
                if let DialogKind::Prompt { text } = &mut dialog.kind {
                    clip(text, MAX_IME_TEXT);
                }
            }
            Self::Refused { scheme: text, .. } => clip(text, MAX_SCHEME),
            Self::Download { state, .. } => match state {
                DownloadState::Started {
                    name, url, mime, ..
                } => {
                    clip(name, MAX_TEXT);
                    clip(url, MAX_URL);
                    clip(mime, MAX_TEXT);
                }
                DownloadState::Failed { reason } | DownloadState::Interrupted { reason } => {
                    clip(reason, MAX_TEXT);
                }
                DownloadState::Refused { name } => clip(name, MAX_TEXT),
                // The UI chose the path and checks it is the one it gave.
                DownloadState::Done { .. } | DownloadState::Progress { .. } => {}
            },
            _ => {}
        }
        self
    }

    /// The pane this event concerns, if any.
    pub fn pane(&self) -> Option<PaneId> {
        event_pane!(self, as_ref).copied()
    }

    /// As [`Self::pane`], to rename it.
    #[cfg(any(feature = "engine", test))]
    pub(crate) fn pane_mut(&mut self) -> Option<&mut PaneId> {
        event_pane!(self, as_mut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_says_whether_pages_run_sandboxed() {
        let ready = Event::Ready {
            protocol: PROTOCOL_VERSION,
            engine: "CEF".into(),
            sandbox: Sandbox::Off {
                why: Unsandboxed::AppArmor,
                notify: true,
            },
            frames: None,
        };
        let text = serde_json::to_string(&ready).unwrap();
        assert!(
            text.contains(r#""sandbox":{"state":"off","why":"app_armor","notify":true}"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), ready);
        // A host of another version may not say, and is still read, so the
        // UI can say which version it is.
        let older = r#"{"type":"ready","protocol":3,"engine":"CEF"}"#;
        assert_eq!(
            serde_json::from_str::<Event>(older).unwrap(),
            Event::Ready {
                protocol: 3,
                engine: "CEF".into(),
                sandbox: Sandbox::On,
                frames: None,
            }
        );
    }

    #[test]
    fn messages_round_trip_through_json() {
        let request = Request::Open {
            pane: PaneId(7),
            url: "https://example.test/".into(),
            size: Size::new(1280, 720),
            scale: 1.5,
            hidden: true,
            covered: true,
            focused: true,
            browser: None,
            profile: Some(
                crate::agent::Profile::new("0b8f3a52-5f0c-4a8e-9d7e-2c1f6a3b4d5e").unwrap(),
            ),
            driven: false,
            software: true,
            scroll: Some(Scroll { x: 0.0, y: 1200.5 }),
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(text.starts_with(r#"{"type":"open""#), "{text}");
        assert!(text.contains(r#""software":true"#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        // A window that started before it was said doesn't say it.
        let before = text.replace(r#""covered":true,"#, "");
        assert_ne!(before, text);
        assert!(matches!(
            serde_json::from_str::<Request>(&before).unwrap(),
            Request::Open { covered: false, .. }
        ));

        // A buffer in shared memory says so, where a DMA-BUF names its
        // layout and planes.
        let shm = Event::Buffer {
            pane: PaneId(7),
            pool: 1,
            index: 2,
            size: Size::new(1280, 768),
            fourcc: DRM_FORMAT_ARGB8888,
            memory: Memory::Shm { stride: 5120 },
        };
        let text = serde_json::to_string(&shm).unwrap();
        assert!(
            text.contains(r#""memory":{"kind":"shm","stride":5120}"#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), shm);
        let dmabuf = Event::Buffer {
            pane: PaneId(7),
            pool: 1,
            index: 2,
            size: Size::new(1280, 768),
            fourcc: DRM_FORMAT_ARGB8888,
            memory: Memory::Dmabuf {
                modifier: 7,
                planes: vec![Plane {
                    offset: 0,
                    stride: 5120,
                }],
            },
        };
        let text = serde_json::to_string(&dmabuf).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), dmabuf);

        let software = Event::SoftwareNeeded {
            pane: PaneId(7),
            reason: "x".repeat(MAX_TEXT * 2),
        };
        assert_eq!(software.pane(), Some(PaneId(7)));
        let Event::SoftwareNeeded { reason, .. } = software.bounded() else {
            unreachable!()
        };
        assert!(reason.len() <= MAX_TEXT);

        // A compositor without DMA-BUFs sends no display.
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION,
            display: None,
            relays: false,
        };
        let text = serde_json::to_string(&hello).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), hello);

        let release = Request::ReleaseProfile {
            profile: crate::agent::Profile::new("0b8f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap(),
        };
        let text = serde_json::to_string(&release).unwrap();
        assert!(text.starts_with(r#"{"type":"release_profile""#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), release);

        let event = Event::Frame {
            pane: PaneId(7),
            pool: 2,
            index: 1,
            content: Size::new(1281, 721),
            damage: vec![Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 20,
            }],
        };
        let text = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
        assert_eq!(event.pane(), Some(PaneId(7)));

        // A plain load says nothing of freshness; a fresh one says so.
        let plain = r#"{"type":"reload","pane":7}"#;
        let reload = Request::Reload {
            pane: PaneId(7),
            fresh: false,
            past_cache: false,
        };
        assert_eq!(serde_json::to_string(&reload).unwrap(), plain);
        assert_eq!(serde_json::from_str::<Request>(plain).unwrap(), reload);
        let navigate = Request::Navigate {
            pane: PaneId(7),
            url: "https://example.test/".into(),
            fresh: true,
        };
        let text = serde_json::to_string(&navigate).unwrap();
        assert!(text.contains(r#""fresh":true"#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), navigate);

        let document = Event::Document {
            pane: PaneId(7),
            arrival: Arrival::History,
            unverified: false,
        };
        let text = serde_json::to_string(&document).unwrap();
        assert_eq!(text, r#"{"type":"document","pane":7,"arrival":"history"}"#);
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), document);
        assert_eq!(document.pane(), Some(PaneId(7)));

        let sign_in = Request::SignIn {
            pane: PaneId(7),
            id: 3,
            name: String::from("ada").into(),
            password: String::from("engine").into(),
        };
        let text = serde_json::to_string(&sign_in).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), sign_in);
        let printed = format!("{sign_in:?}");
        assert!(!printed.contains("ada") && !printed.contains("engine"));

        let connected = Event::Connected {
            pane: PaneId(7),
            connected: true,
        };
        let text = serde_json::to_string(&connected).unwrap();
        assert_eq!(text, r#"{"type":"connected","pane":7,"connected":true}"#);
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), connected);

        let pdf = Event::Pdf {
            pane: PaneId(7),
            url: "https://example.test/doc.pdf".into(),
            content_type: "application/pdf".into(),
            user_agent: "Mozilla/5.0".into(),
        };
        let text = serde_json::to_string(&pdf).unwrap();
        assert!(text.starts_with(r#"{"type":"pdf","pane":7,"#), "{text}");
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), pdf);
        assert_eq!(pdf.pane(), Some(PaneId(7)));
        assert_eq!(pdf.clone().bounded(), pdf);
    }

    #[test]
    fn downloads_round_trip_through_json() {
        let started = Event::Download {
            pane: PaneId(7),
            id: 3,
            state: DownloadState::Started {
                name: "report.zip".into(),
                url: "https://example.test/export".into(),
                mime: "application/zip".into(),
                total: Some(4096),
                unasked: false,
            },
        };
        let text = serde_json::to_string(&started).unwrap();
        assert!(
            text.starts_with(r#"{"type":"download","pane":7,"id":3,"state":{"state":"started""#),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), started);
        assert_eq!(started.pane(), Some(PaneId(7)));
        for state in [
            DownloadState::Progress {
                received: 10,
                total: None,
            },
            DownloadState::Done {
                path: "/cache/x/report.zip".into(),
                bytes: 4096,
            },
            DownloadState::Failed {
                reason: "The server refused it.".into(),
            },
            DownloadState::Interrupted {
                reason: "The connection failed.".into(),
            },
            DownloadState::Refused {
                name: "more.zip".into(),
            },
        ] {
            let event = Event::Download {
                pane: PaneId(7),
                id: 3,
                state,
            };
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
        }
        for decision in [
            DownloadDecision::Accept {
                path: "/cache/x/report.zip".into(),
            },
            DownloadDecision::Resume,
            DownloadDecision::Cancel,
        ] {
            let request = Request::DownloadDecision {
                pane: PaneId(7),
                id: 3,
                decision,
            };
            let text = serde_json::to_string(&request).unwrap();
            assert!(text.starts_with(r#"{"type":"download_decision""#), "{text}");
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        }
        let retry = Request::StartDownload {
            pane: PaneId(7),
            retry: 42,
            url: "https://example.test/export".into(),
        };
        let text = serde_json::to_string(&retry).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), retry);
        for started in [true, false] {
            let outcome = Event::DownloadRetry {
                pane: PaneId(7),
                retry: 42,
                started,
            };
            let text = serde_json::to_string(&outcome).unwrap();
            assert!(text.starts_with(r#"{"type":"download_retry""#), "{text}");
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), outcome);
            assert_eq!(outcome.pane(), Some(PaneId(7)));
        }
        let retire = Request::Retire { pane: PaneId(7) };
        let text = serde_json::to_string(&retire).unwrap();
        assert!(text.starts_with(r#"{"type":"retire""#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), retire);
    }

    #[test]
    fn context_menus_round_trip_through_json() {
        let event = Event::ContextMenu {
            pane: PaneId(3),
            id: 9,
            x: 120,
            y: 48,
            link: Some("https://example.test/a".into()),
            image: None,
            selection: false,
            editable: true,
            edit: EditFlags {
                cut: false,
                copy: false,
                paste: true,
                select_all: true,
            },
        };
        let text = serde_json::to_string(&event).unwrap();
        assert!(text.starts_with(r#"{"type":"context_menu""#), "{text}");
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
        assert_eq!(event.pane(), Some(PaneId(3)));

        let gone = Event::ContextMenuGone {
            pane: PaneId(3),
            id: 9,
        };
        let text = serde_json::to_string(&gone).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), gone);
        assert_eq!(gone.pane(), Some(PaneId(3)));

        let request = Request::ContextMenu {
            pane: PaneId(3),
            id: 9,
            command: MenuCommand::SelectAll,
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(text.contains(r#""command":"select_all""#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
    }

    #[test]
    fn long_text_is_cut_on_a_character_boundary() {
        let mut text = "é".repeat(10);
        clip(&mut text, 7);
        assert_eq!(text, "éé…");
        let mut short = "short".to_owned();
        clip(&mut short, 5);
        assert_eq!(short, "short");
    }

    #[test]
    fn imports_are_asked_for_and_answered_outside_any_pane() {
        for (request, text) in [
            (
                Request::ImportCookies { job: 3 },
                r#"{"type":"import_cookies","job":3}"#,
            ),
            (
                Request::CancelImport { job: 3 },
                r#"{"type":"cancel_import","job":3}"#,
            ),
            (Request::ImportOffered, r#"{"type":"import_offered"}"#),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), text);
            assert_eq!(serde_json::from_str::<Request>(text).unwrap(), request);
        }
        let imported = Event::CookiesImported {
            job: 3,
            outcome: ImportOutcome::Imported {
                accepted: 10,
                skipped: 2,
                sites: 4,
                cancelled: false,
            },
        };
        let offer = Event::OfferImport {
            reason: ImportOffer::KeyringLost,
        };
        for event in [imported, offer] {
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
            assert_eq!(event.pane(), None);
        }
        let failed = Event::CookiesImported {
            job: 3,
            outcome: ImportOutcome::Failed {
                reason: "x".repeat(MAX_MESSAGE),
            },
        }
        .bounded();
        assert!(serde_json::to_vec(&failed).unwrap().len() <= MAX_MESSAGE);
    }

    #[test]
    fn a_refusal_names_only_a_scheme() {
        assert_eq!(scheme("FILE:///etc/passwd"), "file");
        assert_eq!(scheme("view-source:https://a/"), "view-source");
        assert_eq!(scheme("chrome-extension://x/"), "chrome-extension");
        for unnamed in [
            "example.com",
            "",
            "1a:b",
            "a b:c",
            "<b>:x",
            &format!("{}:x", "a".repeat(40)),
        ] {
            assert_eq!(scheme(unnamed), "", "{unnamed}");
        }
        let refused = Event::Refused {
            pane: PaneId(4),
            scheme: "file".into(),
            popup: true,
        };
        let json = serde_json::to_string(&refused).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), refused);
        assert_eq!(refused.pane(), Some(PaneId(4)));
    }

    #[test]
    fn every_bounded_event_fits_one_message() {
        let huge = format!("data:text/plain,{}", "\\\"".repeat(1024 * 1024));
        let events = [
            Event::Address {
                pane: PaneId(1),
                url: huge.clone(),
            },
            Event::Title {
                pane: PaneId(1),
                title: Some("\"".repeat(1024 * 1024)),
            },
            Event::Popup {
                pane: PaneId(1),
                url: Some(huge.clone()),
                background: false,
                opened: None,
            },
            Event::Failed {
                pane: None,
                message: huge.clone(),
            },
            Event::Refused {
                pane: PaneId(1),
                scheme: huge.clone(),
                popup: false,
            },
            Event::History {
                pane: PaneId(1),
                entries: vec![huge.clone(); 50],
                current: 49,
                first: 0,
            },
            Event::ContextMenu {
                pane: PaneId(1),
                id: 1,
                x: 0,
                y: 0,
                link: Some(huge.clone()),
                image: Some(huge.clone()),
                selection: true,
                editable: false,
                edit: EditFlags::default(),
            },
            Event::Pdf {
                pane: PaneId(1),
                url: huge.clone(),
                content_type: huge.clone(),
                user_agent: huge.clone(),
            },
            Event::Download {
                pane: PaneId(1),
                id: 1,
                state: DownloadState::Started {
                    name: huge.clone(),
                    url: huge.clone(),
                    mime: huge.clone(),
                    total: None,
                    unasked: true,
                },
            },
            Event::Download {
                pane: PaneId(1),
                id: 1,
                state: DownloadState::Failed {
                    reason: huge.clone(),
                },
            },
            Event::Download {
                pane: PaneId(1),
                id: 1,
                state: DownloadState::Refused { name: huge.clone() },
            },
            Event::Dialog {
                pane: PaneId(1),
                dialog: Some(Dialog {
                    id: u64::MAX,
                    kind: DialogKind::Prompt {
                        text: "\u{1}".repeat(MAX_MESSAGE),
                    },
                    origin: Some(huge.clone()),
                    embedder: Some(huge.clone()),
                    message: "\u{1}".repeat(MAX_MESSAGE),
                    again: false,
                }),
            },
        ];
        for event in events {
            let bytes = serde_json::to_vec(&event.bounded()).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        }
        let request = Request::Navigate {
            pane: PaneId(1),
            url: huge,
            fresh: true,
        }
        .bounded();
        assert!(serde_json::to_vec(&request).unwrap().len() <= MAX_MESSAGE);
    }

    #[test]
    fn input_messages_round_trip_through_json() {
        let messages = [
            Request::Pointer {
                pane: PaneId(3),
                x: 10.5,
                y: 20.0,
                action: Pointer::Press {
                    button: MouseButton::Back,
                },
            },
            Request::Touch {
                pane: PaneId(3),
                id: 4,
                x: 12.25,
                y: 30.0,
                action: Touch::Cancel,
            },
            Request::Wheel {
                pane: PaneId(3),
                x: 1.0,
                y: 2.0,
                dx: 0.0,
                dy: -76.0,
            },
            Request::Key {
                pane: PaneId(3),
                pressed: true,
                key: "a".into(),
                code: "KeyA".into(),
                location: KeyLocation::Standard,
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                repeat: false,
            },
            Request::Ime {
                pane: PaneId(3),
                ime: Ime::Preedit {
                    text: "にほん".into(),
                    selection: Some((3, 3)),
                },
            },
            Request::Ime {
                pane: PaneId(3),
                ime: Ime::Cancel,
            },
        ];
        for request in messages {
            let text = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        }
        let events = [
            Event::Cursor {
                pane: PaneId(3),
                cursor: Cursor::Text,
            },
            Event::TextInput {
                pane: PaneId(3),
                caret: Some(Rect {
                    x: 4,
                    y: 5,
                    width: 1,
                    height: 16,
                }),
                secure: true,
            },
            Event::ClipboardWrite {
                pane: PaneId(3),
                text: "copied".into(),
                primary: false,
            },
            Event::ClipboardRead {
                pane: PaneId(3),
                id: 9,
                primary: true,
            },
            Event::ClipboardPermission {
                pane: PaneId(3),
                id: 10,
                origin: "https://editor.example".into(),
                embedder: Some("https://example.com".into()),
            },
            Event::Dialog {
                pane: PaneId(3),
                dialog: Some(Dialog {
                    id: 11,
                    kind: DialogKind::Prompt {
                        text: "Untitled".into(),
                    },
                    origin: Some("https://editor.example".into()),
                    embedder: Some("https://example.com".into()),
                    message: "Name it".into(),
                    again: false,
                }),
            },
        ];
        for event in events {
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
            assert_eq!(event.pane(), Some(PaneId(3)));
        }
    }

    #[test]
    fn every_bounded_input_request_fits_one_message() {
        // Control characters escape six bytes long, the worst case.
        let huge = "\u{1}".repeat(1024 * 1024);
        let requests = [
            Request::Key {
                pane: PaneId(1),
                pressed: true,
                key: huge.clone(),
                code: huge.clone(),
                location: KeyLocation::Numpad,
                modifiers: Modifiers::default(),
                repeat: true,
            },
            Request::Ime {
                pane: PaneId(1),
                ime: Ime::Preedit {
                    text: huge.clone(),
                    selection: None,
                },
            },
            Request::Ime {
                pane: PaneId(1),
                ime: Ime::Commit { text: huge.clone() },
            },
            Request::AnswerDialog {
                pane: PaneId(1),
                id: 1,
                accept: true,
                text: Some(huge.clone()),
                silence: false,
            },
            Request::SignIn {
                pane: PaneId(1),
                id: 1,
                name: huge.clone().into(),
                password: huge.into(),
            },
        ];
        for request in requests {
            let bytes = serde_json::to_vec(&request.bounded()).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        }
    }

    #[test]
    fn clipboard_messages_fit_one_message_or_say_they_are_attached() {
        let huge = "\u{1}".repeat(1024 * 1024);
        let fits = |bytes: Vec<u8>| assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        // Text over the inline limit is emptied, never cut, so a sender that
        // forgot to attach it passes on nothing rather than something else.
        let Request::Paste { text, .. } = (Request::Paste {
            pane: PaneId(1),
            id: 1,
            text: Some(huge.clone()),
        })
        .bounded() else {
            unreachable!()
        };
        assert_eq!(text.as_deref(), Some(""));
        let short = "\u{1}".repeat(MAX_INLINE_TEXT);
        let request = Request::Paste {
            pane: PaneId(1),
            id: 1,
            text: Some(short.clone()),
        };
        assert_eq!(request.clone().bounded(), request);
        fits(serde_json::to_vec(&request).unwrap());
        let Event::ClipboardWrite { text, .. } = (Event::ClipboardWrite {
            pane: PaneId(1),
            text: huge,
            primary: false,
        })
        .bounded() else {
            unreachable!()
        };
        assert!(text.is_empty());
        fits(
            serde_json::to_vec(
                &Event::ClipboardWrite {
                    pane: PaneId(1),
                    text: short,
                    primary: false,
                }
                .bounded(),
            )
            .unwrap(),
        );
    }

    #[test]
    fn scroll_offsets_are_finite_and_bounded_both_ways() {
        let event = Event::Scrolled {
            pane: PaneId(2),
            scroll: Scroll {
                x: f64::NAN,
                y: 1e300,
            },
        }
        .bounded();
        let text = serde_json::to_string(&event).unwrap();
        assert_eq!(
            serde_json::from_str::<Event>(&text).unwrap(),
            Event::Scrolled {
                pane: PaneId(2),
                scroll: Scroll {
                    x: 0.0,
                    y: Scroll::MAX,
                },
            }
        );
        let Request::Open { scroll, .. } = (Request::Open {
            pane: PaneId(2),
            url: "https://example.test/".into(),
            size: Size::new(10, 10),
            scale: 1.0,
            hidden: false,
            covered: false,
            focused: false,
            profile: None,
            browser: None,
            driven: false,
            software: false,
            scroll: Some(Scroll {
                x: -f64::INFINITY,
                y: -2e9,
            }),
        })
        .bounded() else {
            unreachable!()
        };
        assert_eq!(
            scroll,
            Some(Scroll {
                x: 0.0,
                y: -Scroll::MAX,
            })
        );
    }

    #[test]
    fn bounded_history_keeps_the_current_entry_and_its_neighbours() {
        let entries: Vec<String> = (0..50)
            .map(|n| format!("https://example.test/{n}/{}", "p".repeat(4000)))
            .collect();
        let Event::History {
            entries: kept,
            current,
            first: left_out,
            ..
        } = (Event::History {
            pane: PaneId(1),
            entries: entries.clone(),
            current: 40,
            first: 0,
        })
        .bounded()
        else {
            unreachable!()
        };
        assert!(kept.iter().map(String::len).sum::<usize>() <= MAX_HISTORY);
        assert!(clipped(
            &{
                let mut long = entries[0].repeat(5);
                clip(&mut long, MAX_URL);
                long
            },
            MAX_URL
        ));
        assert!(!clipped(&entries[0], MAX_URL));
        assert_eq!(kept[current], entries[40]);
        // What is kept is one run around the current entry, about as far
        // back as forward.
        let first = 40 - current;
        assert_eq!(left_out, first);
        assert_eq!(kept, entries[first..first + kept.len()]);
        let ahead = kept.len() - 1 - current;
        assert!(
            current.abs_diff(ahead) <= 1,
            "{current} behind, {ahead} ahead"
        );
    }

    #[test]
    fn the_fourcc_codes_are_drm_s() {
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
        assert_eq!(DRM_FORMAT_XRGB8888, 0x3432_5258);
    }

    #[test]
    fn a_snapshot_is_asked_for_within_bounds_and_answered_outside_any_pane() {
        let request = Request::Snapshot {
            job: 4,
            view: SnapshotView {
                width: 100_000,
                max_height: 0,
                scale: f32::NAN,
                dark: true,
            },
        }
        .bounded();
        let Request::Snapshot { view, .. } = &request else {
            unreachable!()
        };
        assert_eq!(
            (view.width, view.max_height, view.scale),
            (SnapshotView::WIDTHS.1, SnapshotView::HEIGHTS.0, 1.0)
        );
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);

        let drawn = Event::Snapshot {
            job: 4,
            outcome: SnapshotOutcome::Drawn {
                size: Size::new(1440, 900),
            },
        };
        let text = serde_json::to_string(&drawn).unwrap();
        assert!(text.contains(r#""result":"drawn""#), "{text}");
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), drawn);
        assert_eq!(drawn.pane(), None);

        let failed = Event::Snapshot {
            job: 5,
            outcome: SnapshotOutcome::Failed {
                reason: "x".repeat(MAX_TEXT * 2),
                page: true,
            },
        }
        .bounded();
        let Event::Snapshot {
            outcome: SnapshotOutcome::Failed { reason, page },
            ..
        } = failed
        else {
            unreachable!()
        };
        assert!(reason.len() <= MAX_TEXT);
        assert!(page);
        // A failure that doesn't say is the host's, which another try may
        // get past.
        let unsaid: SnapshotOutcome =
            serde_json::from_str(r#"{"result":"failed","reason":"x"}"#).unwrap();
        assert_eq!(
            unsaid,
            SnapshotOutcome::Failed {
                reason: "x".into(),
                page: false
            }
        );
    }

    #[test]
    fn frame_check_is_asked_and_answered_outside_any_pane() {
        let check = Event::FrameCheck {
            size: Size::new(64, 64),
            fourcc: DRM_FORMAT_ARGB8888,
            memory: Memory::Dmabuf {
                modifier: 0,
                planes: vec![Plane {
                    offset: 0,
                    stride: 256,
                }],
            },
        };
        let text = serde_json::to_string(&check).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), check);
        assert_eq!(check.pane(), None);

        for imported in [true, false] {
            let reply = Request::FrameChecked { imported };
            let text = serde_json::to_string(&reply).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), reply);
        }
    }
    #[test]
    fn frame_mode_round_trips_and_is_bounded() {
        let gpu = Event::FrameMode {
            mode: FrameMode::Gpu {
                device: "AMD Radeon RX 7700S".into(),
            },
        };
        let software = Event::FrameMode {
            mode: FrameMode::Software {
                reason: "Chromium drew no frame on the GPU".into(),
            },
        };
        let ready = Event::Ready {
            protocol: PROTOCOL_VERSION,
            engine: "CEF 158".into(),
            sandbox: Sandbox::On,
            frames: Some(FrameMode::Software {
                reason: "x".repeat(MAX_TEXT * 2),
            }),
        };
        for event in [gpu, software] {
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
            assert_eq!(event.pane(), None);
        }
        let Event::Ready {
            frames: Some(FrameMode::Software { reason }),
            ..
        } = ready.bounded()
        else {
            unreachable!()
        };
        assert!(reason.len() <= MAX_TEXT);
        let Event::FrameMode {
            mode: FrameMode::Gpu { device },
        } = (Event::FrameMode {
            mode: FrameMode::Gpu {
                device: "g".repeat(MAX_TEXT * 2),
            },
        })
        .bounded()
        else {
            unreachable!()
        };
        assert!(device.len() <= MAX_TEXT);
    }

    #[test]
    fn pdf_fetches_round_trip_and_stay_bounded() {
        let fetch = Request::FetchPdf {
            pane: PaneId(4),
            job: 9,
            url: "https://example.test/doc.pdf".into(),
            user_agent: "Custom/1.0".into(),
            path: "/cache/x/doc.pdf".into(),
            max_bytes: Some(32 * 1024 * 1024),
        };
        let text = serde_json::to_string(&fetch).unwrap();
        assert!(text.starts_with(r#"{"type":"fetch_pdf""#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), fetch);

        let cancel = Request::CancelPdfFetch {
            pane: PaneId(4),
            job: 9,
        };
        let text = serde_json::to_string(&cancel).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), cancel);

        for state in [
            PdfFetchState::Progress {
                received: 512,
                total: Some(1024),
            },
            PdfFetchState::Done {
                path: "/cache/x/doc.pdf".into(),
                bytes: 1024,
            },
            PdfFetchState::TooLarge,
            PdfFetchState::Failed {
                reason: "The site didn't send a PDF.".into(),
            },
        ] {
            let event = Event::PdfFetch {
                pane: PaneId(4),
                job: 9,
                state,
            };
            let text = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), event);
            assert_eq!(event.pane(), Some(PaneId(4)));
        }

        let huge = "x".repeat(MAX_MESSAGE);
        let bounded = Event::PdfFetch {
            pane: PaneId(4),
            job: 9,
            state: PdfFetchState::Failed { reason: huge },
        }
        .bounded();
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= MAX_MESSAGE);
    }

    /// After an update a window of a released version may start this host, and
    /// a later one connect to it: each must understand the greeting and its
    /// answer, whatever else changed.
    #[test]
    fn a_window_of_a_released_version_and_this_host_understand_the_greeting() {
        // What 0.2.22 sends, and its answer to a window it can't serve.
        let greeting = r#"{"type":"hello","protocol":29,"display":null}"#;
        assert_eq!(
            serde_json::from_str::<Request>(greeting).unwrap(),
            Request::Hello {
                protocol: 29,
                display: None,
                relays: false,
            }
        );
        let answer = Event::Ready {
            protocol: 31,
            engine: "CEF".into(),
            sandbox: Sandbox::On,
            frames: None,
        };
        let text = r#"{"type":"ready","protocol":31,"engine":"CEF","sandbox":{"state":"on"}}"#;
        assert_eq!(serde_json::to_string(&answer).unwrap(), text);
    }
}
