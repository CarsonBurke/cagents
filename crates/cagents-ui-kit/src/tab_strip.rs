//! Shared horizontal tab chrome used by cagents and ceditor.

use cosmic::iced::Length;
use cosmic::iced::widget::scrollable;
use cosmic::{Element, widget};

use crate::design;

mod focus_outline;
pub use focus_outline::focus_outline;

/// Gap between adjacent tabs. A caller computing a reveal offset needs the
/// same pitch the strip lays out with.
pub const SPACING: f32 = 4.0;

/// Content inset at each end of the scrolling row. It scrolls with the tabs;
/// reveal and reorder coordinates include the leading inset.
pub const EDGE_INSET: f32 = 8.0;

/// The narrowest tabs get before the strip scrolls rather than squeezing
/// them further: enough for a mark, a few characters of title and, on the
/// focused or hovered tab, its close control.
pub const SHRUNK_TAB_WIDTH: f32 = 112.0;

/// How many tabs a strip too narrow for [`SHRUNK_TAB_WIDTH`] tabs still keeps
/// in view at once, at no less than [`NARROWEST_TAB_WIDTH`] each.
const TABS_IN_NARROW_VIEW: f32 = 4.0;
const NARROWEST_TAB_WIDTH: f32 = 56.0;

/// The width `count` tabs share in a strip `room` wide, when `natural` is
/// the width that shows every title.
///
/// The tabs take `natural` while the row fits, and once it doesn't they
/// shrink evenly to fill the strip, as a browser's do, rather than to a
/// fixed compact width that leaves most of a wide strip empty. Below
/// [`SHRUNK_TAB_WIDTH`] the strip scrolls instead; a strip too narrow for
/// four such tabs shares its room among four.
pub fn shared_tab_width(count: usize, natural: f32, room: f32) -> f32 {
    let share = |tabs: f32| (room - 2.0 * EDGE_INSET) / tabs - SPACING;
    let fitting = share(count.max(1) as f32);
    if fitting >= natural {
        return natural;
    }
    let scrolling = share(TABS_IN_NARROW_VIEW).min(SHRUNK_TAB_WIDTH);
    fitting.max(scrolling).max(NARROWEST_TAB_WIDTH)
}

/// Where a strip scrolled to `offset` scrolls to show the tab at `index`
/// whole, moving as little as it can, or `None` when the tab is already in
/// view.
///
/// The strip lays out `count` tabs `width` wide, [`SPACING`] apart, between
/// [`EDGE_INSET`]s, with `trailing` after them, such as a new tab control,
/// and shows `viewport` of that row. The tab is kept
/// [`OVERFLOW_FADE`](crate::interaction::OVERFLOW_FADE) clear of an edge
/// where the strip fades, so a revealed tab never reads as cut off; at the
/// row's own ends there is no fade, and the tab may reach the inset.
///
/// A tab already in view stays where it is whatever the offset, even one
/// past the row's end, as while the pointer holds a strip's extent after a
/// close: scrolling then would slide the tabs out from under the pointer.
pub fn reveal_offset(
    index: usize,
    count: usize,
    width: f32,
    trailing: f32,
    viewport: f32,
    offset: f32,
) -> Option<f32> {
    let pitch = width + SPACING;
    let content = 2.0 * EDGE_INSET + count as f32 * pitch + trailing;
    let max = (content - viewport).max(0.0);
    let margin = crate::interaction::OVERFLOW_FADE;
    let leading = EDGE_INSET + index as f32 * pitch;
    // Each fade is as deep as what lies past its edge, up to `margin`.
    let leading_fade = offset.clamp(0.0, margin);
    let trailing_fade = (content - offset - viewport).clamp(0.0, margin);
    if leading >= offset + leading_fade && leading + width <= offset + viewport - trailing_fade {
        return None;
    }
    // The least and greatest offsets that keep the tab clear of both fades;
    // a tab too wide for both keeps its start in view.
    let least = (leading + width + margin - viewport).clamp(0.0, max);
    let greatest = (leading - margin).clamp(0.0, max);
    let target = if least > greatest {
        greatest
    } else {
        offset.clamp(least, greatest)
    };
    ((target - offset).abs() >= 0.5).then_some(target)
}

