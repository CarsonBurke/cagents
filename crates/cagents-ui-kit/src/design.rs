//! The shell's design language: its metrics, its tones and its type.
//!
//! COSMIC supplies the palette and the widget toolkit; everything a surface
//! needs to look like part of this workbench is named here. Dimensions live
//! in this module, the spacing scale in [`space`], semantic color in `color`,
//! the type scale and its spacing rhythm in `typography`, the shared list grid
//! in [`list`], and the responsive mounting of the shell's regions in `layout`. Composed controls live in `ui_controls` in the `cagents-ui` crate.

mod color;
mod failure;
mod layout;
pub(crate) mod light;
pub mod list;
mod look;
pub mod space;
mod typography;

pub use color::*;
pub use failure::*;
pub use layout::*;
pub use look::Look;
pub use typography::*;

use cosmic::{
    Theme,
    iced::{self, Color, Padding},
    widget,
};

pub const GRID_UNIT: f32 = 4.0;
pub const HEADER_HEIGHT: f32 = 44.0;
/// Every standard header includes its bottom separator in HEADER_HEIGHT.
pub const HEADER_CONTENT_HEIGHT: f32 = HEADER_HEIGHT - BORDER_WIDTH;

pub const ROW_HEIGHT: f32 = 32.0;
pub const DENSE_ROW_HEIGHT: f32 = 28.0;
pub const PRIMARY_CONTROL_SIZE: f32 = 30.0;
pub const SECONDARY_CONTROL_MIN_SIZE: f32 = 30.0;

/// Icons that sit inside a row, beside its text. Every surface that renders
/// this role - panel rows, header status, list rows - uses this token, so the
/// same role cannot be 16px in one pane and 14px in the next.
pub const ROW_ICON_SIZE: u16 = 16;
/// The glyph that leads a line of body text and says what the line is: a
/// sidebar row's identity, a transcript step's kind or state. One step under
/// [`ROW_ICON_SIZE`], because these lines are dense and the glyph sits
/// against the words rather than in a control; [`COMPACT_ICON_SIZE`] beside
/// 13px text read as a bullet rather than as the line's subject.
pub const LEADING_ICON_SIZE: u16 = 14;
pub const TAB_STATUS_ICON_SIZE: u16 = 14;
pub const WINDOW_CONTROL_SIZE: f32 = 32.0;
pub const COMMAND_POPOVER_WIDTH: f32 = 292.0;
pub const NOTICE_POPOVER_WIDTH: f32 = 408.0;
pub const TAB_MIN_WIDTH: f32 = 160.0;
pub const TAB_MAX_WIDTH: f32 = 420.0;
/// New panes fill a tiled workspace without changing existing pane widths.
pub const NARROW_WORKSPACE_WIDTH: f32 = 1_100.0;
pub const PULL_REQUEST_BROWSER_ROW_HEIGHT: f32 = 48.0;
/// Icons that stand alone as the illustration of a whole pane state.
pub const STATUS_ICON_SIZE: u16 = 20;
/// A control that sits inside prose rather than in a toolbar, and its icon.
///
/// A message's own controls belong to the message, so they are drawn at
/// caption scale. At the primary size they read as a button bar under every
/// answer and competed with the answer itself.
pub const COMPACT_CONTROL_SIZE: f32 = 20.0;
pub const COMPACT_ICON_SIZE: u16 = 12;

/// One full turn of the activity spinner.
///
/// The shell's indicator reports only that work is in flight, never how much
/// of it is left, so the arc turns at a constant rate. An indicator that eases
/// or breathes reads as progress the shell cannot actually measure.
pub const SPINNER_PERIOD: std::time::Duration = std::time::Duration::from_millis(1_200);

/// How much of the circle the spinner's arc covers, head to faded tail, in
/// turns.
///
/// The tail fades to nothing, so the arc's visible weight sits in its leading
/// half; the span is long enough that the fade reads as a smooth gradient
/// rather than a short dash, and short enough to leave a clear gap before the
/// head, which is what makes the rotation legible.
pub const SPINNER_ARC_SPAN: f32 = 0.85;

