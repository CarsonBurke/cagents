#[cfg(any(feature = "host", feature = "ui"))]
pub mod holder;
pub mod ipc;
#[cfg(any(feature = "host", feature = "ui"))]
pub mod recovery;

/// Shared connection deadlines and handshake checks for terminal clients.
#[doc(hidden)]
pub mod client_session {
    pub use super::ipc::client_session::{
        DeadlineReader, DeadlineWriter, Greeting, HandshakeError, ReplyError, connect_until,
        validate_handshake,
    };
}
pub mod running;
mod search;
mod snapshot;
pub use search::SearchMatch;
mod startup;
mod theme;
mod types;
pub mod typing;
pub use theme::{
    ENHANCED_TEXT_CONTRAST, FAINT_ALPHA, LegibleInk, MINIMUM_TEXT_CONTRAST, PaneColors,
    TerminalMinimumContrast, TerminalPalette, TerminalTheme, ThemeColor,
};

/// Raw PTY bytes retained per terminal transcript. Full-screen apps repaint
/// constantly, so an unbounded log turns one animated pane into endless writes.
pub const DEFAULT_TRANSCRIPT_MAX_BYTES: u64 = 1 << 20;

/// Where this installation records a terminal’s output.
pub fn transcript_path(id: crate::model::TerminalId) -> Option<std::path::PathBuf> {
    crate::instance::project_dirs().map(|dirs| {
        dirs.data_dir()
            .join("transcripts")
            .join(format!("{id}.log"))
    })
}

/// Whether a terminal that runs `recipe` may record its output. A provider's
/// sign-in and GitHub's may not, as their screens can carry an authorization
/// code, nor may a clone, whose Git can show what was typed when it asked for
/// a name.
#[cfg(any(feature = "host", feature = "ui"))]
pub fn records_output(recipe: &crate::model::LaunchRecipe) -> bool {
    !crate::account::login::is_sign_in(recipe)
        && !crate::github_sign_in::signs_in(recipe)
        && crate::clone_recipe::folder(recipe).is_none()
}

/// Heads a transcript whose older output made room for newer. Pruning allows
/// room for this marker in addition to the PTY bytes.
#[cfg(any(feature = "host", feature = "ui"))]
pub const TRANSCRIPT_TRUNCATED_MARKER: &[u8] =
    b"[cagents no longer keeps the output before this]\r\n";

/// The holder may take this long to report a newly spawned process. Keep the
/// CLI reply and window attachment waits longer than this bound.
pub const SPAWN_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub use ipc::TerminalSpawnOptions;

pub use snapshot::{
    CellSnapshot, CellStyle, CellText, CursorShape, CursorSnapshot, HyperlinkSpan, RenderSnapshot,
    Rgb, RowSnapshot, ScrollSnapshot, Underline,
};
pub(crate) use startup::LAUNCHED_DAEMON_TIMEOUT;
pub use startup::{
    HostedTerminalStartError, ReadyDaemon, connect_ready_daemon, connect_ready_daemon_for,
    ensure_daemon_ready, ensure_daemon_ready_for, ensure_daemon_ready_on, past_update,
    start_daemon,
};
pub use startup::{
    allow_restore_start, connect_ready_daemon_at, connect_ready_daemon_for_explicit_action,
    connect_ready_daemon_for_explicit_action_at, connect_ready_daemon_for_restore_at,
    existing_daemon_socket_path,
};
pub use types::{
    KeyAction, KeyInput, KeyModifiers, KeypadKey, ModifierKey, MouseAction, MouseButton,
    MouseInput, PasteOrigin, ProgramClipboard, TerminalConfig, TerminalEvent, TerminalKey,
    TerminalSendError, TerminalSize, TerminalWake,
};