/// A tab's surface. The focused pane's tab is the selected one. A hovered tab
/// lifts by less, so the tab under the pointer never reads as a second
/// focused pane.
pub fn tab_style(theme: &cosmic::Theme, selected: bool, hovered: bool) -> widget::container::Style {
    let fill = if selected {
        Some(crate::ui_controls::selected_fill(theme))
    } else {
        hovered.then(|| crate::ui_controls::hover_fill(theme))
    };
    widget::container::Style {
        background: fill.map(cosmic::iced::Background::Color),
        border: cosmic::iced::Border {
            radius: theme.cosmic().corner_radii.radius_s.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The button around a tab's mark and title, which draws no surface of its
/// own in any state. The tab around it owns the fill, in [`tab_style`], and
/// the keyboard's cue, in [`focus_outline`]: either drawn here would be a
/// box inside the tab that stops short of the tab's other controls.
pub fn title_style() -> cosmic::theme::Button {
    fn appearance(theme: &cosmic::Theme) -> widget::button::Style {
        widget::button::Style {
            icon_color: Some(design::muted_icon_color(theme)),
            ..widget::button::Style::new()
        }
    }
    cosmic::theme::Button::Custom {
        active: Box::new(|_, theme| appearance(theme)),
        disabled: Box::new(|_| widget::button::Style::new()),
        hovered: Box::new(|_, theme| appearance(theme)),
        pressed: Box::new(|_, theme| appearance(theme)),
    }
}

/// Wraps a tab so a middle click closes it without changing left-click
/// selection behavior.
pub fn middle_click_close<'a, Message: Clone + 'a>(
    content: impl Into<Element<'a, Message>>,
    close: Message,
) -> Element<'a, Message> {
    widget::mouse_area(content).on_middle_press(close).into()
}

/// Renders the shared horizontally scrolling tab strip.
pub fn horizontal<'a, Message: 'a>(
    id: widget::Id,
    tab_row: Vec<Element<'a, Message>>,
    row_height: f32,
    header_height: f32,
) -> Element<'a, Message> {
    strip(id, tab_row, row_height, header_height, None, None)
}

/// [`horizontal`], plus the scroll offset reported back on every change.
///
/// A caller that reveals a tab needs the offset it is revealing from: the
/// native scrollable only accepts absolute offsets, so without this a "reveal"
/// snaps an already-visible tab to the viewport edge.
pub fn horizontal_with_scroll<'a, Message: 'a>(
    id: widget::Id,
    tab_row: Vec<Element<'a, Message>>,
    row_height: f32,
    header_height: f32,
    on_scroll: impl Fn(scrollable::Viewport) -> Message + 'a,
) -> Element<'a, Message> {
    strip(
        id,
        tab_row,
        row_height,
        header_height,
        Some(Box::new(on_scroll)),
        None,
    )
}

type OnScroll<'a, Message> = Box<dyn Fn(scrollable::Viewport) -> Message + 'a>;

/// The width the tabs `shown`, which share one width, are drawn at in a
/// strip `available` wide: `live`, what they would take now, unless the
/// pointer holds the strip at a width it had (see
/// [`crate::interaction::hover_hold::HeldWidth`]).
pub fn tab_width(
    hold: Option<&crate::interaction::hover_hold::HeldWidth<crate::model::CardId>>,
    live: f32,
    shown: &[crate::model::CardId],
    available: f32,
) -> f32 {
    hold.map_or(live, |hold| hold.width(live, available, shown))
}

/// How a strip whose owner holds its tabs' width hears the pointer come and
/// go; see [`crate::interaction::hover_region`].
pub struct Hover<'a, Message> {
    /// Whether the owner holds the strip now.
    pub held: bool,
    pub on_hover: Box<dyn Fn(bool) -> Message + 'a>,
}

pub struct Reordering<'a, Message> {
    pub order: Vec<crate::model::CardId>,
    pub tab_width: f32,
    pub enabled: bool,
    pub select: Box<dyn Fn(crate::model::CardId) -> Message + 'a>,
    pub dropped: Box<dyn Fn(crate::model::CardId, Option<crate::model::CardId>) -> Message + 'a>,
}

