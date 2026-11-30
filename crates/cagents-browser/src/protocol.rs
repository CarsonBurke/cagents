//! Messages between the UI and the browser host.
//!
//! Each message is one JSON document in one `SOCK_SEQPACKET` datagram, with
//! the file descriptors it carries attached as `SCM_RIGHTS`. [`Event::Buffer`]
//! carries one per plane, in plane order. Text too long for a message travels
//! in a sealed memfd, with the field that would hold it left empty: an
//! address longer than [`MAX_URL`] in [`Request::Open`] and
//! [`Request::Navigate`], and clipboard text or chosen paths longer than
//! [`MAX_INLINE_TEXT`] in [`Event::ClipboardWrite`], [`Request::Paste`] and
//! [`Request::FilesChosen`].
//!
//! Panes are named by the UI and never reused within a host's life, so a
//! message about a pane that has closed is recognizably stale. Buffers are
//! named by pane, pool generation and index: the host replaces a pane's pool
//! when the frame size outgrows it or the pane is hidden, and the UI keeps a
//! retired pool's buffers only until the compositor releases them.

use serde::{Deserialize, Serialize};

/// Bumped with every incompatible change. The UI and host are built together,
/// so a mismatch means a stale executable, which the UI refuses.
pub const PROTOCOL_VERSION: u32 = 3;

/// The environment variable naming the host's end of the socket pair, as a
/// file descriptor number the host inherits.
pub const SOCKET_ENV: &str = "CAGENTS_BROWSER_SOCKET";

/// The largest message either side sends or accepts.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// The longest address a message carries. A page can make its address
/// megabytes long, with a `data:` URL or `history.pushState`; a longer one is
/// cut short, so the address bar still shows how it starts.
pub const MAX_URL: usize = 16 * 1024;

/// The longest address a request carries in an attached memfd: Chromium's
/// own limit, beyond which it opens nothing.
pub const MAX_ATTACHED_URL: usize = 2 * 1024 * 1024;

/// The longest title, reason or message a message carries.
pub const MAX_TEXT: usize = 2 * 1024;

/// The most bytes of addresses, as JSON, an [`Event::History`] carries. The
/// entries farthest from the current one are left out first.
pub const MAX_HISTORY: usize = 40 * 1024;

/// The longest DOM key or code name a [`Request::Key`] carries.
pub const MAX_KEY_NAME: usize = 64;

/// The most text one [`Request::Ime`] carries: room for it to fit one
/// message even when every character is escaped six bytes long.
pub const MAX_IME_TEXT: usize = 8 * 1024;

/// The most clipboard text, or bytes of chosen paths, a message carries
/// itself; more goes in an attached memfd.
pub const MAX_INLINE_TEXT: usize = 8 * 1024;

/// The most clipboard text either side passes on, in an attached memfd.
pub const MAX_CLIPBOARD_TEXT: usize = 32 * 1024 * 1024;

/// The most bytes of chosen paths, NUL-separated, in an attached memfd.
pub const MAX_ATTACHED_PATHS: usize = 4 * 1024 * 1024;

/// The most bytes of file types, as JSON, a file dialog filters by.
pub const MAX_ACCEPT: usize = 32 * 1024;

/// The longest path a file dialog suggests.
pub const MAX_PATH: usize = 4096;

/// The most descriptors one message carries: one per DMA-BUF plane.
pub const MAX_FDS: usize = 4;

/// DRM fourcc codes for the formats frames use. CEF paints BGRA in memory
/// order, which DRM calls ARGB8888 (little-endian, alpha in the high byte).
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PaneId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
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

