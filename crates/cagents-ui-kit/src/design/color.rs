//! Semantic color: every tone the shell paints, resolved from the active theme.
//!
//! COSMIC supplies the palette; these functions decide how much of it each
//! role takes. They are plain `fn(&Theme) -> Color` so a widget can name a
//! tone when it is built and resolve it from the theme its `draw` is handed.

use super::light::strengths;
use cosmic::{
    Theme,
    iced::{Color, widget::text},
};

pub const SCRIM_ALPHA: f32 = 0.48;
pub const DIFF_DIVIDER_ALPHA: f32 = 0.16;

/// A color resolved when a widget draws, rather than when a view is built.
///
/// `cosmic::theme::active()` locks the process-global theme and clones the
/// active `Theme`, so a per-row builder that reached for a semantic color paid
/// that round trip once per visible row per frame. Naming the resolver instead
/// lets the widget read the `&Theme` its own `draw` is already handed, which is
/// also the theme the frame actually renders with.
#[derive(Clone, Copy)]
pub enum Tone {
    /// A color the caller has already resolved.
    Fixed(Color),
    /// A semantic color, read from the drawing theme.
    Themed(fn(&Theme) -> Color),
}

impl Tone {
    pub fn resolve(self, theme: &Theme) -> Color {
        match self {
            Self::Fixed(color) => color,
            Self::Themed(resolve) => resolve(theme),
        }
    }
}

impl From<Color> for Tone {
    fn from(color: Color) -> Self {
        Self::Fixed(color)
    }
}

impl From<fn(&Theme) -> Color> for Tone {
    fn from(resolve: fn(&Theme) -> Color) -> Self {
        Self::Themed(resolve)
    }
}

/// Mixes `over` into `under` by `amount`, ignoring `over`'s own alpha.
///
/// Compositing by alpha would leave the result translucent, so a widget drawn
/// over another translucent surface would darken twice. Resolving the mix to
/// an opaque color keeps a stack of surfaces predictable.
pub fn mix(under: Color, over: Color, amount: f32) -> Color {
    let keep = 1.0 - amount;
    Color {
        r: under.r * keep + over.r * amount,
        g: under.g * keep + over.g * amount,
        b: under.b * keep + over.b * amount,
        a: 1.0,
    }
}

/// The surface a pane draws on.
pub fn base(theme: &Theme) -> Color {
    theme.current_container().base.into()
}

/// The fill of a `Card` container on the pane. Floating [`elevated`] popovers
/// and overlays use [`floating_fill`] instead.
///
/// [`elevated`]: crate::design::elevated
/// [`floating_fill`]: crate::design::floating_fill
pub fn component_base(theme: &Theme) -> Color {
    theme.current_container().component.base.into()
}

/// The fill of a dialog's surface, `Container::Dialog(true)`.
pub fn dialog_base(theme: &Theme) -> Color {
    theme.cosmic().primary(false).base.into()
}

/// A separator that reads as an edge rather than as a frame.
///
/// A full-strength border turns every element into a box. At this weight the
/// line only defines where one surface stops, which is all a border on a
/// transcript needs to do.
pub fn hairline(theme: &Theme) -> Color {
    mix(
        base(theme),
        theme.current_container().on.into(),
        HAIRLINE * rule_strength(theme),
    )
}

/// How far a [`hairline`] leans from its surface toward the ink.
const HAIRLINE: f32 = 0.12;

/// How strongly shell rules paint relative to the theme's own divider. The
/// theme's divider is tuned for cosmic's boxed widgets; between panes that
/// already differ in content it reads heavier than an edge needs to.
const RULE_STRENGTH: f32 = 0.8;

/// The color every shell rule between surfaces paints: pane separators,
/// splitters, popover and page edges.
///
/// It is opaque, so rules that cross or meet paint one solid junction rather
/// than compounding into a darker dot where two translucent lines overlap.
pub fn rule(theme: &Theme) -> Color {
    let container = theme.current_container();
    soften(theme, base(theme), container.divider.into())
}

/// A [`rule`] as the window's background layer draws it.
fn window_rule(theme: &Theme) -> Color {
    let window = theme.cosmic().background(theme.transparent);
    soften(theme, window.base.into(), window.divider.into())
}

/// The window's own frame around the panes: the header, the status bar and
/// the ground tiled panes lie on, in the sidebar's tone. Opaque even while
/// the system theme is frosted and the sidebar isn't, as panes' corners are
/// covered in it.
pub fn chrome(theme: &Theme) -> Color {
    theme.cosmic().primary(false).base.into()
}

/// The line where the window's [`chrome`] meets the panes. Their fills
/// already tell them apart, so only a high-contrast theme draws one.
pub fn chrome_rule(theme: &Theme) -> Color {
    if theme.cosmic().is_high_contrast {
        window_rule(theme)
    } else {
        Color::TRANSPARENT
    }
}

/// The opaque surface under every pane's content. The window's own
/// background is translucent while the system theme is frosted.
pub fn pane_surface(theme: &Theme) -> Color {
    theme.cosmic().bg_color().into()
}

/// The outline of a tiled pane, and of the one that is `active`: neutral,
/// and no more than it takes to tell which that is.
pub fn pane_edge(theme: &Theme, active: bool) -> Color {
    if !active {
        return window_rule(theme);
    }
    let on: Color = theme.cosmic().on_bg_color().into();
    if theme.cosmic().is_high_contrast {
        on
    } else {
        mix(pane_surface(theme), on, 0.34)
    }
}

/// The black laid over the window behind a modal surface, such as a dialog
/// or the workspace switcher. It sets the surface in front by halving the
/// brightness of everything else, in either theme, and leaves what is behind
/// readable: a question is often about something the window shows.
pub fn modal_scrim(_: &Theme) -> Color {
    Color {
        a: SCRIM_ALPHA,
        ..Color::BLACK
    }
}

/// `rule` for an edge drawn on a component surface such as a popover.
pub fn component_rule(theme: &Theme) -> Color {
    component_rule_on(theme, theme.current_container().component.base.into())
}

/// The crisp 1px border of a floating [`elevated`](crate::design::elevated)
/// surface (popover, select menu). Defined directly off [`floating_fill`] so
/// dark popovers do not melt into the dark pane beneath them.
pub fn elevated_border(theme: &Theme) -> Color {
    if theme.cosmic().is_high_contrast {
        return component_rule(theme);
    }
    let surface = super::floating_fill(theme);
    let on: Color = theme.current_container().component.on.into();
    let strength = if theme.cosmic().is_dark { 0.14 } else { 0.13 };
    mix(surface, on, strength)
}

/// Recessed track behind a segmented control or segmented filter strip.
/// Darkens cleanly on dark surfaces (including popovers) and steps into a
/// soft cool recess on light surfaces.
pub fn segment_well_fill(theme: &Theme) -> Color {
    if theme.cosmic().is_dark {
        Color::from_rgba(0.0, 0.0, 0.0, 0.30)
    } else {
        Color::from_rgba(0.0, 0.0, 0.0, 0.065)
    }
}