/// The radial budget gauge: a ring the height of a status-line row, with its
/// percentage set beside it.
///
/// Sized to the caption it sits next to rather than to a dial, because the
/// figure is what a reader reads and the ring is only what makes the
/// proportion visible without reading it. The stroke is heavy relative to the
/// radius so the first few percent of a budget still register as ink.
pub const RADIAL_GAUGE_SIZE: f32 = 16.0;
pub const RADIAL_GAUGE_STROKE: f32 = 3.0;

/// The height of a linear budget gauge: enough to read as a bar at a glance
/// without taking a row of its own.
pub const BUDGET_BAR_HEIGHT: f32 = 4.0;

/// Corner radii, as a scale rather than one value reused everywhere.
///
/// Stock COSMIC cards answer every question with the same rectangle, which is
/// what makes a surface built out of them read as a stack of slabs. A scale
/// lets a control, a code block, and a message each carry the curvature its
/// size deserves: the larger the element, the larger the radius it needs for
/// the corner to read as deliberate.
pub const RADIUS_XS: f32 = 4.0;
pub const RADIUS_S: f32 = 6.0;
pub const RADIUS_M: f32 = 10.0;
pub const RADIUS_L: f32 = 14.0;

/// A rounded surface with an optional hairline edge.
///
/// `radius` takes the four corners clockwise from the top left, so a shape can
/// be asymmetric where that carries meaning - a message bubble tucking its
/// corner toward its author, a header joining the block below it.
pub fn surface(
    fill: Option<fn(&Theme) -> Color>,
    radius: [f32; 4],
    edge: bool,
) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| widget::container::Style {
        background: fill.map(|fill| iced::Background::Color(fill(theme))),
        border: iced::Border {
            radius: radius.into(),
            width: if edge { BORDER_WIDTH } else { 0.0 },
            color: if edge {
                hairline(theme)
            } else {
                Color::TRANSPARENT
            },
        },
        ..Default::default()
    })
}

pub use crate::layout_metrics::{
    INSPECTOR_DEFAULT_WIDTH, INSPECTOR_MAX_WIDTH, INSPECTOR_MIN_WIDTH, INSPECTOR_NARROW_WIDTH,
    NAVIGATION_DEFAULT_WIDTH, NAVIGATION_MAX_WIDTH, NAVIGATION_MIN_WIDTH,
};
pub const NAVIGATION_RAIL_WIDTH: f32 = 52.0;

/// The band along a free window edge in which the window shell, not the
/// interface, receives presses and starts an interactive resize. It is in the
/// compositor's logical pixels, before the interface scale.
pub const WINDOW_RESIZE_BORDER: f32 = 8.0;

/// Shared gutter geometry for native scrollables and custom-rendered content.
///
/// The three constants are one contract, not three independent numbers. A
/// scrollbar occupies `SCROLLBAR_GUTTER` on its axis; the visible thumb is
/// `SCROLLBAR_THUMB_WIDTH` and sits centred in that rail, all of which grabs
/// it. Content is inset by the full rail, so a floating thumb never overlaps a
/// label, icon, badge, or interactive target even at fractional display
/// scales.
pub use crate::layout_metrics::{SCROLLBAR_GUTTER, SCROLLBAR_MARGIN, SCROLLBAR_THUMB_WIDTH};
pub const BORDER_WIDTH: f32 = 1.0;

/// The app's one scrollbar: a thin thumb with no track, shown while there is
/// more than fits.
///
/// A scrollable that names no direction has it too, as it is the default of
/// our copy of `iced_widget`, so this is for naming an axis. Nothing sizes or
/// colors a bar of its own: `clippy.toml` refuses the setters that would. A
/// widget that scrolls its own content draws its thumb with iced's
/// `scrollable::draw_scroller`.
pub fn scrollbar() -> iced::widget::scrollable::Scrollbar {
    iced::widget::scrollable::Scrollbar::default()
}

/// [`scrollbar`] along the inside of a bordered frame whose corners have
/// `radius`: the bar ends where the corners begin to reach over it.
pub fn scrollbar_in_frame(radius: f32) -> iced::widget::scrollable::Scrollbar {
    let across = (radius - BORDER_WIDTH - SCROLLBAR_MARGIN).max(0.0);
    let reach = radius - (radius * radius - across * across).sqrt() - BORDER_WIDTH;
    #[expect(clippy::disallowed_methods, reason = "its place, not its looks")]
    scrollbar().padding(reach.max(0.0).ceil())
}

