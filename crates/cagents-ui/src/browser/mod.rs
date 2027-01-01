//! Browser cards embedded in libcosmic on Wayland.
//!
//! Every card registers with one engine thread that all cards share; see
//! [`engine`]. The CEF browser host, a separate process, serves them; see
//! [`cef`]. The iced widget supplies input, IME, visibility, and logical
//! geometry, and the engine presents the page on the card's own child
//! `wl_surface`: the widget does not import or draw browser pixels.

mod cef;
mod content;
mod corners;
mod downloads;
mod engine;
mod file;
mod handle;
mod history;
mod import;
mod input;
mod lifecycle;
mod subsurface;
mod types;
mod widget;

pub(crate) use cef::HOST_VERSION_MISMATCH;
#[cfg(test)]
pub(crate) use cef::HostedPage;
pub use cef::PageWindow;
pub use content::{UnrenderableDocument, is_pdf_type};
pub use corners::{CornerStyle, PageCorners};
pub use downloads::BrowserDownloadsHandle;
pub use engine::ProcessShutdown;
pub use file::{Placement, ReceivedFile, Reserved, display_name, save_into};
pub use handle::BrowserHandle;
#[cfg(test)]
pub(crate) use handle::Command;
pub use import::{ImportOffer, ImportReport, ImportRequest};
pub use subsurface::{CapabilityProbe, RawWaylandSubsurfaceFactory, WaylandSubsurfaceFactory};
pub use types::{
    BackendSelection, BrowserBackend, BrowserError, BrowserEvent, BrowserInput, BrowserKeyLocation,
    BrowserLifecycle, BrowserModifiers, BrowserMouseButton, BrowserRestoreState, ButtonState,
    ContextMenu, ContextMenuCommand, DelegateRequest, DelegateRequestId, DevicePoint,
    DocumentArrival, DownloadDecision, DownloadId, DownloadUpdate, EditingAction, ImeInput,
    InputMethodState, PdfFetchUpdate, PhysicalViewport, SurfacePlacement, TouchState, WheelUnit,
};
pub use widget::BrowserWidget;

/// The profile an agent's pane runs in, apart from the person's.
pub use cagents_browser::agent::Profile;

/// An agent's pane, as the engine opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPane {
    /// The agent's profile, apart from the person's.
    pub profile: Profile,
    /// Which pane of the model it is, as the daemon names it to the agent.
    pub browser: crate::model::BrowserId,
    /// Whether the agent controls it now, rather than the person.
    pub driven: bool,
}

/// How CEF browser frames are currently drawn, if the CEF host has reported it,
/// for Settings → About diagnostics (#8090).
pub(crate) fn frame_mode_diagnostic() -> Option<String> {
    cef::frame_mode_diagnostic()
}
