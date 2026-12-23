//! Persisted shell dimensions shared by configuration validation and rendering.

pub const NAVIGATION_DEFAULT_WIDTH: f32 = 260.0;
pub const NAVIGATION_MIN_WIDTH: f32 = 180.0;
pub const NAVIGATION_MAX_WIDTH: f32 = 420.0;
pub const INSPECTOR_MIN_WIDTH: f32 = 200.0;
/// The widest an inspector gets until someone says otherwise. A pane wide
/// enough for it gives it this much; see [`INSPECTOR_SHARE`].
pub const INSPECTOR_DEFAULT_WIDTH: f32 = 380.0;
pub const INSPECTOR_MAX_WIDTH: f32 = 480.0;
/// The part of its pane an inspector takes, between its narrow and widest
/// widths.
pub const INSPECTOR_SHARE: f32 = 0.3;
/// How narrow a pane makes its inspector before giving up more of itself.
pub const INSPECTOR_NARROW_WIDTH: f32 = 240.0;
/// The width of an inspector floating over a pane too narrow to dock it.
pub const INSPECTOR_FLOATING_WIDTH: f32 = 300.0;
pub const SCROLLBAR_GUTTER: f32 = 8.0;
pub const SCROLLBAR_THUMB_WIDTH: f32 = 4.0;
pub const SCROLLBAR_MARGIN: f32 = (SCROLLBAR_GUTTER - SCROLLBAR_THUMB_WIDTH) / 2.0;
