//! Whether a window's frames can be seen, and so whether to draw them.

/// What the platform reports about whether a window can be seen, and whether
/// the window has presented a frame.
///
/// cagents: macOS and X11 report a covered or other-space window as occluded
/// (`WindowEvent::Occluded`), and X11 window managers report minimized or
/// off-workspace windows as hidden (`_NET_WM_STATE_HIDDEN` or unmapped),
/// including under compositing managers that redirect windows offscreen and
/// withhold `VisibilityNotify`. Once a window has presented, its frames are
/// skipped while it is occluded or hidden rather than drawn and presented for
/// no one, and it draws in full once it can be seen again. A window that has
/// never presented still draws: first-frame observers, such as the update
/// probe that confirms a new version can show a window, wait for a present
/// even when the app opens hidden, behind a locked screen or on another space.
/// Wayland reports no occlusion; its compositors withhold frame callbacks
/// instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Visibility {
    occluded: bool,
    hidden: bool,
    presented: bool,
}

impl Visibility {
    /// Records the platform's occlusion report (`WindowEvent::Occluded`).
    /// Returns whether the window has just become visible after being occluded
    /// or hidden, and so must draw what it skipped.
    pub fn set_occluded(&mut self, occluded: bool) -> bool {
        let was_obscured = self.is_obscured();
        self.occluded = occluded;
        was_obscured && !self.is_obscured()
    }

    /// Records whether the window manager reports the window as hidden (such
    /// as `_NET_WM_STATE_HIDDEN` or unmapped on X11 when minimized or on
    /// another workspace). Returns whether the window has just become visible
    /// after being occluded or hidden, and so must draw what it skipped.
    pub fn set_hidden(&mut self, hidden: bool) -> bool {
        let was_obscured = self.is_obscured();
        self.hidden = hidden;
        was_obscured && !self.is_obscured()
    }

    /// Records that the window presented a frame.
    pub fn presented(&mut self) {
        self.presented = true;
    }

    /// Whether either occlusion or window-manager hidden state currently
    /// prevents the window from being seen.
    fn is_obscured(&self) -> bool {
        self.occluded || self.hidden
    }

    /// Whether the window's next frame should be skipped.
    pub fn skips_frames(&self) -> bool {
        self.is_obscured() && self.presented
    }
}

/// Pure X11 window-manager visibility state tracked per watched X11 window.
///
/// Combines EWMH `_NET_WM_STATE_HIDDEN` (minimized, shaded, or on another
/// workspace, even under a compositing manager) with ICCCM unmap state
/// (`UnmapNotify` / `MapNotify`) for minimal window managers that unmap
/// off-workspace or iconified windows without setting `_NET_WM_STATE_HIDDEN`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct X11HiddenState {
    wm_state_hidden: bool,
    unmapped: bool,
}

impl X11HiddenState {
    /// Updates whether `_NET_WM_STATE` currently contains `_NET_WM_STATE_HIDDEN`.
    pub fn set_wm_state_hidden(&mut self, hidden: bool) {
        self.wm_state_hidden = hidden;
    }

    /// Updates whether the window is currently unmapped (`UnmapNotify` vs `MapNotify`).
    pub fn set_unmapped(&mut self, unmapped: bool) {
        self.unmapped = unmapped;
    }

    /// Whether the window is hidden by either `_NET_WM_STATE_HIDDEN` or being unmapped.
    pub fn is_hidden(&self) -> bool {
        self.wm_state_hidden || self.unmapped
    }

    /// Whether `_NET_WM_STATE`'s atom list contains `hidden_atom`.
    pub fn property_contains_hidden(atoms: &[u32], hidden_atom: u32) -> bool {
        atoms.contains(&hidden_atom)
    }
}