pub fn reorderable<'a, Message: 'a>(
    id: widget::Id,
    tab_row: Vec<Element<'a, Message>>,
    row_height: f32,
    header_height: f32,
    on_scroll: Option<OnScroll<'a, Message>>,
    reordering: Reordering<'a, Message>,
    hover: Option<Hover<'a, Message>>,
) -> Element<'a, Message> {
    let strip = strip(
        id,
        tab_row,
        row_height,
        header_height,
        on_scroll,
        Some(reordering),
    );
    match hover {
        Some(Hover { held, on_hover }) => crate::interaction::hover_region(strip, held, on_hover),
        None => strip,
    }
}

fn strip<'a, Message: 'a>(
    id: widget::Id,
    tab_row: Vec<Element<'a, Message>>,
    row_height: f32,
    header_height: f32,
    on_scroll: Option<OnScroll<'a, Message>>,
    reordering: Option<Reordering<'a, Message>>,
) -> Element<'a, Message> {
    let row = widget::row::with_children(tab_row)
        .spacing(SPACING)
        .padding([0.0, EDGE_INSET])
        .align_y(cosmic::iced::Alignment::Center)
        .height(row_height);
    let row = match reordering {
        Some(config) => crate::reorder::strip(
            row,
            config
                .order
                .into_iter()
                .enumerate()
                .map(|(index, id)| crate::reorder::Item {
                    id,
                    start: EDGE_INSET + index as f32 * (config.tab_width + SPACING),
                    width: config.tab_width,
                })
                .collect(),
            false,
            config.enabled,
            None,
            config.select,
            config.dropped,
        ),
        None => row.into(),
    };
    // Every strip keeps its room while the pointer is on it, so a tab
    // closed near the end of a scrolled strip does not slide the rest under
    // the pointer as the strip clamps its offset.
    let row = crate::interaction::hover_hold::hold_extent(row);
    let mut tabs = widget::scrollable::horizontal(row)
        .id(id)
        // No scrollbar rail: the thumb is suppressed outright, so there is nothing
        // for a tab to be overlapped by. `overflow_fade_x` is what tells the
        // reader that the strip continues past the edge, and it needs the tabs to
        // reach that edge to fade them.
        .direction(scrollable::Direction::Horizontal(
            scrollable::Scrollbar::hidden(),
        ))
        .width(Length::Fill)
        .height(row_height);
    if let Some(on_scroll) = on_scroll {
        tabs = tabs.on_scroll(on_scroll);
    }
    widget::container(crate::interaction::overflow_fade_x(
        crate::interaction::horizontal_wheel(tabs),
    ))
    .center_y(Length::Fill)
    // Callers pass the nominal header height; the bar that receives the strip
    // spends `BORDER_WIDTH` of it on the rule beneath. Reserving it here keeps
    // the strip from standing one pixel taller than the bar containing it.
    .height((header_height - design::BORDER_WIDTH).max(0.0))
    .width(Length::Fill)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree, operation},
    };
    use cosmic::iced::{Rectangle, Size, Vector};

    #[test]
    fn whole_tab_hover_is_visible_and_preserves_selection() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let fill = |selected, hovered| tab_style(&theme, selected, hovered).background;
            assert!(fill(false, false).is_none());
            assert!(fill(false, true).is_some());
            assert_eq!(fill(true, true), fill(true, false));
            // The tab under the pointer must not look like the focused
            // pane's.
            assert_ne!(fill(false, true), fill(true, false));
        }
    }

    #[test]
    fn a_tabs_title_paints_no_box_inside_the_tab() {
        let cosmic::theme::Button::Custom {
            active,
            hovered,
            pressed,
            ..
        } = title_style()
        else {
            unreachable!();
        };
        let theme = cosmic::Theme::dark();
        for appearance in [active, hovered, pressed] {
            for focused in [false, true] {
                let style = appearance(focused, &theme);
                assert!(style.background.is_none());
                assert_eq!((style.border_width, style.outline_width), (0.0, 0.0));
            }
        }
    }

    /// The room `count` tabs `width` wide take, insets included.
    fn row(count: usize, width: f32) -> f32 {
        count as f32 * (width + SPACING) + 2.0 * EDGE_INSET
    }

    #[test]
    fn tabs_keep_their_natural_width_while_the_row_fits() {
        assert_eq!(shared_tab_width(7, 300.0, row(7, 300.0)), 300.0);
        assert_eq!(shared_tab_width(1, 420.0, 2_400.0), 420.0);
    }

    #[test]
    fn a_full_row_shrinks_evenly_to_fill_the_strip_instead_of_collapsing() {
        // Seven tabs whose titles want 420 px in a 2,200 px strip, as in a
        // window about 2,500 px wide: they share the strip, far wider than
        // the compact width they used to drop to.
        let width = shared_tab_width(7, 420.0, 2_200.0);
        assert!((row(7, width) - 2_200.0).abs() < 0.01, "fills the strip");
        assert!(width > 300.0, "{width}");
        // Shrinking is continuous: just short of fitting costs a sliver.
        let fits = row(7, 420.0);
        assert!(shared_tab_width(7, 420.0, fits - 1.0) > 419.0);
        // And never grows as the strip narrows.
        // Nor jumps, across the scrolling floor and with few tabs or many.
        for count in [1, 3, 9] {
            let mut last = shared_tab_width(count, 380.0, 3_000.0);
            for room in (100..3_000).rev().map(|room| room as f32) {
                let width = shared_tab_width(count, 380.0, room);
                assert!(width <= last + 0.001, "{count} in {room}: {width} > {last}");
                assert!(
                    last - width <= 1.001,
                    "{count} in {room}: {last} to {width}"
                );
                last = width;
            }
        }
    }

    #[test]
    fn many_tabs_scroll_at_a_legible_width_and_a_narrow_strip_keeps_four_in_view() {
        assert_eq!(shared_tab_width(30, 420.0, 1_200.0), SHRUNK_TAB_WIDTH);
        let room = 400.0;
        let width = shared_tab_width(30, 420.0, room);
        assert!(width < SHRUNK_TAB_WIDTH);
        assert!((row(4, width) - room).abs() < 0.01, "four tabs in view");
        assert_eq!(shared_tab_width(30, 420.0, 100.0), NARROWEST_TAB_WIDTH);
    }

    #[test]
    fn revealing_a_tab_scrolls_just_far_enough_to_show_it_clear_of_the_fades() {
        let margin = crate::interaction::OVERFLOW_FADE;
        // Eleven 112 px tabs and a 32 px control in a 600 px strip.
        let reveal = |index, offset| reveal_offset(index, 11, 112.0, 32.0, 600.0, offset);
        let max = 2.0 * EDGE_INSET + 11.0 * (112.0 + SPACING) + 32.0 - 600.0;
        // In view, clear of the fades: no scroll at all.
        assert_eq!(reveal(1, 0.0), None);
        assert_eq!(reveal(5, 400.0), None);
        // Past the trailing edge: its end comes to rest one fade inside it.
        let leading = |index: usize| EDGE_INSET + index as f32 * (112.0 + SPACING);
        let target = reveal(6, 0.0).unwrap();
        assert!((leading(6) + 112.0 + margin - (target + 600.0)).abs() < 0.01);
        // Before the leading edge: its start comes to rest one fade inside.
        let target = reveal(2, max).unwrap();
        assert!((target - (leading(2) - margin)).abs() < 0.01);
        // Under a fade counts as hidden: a tab cut at the edge is revealed.
        assert!(reveal(5, leading(5) + 112.0 - 600.0 + margin / 2.0).is_some());
        // The row's ends have no fade to keep clear of.
        assert_eq!(reveal(0, 30.0), Some(0.0));
        assert_eq!(reveal(10, max), None);
        // The last tab still clears the new tab control's fade.
        let last = reveal(10, 0.0).unwrap();
        assert!((last - (leading(10) + 112.0 + margin - 600.0)).abs() < 0.01);
        assert!(last <= max);
        // A row that fits never scrolls, and settles back from an offset it
        // no longer has.
        assert_eq!(reveal_offset(2, 3, 112.0, 32.0, 600.0, 0.0), None);
        assert_eq!(reveal_offset(0, 3, 112.0, 32.0, 600.0, 40.0), Some(0.0));
        // A strip held past its end after a close stays put for a tab in
        // view, rather than settling under the pointer.
        assert_eq!(reveal_offset(2, 3, 112.0, 32.0, 600.0, 40.0), None);
        assert_eq!(reveal(9, max + 116.0), None);
        // A tab wider than the strip keeps its start in view.
        let wide = reveal_offset(1, 3, 900.0, 32.0, 600.0, 0.0).unwrap();
        assert!((wide - (EDGE_INSET + 904.0 - margin)).abs() < 0.01);
    }

    #[test]
    fn view_tab_click_survives_rebuild_between_press_and_release_inside_horizontal_strip() {
        use cosmic::iced::advanced::{Shell, clipboard};
        use cosmic::iced::{Event, Point, mouse};
        fn tabs() -> Element<'static, u8> {
            horizontal(
                widget::Id::new("fixture-native-tabs"),
                vec![
                    crate::ui_controls::quiet_tab(
                        crate::ui_controls::QuietTab {
                            label: "Main".into(),
                            limit: None,
                            suffix: None,
                            description: "Main conversation".into(),
                            selected: true,
                            id: None,
                            on_press: Some(0),
                        },
                        None,
                    ),
                    crate::ui_controls::quiet_tab(
                        crate::ui_controls::QuietTab {
                            label: "Native · Reviewer".into(),
                            limit: Some(24),
                            suffix: None,
                            description: "Native child".into(),
                            selected: false,
                            id: None,
                            on_press: Some(1),
                        },
                        Some(crate::ui_controls::passive_icon(
                            crate::ui_controls::Icon::AgentWaiting,
                            design::COMPACT_ICON_SIZE,
                        )),
                    ),
                ],
                crate::ui_controls::view_tab_height(true),
                crate::ui_controls::view_tab_height(true) + design::BORDER_WIDTH,
            )
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut view = tabs();
        let mut tree = Tree::new(view.as_widget());
        let limits = layout::Limits::new(Size::ZERO, Size::new(600.0, 800.0));
        let mut node = view
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .move_to(Point::new(0.0, 500.0));
        let accessible =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let bounds = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .find(|node| node.node().label() == Some("Native child"))
            .and_then(|node| node.node().bounds())
            .expect("native child button is mounted");
        let pointer = Point::new(
            (bounds.x0 + bounds.x1) as f32 / 2.0,
            (bounds.y0 + bounds.y1) as f32 / 2.0,
        );
        let viewport = Rectangle::with_size(Size::new(600.0, 800.0));
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: pointer }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        ] {
            view.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(pointer),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        assert!(messages.is_empty());
        view = tabs();
        tree.diff(view.as_widget_mut());
        node = view
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .move_to(Point::new(0.0, 500.0));
        view.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Layout::new(&node),
            mouse::Cursor::Available(pointer),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert_eq!(
            messages,
            vec![1],
            "a native child tab remains clickable across the redraw caused by pressing it"
        );
    }

    #[test]
    fn horizontal_viewport_reaches_strip_edges_and_inset_belongs_to_content() {
        #[derive(Default)]
        struct Probe {
            bounds: Option<(Rectangle, Rectangle)>,
        }
        impl Operation for Probe {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: Rectangle,
                content: Rectangle,
                _: Vector,
                _: &mut dyn operation::Scrollable,
            ) {
                self.bounds = Some((bounds, content));
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut strip: Element<'_, ()> = horizontal(
            widget::Id::unique(),
            vec![widget::Space::new().width(500).height(24).into()],
            24.0,
            32.0,
        );
        let mut tree = Tree::new(strip.as_widget());
        let node = strip.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 32.0)),
        );
        let mut probe = Probe::default();
        strip
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut probe);
        let (viewport, content) = probe.bounds.expect("scrollable tab strip");
        assert_eq!(viewport.x, 0.0);
        assert_eq!(viewport.width, 300.0);
        assert_eq!(content.width, 500.0 + 2.0 * EDGE_INSET);
    }
}