/// Reserves the vertical scrollbar's rail inside `padding`.
///
/// Every vertical scrollable insets its content this way rather than letting
/// the thumb float over it. `Scrollbar::spacing` reserves the rail only while
/// the content overflows, so a list would shift sideways as it grows past its
/// viewport. A table uses it for the rail beneath, where nothing shifts.
pub fn with_vertical_rail(padding: Padding) -> Padding {
    Padding {
        right: padding.right + SCROLLBAR_GUTTER,
        ..padding
    }
}

/// `content` scrolling up and down, as wide as the area less the scrollbar's
/// rail: for text or rows with no padding of their own to hold the rail.
///
/// It keeps the text color around it, which cosmic's default container would
/// replace.
pub fn scrolled<'a, Message: 'a>(
    content: impl Into<cosmic::Element<'a, Message>>,
) -> iced::widget::Scrollable<'a, Message, Theme, cosmic::Renderer> {
    widget::scrollable(
        widget::container(content)
            .padding(with_vertical_rail(Padding::ZERO))
            .width(iced::Length::Fill)
            .class(transparent()),
    )
    .width(iced::Length::Fill)
}

/// Reserves the horizontal scrollbar's rail inside `padding`.
pub fn with_horizontal_rail(padding: Padding) -> Padding {
    Padding {
        bottom: padding.bottom + SCROLLBAR_GUTTER,
        ..padding
    }
}

/// Reserves both rails, leaving the bottom-right junction clear of content.
pub fn with_both_rails(padding: Padding) -> Padding {
    with_horizontal_rail(with_vertical_rail(padding))
}

/// How wide the model picker's popup is.
///
/// A picker is sized to the identifiers it lists rather than to the pane it
/// hangs off: a provider offering `claude-sonnet-4-5-20250929` needs about
/// this much, and a list that took its width from the pane put a three-word
/// label on a row several hundred points long. It is a fixed width rather
/// than a ceiling because a popup's content is free to fill the space it is
/// given, and a panel that hugged its widest row would change width with
/// every keystroke of the query.
pub const MODEL_POPUP_WIDTH: f32 = 296.0;
/// How tall the model list is allowed to grow before it scrolls.
pub const MODEL_POPUP_CEILING: f32 = 280.0;
/// How wide the permissions popover grows before capping.
pub const PERMISSIONS_POPOVER_WIDTH: f32 = 380.0;

/// Canonical layout rhythm shared by structured popovers (pickers, menus,
/// option lists) so headers, search fields, tabs, section labels, rows and
/// footers snap to one alignment grid and keep concentric corner radii
/// (`RADIUS_M - POPOVER_INSET == RADIUS_S`).
pub const POPOVER_INSET: f32 = space::XS;
pub const POPOVER_ROW_INSET_X: f32 = space::S;
pub const POPOVER_ROW_GAP: f32 = space::XXS;
pub const POPOVER_SECTION_GAP: f32 = space::S;

/// The leading and trailing inset of a header toolbar, and the gap between the
/// control groups inside it.
///
/// A header reads as a single rhythm: the inset that holds its first group off
/// the window edge is the same measure as the gap between two groups, so one
/// number describes both. Naming it here is what stops an embedding shell from
/// adding a second, different inset of its own on top of the toolbar's.
pub const TOOLBAR_INSET: f32 = space::M;
pub const TOOLBAR_GROUP_SPACING: f32 = TOOLBAR_INSET;

/// Room for the widest label a counter wedged between two step controls can
/// hold, so the control after it does not move as the count changes.
pub const STEPPER_LABEL_WIDTH: f32 = GRID_UNIT * 12.0;