/// What a page's file dialog chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileDialogMode {
    /// One existing file.
    Open,
    /// Any number of existing files.
    OpenMultiple,
    /// A folder, such as for `<input webkitdirectory>`.
    Folder,
    /// Where to save a file, which need not exist.
    Save,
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
    Hello {
        protocol: u32,
        display: Display,
    },
    /// Opens a browser for a pane at `url`, `size` physical pixels at
    /// `scale` physical pixels per CSS pixel.
    Open {
        pane: PaneId,
        url: String,
        size: Size,
        scale: f32,
        hidden: bool,
        focused: bool,
    },
    Navigate {
        pane: PaneId,
        url: String,
    },
    Back {
        pane: PaneId,
    },
    Forward {
        pane: PaneId,
    },
    Reload {
        pane: PaneId,
    },
    Stop {
        pane: PaneId,
    },
    Resize {
        pane: PaneId,
        size: Size,
        scale: f32,
    },
    /// A hidden pane paints nothing and gives up its buffers.
    SetHidden {
        pane: PaneId,
        hidden: bool,
    },
    SetFocus {
        pane: PaneId,
        focused: bool,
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
    /// The system clipboard's text, answering [`Event::ClipboardRead`];
    /// `None` when it holds none. Empty with a memfd attached when longer
    /// than [`MAX_INLINE_TEXT`].
    Paste {
        pane: PaneId,
        id: u64,
        text: Option<String>,
    },
    /// The paths chosen in a file dialog, answering [`Event::FileDialog`];
    /// `None` when it was cancelled. Empty with a memfd of NUL-separated
    /// paths attached when they take more than [`MAX_INLINE_TEXT`].
    FilesChosen {
        pane: PaneId,
        id: u64,
        paths: Option<Vec<String>>,
    },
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
    },
    /// One buffer of a pane's pool, with a descriptor per plane attached. The
    /// pool's buffers all precede its first [`Event::Frame`].
    Buffer {
        pane: PaneId,
        pool: u32,
        index: u32,
        size: Size,
        fourcc: u32,
        modifier: u64,
        planes: Vec<Plane>,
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
    Title {
        pane: PaneId,
        title: Option<String>,
    },
    Loading {
        pane: PaneId,
        loading: bool,
    },
    History {
        pane: PaneId,
        entries: Vec<String>,
        current: usize,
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
    /// The page copied or cut text, for the system clipboard. Empty with a
    /// memfd attached when longer than [`MAX_INLINE_TEXT`].
    ClipboardWrite {
        pane: PaneId,
        text: String,
    },
    /// The page is pasting: the UI answers with [`Request::Paste`].
    ClipboardRead {
        pane: PaneId,
        id: u64,
    },
    /// The page asked to choose files. `accept` holds the MIME types, such as
    /// `image/*`, and extensions, such as `.png`, it takes; none means any.
    /// The UI answers with [`Request::FilesChosen`].
    FileDialog {
        pane: PaneId,
        id: u64,
        mode: FileDialogMode,
        default_path: Option<String>,
        accept: Vec<String>,
    },
    /// The page asked to open a window, which the host did not open.
    Popup {
        pane: PaneId,
        url: Option<String>,
    },
    /// The pane can't go on: its page's process ended, or its frames can't
    /// be shown. `reason` is for the person using the app.
    Terminated {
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

/// Clips each entry to [`MAX_URL`] and leaves out the entries farthest from
/// `current` until the rest fit [`MAX_HISTORY`], keeping `current` on the
/// same entry.
fn bound_history(entries: &mut Vec<String>, current: &mut usize) {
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
            entries.remove(0)
        } else {
            entries.pop().unwrap_or_default()
        };
        total -= encoded(&left_out);
    }
}

impl Request {
    /// The request with its text cut to fit one message.
    pub fn bounded(mut self) -> Self {
        match &mut self {
            Self::Open { url, .. } | Self::Navigate { url, .. } => clip(url, MAX_URL),
            Self::Key { key, code, .. } => {
                // DOM key and code names are short; anything longer is no
                // key the host knows.
                clip(key, MAX_KEY_NAME);
                clip(code, MAX_KEY_NAME);
            }
            Self::Ime {
                ime: Ime::Preedit { text, .. } | Ime::Commit { text },
                ..
            } => clip(text, MAX_IME_TEXT),
            // Longer text travels attached; cutting it would change it.
            Self::Paste {
                text: Some(text), ..
            } if text.len() > MAX_INLINE_TEXT => text.clear(),
            Self::FilesChosen {
                paths: Some(paths), ..
            } if paths.iter().map(String::len).sum::<usize>() > MAX_INLINE_TEXT => paths.clear(),
            _ => {}
        }
        self
    }
}

impl Event {
    /// The event with its text cut to fit one message.
    pub fn bounded(mut self) -> Self {
        match &mut self {
            Self::Ready { engine: text, .. }
            | Self::Title {
                title: Some(text), ..
            }
            | Self::Terminated { reason: text, .. }
            | Self::Failed { message: text, .. } => clip(text, MAX_TEXT),
            Self::Address { url, .. } | Self::Popup { url: Some(url), .. } => clip(url, MAX_URL),
            Self::History {
                entries, current, ..
            } => bound_history(entries, current),
            Self::ClipboardWrite { text, .. } if text.len() > MAX_INLINE_TEXT => text.clear(),
            Self::FileDialog {
                default_path,
                accept,
                ..
            } => {
                // A cut path would be another one, and a filter missing
                // some types would hide files the page takes: both go.
                if default_path
                    .as_ref()
                    .is_some_and(|path| path.len() > MAX_PATH)
                {
                    *default_path = None;
                }
                if serde_json::to_vec(accept).map_or(true, |json| json.len() > MAX_ACCEPT) {
                    accept.clear();
                }
            }
            _ => {}
        }
        self
    }

    /// The pane this event concerns, if any.
    pub fn pane(&self) -> Option<PaneId> {
        match self {
            Self::Buffer { pane, .. }
            | Self::PoolRetired { pane, .. }
            | Self::Frame { pane, .. }
            | Self::Address { pane, .. }
            | Self::Title { pane, .. }
            | Self::Loading { pane, .. }
            | Self::History { pane, .. }
            | Self::Popup { pane, .. }
            | Self::Cursor { pane, .. }
            | Self::TextInput { pane, .. }
            | Self::ClipboardWrite { pane, .. }
            | Self::ClipboardRead { pane, .. }
            | Self::FileDialog { pane, .. }
            | Self::Terminated { pane, .. }
            | Self::Closed { pane } => Some(*pane),
            Self::Failed { pane, .. } => *pane,
            Self::Ready { .. } | Self::Pong { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_through_json() {
        let request = Request::Open {
            pane: PaneId(7),
            url: "https://example.test/".into(),
            size: Size::new(1280, 720),
            scale: 1.5,
            hidden: false,
            focused: true,
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(text.starts_with(r#"{"type":"open""#), "{text}");
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);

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
            },
            Event::Failed {
                pane: None,
                message: huge.clone(),
            },
            Event::History {
                pane: PaneId(1),
                entries: vec![huge.clone(); 50],
                current: 49,
            },
        ];
        for event in events {
            let bytes = serde_json::to_vec(&event.bounded()).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        }
        let request = Request::Navigate {
            pane: PaneId(1),
            url: huge,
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
            },
            Event::ClipboardRead {
                pane: PaneId(3),
                id: 9,
            },
            Event::FileDialog {
                pane: PaneId(3),
                id: 10,
                mode: FileDialogMode::OpenMultiple,
                default_path: Some("/home/user/notes.txt".into()),
                accept: vec!["image/*".into(), ".pdf".into()],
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
                ime: Ime::Commit { text: huge },
            },
        ];
        for request in requests {
            let bytes = serde_json::to_vec(&request.bounded()).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        }
    }

    #[test]
    fn clipboard_and_file_messages_fit_one_message_or_say_they_are_attached() {
        let huge = "\u{1}".repeat(1024 * 1024);
        let fits = |bytes: Vec<u8>| assert!(bytes.len() <= MAX_MESSAGE, "{} bytes", bytes.len());
        // Text and paths over the inline limit are emptied, never cut, so a
        // sender that forgot to attach them passes on nothing rather than
        // something else.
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
        let request = Request::FilesChosen {
            pane: PaneId(1),
            id: 2,
            paths: Some(vec![short.clone(); 20]),
        }
        .bounded();
        assert_eq!(
            request,
            Request::FilesChosen {
                pane: PaneId(1),
                id: 2,
                paths: Some(Vec::new()),
            }
        );
        let Event::ClipboardWrite { text, .. } = (Event::ClipboardWrite {
            pane: PaneId(1),
            text: huge.clone(),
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
                }
                .bounded(),
            )
            .unwrap(),
        );
        let Event::FileDialog {
            default_path,
            accept,
            ..
        } = (Event::FileDialog {
            pane: PaneId(1),
            id: 3,
            mode: FileDialogMode::Save,
            default_path: Some(huge.clone()),
            accept: vec![".png".to_owned(); 10_000],
        })
        .bounded()
        else {
            unreachable!()
        };
        assert_eq!(default_path, None);
        assert!(accept.is_empty());
        let dialog = Event::FileDialog {
            pane: PaneId(1),
            id: 3,
            mode: FileDialogMode::Save,
            default_path: Some("\u{1}".repeat(MAX_PATH)),
            accept: vec!["\u{1}".repeat(64); MAX_ACCEPT / (64 * 6 + 3)],
        };
        assert_eq!(dialog.clone().bounded(), dialog);
        fits(serde_json::to_vec(&dialog).unwrap());
    }

    #[test]
    fn bounded_history_keeps_the_current_entry_and_its_neighbours() {
        let entries: Vec<String> = (0..50)
            .map(|n| format!("https://example.test/{n}/{}", "p".repeat(4000)))
            .collect();
        let Event::History {
            entries: kept,
            current,
            ..
        } = (Event::History {
            pane: PaneId(1),
            entries: entries.clone(),
            current: 40,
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
}
