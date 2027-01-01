use super::PageCorners;
use std::{
    ops::Range,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use cosmic::iced::keyboard::key::Physical as PhysicalKey;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::location::SanitizedLocation;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserLifecycle {
    Visible,
    OffscreenHot,
    Hibernating,
    Hibernated,
    Restoring,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalViewport {
    pub width: u32,
    pub height: u32,
}

impl PhysicalViewport {
    pub const MIN: Self = Self {
        width: 1,
        height: 1,
    };

    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
        }
    }

    pub fn from_logical(width: f32, height: f32, scale_factor: f32) -> Self {
        let scale = if scale_factor.is_finite() {
            scale_factor.max(0.01)
        } else {
            1.0
        };
        Self::new(
            (width.max(0.0) * scale).round() as u32,
            (height.max(0.0) * scale).round() as u32,
        )
    }
}

impl Default for PhysicalViewport {
    fn default() -> Self {
        Self::MIN
    }
}

/// Native placement of a browser child surface: where its presented region sits
/// inside the parent surface, and which part of the browser's buffer is
/// presented there.
///
/// The widget derives this from the intersection of its layout rectangle with
/// iced's clip rectangle. Clipping is expressed as a `wp_viewport` source
/// rectangle rather than as visibility so that a partially scrolled-out card is
/// cropped instead of unmapped, and so the browser keeps laying the page out at
/// the full widget size while the card is panned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfacePlacement {
    /// Logical position of the presented region inside the parent surface.
    pub logical_x: i32,
    pub logical_y: i32,
    /// Logical size of the presented region: the `wp_viewport` destination.
    pub logical_width: i32,
    pub logical_height: i32,
    /// Physical origin of the presented region inside the browser's buffer.
    pub source_x: u32,
    pub source_y: u32,
    /// Physical size of the presented region inside the browser's buffer.
    pub source_width: u32,
    pub source_height: u32,
    /// How far the strip's scroll moved the presented region left, in
    /// logical pixels of the parent surface: where it would be unscrolled,
    /// less `logical_x`.
    pub scrolled_by: i32,
    /// Those of the presented region, if its pane rounds any.
    pub corners: Option<PageCorners>,
}

impl SurfacePlacement {
    /// Presents the whole buffer at the parent surface origin.
    ///
    /// A unit buffer scale plus a viewport destination preserves the exact
    /// physical browser buffer while supporting fractional logical scaling, so
    /// the destination is the buffer divided by the scale factor.
    pub fn unclipped(buffer: PhysicalViewport, scale_factor: f32) -> Self {
        let (logical_width, logical_height) =
            logical_extent(buffer.width, buffer.height, scale_factor);
        Self {
            logical_x: 0,
            logical_y: 0,
            logical_width,
            logical_height,
            source_x: 0,
            source_y: 0,
            source_width: buffer.width,
            source_height: buffer.height,
            scrolled_by: 0,
            corners: None,
        }
    }
}

