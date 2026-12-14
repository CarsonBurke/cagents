//! Whether a window's frames can be seen, and so whether to draw them.

/// What the platform reports about whether a window can be seen, and whether
/// the window has presented a frame.
///
/// cagents: macOS and X11 report a minimized, fully covered or other-space
/// window as occluded (`WindowEvent::Occluded`). Its frames are skipped
/// rather than drawn and presented for no one, and it draws in full once it
/// can be seen again. A window that has never presented still draws: the
/// first-frame observers, such as the update probe that confirms a new
/// version can show a window, wait for a present even when the app opens
/// hidden, behind a locked screen or on another space. Wayland reports no
/// occlusion; its compositors withhold frame callbacks instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Visibility {
    occluded: bool,
    presented: bool,
}

impl Visibility {
    /// Records the platform's occlusion report. Returns whether the window
    /// has just become visible after being occluded, and so must draw what
    /// it skipped.
    pub fn set_occluded(&mut self, occluded: bool) -> bool {
        let shown = self.occluded && !occluded;
        self.occluded = occluded;
        shown
    }

    /// Records that the window presented a frame.
    pub fn presented(&mut self) {
        self.presented = true;
    }

    /// Whether the window's next frame should be skipped.
    pub fn skips_frames(&self) -> bool {
        self.occluded && self.presented
    }
}