/// The fill of a surface that floats above the workbench: in dark themes, the
/// container's component colour laid over the window's background; in light
/// themes, a crisp lifted near-white tinted gently by the theme's canvas so
/// floating popovers and menus always read as elevated *above* the page rather
/// than dropping darker than it. Always opaque, even under a theme whose own
/// background is translucent, so nothing beneath shows through its text.
pub fn floating_fill(theme: &Theme) -> Color {
    let bottom: Color = theme.cosmic().background(false).base.into();
    if !theme.cosmic().is_dark {
        return mix(Color::WHITE, bottom, 0.12);
    }
    let top: Color = theme.current_container().component.base.into();
    let alpha = top.a + bottom.a * (1.0 - top.a);
    if alpha <= f32::EPSILON {
        return Color { a: 1.0, ..bottom };
    }
    let mix_channel = |top_channel: f32, bottom_channel: f32| {
        (top_channel * top.a + bottom_channel * bottom.a * (1.0 - top.a)) / alpha
    };
    Color {
        r: mix_channel(top.r, bottom.r),
        g: mix_channel(top.g, bottom.g),
        b: mix_channel(top.b, bottom.b),
        a: 1.0,
    }
}

/// The surface of anything that floats above the workbench: a popover, a
/// menu, a tooltip.
///
/// One treatment for all of them - the component fill, a hairline edge and a
/// soft drop shadow - so a floating surface is recognised as one before its
/// content is read. Its radius is concentric with the controls it holds at
/// the [`space::XS`] inset its content is given.
pub fn elevated() -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(|theme| {
        let component = &theme.current_container().component;
        widget::container::Style {
            background: Some(iced::Background::Color(floating_fill(theme))),
            text_color: Some(component.on.into()),
            icon_color: Some(component.on.into()),
            border: iced::Border {
                color: elevated_border(theme),
                width: BORDER_WIDTH,
                radius: RADIUS_M.into(),
            },
            shadow: elevation_shadow(theme),
            ..Default::default()
        }
    })
}

/// The shadow under an [`elevated`] surface. Kept as a constant for callers
/// without a theme handle; prefer [`elevation_shadow`] so dark and light
/// surfaces get appropriately calibrated depth.
pub const ELEVATION: iced::Shadow = iced::Shadow {
    color: Color::from_rgba(0.0, 0.0, 0.0, 0.36),
    offset: iced::Vector::new(0.0, 6.0),
    blur_radius: 20.0,
};

/// Theme-calibrated elevation shadow for floating surfaces (popovers, select
/// menus, floating panels). Dark themes need deeper alpha to separate a dark
/// elevated card from a dark pane; light themes stay crisp and airy.
pub fn elevation_shadow(theme: &Theme) -> iced::Shadow {
    if theme.cosmic().is_dark {
        iced::Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.48),
            offset: iced::Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        }
    } else {
        iced::Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.14),
            offset: iced::Vector::new(0.0, 6.0),
            blur_radius: 20.0,
        }
    }
}

/// A pane docked against the window's leading edge, on COSMIC's Primary
/// layer.
///
/// `Container::Primary` rounds all four corners for a card floating in a
/// layout. A navigation pane runs the full height of the window and meets its
/// neighbour at an edge, so a rounded corner there only notches the frame:
/// against the content beside it and the status bar beneath it. Only the
/// top-left corner is the window's own, so it alone follows the window: round
/// as libcosmic rounds a floating window, square when the window is
/// maximized or tiled. The layer's fill and ink are unchanged.
pub fn docked_primary(window_rounded: bool) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| widget::container::Style {
        border: iced::Border {
            radius: iced::border::Radius::default().top_left(if window_rounded {
                window_corner_radius(theme)
            } else {
                0.0
            }),
            ..iced::Border::default()
        },
        ..cosmic::theme::Container::primary(theme.cosmic(), theme.transparent)
    })
}

/// A docked pane's content on its Primary fill, as [`docked_primary`] draws
/// it: the navigation pane at the window's leading edge and an inspector at
/// its trailing side. The window reads as navigation, content and inspector
/// by fill alone.
///
/// It also draws its content on that layer, so every color mixed from
/// [`base`], such as a hover, a selection, a hairline or an overflow fade, is
/// mixed from the Primary fill it sits on rather than from the window's, and
/// a selected row looks the same on either side of the window.
/// `window_rounded` rounds the top-left corner, which only the navigation
/// pane's is the window's own.
pub fn docked_primary_layer<'a, Message: 'static>(
    content: impl Into<cosmic::Element<'a, Message>>,
    window_rounded: bool,
) -> cosmic::widget::LayerContainer<'a, Message, cosmic::Renderer> {
    cosmic::widget::layer_container(content)
        .layer(cosmic::cosmic_theme::Layer::Primary)
        .class(docked_primary(window_rounded))
}