/// Subtle 1px edge framing a segmented control's recessed track.
pub fn segment_well_border(theme: &Theme) -> Color {
    ink_tint(theme, 0.08)
}

/// Elevated thumb fill of the active segment in a segmented control or filter
/// tab bar. Opaque and crisply lifted off [`segment_well_fill`] so the active
/// choice reads immediately without loud neon fills, while staying within WCAG
/// AA text contrast on lower-headroom themes.
pub fn segment_thumb_fill(theme: &Theme) -> Color {
    let on: Color = theme.current_container().on.into();
    if theme.cosmic().is_dark {
        let floating = super::floating_fill(theme);
        let desired = 0.11_f32;
        if contrast(on, mix(floating, on, desired)) >= TEXT_CONTRAST {
            return mix(floating, on, desired);
        }
        let (mut lo, mut hi) = (0.0_f32, desired);
        for _ in 0..10 {
            let mid = (lo + hi) / 2.0;
            if contrast(on, mix(floating, on, mid)) >= TEXT_CONTRAST {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        mix(floating, on, lo)
    } else {
        Color::WHITE
    }
}

/// Subtle 1px highlight edge around the elevated active segment thumb.
pub fn segment_thumb_border(theme: &Theme) -> Color {
    if theme.cosmic().is_dark {
        ink_tint(theme, 0.15)
    } else {
        ink_tint(theme, 0.11)
    }
}

/// Tactile resting surface of a bordered form trigger (e.g. a Select control).
pub fn control_surface_fill(theme: &Theme) -> Color {
    let on: Color = theme.current_container().on.into();
    if theme.cosmic().is_dark {
        mix(base(theme), on, 0.055)
    } else {
        mix(Color::WHITE, base(theme), 0.12)
    }
}

/// Hover fill of a bordered form trigger.
pub fn control_surface_hover_fill(theme: &Theme) -> Color {
    let on: Color = theme.current_container().on.into();
    if theme.cosmic().is_dark {
        mix(base(theme), on, 0.10)
    } else {
        mix(base(theme), on, 0.045)
    }
}

/// Resting 1px border of a bordered form trigger.
pub fn control_surface_border(theme: &Theme) -> Color {
    control_edge(theme).unwrap_or_else(|| {
        let on: Color = theme.current_container().on.into();
        mix(
            base(theme),
            on,
            if theme.cosmic().is_dark { 0.15 } else { 0.16 },
        )
    })
}

/// Resting 1px border of a field a person types in: a [`hairline`] that, as
/// the field's own fill, stands off whichever surface the field is on.
pub fn field_edge(theme: &Theme) -> Color {
    control_edge(theme).unwrap_or_else(|| field_edge_disabled(theme))
}

/// [`field_edge`] of a field that can't be typed in now.
pub fn field_edge_disabled(theme: &Theme) -> Color {
    ink_tint(theme, HAIRLINE * rule_strength(theme))
}

/// [`field_edge`] under the pointer.
pub fn field_edge_hovered(theme: &Theme) -> Color {
    match control_edge(theme) {
        Some(edge) => mix(edge, theme.current_container().on.into(), 0.3),
        None => ink_tint(theme, 0.24),
    }
}

/// [`field_edge`] while the field holds keyboard focus.
pub fn field_edge_focused(theme: &Theme) -> Color {
    focused_edge(theme, field_edge(theme))
}

/// The edge of a control resting at `rest` while it holds keyboard focus.
/// The caret already says where the user is writing, so focus draws no
/// stronger outline; only a high-contrast theme, which marks every focus,
/// rings the control.
pub fn focused_edge(theme: &Theme, rest: Color) -> Color {
    if theme.cosmic().is_high_contrast {
        theme.current_container().on.into()
    } else {
        rest
    }
}

/// The edge of a checkbox's empty tile, on a theme whose surfaces are too
/// light for the tile's soft fill to show where it is. The tile has no
/// outline by design (#8851), but on white its fill alone is at 1.3:1, and an
/// empty checkbox that can't be found is worse than a line around it.
pub fn tile_edge(theme: &Theme) -> Option<Color> {
    control_edge(theme)
}

/// A control's edge at the 3:1 that finds it on the surface, where the theme
/// draws its edges so.
fn control_edge(theme: &Theme) -> Option<Color> {
    let share = strengths(theme).control_edge?;
    Some(mix(base(theme), theme.current_container().on.into(), share))
}

/// Accent-tinted wash for a count pill or inline tag inside a selected tab or
/// option row (e.g. `All 11` or `Default`), giving crisp separation instead of
/// grey-on-grey mud while staying within WCAG AA headroom on every theme.
pub fn selected_badge_fill(theme: &Theme) -> Color {
    let tone = accent_color(theme);
    let desired = if theme.cosmic().is_dark { 0.19 } else { 0.13 };
    let extreme = if theme.cosmic().is_dark {
        Color::WHITE
    } else {
        Color::BLACK
    };
    let thumb = segment_thumb_fill(theme);
    let floating = super::floating_fill(theme);
    let legible = |a: f32| {
        contrast(extreme, mix(thumb, tone, a)) >= TEXT_CONTRAST
            && contrast(extreme, mix(floating, tone, a)) >= TEXT_CONTRAST
    };
    let safe_alpha = if legible(desired) {
        desired
    } else {
        let (mut lo, mut hi) = (0.0_f32, desired);
        for _ in 0..10 {
            let mid = (lo + hi) / 2.0;
            if legible(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        lo
    };
    Color {
        a: tone.a * safe_alpha,
        ..tone
    }
}

/// Accessible text color inside [`selected_badge_fill`], guaranteed WCAG AA
/// (≥ 4.5:1) against pane, popover, and elevated [`segment_thumb_fill`]
/// surfaces.
pub fn selected_badge_text(theme: &Theme) -> Color {
    let tone = accent_color(theme);
    let wash = selected_badge_fill(theme).a;
    let container = theme.current_container();
    let grounds = [
        container.base.into(),
        container.component.base.into(),
        super::floating_fill(theme),
        segment_thumb_fill(theme),
    ]
    .map(|surface: Color| luminance(mix(surface, tone, wash)));
    let legible = |color: Color| {
        let l = luminance(color);
        grounds
            .iter()
            .all(|&ground| luminance_contrast(l, ground) >= TEXT_CONTRAST)
    };
    if legible(tone) {
        return tone;
    }
    let ink: Color = container.on.into();
    let target = if legible(ink) {
        ink
    } else if theme.cosmic().is_dark {
        Color::WHITE
    } else {
        Color::BLACK
    };
    let (mut short, mut enough) = (0.0, 1.0);
    for _ in 0..10 {
        let share = (short + enough) / 2.0;
        if legible(mix(tone, target, share)) {
            enough = share;
        } else {
            short = share;
        }
    }
    mix(tone, target, enough)
}

/// [`component_rule`] for an edge drawn over `surface` on a component, such
/// as a selected row's tint, so it stands off that surface as far as it would
/// off the component's own.
pub fn component_rule_on(theme: &Theme, surface: Color) -> Color {
    soften(
        theme,
        surface,
        theme.current_container().component.divider.into(),
    )
}

/// How strongly `theme` paints its rules. A high-contrast theme asked for its
/// edges at full strength, so it keeps them.
fn rule_strength(theme: &Theme) -> f32 {
    if theme.cosmic().is_high_contrast {
        1.0
    } else {
        RULE_STRENGTH
    }
}

fn soften(theme: &Theme, surface: Color, divider: Color) -> Color {
    softened(surface, divider, rule_strength(theme))
}

/// `divider` as painted on `surface`, moved back toward the surface by the
/// share of `strength` the rule gives up.
fn softened(surface: Color, divider: Color, strength: f32) -> Color {
    let painted = mix(surface, divider, divider.a);
    mix(surface, painted, strength)
}

/// What the pointer is doing to a row or a control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Away,
    Over,
    Down,
}

/// How strongly the highlights of rows, tabs and quiet controls are tinted
/// with their surface's ink. One ink share is a bigger step on a dark surface
/// than on a light one to the eye that looks for it, so each has its own.
struct Highlights {
    pointed: f32,
    chosen: f32,
    pressed: f32,
}

fn highlights(is_dark: bool) -> Highlights {
    if is_dark {
        Highlights {
            pointed: 0.07,
            chosen: 0.115,
            pressed: 0.2,
        }
    } else {
        Highlights {
            pointed: 0.055,
            chosen: 0.105,
            pressed: 0.18,
        }
    }
}

/// How strongly what the pointer is over is tinted with its surface's ink.
pub fn pointed_tint(theme: &Theme) -> f32 {
    highlights(theme.cosmic().is_dark).pointed
}

/// How strongly what is chosen is tinted with its surface's ink.
pub fn chosen_tint(theme: &Theme) -> f32 {
    chosen_tint_where(theme.cosmic().is_dark)
}

/// [`chosen_tint`] of a theme still being made, by whether it is dark.
pub(crate) fn chosen_tint_where(is_dark: bool) -> f32 {
    highlights(is_dark).chosen
}

/// How strongly a control held down is tinted with its surface's ink.
pub fn pressed_tint(theme: &Theme) -> f32 {
    highlights(theme.cosmic().is_dark).pressed
}

/// The one highlight of a row, a tab or a quiet control: the surface's ink,
/// neutral and translucent, in two strengths. What the pointer is over takes
/// the lighter one, and what is chosen the stronger: the open chat in the
/// sidebar, the shown settings page, the row of a menu or a list Enter takes.
/// `None` where there is nothing to draw.
///
/// The two are told apart by strength alone, so a list never shows both at
/// once for the same question. In a menu or a list steered by the keyboard
/// the pointer moves the chosen row, or draws an edge and no fill; a menu's
/// current choice has a check mark and no fill, so its only fill is the row
/// Enter takes. A high-contrast theme draws an edge around what is chosen as
/// well: see [`chosen_edge`].
pub fn highlight(theme: &Theme, chosen: bool, pointer: Pointer) -> Option<Color> {
    let share = match (chosen, pointer) {
        (false, Pointer::Away) => return None,
        (false, Pointer::Over) => pointed_tint(theme),
        // Pressed, it shows what it is about to be.
        (false, Pointer::Down) | (true, Pointer::Away) => chosen_tint(theme),
        (true, Pointer::Over) => (chosen_tint(theme) + pressed_tint(theme)) / 2.0,
        (true, Pointer::Down) => pressed_tint(theme),
    };
    Some(ink_tint(theme, share))
}

/// The fill of what is chosen, at rest: see [`highlight`].
pub fn chosen_fill(theme: &Theme) -> Color {
    ink_tint(theme, chosen_tint(theme))
}

/// The line around a chosen row where the theme asks for edges at full
/// strength, quieter than the keyboard's [`focus_edge`].
pub fn chosen_edge(theme: &Theme) -> Option<Color> {
    theme.cosmic().is_high_contrast.then(|| {
        mix(
            base(theme),
            theme.current_container().on.into(),
            CHOSEN_EDGE,
        )
    })
}

/// How far a [`chosen_edge`] leans from the surface toward the ink.
const CHOSEN_EDGE: f32 = 0.6;

pub const FOCUS_FILL_TINT: f32 = 0.18;

/// The soft neutral fill that shows keyboard focus on a quiet control: clearly
/// distinct from both hover and selection, with no accent outline.
pub fn focus_fill(theme: &Theme) -> Color {
    ink_tint(theme, FOCUS_FILL_TINT)
}

/// The neutral edge that shows keyboard focus where a soft fill alone cannot
/// (already-selected controls, filled buttons, cards, checkboxes) or whenever
/// the system requests high contrast. Never uses the theme's accent color.
pub fn focus_edge(theme: &Theme) -> Color {
    let on: Color = theme.current_container().on.into();
    if theme.cosmic().is_high_contrast {
        return on;
    }
    if strengths(theme).control_edge.is_some() {
        mix(base(theme), on, 0.72)
    } else {
        mix(base(theme), on, 0.36)
    }
}

/// The surface's ink at `share` of its strength, translucent, so it darkens a
/// light surface and lightens a dark one by the same share whichever surface
/// it is laid over.
pub fn ink_tint(theme: &Theme, share: f32) -> Color {
    tint(theme.current_container().on.into(), share)
}

/// How far a [`raised`] surface leans from its own toward the ink.
pub(crate) const RAISED: f32 = 0.045;

/// One step above the surface: a code block, a composer, a notice.
pub fn raised(theme: &Theme) -> Color {
    mix(base(theme), theme.current_container().on.into(), RAISED)
}

/// How strongly an ordinary control is tinted with its surface's ink.
const LIFT: f32 = 0.07;
/// A [`lift`] under the pointer.
const LIFT_HOVERED: f32 = 0.11;
/// A [`lift`] held down by the pointer.
const LIFT_PRESSED: f32 = 0.15;
/// A [`lift`] that can't be used now: still there, but flatter.
const LIFT_DISABLED: f32 = 0.05;

/// The fill of an ordinary control without an edge, such as a button, a
/// select, the composer's Send or an image in its draft. Translucent, so a
/// control stands off a pane, a card, a dialog or a popover by the same step
/// without being told which it is on.
pub fn lift(theme: &Theme) -> Color {
    ink_tint(theme, LIFT)
}

/// [`lift`] under the pointer.
pub fn lift_hovered(theme: &Theme) -> Color {
    ink_tint(theme, LIFT_HOVERED)
}

/// [`lift`] held down by the pointer.
pub fn lift_pressed(theme: &Theme) -> Color {
    ink_tint(theme, LIFT_PRESSED)
}

/// [`lift`] on a control that can't be used now.
pub fn lift_disabled(theme: &Theme) -> Color {
    ink_tint(theme, LIFT_DISABLED)
}

/// How strongly a checkbox's empty tile is tinted with its surface's ink. The
/// tile has no outline outside the light theme (see [`tile_edge`]), so this
/// alone sets it apart: a step past the tint of a selected row, which it may
/// lie on.
const TILE_TINT: f32 = 0.14;
/// An empty tile under the pointer.
const TILE_TINT_HOVERED: f32 = 0.26;
/// An empty tile held down by the pointer.
const TILE_TINT_PRESSED: f32 = 0.34;
/// The tile of a checkbox that can't be used now.
const TILE_TINT_DISABLED: f32 = 0.07;

/// The soft fill of a checkbox's empty tile, translucent so it stands off
/// whichever surface it lies on by the same step.
///
/// A high-contrast theme asks for controls no one can miss, so its tint is
/// raised until the tile stands off a chosen row, the surface it is
/// hardest to tell from, by the 3:1 of a control's edge, and the hovered and
/// pressed ones with it.
pub fn tile_fill(theme: &Theme) -> Color {
    tile_tint(theme, TILE_TINT)
}

/// [`tile_fill`] under the pointer.
pub fn tile_fill_hovered(theme: &Theme) -> Color {
    tile_tint(theme, TILE_TINT_HOVERED)
}

/// [`tile_fill`] held down by the pointer.
pub fn tile_fill_pressed(theme: &Theme) -> Color {
    tile_tint(theme, TILE_TINT_PRESSED)
}

/// The tile of a checkbox that can't be used now, checked or not.
pub fn tile_fill_disabled(theme: &Theme) -> Color {
    ink_tint(theme, TILE_TINT_DISABLED)
}

fn tile_tint(theme: &Theme, share: f32) -> Color {
    if !theme.cosmic().is_high_contrast {
        return ink_tint(theme, share);
    }
    let row = chosen_fill(theme);
    let ground = mix(base(theme), Color { a: 1.0, ..row }, row.a);
    let ink = theme.current_container().on.into();
    let (mut short, mut enough) = (0.0, 1.0);
    for _ in 0..10 {
        let tint = (short + enough) / 2.0;
        if contrast(mix(ground, ink, tint), ground) >= CONTROL_CONTRAST {
            enough = tint;
        } else {
            short = tint;
        }
    }
    ink_tint(theme, enough.max(TILE_TINT) + share - TILE_TINT)
}

/// The chip behind inline code in prose.
///
/// The chip is all that sets a short identifier apart from the words around
/// it, so it needs more weight than [`raised`]. At that step's 4.5% it was
/// a few levels off a dark pane and could not be seen. It stays a tint
/// toward the ink, so it reads the same way on light and dark surfaces and
/// stays well under the text's own contrast.
pub fn code_chip(theme: &Theme) -> Color {
    code_chip_over(base(theme), theme)
}

/// The inline code chip where something else covers the pane beneath it,
/// such as a selection's or a Find match's wash: the same tint toward the
/// ink, taken from that ground, so selected or found code keeps its chip.
pub fn code_chip_over(ground: Color, theme: &Theme) -> Color {
    mix(ground, theme.current_container().on.into(), 0.1)
}

/// One step below the surface, for content quoted from elsewhere.
pub fn sunken(theme: &Theme) -> Color {
    let on: Color = theme.current_container().on.into();
    // Darkening is only available where the surface has room to darken. On a
    // light theme the same intent is served by tinting toward the ink.
    if on.r + on.g + on.b > 1.5 {
        mix(base(theme), Color::BLACK, 0.28)
    } else {
        mix(base(theme), on, 0.06)
    }
}

/// The unfilled part of a gauge.
///
/// A gauge has to read as a whole even where it is empty, so its track is
/// drawn from the surface's ink at a low opacity rather than as an opaque
/// shade off [`base`]. An opaque grey blended from [`base`] matched a
/// keyboard-focused control's fill and faded into hovered, open, raised and
/// popover surfaces, leaving a small fill looking like a stray mark with no
/// ring or bar to measure it against. Translucent ink matches the plain
/// bar's shade while stepping off whichever fill sits beneath it.
pub fn track(theme: &Theme) -> Color {
    ink_tint(theme, TRACK_STRENGTH)
}

/// How far a gauge's unfilled track leans from the surface beneath it toward
/// the ink.
const TRACK_STRENGTH: f32 = 0.18;

/// The accent at reading strength: enough to claim a surface as the user's
/// own without turning their message into a colored block.
pub fn accent_wash(theme: &Theme) -> Color {
    mix(base(theme), theme.cosmic().accent.base.into(), 0.14)
}

/// `color` at `share` of its strength.
fn tint(color: Color, share: f32) -> Color {
    Color {
        a: color.a * share,
        ..color
    }
}

/// Two translucent fills as one: what `over` on `under` looks like, whichever
/// surface they are laid on.
pub(crate) fn layered(under: Color, over: Color) -> Color {
    let alpha = over.a + under.a * (1.0 - over.a);
    if alpha == 0.0 {
        return Color::TRANSPARENT;
    }
    let blend = |under_part: f32, over_part: f32| {
        (under_part * under.a * (1.0 - over.a) + over_part * over.a) / alpha
    };
    Color {
        r: blend(under.r, over.r),
        g: blend(under.g, over.g),
        b: blend(under.b, over.b),
        a: alpha,
    }
}

/// The ground under every find match the reader is not on: strong enough
/// to pick out on bold or dim code text, unlike the reading-strength
/// [`accent_wash`], and well short of [`find_current_wash`].
pub fn find_match_wash(theme: &Theme) -> Color {
    mix(base(theme), theme.cosmic().accent.base.into(), 0.28)
}

/// The ground under the find match the reader is on, among the others on
/// [`find_match_wash`]: stronger than a selection's, so the two stay apart.
pub fn find_current_wash(theme: &Theme) -> Color {
    mix(base(theme), theme.cosmic().accent.base.into(), 0.5)
}

/// The ground selected text sits on. Text keeps its own color over it, so it
/// is a tint rather than the accent itself: a link, drawn in the accent,
/// would otherwise vanish into its own selection.
pub fn selection_wash(theme: &Theme) -> Color {
    mix(base(theme), theme.cosmic().accent.base.into(), 0.4)
}

/// The tray a project's rows share in the navigation rail: one step off the
/// Primary layer the rail is drawn on, enough to group without boxing.
pub fn rail_tray(theme: &Theme) -> Color {
    let primary = theme.cosmic().primary(theme.transparent);
    mix(primary.base.into(), primary.on.into(), 0.06)
}

pub fn accent_color(theme: &Theme) -> Color {
    theme.cosmic().accent.base.into()
}

/// Work in flight that the user started, such as an agent's turn: the accent,
/// so a busy sidebar reads as calm progress rather than trouble. Work the
/// application does for itself (loading, refreshing, deleting) recedes
/// further, in [`muted_icon_color`].
pub fn activity_color(theme: &Theme) -> Color {
    accent_color(theme)
}

/// Something needs the user before it can go on: an agent waiting for
/// permission, an answer or input, or stopped by a usage limit; or a loss
/// the user should weigh before they confirm. A failure is
/// [`destructive_color`]. Never a count, routine progress, a budget running
/// low, a setting that is off or a durable fact such as uncommitted changes.
/// The stock themes paint it yellow, an amber on a light theme
/// (`settings::shell_palette`).
///
/// It appears once for one thing: on its mark or on its words, not both.
///
/// This is the tone at the strength of a mark: a glyph, a frame or a gauge.
/// Text in it takes [`warning_text`], which keeps it legible.
pub fn warning_color(theme: &Theme) -> Color {
    theme.cosmic().warning.base.into()
}

pub fn success_color(theme: &Theme) -> Color {
    theme.cosmic().success.base.into()
}

/// A failure the user needs to know about, or what a press destroys. Never an
/// ordinary end, such as a closed pull request, a deleted file or a budget
/// that is used up; a removed line of a diff has its own [`removed_text`]. Like
/// [`warning_color`], it is on the mark or on the words, not both.
pub fn destructive_color(theme: &Theme) -> Color {
    theme.cosmic().destructive.base.into()
}

/// Landed work. COSMIC has no role for it, so it takes GitHub's purple, darker
/// on a light surface so it keeps its contrast there.
pub fn merged_color(theme: &Theme) -> Color {
    let (r, g, b) = if theme.cosmic().is_dark {
        (0xA3, 0x71, 0xF7)
    } else if super::light::is_own(theme.cosmic()) {
        super::light::MERGED
    } else {
        (0x82, 0x50, 0xDF)
    };
    Color::from_rgb8(r, g, b)
}

/// Secondary labels stay readable without competing with active content.
///
/// The margin between this and full strength is deliberately small. At a
/// heavier mute the sidebar's own rows read as disabled controls, which is the
/// one thing a navigable row must not look like; `sidebar_button_style` keeps
/// its disabled alpha well below this so the two states stay distinguishable.
pub fn muted_color(theme: &Theme) -> Color {
    let mut color: Color = theme.current_container().on.into();
    color.a *= 0.88;
    color
}

/// What a person has typed into a field: the surface's full-strength ink, so
/// their own words never read as secondary to anything around them.
pub fn field_text_color(theme: &Theme) -> Color {
    theme.current_container().on.into()
}

/// A field's placeholder: well on its way to the surface, clearly weaker than
/// [`field_text_color`] so an empty field never looks filled in. A muted
/// label is too strong for this; beside a field's own text it read as the
/// stronger of the two.
pub fn field_placeholder_color(theme: &Theme) -> Color {
    let container = theme.current_container();
    mix(
        container.base.into(),
        container.on.into(),
        strengths(theme).placeholder,
    )
}

/// The ink of a control that cannot be used now: mixed toward its surface
/// rather than faded, so it stays legible yet reads apart from muted labels.
pub fn disabled_color(theme: &Theme) -> Color {
    let container = theme.current_container();
    mix(
        container.base.into(),
        container.on.into(),
        strengths(theme).disabled,
    )
}

/// The glyph of an icon button that cannot be used now, on the component it
/// sits in. A symbolic SVG takes no alpha, so it is mixed as well.
pub fn disabled_icon_color(theme: &Theme) -> Color {
    let component = &theme.current_container().component;
    mix(
        component.base.into(),
        component.on.into(),
        strengths(theme).disabled_icon,
    )
}

/// The share of an editor's ink its Markdown marks and addresses are drawn
/// at.
pub fn markup_share(theme: &Theme) -> f32 {
    strengths(theme).markup
}

fn ink(color: Color) -> text::Style {
    text::Style {
        color: Some(color),
        ..Default::default()
    }
}

pub fn muted_text(theme: &Theme) -> text::Style {
    ink(muted_color(theme))
}

/// A step quieter than [`muted_text`], for a figure beside a muted label
/// that it qualifies, such as a section header's count. Mixed toward the
/// surface rather than faded, so it stays legible on every theme.
pub fn faint_color(theme: &Theme) -> Color {
    let container = theme.current_container();
    mix(
        container.base.into(),
        container.on.into(),
        strengths(theme).faint,
    )
}

pub fn faint_text(theme: &Theme) -> text::Style {
    ink(faint_color(theme))
}

/// A qualifier beside a label, such as where a row's pane runs: inked like a
/// muted glyph, so it plainly recedes behind the label it qualifies even when
/// that label is itself muted. Never a whole row's ink; see [`muted_color`].
pub fn secondary_text(theme: &Theme) -> text::Style {
    ink(muted_icon_color(theme))
}

/// The ink of a transcript's timeline: the rows that say what an agent did
/// and thought, their times and the counts that sum them up, a clear step
/// behind the words the agent says to the reader, which keep full strength
/// so that they, not the activity around them, are what a reader finds. The
/// rows are still read, so they keep ordinary text contrast (4.5:1), with a
/// margin, on the pane and for inline code on its chip; and they share the
/// ink of the muted glyphs that lead them, so a row reads as one piece.
pub fn timeline_color(theme: &Theme) -> Color {
    mix(
        base(theme),
        theme.current_container().on.into(),
        strengths(theme).secondary,
    )
}

pub fn timeline_text(theme: &Theme) -> text::Style {
    ink(timeline_color(theme))
}

/// Text that says what waits for the reader, or what they would lose, where no
/// mark beside it has [`warning_color`].
pub fn warning_text(theme: &Theme) -> text::Style {
    ink(tone_text_color(theme, warning_color(theme)))
}

/// The contrast text keeps against the surface it is set on.
const TEXT_CONTRAST: f32 = 4.5;
/// The contrast a control's shape, or a mark drawn on one, keeps against what
/// is around it.
const CONTROL_CONTRAST: f32 = 3.0;

/// `tone` for text: the tone itself where it already reads as text on the
/// pane and on a component surface such as a popover, otherwise moved toward
/// the surface's ink only as far as it takes to.
///
/// A tone chosen to be seen as a mark, such as a light theme's attention
/// amber in a 14px glyph, can be too light for the words beside it; text in
/// it keeps its hue and gains the contrast.
pub fn tone_text_color(theme: &Theme, tone: Color) -> Color {
    tone_text_color_on_wash(theme, tone, 0.0)
}

/// [`tone_text_color`] for text set on a wash of its own tone, such as a
/// badge's label on its tinted pill: `wash` is the share of the tone in the
/// pill's fill.
pub fn tone_text_color_on_wash(theme: &Theme, tone: Color, wash: f32) -> Color {
    let container = theme.current_container();
    let ink: Color = container.on.into();
    let base: Color = container.base.into();
    let deepest = strengths(theme)
        .toned_text_ground
        .map_or(container.component.base.into(), |share| {
            mix(base, ink, share)
        });
    let grounds = [base, deepest].map(|surface| luminance(mix(surface, tone, wash)));
    let legible = |color: Color| {
        let color = luminance(color);
        grounds
            .iter()
            .all(|&ground| luminance_contrast(color, ground) >= TEXT_CONTRAST)
    };
    if legible(tone) {
        return tone;
    }
    // Contrast grows with the share of ink, so halving the interval ten
    // times finds the least share that reads to within 1/1024.
    let (mut short, mut enough) = (0.0, 1.0);
    for _ in 0..10 {
        let share = (short + enough) / 2.0;
        if legible(mix(tone, ink, share)) {
            enough = share;
        } else {
            short = share;
        }
    }
    mix(tone, ink, enough)
}

/// `color` in OKLab: lightness, then the green-red and blue-yellow axes,
/// where equal distances look about equally different.
pub fn oklab(color: Color) -> [f32; 3] {
    let linear = |c: f32| {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = (linear(color.r), linear(color.g), linear(color.b));
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

/// The WCAG contrast ratio between two opaque colors.
pub fn contrast(a: Color, b: Color) -> f32 {
    luminance_contrast(luminance(a), luminance(b))
}

fn luminance_contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The WCAG relative luminance of an opaque color.
fn luminance(color: Color) -> f32 {
    let channel = |c: f32| {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

/// Text that reports a failure, where no mark beside it has
/// [`destructive_color`].
pub fn destructive_text(theme: &Theme) -> text::Style {
    ink(destructive_color(theme))
}

/// Text inked in the accent, such as the characters a search matched.
pub fn accent_text(theme: &Theme) -> text::Style {
    ink(accent_color(theme))
}

/// Text that reports something finished well, such as passing checks.
pub fn success_text(theme: &Theme) -> text::Style {
    ink(success_color(theme))
}

/// The gutter marker on an added or removed patch line.
///
/// The marker is tinted rather than the whole line, so the line keeps the
/// reader's ink while the gutter says what happened to it.
pub fn added_text(theme: &Theme) -> text::Style {
    ink(success_color(theme))
}

pub fn removed_text(theme: &Theme) -> text::Style {
    ink(destructive_color(theme))
}

/// Symbolic icons ignore alpha in their SVG recoloring. Blend them toward the
/// surface instead so muted navigation glyphs stay visibly quieter than text
/// while still carrying most of the foreground's contrast.
pub fn muted_icon_color(theme: &Theme) -> Color {
    mix(
        base(theme),
        theme.current_container().on.into(),
        strengths(theme).secondary,
    )
}

/// A patch's added and removed lines, tinted rather than filled.
///
/// The semantic accent at full strength competes with the code it is meant to
/// annotate, so each tone is mixed toward the surface it draws on: strong
/// enough to read at a glance down the gutter, weak enough that the text on
/// top keeps its contrast.
pub fn diff_tone(theme: &Theme, accent: Color) -> Color {
    mix(base(theme), accent, strengths(theme).diff_row)
}

/// The share of the ink a diff's line numbers are drawn at.
pub fn diff_gutter_alpha(theme: &Theme) -> f32 {
    strengths(theme).gutter
}

pub fn diff_added_color(theme: &Theme) -> Color {
    diff_tone(theme, theme.cosmic().success.base.into())
}

pub fn diff_removed_color(theme: &Theme) -> Color {
    diff_tone(theme, theme.cosmic().destructive.base.into())
}

/// The wash an editor lays under a line the unsaved buffer has added.
///
/// Translucent rather than mixed toward a surface colour, because it is
/// painted over the editor's own background rather than over the container
/// [`diff_tone`] mixes against, and the glyphs are drawn on top of it: a fill
/// strong enough to be seen down the side of the buffer still has to leave
/// the code its contrast.
pub fn added_line_wash(theme: &Theme) -> Color {
    Color {
        a: 0.12,
        ..success_color(theme)
    }
}

/// How full a budget is once it is low, and once it is nearly gone. Being low is
/// ordinary, so it is said in quiet text.
pub const BUDGET_WARNING: f32 = 0.75;
pub const BUDGET_CRITICAL: f32 = 0.9;

/// Every theme the shell can be given, by name: the desktop's own, those it
/// makes from its high-contrast ones, and each the settings offer.
#[cfg(test)]
pub(crate) fn every_theme() -> Vec<(String, Theme)> {
    use crate::settings::AppTheme;

    let desktop = [
        ("cosmic-dark", Theme::dark()),
        ("cosmic-light", Theme::light()),
        ("cosmic-dark-hc", Theme::dark_hc()),
        ("cosmic-light-hc", Theme::light_hc()),
    ];
    let offered = [("dark", Theme::dark()), ("light", Theme::light())]
        .into_iter()
        .flat_map(|(desktop, system)| {
            AppTheme::ALL.into_iter().map(move |theme| {
                (
                    format!("{} ({desktop} sys)", theme.label()),
                    crate::theme::resolve_theme(theme, &system),
                )
            })
        });
    desktop
        .into_iter()
        .map(|(name, theme)| (name.to_owned(), theme))
        .chain(offered)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The timeline recedes behind what the agent says on the surface both
    /// are drawn on, and stays body text, at the 4.5:1 of ordinary text,
    /// inline code on its chip included, in its glyphs' ink.
    #[test]
    fn the_timeline_recedes_but_stays_readable() {
        let luminance = |color: Color| {
            let channel = |c: f32| {
                if c <= 0.039_28 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
        };
        let contrast = |a: Color, b: Color| {
            let (a, b) = (luminance(a), luminance(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for theme in [Theme::dark(), Theme::light()] {
            let surface = base(&theme);
            let answer = contrast(theme.current_container().on.into(), surface);
            let timeline = contrast(timeline_color(&theme), surface);
            assert!(timeline >= 4.5, "{timeline}");
            // Inline code in a thought keeps the thought's ink, on its chip.
            let on_chip = contrast(timeline_color(&theme), code_chip(&theme));
            assert!(on_chip >= 4.5, "{on_chip} on the code chip");
            // A step a reader sees at a glance, not a shade.
            assert!(timeline < answer * 0.6, "{timeline} against {answer}");
            // A row's glyph and its words are one ink.
            assert_eq!(timeline_color(&theme), muted_icon_color(&theme));
        }
    }

    /// A selected link is drawn in the accent over the selection, so the two
    /// must stay apart in both themes.
    #[test]
    fn a_selected_link_stays_legible() {
        // Links keep the 3:1 of large or non-text UI, and body text the 4.5:1
        // of ordinary text, on the selection.
        for theme in [Theme::dark(), Theme::light()] {
            let wash = selection_wash(&theme);
            let link = contrast(accent_color(&theme), wash);
            assert!(link >= 3.0, "{link}");
            let text = contrast(theme.cosmic().on_bg_color().into(), wash);
            assert!(text >= 4.5, "{text}");
        }
    }

    /// What the pointer is over and what is chosen are seen on every surface
    /// a list lies on, in every theme, and told apart by strength; text reads
    /// on each, and a high-contrast theme draws a line around the chosen one
    /// that is found at the 3:1 of a control's.
    #[test]
    fn a_pointed_at_row_and_a_chosen_one_show_on_every_surface() {
        let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
        for (name, theme) in every_theme() {
            let ink: Color = theme.current_container().on.into();
            let fill = |chosen, pointer| highlight(&theme, chosen, pointer).expect("a fill");
            assert_eq!(highlight(&theme, false, Pointer::Away), None);
            for (place, surface) in [
                ("the pane", base(&theme)),
                ("the sidebar", rail_tray(&theme)),
                ("a card", raised(&theme)),
                ("a popover", crate::design::floating_fill(&theme)),
            ] {
                let shades = [
                    fill(false, Pointer::Over),
                    fill(true, Pointer::Away),
                    fill(true, Pointer::Over),
                    fill(true, Pointer::Down),
                ]
                .map(|fill| over(surface, fill));
                let shown = shades.map(|shade| contrast(shade, surface));
                let [pointed, chosen, chosen_pointed, pressed] = shown;
                assert!(pointed >= 1.08, "{name} on {place}: {shown:?}");
                assert!(chosen >= 1.17, "{name} on {place}: {shown:?}");
                assert!(
                    pointed * 1.05 < chosen && chosen < chosen_pointed && chosen_pointed < pressed,
                    "{name} on {place}: {shown:?}"
                );
                let text = contrast(ink, shades[1]);
                assert!(text >= 4.5, "{name} on {place}: text at {text}");
                if let Some(edge) = chosen_edge(&theme) {
                    let found = contrast(edge, surface);
                    assert!(found >= CONTROL_CONTRAST, "{name} on {place}: {found}");
                }
            }
            assert_eq!(
                chosen_edge(&theme).is_some(),
                theme.cosmic().is_high_contrast,
                "{name}"
            );
        }
    }

    /// A badge's label is set in its tone on a wash of that tone; whatever
    /// the tone, the label reads on the wash over the pane and over a
    /// popover.
    #[test]
    fn tone_text_reads_on_its_own_wash() {
        for theme in [Theme::dark(), Theme::light()] {
            let container = theme.current_container();
            for tone in [
                accent_color(&theme),
                warning_color(&theme),
                theme.cosmic().destructive_color().into(),
                theme.cosmic().success_color().into(),
            ] {
                for wash in [0.0, 0.12, 0.18] {
                    let text = tone_text_color_on_wash(&theme, tone, wash);
                    for surface in [container.base.into(), container.component.base.into()] {
                        let ground = mix(surface, tone, wash);
                        let ratio = contrast(text, ground);
                        assert!(ratio >= 4.5, "{tone:?} on a {wash} wash: {ratio}");
                    }
                }
            }
        }
    }

    /// The context panel holding the source-control and file lists is a
    /// `Container::Background`, so lists that fade at its edges fade into
    /// [`base`]. COSMIC's Primary layer is a different fill wherever a theme
    /// sets its containers apart, as dark palettes such as Catppuccin do.
    #[test]
    fn base_is_the_fill_of_a_background_container() {
        use cosmic::iced::widget::container::Catalog;
        for theme in [Theme::dark(), Theme::light()] {
            let style = theme.style(&cosmic::theme::Container::Background);
            assert_eq!(style.background, Some(base(&theme).into()));
        }
    }

    #[test]
    fn rules_sit_a_fifth_closer_to_their_surface_and_stay_opaque() {
        let close = |a: Color, b: Color| {
            [a.r - b.r, a.g - b.g, a.b - b.b, a.a - b.a]
                .iter()
                .all(|delta| delta.abs() < 1e-6)
        };
        let opaque = softened(Color::BLACK, Color::WHITE, RULE_STRENGTH);
        assert!(close(opaque, Color::from_rgb(0.8, 0.8, 0.8)), "{opaque:?}");
        // A translucent divider is first painted on the surface it sits on.
        let translucent = softened(
            Color::BLACK,
            Color::from_rgba(1.0, 1.0, 1.0, 0.5),
            RULE_STRENGTH,
        );
        assert!(
            close(translucent, Color::from_rgb(0.4, 0.4, 0.4)),
            "{translucent:?}"
        );
    }

    /// Every upgraded selection and segmented-control token preserves WCAG AA
    /// text contrast (4.5:1) and clear surface separation across every bundled
    /// theme (dark, light, and high-contrast), and floating surfaces lift above
    /// the page canvas on light themes.
    #[test]
    fn upgraded_selection_and_segment_tokens_keep_wcag_aa_contrast() {
        for (name, theme) in every_theme() {
            let ink: Color = theme.current_container().on.into();
            let floating = crate::design::floating_fill(&theme);
            assert!(
                (floating.a - 1.0).abs() < 1e-6,
                "{name}: floating_fill must be opaque so overflow fades do not bleed through: {floating:?}"
            );
            if !theme.cosmic().is_dark {
                assert!(
                    luminance(floating) >= luminance(base(&theme)),
                    "{name}: light floating_fill should lift above base canvas"
                );
            }
            let thumb = segment_thumb_fill(&theme);
            assert!(
                contrast(ink, thumb) >= 4.5,
                "{name}: primary text on segment_thumb_fill: {}",
                contrast(ink, thumb)
            );
            let badge_fill = selected_badge_fill(&theme);
            for surface in [thumb, floating] {
                let badge_ground = mix(
                    surface,
                    Color {
                        a: 1.0,
                        ..badge_fill
                    },
                    badge_fill.a,
                );
                assert!(
                    contrast(selected_badge_text(&theme), badge_ground) >= 4.5,
                    "{name}: selected_badge_text on badge wash: {}",
                    contrast(selected_badge_text(&theme), badge_ground)
                );
            }
            let trigger = control_surface_fill(&theme);
            assert!(
                contrast(ink, trigger) >= 4.5,
                "{name}: primary text on control_surface_fill: {}",
                contrast(ink, trigger)
            );
        }
    }

    /// An ordinary control has no edge, so its fill alone has to show it, by
    /// the same step on whatever it lies on: on a card as on the pane (#12058).
    #[test]
    fn a_control_stands_off_every_surface_by_the_same_step() {
        let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
        for (name, theme) in every_theme() {
            for (place, theme, surface) in surfaces(&theme) {
                let shown = [
                    lift_disabled(&theme),
                    lift(&theme),
                    lift_hovered(&theme),
                    lift_pressed(&theme),
                ]
                .map(|fill| contrast(over(surface, fill), surface));
                let [disabled, rest, hovered, pressed] = shown;
                assert!(rest >= 1.12, "{name} on {place}: {shown:?}");
                assert!(
                    disabled < rest && rest < hovered && hovered < pressed,
                    "{name} on {place}: {shown:?}"
                );
            }
        }
    }

    /// Each surface a control can stand on, by name, and the theme it is drawn
    /// with there: the sidebar is a layer of its own.
    fn surfaces(theme: &Theme) -> [(&'static str, Theme, Color); 7] {
        let mut sidebar = theme.clone();
        sidebar.layer = cosmic::cosmic_theme::Layer::Primary;
        let on_pane = |place, surface| (place, theme.clone(), surface);
        [
            on_pane("the pane", base(theme)),
            on_pane("a card", raised(theme)),
            on_pane("a sunken surface", sunken(theme)),
            on_pane("a component", component_base(theme)),
            on_pane("a dialog", dialog_base(theme)),
            on_pane("a popover", crate::design::floating_fill(theme)),
            ("the sidebar", sidebar.clone(), base(&sidebar)),
        ]
    }

    /// A field is a shallower well than a control's lift, so its edge shows
    /// where it is on every surface, and more so under the pointer.
    #[test]
    fn a_field_shows_on_every_surface() {
        let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
        for (name, theme) in every_theme() {
            for (place, theme, surface) in surfaces(&theme) {
                let shown = [
                    crate::ui_controls::field::well(&theme),
                    field_edge(&theme),
                    field_edge_hovered(&theme),
                ]
                .map(|color| contrast(over(surface, color), surface));
                let [fill, edge, hovered] = shown;
                assert!(
                    1.04 <= fill && fill < edge && edge < hovered,
                    "{name} on {place}: {shown:?}"
                );
            }
        }
    }

    /// What a button says reads on its fill in every state, on whichever
    /// surface it stands, in a theme with as little room as Nord too.
    #[test]
    fn a_controls_label_reads_on_its_fill() {
        let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
        let mut faint = Vec::new();
        for (name, theme) in every_theme() {
            for (place, theme, surface) in surfaces(&theme) {
                let ink: Color = theme.current_container().on.into();
                for (state, fill) in [
                    ("at rest", lift(&theme)),
                    ("under the pointer", lift_hovered(&theme)),
                    ("held down", lift_pressed(&theme)),
                ] {
                    let ratio = contrast(ink, over(surface, fill));
                    if ratio < TEXT_CONTRAST {
                        faint.push(format!("{name} on {place} {state}: {ratio:.2}"));
                    }
                }
            }
        }
        assert!(faint.is_empty(), "{}", faint.join("\n"));
    }

    /// A checkbox's empty tile has no outline, so its fill alone has to show
    /// it on whatever it lies on, and show the pointer on it.
    #[test]
    fn an_empty_tile_stands_off_every_surface_in_every_theme() {
        for (name, theme) in every_theme() {
            let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
            let ground = base(&theme);
            let surfaces = [
                ("the pane", ground),
                ("a component", component_base(&theme)),
                ("a dialog", dialog_base(&theme)),
                ("a popover", crate::design::floating_fill(&theme)),
                ("a raised surface", raised(&theme)),
                ("a sunken surface", sunken(&theme)),
                ("a wash of the accent", accent_wash(&theme)),
                ("a chosen row", over(ground, chosen_fill(&theme))),
            ];
            let floor = if theme.cosmic().is_high_contrast {
                CONTROL_CONTRAST
            } else {
                1.2
            };
            for (place, surface) in surfaces {
                let shown = [
                    tile_fill_disabled(&theme),
                    tile_fill(&theme),
                    tile_fill_hovered(&theme),
                    tile_fill_pressed(&theme),
                ]
                .map(|fill| contrast(over(surface, fill), surface));
                let [disabled, rest, hovered, pressed] = shown;
                assert!(rest >= floor, "{name} on {place}: {shown:?}");
                assert!(
                    1.05 <= disabled && disabled < rest && rest < hovered && hovered < pressed,
                    "{name} on {place}: {shown:?}"
                );
            }
        }
    }

    /// A radio button's ring is all there is of one that isn't chosen, so it
    /// has to be found on the card a question is asked on, and on the row
    /// under the pointer there.
    #[test]
    fn an_unchosen_ring_is_found_on_a_card_in_every_theme() {
        for (name, theme) in every_theme() {
            let card = raised(&theme);
            let ink: Color = theme.current_container().on.into();
            let ring = faint_color(&theme);
            for (place, ground) in [
                ("a card", card),
                ("a hovered row", mix(card, ink, pointed_tint(&theme))),
            ] {
                let ratio = contrast(ring, ground);
                assert!(ratio >= CONTROL_CONTRAST, "{name} on {place}: {ratio}");
            }
        }
    }

    /// A gauge's unfilled track has to stay visibly distinct from every fill
    /// a control holding it can take (rest, hover, focus, open, pressed, and
    /// menu or card surfaces), in dark, light, high-contrast and bundled
    /// themes, while matching today's shade on the plain bar.
    #[test]
    fn a_gauge_track_stands_off_every_control_fill_in_every_theme() {
        let over = |surface: Color, fill: Color| mix(surface, Color { a: 1.0, ..fill }, fill.a);
        for (name, theme) in every_theme() {
            let empty = track(&theme);
            assert!(
                empty.a > 0.0 && empty.a < 1.0,
                "{name}: track must be translucent so it steps off any fill: {empty:?}"
            );
            let ink: Color = theme.current_container().on.into();
            let plain = base(&theme);
            let on_plain = over(plain, empty);
            let legacy = mix(plain, ink, TRACK_STRENGTH);
            for (actual, expected) in [
                (on_plain.r, legacy.r),
                (on_plain.g, legacy.g),
                (on_plain.b, legacy.b),
            ] {
                assert!(
                    (actual - expected).abs() < 1e-5,
                    "{name}: track on plain bar drifted ({on_plain:?} vs {legacy:?})"
                );
            }
            let card = raised(&theme);
            let popup = crate::design::floating_fill(&theme);
            let fills = [
                ("rest on bar", plain),
                (
                    "hover on bar",
                    over(plain, ink_tint(&theme, pointed_tint(&theme))),
                ),
                ("open on bar", over(plain, chosen_fill(&theme))),
                ("focus on bar", over(plain, focus_fill(&theme))),
                (
                    "pressed on bar",
                    over(plain, ink_tint(&theme, pressed_tint(&theme))),
                ),
                ("rest on card", card),
                (
                    "hover on card",
                    over(card, ink_tint(&theme, pointed_tint(&theme))),
                ),
                ("open on card", over(card, chosen_fill(&theme))),
                ("focus on card", over(card, focus_fill(&theme))),
                (
                    "pressed on card",
                    over(card, ink_tint(&theme, pressed_tint(&theme))),
                ),
                ("rest in popup", popup),
                (
                    "hover in popup",
                    over(popup, ink_tint(&theme, pointed_tint(&theme))),
                ),
                ("open in popup", over(popup, chosen_fill(&theme))),
            ];
            for (state, ground) in fills {
                let ratio = contrast(over(ground, empty), ground);
                assert!(
                    ratio >= 1.25,
                    "{name} ({state}): track contrast {ratio:.3} < 1.25"
                );
            }
        }
    }
}
