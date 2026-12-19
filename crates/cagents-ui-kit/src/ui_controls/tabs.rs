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

/// One tab of a [`quiet_tab`] strip.
pub struct QuietTab<'a, Message> {
    /// The single-line visible name. It fades past [`QuietTab::limit`].
    /// [`QuietTab::description`] provides the accessible name.
    pub label: Cow<'a, str>,
    /// How many characters of `label` the tab shows.
    pub limit: Option<usize>,
    /// Drawn whole after the label, which fades before it does: the number
    /// that tells two tabs of one name apart.
    pub suffix: Option<Cow<'a, str>>,
    /// The accessible name and tooltip, which say what the label cannot fit.
    pub description: Cow<'a, str>,
    pub selected: bool,
    pub id: Option<widget::Id>,
    /// What choosing the tab raises. The selected tab raises it too: it stays
    /// a focus stop, an available control and a tooltip's target, so the
    /// keyboard and the pointer both reach what its description says about
    /// the view it heads. Choosing it again should change nothing.
    pub on_press: Option<Message>,
}

/// How thick the accent line under a selected [`quiet_tab`] is.
pub const QUIET_TAB_UNDERLINE: f32 = 2.0;

/// What a [`quiet_tab_with_end`] draws after its label, inside the tab.
pub enum TabEnd<'a, Message> {
    /// A control of the tab's own, such as Stop, [`TAB_END`] square: a
    /// target of its own that the keyboard reaches after the tab, as a
    /// browser tab's close button. Pass a
    /// [`compact`](crate::ui_controls::IconButton::compact) icon button, the
    /// size of the strip's other compact controls.
    Control(Element<'a, Message>),
    /// The room such a control took, left empty, so a tab whose control has
    /// just gone keeps its width while the pointer is on its strip.
    Room,
}

/// The side of the square a [`TabEnd`] takes: the tab's whole height, so a
/// control at its end is as large a target as the strip's other compact
/// controls and never makes the strip taller. Its accent line is drawn over
/// the control's foot.
pub const TAB_END: f32 = design::COMPACT_CONTROL_SIZE;

/// A quiet tab, with an optional leading status mark: plain caption text
/// with no surface of its own, so a strip of them reads as words rather than
/// as a row of buttons. The selected tab is marked by an accent line along
/// its foot and a full-strength label; the others stay muted until hovered.
/// Every tab keeps the line's room, so selection never moves a label.
pub fn quiet_tab<'a, Message: Clone + 'a>(
    tab: QuietTab<'a, Message>,
    leading: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    quiet_tab_with_end(tab, leading, None)
}

/// A [`quiet_tab`] with a control, or the room one took, at its end. The
/// accent line runs under both, so the control reads as part of the tab.
pub fn quiet_tab_with_end<'a, Message: Clone + 'a>(
    tab: QuietTab<'a, Message>,
    leading: Option<Element<'a, Message>>,
    end: Option<TabEnd<'a, Message>>,
) -> Element<'a, Message> {
    let QuietTab {
        label,
        limit,
        suffix,
        description,
        selected,
        id,
        on_press,
    } = tab;
    let mut content = widget::row::with_capacity(3)
        .spacing(space::XS)
        .align_y(iced::Alignment::Center);
    if let Some(leading) = leading {
        content = content.push(leading);
    }
    content = content.push(crate::ui_controls::FadeText::control_caption(label, limit));
    if let Some(suffix) = suffix {
        content =
            content.push(design::caption(suffix).wrapping(iced::widget::text::Wrapping::None));
    }
    let underline = widget::container(widget::Space::new())
        .width(Length::Fill)
        .height(QUIET_TAB_UNDERLINE)
        .class(if selected {
            cosmic::theme::Container::custom(|theme| widget::container::Style {
                background: Some(iced::Background::Color(design::accent_color(theme))),
                ..Default::default()
            })
        } else {
            design::transparent()
        });
    let mut content: Element<'a, Message> = widget::container(content)
        .padding([0.0, space::S])
        .center_y(Length::Fill)
        .into();
    let mut control = None;
    match end {
        None => {}
        // The empty room is the tab's own, so hovering it lifts the tab.
        Some(TabEnd::Room) => {
            content = widget::row::with_children(vec![
                content,
                widget::Space::new().width(TAB_END).into(),
            ])
            .height(Length::Fill)
            .into();
        }
        Some(TabEnd::Control(end)) => {
            // The line is drawn beneath the control, along its foot, so the
            // whole square stays its target while the line runs on under it
            // unbroken. (A stack would lay the line over it, but publishes
            // nothing to assistive technology.)
            let line = QUIET_TAB_UNDERLINE / TAB_END;
            control = Some(
                widget::container(end)
                    .width(TAB_END)
                    .height(TAB_END)
                    .class(if selected {
                        cosmic::theme::Container::custom(move |theme| {
                            let accent = design::accent_color(theme);
                            widget::container::Style {
                                // Upward from the foot: the line, then clear.
                                background: Some(iced::Background::Gradient(
                                    iced::Gradient::Linear(
                                        iced::gradient::Linear::new(iced::Radians(0.0))
                                            .add_stop(0.0, accent)
                                            .add_stop(line, accent)
                                            .add_stop(
                                                line + f32::EPSILON.sqrt(),
                                                iced::Color::TRANSPARENT,
                                            )
                                            .add_stop(1.0, iced::Color::TRANSPARENT),
                                    ),
                                )),
                                ..Default::default()
                            }
                        })
                    } else {
                        design::transparent()
                    })
                    .into(),
            );
        }
    }
    let body = widget::column::with_children(vec![content, underline.into()]);
    let mut button = widget::button::custom(body)
        .class(quiet_tab_style(selected))
        .name(description.clone())
        .selected(selected)
        .padding(0)
        .height(view_tab_height(true))
        .on_press_maybe(on_press);
    if let Some(id) = id {
        button = button.id(id);
    }
    let tab = tooltip(button, description);
    match control {
        None => tab,
        // Beside the tab's button rather than inside it, so each is a
        // target, a focus stop and an accessible control of its own.
        Some(control) => widget::row::with_children(vec![tab, control])
            .align_y(iced::Alignment::Start)
            .into(),
    }
}