/// A bar of the window's own frame: `content` on [`chrome`], and on the
/// Primary layer so what it holds is mixed from that fill. `corners` picks,
/// from the window's radius, which of them are the window's.
pub fn chrome_layer<'a, Message: 'static>(
    content: impl Into<cosmic::Element<'a, Message>>,
    corners: impl Fn(f32) -> iced::border::Radius + 'static,
) -> cosmic::widget::LayerContainer<'a, Message, cosmic::Renderer> {
    cosmic::widget::layer_container(content)
        .layer(cosmic::cosmic_theme::Layer::Primary)
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(chrome(theme))),
                border: iced::Border {
                    radius: corners(window_corner_radius(theme)),
                    ..iced::Border::default()
                },
                ..cosmic::theme::Container::primary(theme.cosmic(), false)
            }
        }))
}

/// The radius libcosmic gives a floating window's corners
/// (`cosmic::app::Application::view_main`), so content painted into a window
/// corner meets the window's outline instead of squaring it off.
pub fn window_corner_radius(theme: &cosmic::Theme) -> f32 {
    let radius = theme.cosmic().radius_s()[0];
    if radius < 4.0 { radius } else { radius + 4.0 }
}

/// An alignment-only container class.
///
/// COSMIC's default transparent container resets the ink it inherits. A
/// wrapper that only centers or pads must instead pass its parent's text and
/// icon colors through, or a button's status tone never reaches its glyph.
pub fn transparent() -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(|_| widget::container::Style::default())
}

/// The blank every button style starts from.
///
/// `button::Style::new()` reads one radius from the process-global theme,
/// which costs a lock on every style resolution of every button in a frame.
/// The shell sets its own radius, so it starts from this instead.
pub fn button_style() -> widget::button::Style {
    widget::button::Style {
        shadow_offset: iced::Vector::ZERO,
        background: None,
        overlay: None,
        border_radius: RADIUS_S.into(),
        border_width: 0.0,
        border_color: Color::TRANSPARENT,
        outline_width: 0.0,
        outline_color: Color::TRANSPARENT,
        icon_color: None,
        text_color: None,
    }
}

pub fn horizontal_rule<'a, Message: 'a>() -> cosmic::Element<'a, Message> {
    crate::separator::horizontal()
}

/// The line between the window's chrome and the panes; see [`chrome_rule`].
/// It always takes its thickness, so chrome is as tall in every theme.
pub fn chrome_horizontal_rule<'a, Message: 'a>() -> cosmic::Element<'a, Message> {
    crate::separator::chrome_horizontal()
}

pub fn vertical_rule<'a, Message: 'a>() -> cosmic::Element<'a, Message> {
    crate::separator::vertical()
}

#[cfg(test)]
mod scrollbar_tests {
    use super::*;
    use iced::widget::scrollable::{Catalog, Direction, Status};

    /// A scrollable that names no scrollbar gets the measures its content is
    /// inset by, which are also what the terminal's grid leaves free, and no
    /// track.
    #[test]
    fn the_default_scrollbar_is_the_apps() {
        #[expect(clippy::disallowed_methods, reason = "the measures themselves")]
        let measured = iced::widget::scrollable::Scrollbar::default()
            .width(SCROLLBAR_THUMB_WIDTH)
            .scroller_width(SCROLLBAR_THUMB_WIDTH)
            .margin(SCROLLBAR_MARGIN);
        assert_eq!(scrollbar(), measured);
        assert_eq!(Direction::default(), Direction::Vertical(measured));

        for theme in [Theme::dark(), Theme::light()] {
            let style = theme.style(
                &<Theme as Catalog>::default(),
                Status::Active {
                    is_horizontal_scrollbar_disabled: false,
                    is_vertical_scrollbar_disabled: false,
                },
            );
            assert_eq!(style.vertical_rail.background, None);
            assert_eq!(style.horizontal_rail, style.vertical_rail);
        }
    }
}
