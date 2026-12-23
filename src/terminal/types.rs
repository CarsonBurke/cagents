use serde::{Deserialize, Serialize};
use thiserror::Error;

const DEFAULT_COMMAND_CAPACITY: usize = 256;
const DEFAULT_PTY_CAPACITY: usize = 64;
const DEFAULT_TRANSCRIPT_CAPACITY: usize = 64;
use super::{
    DEFAULT_TRANSCRIPT_MAX_BYTES,
    theme::{TerminalMinimumContrast, TerminalTheme},
};

#[derive(Clone, Debug)]
pub struct TerminalConfig {
    pub columns: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    /// Ghostty history page budget in bytes, allocated lazily.
    pub max_scrollback_bytes: usize,
    pub initially_visible: bool,
    pub theme: TerminalTheme,
    pub minimum_contrast: TerminalMinimumContrast,
    pub command_capacity: usize,
    pub pty_capacity: usize,
    pub transcript_capacity: usize,
    /// Cap on PTY bytes per transcript, including output already on disk.
    /// When output crosses the cap, the writer appends a truncation marker.
    pub transcript_max_bytes: u64,
    /// Exact native execution environment for a host-owned CLI replacement.
    /// Never serialized with the terminal's durable launch recipe.
    pub execution_environment: Option<super::ipc::ChatExecutionEnvironment>,
    /// Daemon-issued identity for child-agent tools, never a durable recipe.
    pub agent_authority: crate::agent_execution::Authority,
    /// Exact launching daemon, while its thin console waits for startup.
    /// This transient proof is not part of the durable terminal recipe.
    pub console_startup_owner: Option<crate::model::HostSessionProof>,
    /// Take over the terminal a previous daemon left to its holder, which
    /// waits on this socket, instead of starting the session's launch.
    pub adoption: Option<std::path::PathBuf>,
    #[cfg(feature = "host")]
    pub holder_recovery: Option<super::holder::Recovery>,
    /// The directory the daemon admitted for a managed provider launch.
    #[cfg(feature = "host")]
    pub launch_directory: Option<std::sync::Arc<std::fs::File>>,
}

