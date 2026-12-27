//! A pane's row of text tabs.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};

use crate::{
    design::{self, space},
    interaction::tooltip,
    ui_controls::{hover_fill, pressed_fill, selected_fill},
};

/// One entry of a [`view_tabs`] bar.
pub struct ViewTab<'a, Message> {
    /// The short visible name.
    pub label: Cow<'a, str>,
    /// The accessible name and tooltip, which say what the label cannot fit.
    pub description: Cow<'a, str>,
    /// How many rows the view holds, drawn as a [`count_badge`] after the
    /// label, in its tone.
    ///
    /// [`count_badge`]: crate::ui_controls::count_badge
    pub count: Option<(Cow<'a, str>, crate::ui_controls::CountTone)>,
    pub selected: bool,
    pub id: Option<widget::Id>,
    /// What choosing the tab raises. The selected tab publishes nothing:
    /// choosing the view already on screen is not an intent. In
    /// [`nested_view_tabs`] it returns from a page open beneath the view.
    pub on_press: Option<Message>,
}

impl<'a, Message> ViewTab<'a, Message> {
    /// The tab, raising what `map` makes of its message.
    pub fn map<Other>(self, map: impl FnOnce(Message) -> Other) -> ViewTab<'a, Other> {
        ViewTab {
            label: self.label,
            description: self.description,
            count: self.count,
            selected: self.selected,
            id: self.id,
            on_press: self.on_press.map(map),
        }
    }
}

/// A pane's single row of text tabs.
///
/// Views of one pane are peers, so they are words on one baseline rather than
/// unlabeled glyphs in a boxed selector: the selected view reads from its
/// filled surface and full-strength label, the others stay quiet until
/// hovered. Nothing else belongs in the row; a view's own options live in the
/// pane's header, beside the identity they act on.
///
/// `compact` tightens each tab's inset for a narrow pane. Tabs that still do
/// not fit wrap onto a line beneath, each whole, and the row is only as wide
/// as its tabs, so the controls after it in a [`pane_toolbar`] can share
/// its line. Only a tab wider than the pane by itself is clipped.
///
/// [`pane_toolbar`]: crate::ui_controls::pane_toolbar
pub fn view_tabs<'a, Message: Clone + 'a>(
    tabs: Vec<ViewTab<'a, Message>>,
    compact: bool,
) -> Element<'a, Message> {
    tab_row(tabs, compact, false)
}

/// [`view_tabs`] for views that open pages beneath themselves, such as a
/// detail or a single record. The selected tab keeps the press message its
/// caller gives it, which returns the view to its root while a page is open
/// beneath it. With nothing open the caller passes none, so choosing the view
/// already on screen is still never an intent.
pub fn nested_view_tabs<'a, Message: Clone + 'a>(
    tabs: Vec<ViewTab<'a, Message>>,
    compact: bool,
) -> Element<'a, Message> {
    tab_row(tabs, compact, true)
}

fn tab_row<'a, Message: Clone + 'a>(
    tabs: Vec<ViewTab<'a, Message>>,
    compact: bool,
    returns: bool,
) -> Element<'a, Message> {
    // A tab's count comes, grows and goes with what its view holds; while
    // the pointer is on the row, the tabs keep their widths so none slides
    // under it.
    let row = crate::interaction::hover_hold::held_wrapping_row(
        tabs.into_iter()
            .map(|tab| tab_button(tab, compact, returns))
            .collect(),
        space::XS,
    );
    widget::container(row).clip(true).into()
}

/// A view tab; `returns` keeps a selected tab's press message.
fn tab_button<'a, Message: Clone + 'a>(
    tab: ViewTab<'a, Message>,
    compact: bool,
    returns: bool,
) -> Element<'a, Message> {
    let ViewTab {
        label,
        description,
        count,
        selected,
        id,
        on_press,
    } = tab;
    let mut content = widget::row::with_capacity(2)
        .spacing(space::S)
        .align_y(iced::Alignment::Center);
    let label = if compact {
        let caption = design::caption(label);
        if selected {
            caption.font(design::heading_font())
        } else {
            caption
        }
    } else if selected {
        design::heading(label)
    } else {
        design::body(label)
    };
    content = content.push(label.wrapping(iced::widget::text::Wrapping::None));
    // The count is drawn, so it is spoken too.
    let name: Cow<'a, str> = match &count {
        Some((count, _)) => format!("{description}: {count}").into(),
        None => description,
    };
    if let Some((count, tone)) = count {
        let tone = if selected && tone == crate::ui_controls::CountTone::Neutral {
            crate::ui_controls::CountTone::Selected
        } else {
            tone
        };
        content = content.push(crate::ui_controls::count_badge(count, tone));
    }
    let mut button = widget::button::custom(widget::container(content).center_y(Length::Fill))
        .class(view_tab_style(selected))
        .name(name.clone())
        .selected(selected)
        .current(selected)
        .padding([0.0, if compact { space::S } else { space::M }])
        .height(view_tab_height(compact))
        .on_press_maybe(if selected && !returns { None } else { on_press });
    if let Some(id) = id {
        button = button.id(id);
    }
    tooltip(button, name)
}

