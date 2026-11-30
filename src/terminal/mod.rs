#[cfg(feature = "host")]
pub mod holder;
mod hosted;
pub mod ipc;
#[cfg(feature = "host")]
mod reactor;
mod search;
#[cfg(feature = "host")]
mod service_init;
mod snapshot;
pub use search::SearchMatch;
#[cfg(feature = "ui")]
mod surface;
mod theme;
mod types;
pub use theme::{TerminalPalette, TerminalTheme, ThemeColor};
#[cfg(feature = "ui")]
mod widget;
#[cfg(feature = "ui")]
pub use widget::SnapshotPreview;
#[cfg(feature = "ui")]
pub use widget::{drop_faces_without_advances, monospace_font};
#[cfg(feature = "host")]
mod worker;

/// Raw PTY bytes retained per terminal transcript. Full-screen apps repaint
/// constantly, so an unbounded log turns one animated pane into endless writes.
pub const DEFAULT_TRANSCRIPT_MAX_BYTES: u64 = 1 << 20;

/// Appended once when a writer drops output at the cap. Pruning allows room
/// for this marker in addition to the PTY bytes.
#[cfg(any(feature = "host", feature = "ui"))]
pub const TRANSCRIPT_TRUNCATED_MARKER: &[u8] =
    b"\n[cagents transcript truncated: size cap reached]\n";

/// The holder may take this long to report a newly spawned process. Keep the
/// CLI reply and window attachment waits longer than this bound.
pub const SPAWN_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub use ipc::TerminalSpawnOptions;

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub use hosted::RetainedPresentationFixture;
pub use hosted::{
    HostedTerminalHandle, HostedTerminalStartError, ReadyDaemon, connect_ready_daemon,
    connect_ready_daemon_for, ensure_daemon_ready, ensure_daemon_ready_for,
};
pub use hosted::{connect_ready_daemon_for_explicit_action, existing_daemon_socket_path};
pub use snapshot::{
    CellSnapshot, CellStyle, CellText, CursorShape, CursorSnapshot, HyperlinkSpan, RenderSnapshot,
    Rgb, RowSnapshot, ScrollSnapshot, Underline,
};
#[cfg(feature = "ui")]
pub use surface::TerminalSurface;
pub use types::{
    KeyAction, KeyInput, KeyModifiers, MouseAction, MouseButton, MouseInput, PasteOrigin,
    TerminalConfig, TerminalEvent, TerminalKey, TerminalSendError, TerminalSize, TerminalWake,
};
#[cfg(feature = "ui")]
pub use widget::ReviewInputBarrier;
#[cfg(feature = "ui")]
pub use widget::{CellMetrics, TerminalWidget};
#[cfg(feature = "host")]
pub use worker::ParkedTerminalPromotion;
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub use worker::RenderStreamFixture;
#[cfg(feature = "host")]
pub use worker::TerminalHandle;
#[cfg(feature = "host")]
pub use worker::TerminalRetirement;
#[cfg(feature = "host")]
pub use worker::TerminalStartError;
#[cfg(feature = "host")]
pub use worker::UpgradeSnapshot;
#[cfg(feature = "host")]
pub use worker::WeakTerminalHandle;
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub use worker::flush_archived_notices;
#[cfg(all(feature = "host", target_os = "macos"))]
pub use worker::holder::protects_replay as holder_protects_replay;
#[cfg(feature = "host")]
pub use worker::holder::{inspect as inspect_holder, inspect_current as inspect_current_holder};