/// A quiet tab has no surface until it is hovered or pressed, and the
/// selected one none at all: its accent line says it is the one shown.
/// Keyboard focus rings a tab inside its bounds, as a view tab does.
fn quiet_tab_style(selected: bool) -> cosmic::theme::Button {
    let appearance = move |focused: bool, theme: &cosmic::Theme| widget::button::Style {
        text_color: Some(if selected {
            theme.current_container().component.on.into()
        } else {
            design::muted_color(theme)
        }),
        border_width: if focused { design::BORDER_WIDTH } else { 0.0 },
        border_color: if focused {
            design::accent_color(theme)
        } else {
            iced::Color::TRANSPARENT
        },
        ..design::button_style()
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| appearance(false, theme)),
        hovered: Box::new(move |focused, theme| widget::button::Style {
            background: (!selected).then(|| iced::Background::Color(hover_fill(theme))),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
        }),
        // Pressing the selected tab chooses nothing, so it does not give way.
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: (!selected).then(|| iced::Background::Color(pressed_fill(theme))),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
        }),
    }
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
/// ("Uncommitted 1") rather than as a badge, and spoken with its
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
        .padding([0.0, space::S])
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
    let appearance = move |focused: bool, theme: &cosmic::Theme| widget::button::Style {
        background: selected.then(|| iced::Background::Color(selected_fill(theme))),
        text_color: Some(if selected {
            theme.current_container().component.on.into()
        } else {
            design::muted_color(theme)
        }),
        border_width: if focused { design::BORDER_WIDTH } else { 0.0 },
        border_color: if focused {
            design::accent_color(theme)
        } else {
            iced::Color::TRANSPARENT
        },
        border_radius: radius.into(),
        ..design::button_style()
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| appearance(false, theme)),
        hovered: Box::new(move |focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(if selected {
                selected_fill(theme)
            } else {
                hover_fill(theme)
            })),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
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

    #[test]
    fn only_the_selected_tab_draws_the_selected_fill() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let selected_fill = Some(iced::Background::Color(selected_fill(&theme)));
            for selected in [false, true] {
                let cosmic::theme::Button::Custom {
                    active, hovered, ..
                } = view_tab_style(selected)
                else {
                    panic!("a custom style");
                };
                let expected = if selected { selected_fill } else { None };
                let focused = active(true, &theme);
                assert_eq!(focused.background, expected, "focus is not selection");
                // Inside the tab, where the clipping row cannot cut it.
                assert!(focused.border_width > 0.0, "focus rings the tab");
                assert_eq!(focused.outline_width, 0.0);
                assert_eq!(active(false, &theme).border_width, 0.0);
                let hover = hovered(false, &theme).background;
                assert!(hover.is_some());
                assert_eq!(
                    hover == selected_fill,
                    selected,
                    "a hovered peer is not selected"
                );
            }
        }
    }
    #[test]
    fn a_quiet_tab_has_no_surface_and_only_hover_lifts_an_unselected_one() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            for selected in [false, true] {
                let cosmic::theme::Button::Custom {
                    active, hovered, ..
                } = quiet_tab_style(selected)
                else {
                    panic!("a custom style");
                };
                assert_eq!(active(false, &theme).background, None);
                assert_eq!(
                    active(true, &theme).background,
                    None,
                    "focus is not selection"
                );
                assert!(
                    active(true, &theme).border_width > 0.0,
                    "focus rings the tab"
                );
                assert_eq!(
                    hovered(false, &theme).background.is_some(),
                    !selected,
                    "only a peer lifts under the pointer"
                );
            }
        }
    }

    /// The accent line is the selected tab's only mark, and every tab keeps
    /// its room, so choosing a tab moves no label.
    #[test]
    fn selecting_a_quiet_tab_does_not_resize_it() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = headless_renderer();
        let sizes: Vec<_> = [false, true]
            .into_iter()
            .map(|selected| {
                let mut tab: Element<'_, ()> = quiet_tab(
                    QuietTab {
                        label: "Main".into(),
                        limit: None,
                        suffix: None,
                        description: "Main conversation".into(),
                        selected,
                        id: None,
                        on_press: Some(()),
                    },
                    None,
                );
                let mut tree = Tree::new(tab.as_widget());
                let node = tab.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(400.0, 80.0)),
                );
                node.size()
            })
            .collect();
        assert_eq!(sizes[0], sizes[1]);
        assert_eq!(sizes[0].height, design::COMPACT_CONTROL_SIZE);
    }

    /// A control at a tab's end never makes the strip taller, and the room
    /// it leaves when it goes is as wide as it was, so a strip held still
    /// under the pointer keeps every tab after it in place.
    #[test]
    fn a_tab_end_keeps_the_tabs_height_and_its_room_keeps_its_width() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};
        let renderer = headless_renderer();
        let size = |end: Option<TabEnd<'static, ()>>| {
            let mut tab: Element<'_, ()> = quiet_tab_with_end(
                QuietTab {
                    label: "Worker".into(),
                    limit: Some(24),
                    suffix: None,
                    description: "Worker · Working".into(),
                    selected: true,
                    id: None,
                    on_press: Some(()),
                },
                None,
                end,
            );
            let mut tree = Tree::new(tab.as_widget());
            tab.as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(400.0, 80.0)),
                )
                .size()
        };
        let plain = size(None);
        let control = size(Some(TabEnd::Control(
            crate::ui_controls::icon_button(crate::ui_controls::Icon::Stop, "Stop Worker")
                .compact()
                .on_press(())
                .into(),
        )));
        let room = size(Some(TabEnd::Room));
        assert_eq!(plain.height, design::COMPACT_CONTROL_SIZE);
        assert_eq!(control.height, plain.height);
        assert_eq!(room.height, plain.height);
        assert_eq!(control.width, plain.width + TAB_END);
        assert_eq!(room.width, control.width);
    }

    #[test]
    fn a_task_named_tab_exposes_only_its_existing_accessible_description() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

        let task = "Review the evidence used to approve this release. ".repeat(512);
        let description =
            "Review the evidence used to approve this release… · Working · Codex subagent";
        let mut tab: Element<'_, ()> = quiet_tab(
            QuietTab {
                label: task.as_str().into(),
                limit: Some(24),
                suffix: None,
                description: description.into(),
                selected: false,
                id: None,
                on_press: Some(()),
            },
            None,
        );
        let renderer = headless_renderer();
        let mut tree = Tree::new(tab.as_widget());
        let node = tab.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 80.0)),
        );
        let accessible =
            tab.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let labels = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter_map(|node| node.node().label())
            .collect::<Vec<_>>();
        assert_eq!(labels, [description]);
    }

    use crate::ui_controls::{accessibility_probe::headless_renderer, activity_spinner};

    #[test]
    fn the_selected_quiet_tab_stays_a_control_and_a_focus_stop() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size};

        let renderer = headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 80.0));
        for selected in [false, true] {
            let mut tab = quiet_tab(
                QuietTab {
                    label: "Worker".into(),
                    limit: Some(24),
                    suffix: None,
                    description: "Worker · Running".into(),
                    selected,
                    id: None,
                    on_press: Some(()),
                },
                Some(activity_spinner(12.0, design::accent_color)),
            );
            let mut tree = Tree::new(tab.as_widget());
            let node = tab.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            assert_eq!(node.size().height, design::COMPACT_CONTROL_SIZE);
            let cursor = mouse::Cursor::Available(node.bounds().center());
            // The selected tab heads the view it shows, so it stays a focus
            // stop and an available control: its tooltip and accessible
            // name are how the keyboard and the pointer reach the rest of
            // what it says.
            struct Stops(usize);
            impl cosmic::iced::advanced::widget::Operation for Stops {
                fn traverse(
                    &mut self,
                    visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
                ) {
                    visit(self);
                }
                fn focusable(
                    &mut self,
                    _: Option<&cosmic::iced::advanced::widget::Id>,
                    _: Rectangle,
                    state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
                ) {
                    self.0 += usize::from(state.is_focus_stop());
                }
            }
            let mut stops = Stops(0);
            tab.as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut stops);
            assert_eq!(stops.0, 1, "selected: {selected}");
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                tab.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            // Its press is the caller's, which changes nothing for it.
            assert_eq!(messages.len(), 1, "selected: {selected}");
        }
    }
}
