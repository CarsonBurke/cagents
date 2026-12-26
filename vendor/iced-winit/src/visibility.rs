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
/// even when the app opens behind a locked screen or on another space.
/// Wayland reports no occlusion; its compositors withhold frame callbacks
/// instead.
///
/// A window opened with `Settings::visible` off is withheld: it has its
/// surface and its renderer, and draws nothing until the application shows it
/// with `window::set_mode`. Wayland has no hidden windows, a window is on the
/// screen from its first frame on, so not drawing is what keeps it off there.
/// Shown, it draws first and appears with that frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Visibility {
    appearance: Appearance,
    occluded: bool,
    hidden: bool,
    presented: bool,
    reported_obscured: Option<bool>,
}

/// Whether the application has had the window appear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Appearance {
    #[default]
    Shown,
    Withheld,
    WithNextFrame,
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

    /// Returns the combined obscured state (`occluded || hidden`) when it
    /// differs from the last state broadcast to subscriptions, recording it as
    /// reported. Call only after receiving a platform visibility signal so
    /// compositors that provide none never emit a synthetic report.
    pub fn take_reported_obscured(&mut self) -> Option<bool> {
        let obscured = self.is_obscured();
        if self.reported_obscured == Some(obscured) {
            None
        } else {
            self.reported_obscured = Some(obscured);
            Some(obscured)
        }
    }

    /// Keeps a newly opened window from drawing until [`Self::show`].
    pub fn withhold(&mut self) {
        self.appearance = Appearance::Withheld;
    }

    /// Lets a withheld window draw. Returns whether the window appears with
    /// its first frame rather than now.
    pub fn show(&mut self) -> bool {
        if self.appearance == Appearance::Withheld {
            self.appearance = Appearance::WithNextFrame;
        }
        self.appearance == Appearance::WithNextFrame
    }

    /// Records that the application hides the window. One that hasn't appeared
    /// yet is withheld again.
    pub fn hide(&mut self) {
        if self.appearance == Appearance::WithNextFrame {
            self.withhold();
        }
    }

    /// Records that the window presented a frame. Returns whether the
    /// platform is to show the window now, with this first frame.
    pub fn presented(&mut self) -> bool {
        self.presented = true;
        std::mem::take(&mut self.appearance) == Appearance::WithNextFrame
    }

    /// Whether either occlusion or window-manager hidden state currently
    /// prevents the window from being seen.
    fn is_obscured(&self) -> bool {
        self.occluded || self.hidden
    }

    /// Whether the application hasn't let the window appear yet.
    pub fn is_withheld(&self) -> bool {
        self.appearance == Appearance::Withheld
    }

    /// Whether the window's next frame should be skipped.
    pub fn skips_frames(&self) -> bool {
        self.is_withheld() || (self.is_obscured() && self.presented)
    }

    /// Whether `frame::presented` should run right after presenting a frame.
    ///
    /// X11 drops frames drawn before a window is mapped, so a newly appearing
    /// X11 window waits for its post-map frame unless it is already obscured
    /// and skips further frames.
    pub fn notifies_presented(&self, appears: bool, is_x11: bool) -> bool {
        !(appears && is_x11) || self.skips_frames()
    }

    /// Whether an occlusion or hidden-state report should release
    /// `frame::presented` waiters because no further frame will be drawn.
    pub fn notifies_when_obscured(&self) -> bool {
        self.skips_frames() && !self.is_withheld()
    }

    /// Whether an application update leaves rebuilding the window's interface
    /// to the frame that shows it, so that however many updates arrive between
    /// two frames, the window is built and laid out once. That holds before the
    /// first frame too, when a starting application is sent the most. Only a
    /// window whose surface `fits_content`, and so takes its size from its
    /// interface, is rebuilt with the update.
    pub fn defers_interface(&self, fits_content: bool) -> bool {
        self.skips_frames() || !fits_content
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

    /// Whether `_NET_WM_STATE`'s atom list contains `atom`.
    pub fn property_contains(atoms: &[u32], atom: u32) -> bool {
        atoms.contains(&atom)
    }
}