/// Converts a physical extent to the logical extent a `wp_viewport` destination
/// needs. Wayland rejects a non-positive destination, and the protocol caps
/// logical geometry at `i32`, so both bounds are enforced here rather than
/// surfaced as an error: every caller has already clamped its scale factor.
fn logical_extent(width: u32, height: u32, scale_factor: f32) -> (i32, i32) {
    let scale = if scale_factor.is_finite() {
        f64::from(scale_factor.max(0.01))
    } else {
        1.0
    };
    let logical = |extent: u32| {
        (f64::from(extent.max(1)) / scale)
            .round()
            .clamp(1.0, f64::from(i32::MAX)) as i32
    };
    (logical(width), logical(height))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserRestoreState {
    pub url: Url,
    pub history: Vec<Url>,
    pub history_index: usize,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub scale_factor: f32,
    pub viewport: PhysicalViewport,
}

impl BrowserRestoreState {
    pub fn normalized(mut self) -> Self {
        if self.history.is_empty() {
            self.history.push(self.url.clone());
            self.history_index = 0;
        } else {
            self.history_index = self.history_index.min(self.history.len() - 1);
            self.url = self.history[self.history_index].clone();
        }
        self.scale_factor = if self.scale_factor.is_finite() {
            self.scale_factor.max(0.01)
        } else {
            1.0
        };
        self.viewport = PhysicalViewport::new(self.viewport.width, self.viewport.height);
        if !self.scroll_x.is_finite() {
            self.scroll_x = 0.0;
        }
        if !self.scroll_y.is_finite() {
            self.scroll_y = 0.0;
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserBackend {
    /// The CEF browser host, presenting its frames as DMA-BUFs or shared memory.
    CefHost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendSelection {
    pub selected: BrowserBackend,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DevicePoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrowserMouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
    Other(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelUnit {
    Pixels,
    Lines,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BrowserModifiers {
    pub alt: bool,
    pub control: bool,
    pub shift: bool,
    pub meta: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKeyLocation {
    Standard,
    Left,
    Right,
    Numpad,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserInput {
    MouseMove {
        point: DevicePoint,
    },
    MouseLeave,
    MouseButton {
        state: ButtonState,
        button: BrowserMouseButton,
        point: DevicePoint,
    },
    Wheel {
        x: f64,
        y: f64,
        unit: WheelUnit,
        point: DevicePoint,
    },
    Touch {
        state: TouchState,
        id: i32,
        point: DevicePoint,
    },
    /// The person is dragging files over the page, or no longer is.
    DragFiles {
        at: Option<DevicePoint>,
    },
    /// The person dropped these files on the page.
    DropFiles {
        point: DevicePoint,
        paths: Vec<PathBuf>,
    },
    Key {
        state: ButtonState,
        key: String,
        physical_key: PhysicalKey,
        location: BrowserKeyLocation,
        modifiers: BrowserModifiers,
        repeat: bool,
        composing: bool,
    },
    Ime(ImeInput),
    Editing(EditingAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchState {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeInput {
    Opened,
    Preedit {
        text: String,
        selection: Option<Range<usize>>,
    },
    Commit(String),
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditingAction {
    Copy,
    Cut,
    Paste,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DelegateRequestId(pub u64);

impl DelegateRequestId {
    /// Clipboard replies outlive individual webviews and CEF host processes.
    pub(crate) fn clipboard() -> Self {
        static NEXT_CLIPBOARD_REQUEST: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_CLIPBOARD_REQUEST.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegateRequest {
    /// The page is pasting: the system clipboard, or the primary selection.
    ClipboardRead {
        id: DelegateRequestId,
        primary: bool,
    },
    /// The page's focused frame, just clicked or typed in, asks to read
    /// the clipboard with `navigator.clipboard`. The window asks the person
    /// whether `origin` may, and answers with `respond_clipboard`: the
    /// clipboard's text if they allow it, an error if not. `embedder`
    /// is the page's own origin when the frame is embedded from another.
    /// Only CEF asks.
    ClipboardPermission {
        id: DelegateRequestId,
        origin: String,
        embedder: Option<String>,
    },
    /// Text for the system clipboard, or the primary selection.
    ClipboardWrite {
        text: String,
        primary: bool,
    },
    ClipboardClear,
    /// The page opened a window. `window` is the one the browser has open
    /// for it, which a card shows; without one, a card opens `url` afresh.
    NewWindow {
        url: Option<Url>,
        /// The person asked for it behind the page they are on.
        background: bool,
        window: Option<super::PageWindow>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputMethodState {
    pub id: DelegateRequestId,
    pub text: String,
    pub insertion_point: Option<u32>,
    pub device_rect: (i32, i32, i32, i32),
    pub multiline: bool,
    pub allow_virtual_keyboard: bool,
    pub secure: bool,
}

/// What the person right-clicked in a page that left its context menu to
/// the browser. Only CEF reports one.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenu {
    /// The engine's name for it, which [`ContextMenuCommand`]s answer.
    pub id: u64,
    /// Where it was opened, in logical pixels of the window.
    pub at: (f32, f32),
    /// The strip's scroll the page was shown at as it was opened: see
    /// [`SurfacePlacement::scrolled_by`].
    pub scrolled_by: f32,
    pub link: Option<Url>,
    /// An image's address, when it was opened on one.
    pub image: Option<Url>,
    /// Text is selected where it was opened.
    pub selection: bool,
    /// It was opened in a field the person can type in.
    pub editable: bool,
    pub can_copy: bool,
    pub can_cut: bool,
    pub can_select_all: bool,
}

/// What a page's context menu asks of the page itself. The menu does the
/// rest, such as copying a link's address, without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuCommand {
    Copy,
    Cut,
    Paste,
    SelectAll,
    /// The menu closed without a choice the page does.
    Dismiss,
}

/// How a new document came to a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentArrival {
    Reload,
    /// An address the browser was given, as the address bar gives one.
    Typed,
    /// Back or forward, which may bring back a document from before.
    History,
    /// A link, a form, a page's script.
    Other,
}

/// A download of the pane's, unique within the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DownloadId(pub(super) u64);

#[cfg(test)]
impl DownloadId {
    pub(crate) fn fixture(id: u64) -> Self {
        Self(id)
    }
}

/// How a download of the person's pane is getting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadUpdate {
    /// The page started one from `url`, named `name` as the browser
    /// suggests. It waits for [`DownloadDecision`]. `unasked` is one the
    /// page started by itself, after another, which the person is asked
    /// about first.
    Started {
        name: String,
        url: String,
        total: Option<u64>,
        unasked: bool,
    },
    Progress {
        received: u64,
        total: Option<u64>,
    },
    /// It stopped part way, for `reason`, and may go on, by itself or when
    /// resumed.
    Interrupted {
        reason: String,
    },
    /// The whole file, `bytes` long, is at `path`.
    Finished {
        path: PathBuf,
        bytes: u64,
    },
    /// It stopped and left no file. `reason` is for the person.
    Failed {
        reason: String,
    },
    /// The page started one named `name` with too many under way, which
    /// never began.
    Refused {
        name: String,
    },
    /// A `"Try again"` retry for a failed download was accepted by a live
    /// person browser pane and will start under a new [`DownloadId`].
    RetryStarted,
    /// A `"Try again"` retry for a failed download could not start because no
    /// live person browser pane was open when the engine handled it.
    RetryUnavailable,
}

impl DownloadUpdate {
    /// Whether it begins or ends a download, which the UI must hear of
    /// however many events wait: its row would otherwise stay forever.
    pub(crate) fn is_edge(&self) -> bool {
        matches!(
            self,
            Self::Started { .. }
                | Self::Finished { .. }
                | Self::Failed { .. }
                | Self::RetryStarted
                | Self::RetryUnavailable
        )
    }
}

/// Where a started download goes, or that it stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadDecision {
    /// Into `path`, in a private directory made for it.
    Accept(PathBuf),
    /// Go on with one interrupted.
    Resume,
    Cancel,
}

/// How an agent pane's host-side PDF fetch is getting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfFetchUpdate {
    Progress { received: u64, total: Option<u64> },
    Finished { path: PathBuf, bytes: u64 },
    TooLarge,
    Failed { reason: String },
}

impl PdfFetchUpdate {
    /// Whether this ends the fetch, which the UI must hear of so the viewer
    /// doesn't stay loading forever.
    pub(crate) fn is_edge(&self) -> bool {
        !matches!(self, Self::Progress { .. })
    }
}

#[derive(Debug, Clone)]
pub enum BrowserEvent {
    Ready {
        backend: BackendSelection,
    },
    UrlChanged(Url),
    HistoryChanged {
        entries: Vec<Url>,
        current: usize,
    },
    TitleChanged(Option<String>),
    /// Match `current` of `total`, counted from one, is selected in the page;
    /// none is while `current` is zero.
    Found {
        current: u32,
        total: u32,
    },
    /// The page shows at this percentage of its own size.
    Zoomed(u32),
    /// The page's main frame was scrolled to `x`, `y` CSS pixels, said once
    /// the scrolling pauses, or a new page started at its top. Only CEF
    /// says so.
    ScrollChanged {
        x: f64,
        y: f64,
    },
    LoadStateChanged(String),
    /// The main frame began loading a new document, which ends the scripts
    /// of the one before it. Only CEF says so.
    DocumentStarted {
        arrival: DocumentArrival,
        /// The person let its server's certificate stand unverified.
        unverified: bool,
    },
    /// Whether the page can't load more until it is reloaded, as the person
    /// went to another server on this computer since: see
    /// [`cagents_browser::protocol::Event::CutOff`].
    CutOff(bool),
    FocusChanged(bool),
    InputMethod(Option<InputMethodState>),
    /// The pointer's shape over the page changed.
    CursorChanged(cosmic::iced::mouse::Interaction),
    /// The person right-clicked the page, which left the menu to the
    /// browser. It waits for a [`ContextMenuCommand`].
    ContextMenu(ContextMenu),
    /// The page waits on this dialog, or on none any more. It is answered
    /// with [`super::BrowserHandle::answer_dialog`].
    Dialog(Option<cagents_browser::protocol::Dialog>),
    /// What the menu of this id was opened over is gone.
    ContextMenuGone(u64),
    Delegate(DelegateRequest),
    LifecycleChanged(BrowserLifecycle),
    ClosedByContent,
    /// The page loaded is one the browser host cannot show inline (an agent's
    /// PDF).
    Unrenderable(super::UnrenderableDocument),
    /// The person asked an agent's page to go to, or open a window at, an
    /// address of `scheme` it may not; empty when the address has none.
    Refused {
        scheme: String,
        popup: bool,
    },
    /// Whether an agent's DevTools connection is on the page now.
    AgentConnected(bool),
    /// The engine's profile asks for the person to be offered an import of
    /// their sign-ins from another browser. Only CEF, whose profile keeps
    /// them, asks; it does once per profile, and again when its keyring is
    /// lost. Answer with [`super::BrowserHandle::import_offered`].
    OfferImport(super::ImportOffer),
    /// The browser runs its pages outside Chromium's sandbox, for this
    /// reason, and the person hasn't been told. Only CEF says so.
    Unsandboxed(cagents_browser::protocol::Unsandboxed),
    /// The browser's profile stores cookies without the system keyring
    /// (`basic`) and the person hasn't been told yet. Only CEF says so, and
    /// never for agents' in-memory profiles.
    CookiesWithoutKeyring,
    /// Progress or outcome of an agent pane's host-side PDF fetch. Only CEF
    /// has them.
    PdfFetch {
        job: u64,
        update: PdfFetchUpdate,
    },
    Error(BrowserError),
    Crashed {
        reason: String,
        backtrace: Option<String>,
    },
    /// The browser never served this window. `reason` says why and what the
    /// person can do, in sentences.
    Unreached {
        reason: String,
    },
    /// The browser served this window and then stopped responding, so its page is
    /// lost. `reason` says so and what the person can do, in sentences.
    Hung {
        reason: String,
    },
    /// Whether the page waits for another version of cagents to let go of the
    /// browser, which only windows of one version share.
    Waiting(bool),
    /// The pane has no page open here, and opens the one its window last said
    /// to follow: see
    /// [`BrowserHandle::follow_page`](super::BrowserHandle::follow_page).
    Followed,
    /// Whether the page, an agent's, is in another window: it runs in one at a
    /// time.
    Elsewhere(bool),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserError {
    #[error("{0}")]
    Capability(crate::capability::BrowserUnavailable),
    #[error("browser command queue is full")]
    CommandQueueFull,
    #[error("browser thread has stopped")]
    ThreadStopped,
    #[error("invalid URL: {0}")]
    InvalidUrl(SanitizedLocation),
    #[error("Wayland subsurface fallback unavailable: {0}")]
    Wayland(String),
    #[error("the browser host failed: {0}")]
    Host(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_url_errors_can_only_format_a_sanitized_location() {
        let url =
            Url::parse("https://alice:password@example.test/private?oauth=secret#access-token")
                .unwrap();
        let error = BrowserError::InvalidUrl(SanitizedLocation::from(&url)).to_string();

        assert_eq!(error, "invalid URL: https://example.test/private");
        assert!(!error.contains("alice"));
        assert!(!error.contains("password"));
        assert!(!error.contains("oauth"));
        assert!(!error.contains("secret"));
        assert!(!error.contains("access-token"));
    }

    #[test]
    fn fractional_scale_maps_physical_buffer_to_logical_destination() {
        let placement = SurfacePlacement::unclipped(PhysicalViewport::new(150, 75), 1.5);
        assert_eq!(
            (placement.logical_width, placement.logical_height),
            (100, 50)
        );
        assert_eq!((placement.source_width, placement.source_height), (150, 75));
        assert_eq!((placement.source_x, placement.source_y), (0, 0));
    }

    #[test]
    fn a_degenerate_scale_factor_still_yields_a_committable_destination() {
        for scale in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let placement = SurfacePlacement::unclipped(PhysicalViewport::MIN, scale);
            assert!(placement.logical_width >= 1 && placement.logical_height >= 1);
        }
    }
}
