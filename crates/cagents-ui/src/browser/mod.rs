//! Browser cards embedded in libcosmic on Wayland.
//!
//! Every card registers with one engine thread that all cards share; see
//! [`engine`]. Servo serves them by default; see [`servo`].
//! `CAGENTS_BROWSER_ENGINE=cef` instead serves every card from the CEF
//! browser host, a separate process; see [`cef`]. Either way the iced widget
//! supplies input, IME, visibility, and logical geometry, and the engine
//! presents the page on the card's own child `wl_surface`: the widget does not
//! import or draw browser pixels.

mod cef;
mod content;
mod download;
mod engine;
mod fallback;
mod file;
mod handle;
mod history;
mod import;
mod input;
mod lifecycle;
mod servo;
mod types;
mod widget;

pub use content::{UnrenderableDocument, is_pdf_type};
#[cfg(test)]
pub(crate) use download::tests::fetch_preview_fixture;
pub use download::{FetchFailure, FetchMode, FetchProgress, fetch_document};
pub use engine::ProcessShutdown;
pub use fallback::{CapabilityProbe, RawWaylandSubsurfaceFactory, WaylandSubsurfaceFactory};
pub use file::{Placement, ReceivedFile, Reserved, display_name, save_into};
pub use handle::BrowserHandle;
pub use import::{ImportOffer, ImportReport, ImportRequest};
pub(crate) use types::InitialCookieSite;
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

/// Why an agent's pane doesn't load under an engine without profiles,
/// such as Servo, which is also integrated.
pub const AGENT_ENGINE_NEEDED: &str = "This browser engine can't open agents' pages";

/// How CEF browser frames are currently drawn, if the CEF host has reported it,
/// for Settings → About diagnostics (#8090).
pub(crate) fn frame_mode_diagnostic() -> Option<String> {
    cef::frame_mode_diagnostic()
}

/// Whether this process's engine runs each agent's pages in a profile of its
/// own. Servo has one profile for every page, so it opens no agent's pane.
pub fn separates_profiles() -> bool {
    #[cfg(test)]
    if let Some(separates) = SEPARATE_PROFILES.with(std::cell::Cell::get) {
        return separates;
    }
    cef::selected()
}

/// Whether imported sign-ins persist in the person's profile, which says
/// when to offer an import ([`BrowserEvent::OfferImport`]), as CEF's does.
/// Servo's last the application session.
pub fn imports_persist() -> bool {
    #[cfg(test)]
    if let Some(persist) = IMPORTS_PERSIST.with(std::cell::Cell::get) {
        return persist;
    }
    cef::selected()
}

#[cfg(test)]
thread_local! {
    static IMPORTS_PERSIST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Answers [`imports_persist`] on this thread as CEF (`true`) or Servo
/// (`false`) would, or as the selected engine does again (`None`).
#[cfg(test)]
pub(crate) fn assume_imports_persist(persist: Option<bool>) {
    IMPORTS_PERSIST.with(|cell| cell.set(persist));
}

#[cfg(test)]
thread_local! {
    static SEPARATE_PROFILES: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Answers [`separates_profiles`] on this thread as CEF (`true`) or Servo
/// (`false`) would, or as the selected engine does again (`None`).
#[cfg(test)]
pub(crate) fn assume_profiles_separate(separates: Option<bool>) {
    SEPARATE_PROFILES.with(|cell| cell.set(separates));
}