/// Pure X11 `_NET_WM_STATE` fill flags tracked per watched X11 window.
///
/// Tracks maximized (`_NET_WM_STATE_MAXIMIZED_HORZ` and
/// `_NET_WM_STATE_MAXIMIZED_VERT`) and full screen (`_NET_WM_STATE_FULLSCREEN`)
/// so unrelated `_NET_WM_STATE` updates (such as `_NET_WM_STATE_FOCUSED`) do
/// not wake the shell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct X11FillState {
    maximized: bool,
    fullscreen: bool,
}

impl X11FillState {
    /// Reads maximized and full screen flags from a `_NET_WM_STATE` atom list.
    pub fn from_atoms(
        atoms: &[u32],
        maximized_horz: u32,
        maximized_vert: u32,
        fullscreen: u32,
    ) -> Self {
        Self {
            maximized: atoms.contains(&maximized_horz)
                && atoms.contains(&maximized_vert),
            fullscreen: atoms.contains(&fullscreen),
        }
    }

    /// Updates the tracked fill state. Returns whether maximized or full
    /// screen changed.
    pub fn update(&mut self, next: Self) -> bool {
        if *self == next {
            false
        } else {
            *self = next;
            true
        }
    }

    /// Whether `_NET_WM_STATE` marks the window as maximized on both axes.
    pub fn maximized(self) -> bool {
        self.maximized
    }

    /// Whether `_NET_WM_STATE` marks the window as full screen.
    pub fn fullscreen(self) -> bool {
        self.fullscreen
    }
}

/// Saved outer position of a window that opened full screen on X11, to restore
/// once its first full screen ends.
///
/// On X11, a window created already full screen was never mapped at its saved
/// place before going full screen, so leaving that first full screen may land
/// at the monitor's corner. Once full screen has been observed and then ends
/// into a non-maximized window, the shell moves the window back to its
/// validated saved position (if the current monitor still contains it).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum X11RestoredFullscreen {
    #[default]
    None,
    /// Opened asking for full screen with this validated outer position;
    /// waiting to observe full screen take effect.
    Pending(crate::core::Point),
    /// Full screen has been observed; move here when it first ends into a
    /// non-maximized window.
    Active(crate::core::Point),
}

impl X11RestoredFullscreen {
    /// Tracks `position` when a window opens asking for `fullscreen` with a
    /// specific outer position.
    pub fn new(
        fullscreen: bool,
        position: crate::core::window::Position,
    ) -> Self {
        match (fullscreen, position) {
            (true, crate::core::window::Position::Specific(corner)) => {
                Self::Pending(corner)
            }
            _ => Self::None,
        }
    }

    /// Advances the state with observed X11 fill flags.
    ///
    /// Returns the saved outer position to move to when the first restored
    /// full screen ends into a non-maximized window.
    pub fn on_fill(&mut self, fill: X11FillState) -> Option<crate::core::Point> {
        match *self {
            Self::None => None,
            Self::Pending(corner) => {
                if fill.fullscreen() {
                    *self = Self::Active(corner);
                }
                None
            }
            Self::Active(corner) => {
                if !fill.fullscreen() {
                    *self = Self::None;
                    (!fill.maximized()).then_some(corner)
                } else {
                    None
                }
            }
        }
    }

    /// Drops a pending restore once the window receives input without having
    /// entered full screen, so a later full screen does not jump back to the
    /// startup corner.
    pub fn cancel_pending(&mut self) {
        if matches!(self, Self::Pending(_)) {
            *self = Self::None;
        }
    }

    /// Drops any pending or active restore, as when the application moves the
    /// window explicitly.
    pub fn clear(&mut self) {
        *self = Self::None;
    }
}