/// Views of one list drawn as small pills on one line, for a dense pane
/// where a full-height tab row would outweigh the list it switches: the
/// selected pill is filled, the others are quiet words until hovered. A
/// view's count is drawn inside its pill as plain figures after the label
/// ("Changes 1") rather than as a badge, and spoken with its
/// description, as a [`view_tabs`] count is.
///
/// The selected pill publishes nothing; choosing the view on screen is not
/// an intent. In a pane too narrow for every pill, the pills that do not
/// fit start another line rather than being cut off at its edge.
pub fn pill_tabs<'a, Message: Clone + 'a>(tabs: Vec<ViewTab<'a, Message>>) -> Element<'a, Message> {
    let row = crate::interaction::hover_hold::held_wrapping_row(
        tabs.into_iter().map(pill_tab).collect(),
        space::XXS,
    );
    // One line of pills keeps a dense row's height.
    widget::container(row)
        .padding([(design::DENSE_ROW_HEIGHT - PILL_TAB_HEIGHT) / 2.0, 0.0])
        .width(Length::Fill)
        .clip(true)
        .into()
}

/// The height of one [`pill_tabs`] pill.
const PILL_TAB_HEIGHT: f32 = design::COMPACT_CONTROL_SIZE;

/// The room either side of a [`pill_tabs`] pill's words, so an inspector no
/// wider than a narrow pane gives it holds a branch's four views on one line.
const PILL_TAB_INSET: f32 = 5.0;

fn pill_tab<'a, Message: Clone + 'a>(tab: ViewTab<'a, Message>) -> Element<'a, Message> {
    let ViewTab {
        label,
        description,
        count,
        selected,
        id,
        on_press,
    } = tab;
    let mut content = widget::row::with_capacity(2)
        .spacing(space::XS)
        .align_y(iced::Alignment::Center)
        .push(design::caption(label).wrapping(iced::widget::text::Wrapping::None));
    let name: Cow<'a, str> = match &count {
        Some((count, _)) => format!("{description}: {count}").into(),
        None => description,
    };
    if let Some((count, _)) = count {
        content = content.push(design::caption(count).wrapping(iced::widget::text::Wrapping::None));
    }
    let mut button = widget::button::custom(widget::container(content).center_y(Length::Fill))
        .class(tab_style(selected, PILL_TAB_HEIGHT / 2.0))
        .name(name.clone())
        .selected(selected)
        .current(selected)
        .padding([0.0, PILL_TAB_INSET])
        .height(PILL_TAB_HEIGHT)
        .on_press_maybe(if selected { None } else { on_press });
    if let Some(id) = id {
        button = button.id(id);
    }
    tooltip(button, name)
}

pub fn view_tab_height(compact: bool) -> f32 {
    if compact {
        design::COMPACT_CONTROL_SIZE
    } else {
        design::DENSE_ROW_HEIGHT
    }
}

/// [`control_style`]'s surface with a label tone: the selected tab keeps its
/// fill and full-strength label even though it publishes nothing, and the
/// rest read as quieter peers rather than as disabled controls. A hovered
/// peer lifts by less than the selected tab, and keyboard focus rings a tab
/// rather than filling it, so only the selected tab reads as selected. The
/// ring is drawn inside the tab: the row clips to the tabs' height, which
/// would cut an outline drawn outside them.
///
/// [`control_style`]: crate::ui_controls::control_style
fn view_tab_style(selected: bool) -> cosmic::theme::Button {
    tab_style(selected, design::RADIUS_S)
}

/// [`view_tab_style`] at a given corner radius; a pill rounds fully.
fn tab_style(selected: bool, radius: f32) -> cosmic::theme::Button {
    let appearance = move |focused: bool, theme: &cosmic::Theme| {
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        super::focus_ring_within(
            widget::button::Style {
                background: selected.then(|| iced::Background::Color(selected_fill(theme))),
                text_color: Some(if selected || keyboard_focused {
                    theme.current_container().component.on.into()
                } else {
                    design::muted_color(theme)
                }),
                border_radius: radius.into(),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| appearance(false, theme)),
        hovered: Box::new(move |focused, theme| {
            let base = appearance(focused, theme);
            widget::button::Style {
                background: base
                    .background
                    .or_else(|| Some(iced::Background::Color(hover_fill(theme)))),
                text_color: Some(theme.current_container().component.on.into()),
                ..base
            }
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(pressed_fill(theme))),
            ..appearance(focused, theme)
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #7962: a pane's view tabs that don't fit its width wrap beneath one
    /// another, each whole, as a candidate's Conversation, Commits and Files
    /// changed do in a pane beside a chat, rather than clip the last.
    #[test]
    fn view_tabs_and_pills_wrap_whole_in_a_narrow_pane() {
        fn tabs() -> Vec<ViewTab<'static, ()>> {
            [
                ("Conversation", "What happened", Some("12")),
                ("Commits", "The commits its base does not have", Some("3")),
                ("Files changed", "What it changes", Some("27")),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (label, description, count))| ViewTab {
                label: label.into(),
                description: description.into(),
                count: count.map(|count| (count.into(), crate::ui_controls::CountTone::Neutral)),
                selected: index == 0,
                id: None,
                on_press: (index != 0).then_some(()),
            })
            .collect()
        }
        let rows: [(&str, fn() -> Element<'static, ()>); 2] = [
            ("view tabs", || view_tabs(tabs(), true)),
            ("pill tabs", || pill_tabs(tabs())),
        ];
        for (kind, row) in rows {
            let names = crate::ui_controls::accessibility_probe::assert_controls_whole(
                row,
                1200.0,
                &[360.0, 285.0, 160.0],
            );
            assert_eq!(names.len(), 3, "{kind}: {names:?}");
            let wide = crate::ui_controls::accessibility_probe::control_bounds(row(), 1200.0);
            let narrow = crate::ui_controls::accessibility_probe::control_bounds(row(), 160.0);
            assert!(
                wide.iter().all(|(_, bounds)| bounds.y == wide[0].1.y),
                "{kind}: one line when they fit: {wide:?}"
            );
            assert!(narrow[2].1.y > narrow[0].1.y, "{kind}: {narrow:?}");
        }
    }

    /// A pane's inspector switches between four views of a branch, which share
    /// a line, with dozens of files changed, at the least a narrow pane gives
    /// it. One dragged narrower than that wraps them.
    #[test]
    fn a_branchs_views_share_a_line_in_a_narrow_inspector() {
        let row = || {
            pill_tabs(
                ["Changes", "Branch", "History", "Files"]
                    .into_iter()
                    .map(|label| ViewTab {
                        label: label.into(),
                        description: label.into(),
                        count: (label == "Changes")
                            .then(|| ("28".into(), crate::ui_controls::CountTone::Neutral)),
                        selected: label == "Changes",
                        id: None,
                        on_press: (label != "Changes").then_some(()),
                    })
                    .collect(),
            )
        };
        // The gaps either side of the card, and its rows' gutters.
        let room = design::INSPECTOR_NARROW_WIDTH - 2.0 * space::S - 2.0 * design::list::GUTTER;
        let tabs = crate::ui_controls::accessibility_probe::control_bounds(row(), room);
        assert_eq!(tabs.len(), 4, "{tabs:?}");
        assert!(
            tabs.iter().all(|(_, bounds)| bounds.y == tabs[0].1.y),
            "{room} px: {tabs:?}"
        );
    }

    #[test]
    fn the_current_tab_says_it_is_selected() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let tabs = || {
            ["Commits", "Files"]
                .into_iter()
                .map(|label| ViewTab {
                    label: label.into(),
                    description: label.into(),
                    count: None,
                    selected: label == "Files",
                    id: None,
                    on_press: Some(()),
                })
                .collect::<Vec<_>>()
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for mut row in [view_tabs(tabs(), false), pill_tabs(tabs())] {
            let mut tree = Tree::new(row.as_widget());
            let node = row.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(600.0, 100.0)),
            );
            let nodes =
                row.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            let selected: Vec<_> = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .map(|node| node.node())
                .filter(|node| node.is_selected() == Some(true))
                .filter_map(|node| node.label())
                .collect();
            assert_eq!(selected, ["Files"]);
        }
    }

    #[test]
    fn only_the_selected_tab_draws_the_selected_fill() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let selected_fill = Some(iced::Background::Color(selected_fill(&theme)));
            let focus_fill = Some(iced::Background::Color(design::focus_fill(&theme)));
            for selected in [false, true] {
                let cosmic::theme::Button::Custom {
                    active, hovered, ..
                } = view_tab_style(selected)
                else {
                    panic!("a custom style");
                };
                let focused = active(true, &theme);
                assert_eq!(focused.outline_width, 0.0);
                assert_eq!(active(false, &theme).border_width, 0.0);
                if selected {
                    assert_eq!(focused.background, selected_fill);
                    assert!(
                        focused.border_width > 0.0,
                        "selected focused tab gets neutral edge"
                    );
                    assert_eq!(focused.border_color, design::focus_edge(&theme));
                } else {
                    assert_eq!(
                        focused.background, focus_fill,
                        "focus fill is distinct from selection"
                    );
                    assert_eq!(focused.border_width, 0.0);
                }
                let hover = hovered(false, &theme).background;
                assert!(hover.is_some());
                assert_ne!(hover, focus_fill);
                assert_eq!(
                    hover == selected_fill,
                    selected,
                    "a hovered peer is not selected"
                );
            }
        }
    }
}