impl TerminalConfig {
    pub const DEFAULT_SCROLLBACK_BYTES: usize = 16 * 1024 * 1024;
    pub const MAX_SCROLLBACK_BYTES: usize = 1024 * 1024 * 1024;
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            columns: 80,
            rows: 24,
            cell_width_px: 9,
            cell_height_px: 18,
            max_scrollback_bytes: Self::DEFAULT_SCROLLBACK_BYTES,
            initially_visible: true,
            theme: TerminalTheme::default(),
            minimum_contrast: TerminalMinimumContrast::default(),
            command_capacity: DEFAULT_COMMAND_CAPACITY,
            pty_capacity: DEFAULT_PTY_CAPACITY,
            transcript_capacity: DEFAULT_TRANSCRIPT_CAPACITY,
            transcript_max_bytes: DEFAULT_TRANSCRIPT_MAX_BYTES,
            execution_environment: None,
            agent_authority: Default::default(),
            console_startup_owner: None,
            adoption: None,
            #[cfg(feature = "host")]
            holder_recovery: None,
            #[cfg(feature = "host")]
            launch_directory: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalWake {
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    TitleChanged(String),
    ResumeHintChanged(Option<String>),
    Bell,
    Exited {
        exit_code: u32,
        signal: Option<String>,
        /// The PTY owner successfully requested this root's observed SIGKILL.
        intentional: bool,
    },
    Error {
        operation: &'static str,
        message: String,
    },
    /// A locally correlated daemon admission refusal; the command had no
    /// effects and this attachment remains live. Never inferred from wire text.
    InputRejected {
        operation: &'static str,
        message: String,
    },
    /// A recoverable condition reported by the input owner. Earlier input may
    /// already have effects; this neither promises rejection nor requests replay.
    InputNotice {
        operation: &'static str,
        message: String,
    },
    AgentActivityChanged(Option<crate::agent::Activity>),
    /// The PTY has drained and the final grid is published. Unlike `Exited`,
    /// this confirms that descendants no longer own the terminal.
    Completed {
        exit_code: u32,
        signal: Option<String>,
        intentional: bool,
    },
    /// Worker cleanup finished after the exact holder and root exited
    /// without a reported wait status. The wire carries the existing notice.
    #[cfg(feature = "host")]
    CompletedWithoutStatus,
    ConversationTitleChanged(String),
    WorkingDirectoryChanged(std::path::PathBuf),
    ClipboardText {
        request: uuid::Uuid,
        result: Result<String, String>,
    },
    SearchResults {
        /// Daemon client that owns the response; omitted on the client wire.
        owner: Option<u64>,
        request: u64,
        query: String,
        matches: Vec<super::SearchMatch>,
        truncated: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyModifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
    pub super_key: bool,
    pub caps_lock: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyAction {
    Press,
    Release,
    Repeat,
    /// A synthetic keystroke with no separate release command.
    Tap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalKey {
    Unidentified,
    Character(char),
    Backspace,
    Enter,
    Tab,
    Escape,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Function(u8),
    /// A key of the numeric keypad, which the child can tell from the main
    /// block's: by its codes under the kitty protocol, and in application
    /// keypad mode.
    Keypad(KeypadKey),
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    SuperLeft,
    SuperRight,
    CapsLock,
    NumLock,
    ScrollLock,
    PrintScreen,
    Pause,
    ContextMenu,
    Help,
}

impl TerminalKey {
    /// Whether the key only changes what others do, and so types nothing.
    pub const fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::ShiftLeft
                | Self::ShiftRight
                | Self::ControlLeft
                | Self::ControlRight
                | Self::AltLeft
                | Self::AltRight
                | Self::SuperLeft
                | Self::SuperRight
                | Self::CapsLock
                | Self::NumLock
                | Self::ScrollLock
        )
    }

    /// The key as a daemon from before
    /// [`KEYPAD_AND_MODIFIER_KEYS`](super::ipc::KEYPAD_AND_MODIFIER_KEYS)
    /// was sent it: a keypad key as the main block's, and the rest unnamed.
    const fn before_keypad_and_modifiers(self) -> Self {
        match self {
            Self::Keypad(key) => key.main_block(),
            Self::PrintScreen | Self::Pause | Self::ContextMenu | Self::Help => Self::Unidentified,
            key if key.is_modifier() => Self::Unidentified,
            key => key,
        }
    }
}

/// What a numeric keypad key does, as Num Lock and Shift have it: `7` or
/// `Home` for the same key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeypadKey {
    Digit(u8),
    Decimal,
    Separator,
    Divide,
    Multiply,
    Subtract,
    Add,
    Enter,
    Equal,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    /// The middle key without Num Lock.
    Begin,
}

impl KeypadKey {
    /// The main block's key that does the same.
    pub const fn main_block(self) -> TerminalKey {
        match self {
            Self::Digit(digit @ 0..=9) => TerminalKey::Character((b'0' + digit) as char),
            Self::Digit(_) | Self::Begin => TerminalKey::Unidentified,
            Self::Decimal => TerminalKey::Character('.'),
            Self::Separator => TerminalKey::Character(','),
            Self::Divide => TerminalKey::Character('/'),
            Self::Multiply => TerminalKey::Character('*'),
            Self::Subtract => TerminalKey::Character('-'),
            Self::Add => TerminalKey::Character('+'),
            Self::Enter => TerminalKey::Enter,
            Self::Equal => TerminalKey::Character('='),
            Self::Insert => TerminalKey::Insert,
            Self::Delete => TerminalKey::Delete,
            Self::Home => TerminalKey::Home,
            Self::End => TerminalKey::End,
            Self::PageUp => TerminalKey::PageUp,
            Self::PageDown => TerminalKey::PageDown,
            Self::ArrowUp => TerminalKey::ArrowUp,
            Self::ArrowDown => TerminalKey::ArrowDown,
            Self::ArrowLeft => TerminalKey::ArrowLeft,
            Self::ArrowRight => TerminalKey::ArrowRight,
        }
    }
}

/// Encodes a key for its peer: one a later protocol added goes to a daemon
/// from before it as the key it was sent as then.
fn peer_key<S: serde::Serializer>(key: &TerminalKey, serializer: S) -> Result<S::Ok, S::Error> {
    if super::ipc::encoding_before(super::ipc::KEYPAD_AND_MODIFIER_KEYS) {
        key.before_keypad_and_modifiers().serialize(serializer)
    } else {
        key.serialize(serializer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyInput {
    pub action: KeyAction,
    #[serde(serialize_with = "peer_key")]
    pub key: TerminalKey,
    pub modifiers: KeyModifiers,
    /// What the key types without Ctrl: `c` for Ctrl+C, never the ETX Ctrl
    /// makes of it, which the encoder derives from the key and modifiers.
    pub text: Option<String>,
    pub unshifted_codepoint: Option<char>,
}

/// Where pasted text came from, which decides how much of it may act as keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasteOrigin {
    /// The reader pasted it, from the clipboard or the primary selection. A
    /// line break in it enters the line, as it does in every terminal.
    Clipboard,
    /// A drag dropped it. The reader aimed at a pane, not at a command line,
    /// and a drag source chooses its own text - a web page can make it
    /// anything - so a drop never enters a line or presses a key of its own.
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
    WheelUp,
    WheelDown,
    Other(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MouseInput {
    pub action: MouseAction,
    pub button: Option<MouseButton>,
    pub modifiers: KeyModifiers,
    pub x: f32,
    pub y: f32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub cell_width: u32,
    pub cell_height: u32,
    pub any_button_pressed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum TerminalSendError {
    #[error("terminal command queue is full")]
    Full,
    #[error("terminal worker has closed")]
    Closed,
    /// Text larger than the daemon takes as one paste, refused before it is
    /// sent: a request that large would not fit in a frame, and losing the
    /// connection over it would lose the paste without a word.
    #[error(
        "cannot paste {0} bytes into a terminal at once; the limit is {limit} bytes",
        limit = super::ipc::MAX_INPUT_BYTES
    )]
    PasteTooLarge(usize),
}