/// Outcome of evaluating one window's cached interface during a rebuild cycle.
#[derive(Debug, PartialEq, Eq)]
pub enum InterfaceDecision<I, C> {
    /// Window is visible and its interface was rebuilt.
    Built(I),
    /// Nothing shows or asks for the interface yet; keep its cache parked
    /// without rebuilding.
    Deferred(C),
    /// Window is gone; drop its cache.
    Closed,
}

/// Rebuilds the interfaces that `decide` builds at once while parking the
/// others' caches in `deferred`, preserving each window's cached widget tree
/// across updates without invoking `build` until its interface is needed.
pub fn rebuild_interfaces<K, I, C, S>(
    cached: impl IntoIterator<Item = (K, C)>,
    deferred: &mut std::collections::HashMap<K, C, S>,
    mut decide: impl FnMut(K, C) -> InterfaceDecision<I, C>,
) -> std::collections::HashMap<K, I, S>
where
    K: Eq + std::hash::Hash + Copy,
    S: std::hash::BuildHasher + Default,
{
    let prior_deferred = std::mem::take(deferred);
    let mut built = std::collections::HashMap::default();

    for (id, cache) in cached.into_iter().chain(prior_deferred) {
        if built.contains_key(&id) || deferred.contains_key(&id) {
            continue;
        }
        match decide(id, cache) {
            InterfaceDecision::Built(ui) => {
                let _ = built.insert(id, ui);
            }
            InterfaceDecision::Deferred(cache) => {
                let _ = deferred.insert(id, cache);
            }
            InterfaceDecision::Closed => {}
        }
    }

    built
}

/// Materializes `id`'s deferred interface from `deferred` into `built` when it
/// is not already built.
///
/// Returns `Some(true)` if a fresh interface was built from `deferred`,
/// `Some(false)` if `id` was already built, or `None` if `id` exists in
/// neither map.
pub fn ensure_interface_built<K, I, C, S>(
    id: K,
    built: &mut std::collections::HashMap<K, I, S>,
    deferred: &mut std::collections::HashMap<K, C, S>,
    build: impl FnOnce(C) -> I,
) -> Option<bool>
where
    K: Eq + std::hash::Hash + Copy,
    S: std::hash::BuildHasher,
{
    if built.contains_key(&id) {
        return Some(false);
    }
    let cache = deferred.remove(&id)?;
    let _ = built.insert(id, build(cache));
    Some(true)
}

/// Materializes every deferred interface in `deferred` into `built`.
/// Entries for which `build` returns `None` (closed windows) are dropped.
pub fn ensure_all_interfaces_built<K, I, C, S>(
    built: &mut std::collections::HashMap<K, I, S>,
    deferred: &mut std::collections::HashMap<K, C, S>,
    mut build: impl FnMut(K, C) -> Option<I>,
) where
    K: Eq + std::hash::Hash + Copy,
    S: std::hash::BuildHasher,
{
    for (id, cache) in deferred.drain() {
        if built.contains_key(&id) {
            continue;
        }
        if let Some(ui) = build(id, cache) {
            let _ = built.insert(id, ui);
        }
    }
}

/// Reloads one window's interface: if `defer` is true, parks its cache in
/// `deferred` without invoking `build`; otherwise rebuilds immediately from
/// its active interface or deferred cache.
///
/// Returns `true` when a visible interface was rebuilt.
pub fn reload_interface<K, I, C, S>(
    id: K,
    defer: bool,
    built: &mut std::collections::HashMap<K, I, S>,
    deferred: &mut std::collections::HashMap<K, C, S>,
    into_cache: impl FnOnce(I) -> C,
    build: impl FnOnce(C) -> I,
) -> bool
where
    K: Eq + std::hash::Hash + Copy,
    S: std::hash::BuildHasher,
{
    let Some(cache) = built
        .remove(&id)
        .map(into_cache)
        .or_else(|| deferred.remove(&id))
    else {
        return false;
    };
    if defer {
        let _ = deferred.insert(id, cache);
        false
    } else {
        let _ = built.insert(id, build(cache));
        true
    }
}
