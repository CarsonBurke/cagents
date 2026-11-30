//! Messages between the UI and the browser host.
//!
//! Each message is one JSON document in one `SOCK_SEQPACKET` datagram, with
//! the file descriptors it carries attached as `SCM_RIGHTS`. Only
//! [`Event::Buffer`] carries descriptors: one per plane, in plane order.
//!
//! Panes are named by the UI and never reused within a host's life, so a
//! message about a pane that has closed is recognizably stale. Buffers are
//! named by pane, pool generation and index: the host replaces a pane's pool
//! when the frame size outgrows it or the pane is hidden, and the UI keeps a
//! retired pool's buffers only until the compositor releases them.

use serde::{Deserialize, Serialize};

/// Bumped with every incompatible change. The UI and host are built together,
/// so a mismatch means a stale executable, which the UI refuses.
pub const PROTOCOL_VERSION: u32 = 1;

/// The environment variable naming the host's end of the socket pair, as a
/// file descriptor number the host inherits.
pub const SOCKET_ENV: &str = "CAGENTS_BROWSER_SOCKET";

/// The largest message either side sends or accepts.
pub const MAX_MESSAGE: usize = 64 * 1024;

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
    /// The page asked to open a window, which the host did not open.
    Popup {
        pane: PaneId,
        url: Option<String>,
    },
    /// The pane's renderer process ended.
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

impl Event {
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
    fn the_fourcc_codes_are_drm_s() {
        assert_eq!(DRM_FORMAT_ARGB8888, 0x3432_5241);
        assert_eq!(DRM_FORMAT_XRGB8888, 0x3432_5258);
    }
}
