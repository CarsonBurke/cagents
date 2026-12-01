//! Compact, keyboard-accessible icon targets and the flat surface they share.

use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};

use crate::{
    design::{self, Tone, space},
    interaction::{TipBody, tooltip},
};

/// How large an icon target is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scale {
    /// A toolbar or row control.
    #[default]
    Regular,
    /// A control that belongs to a message rather than to a toolbar, drawn at
    /// caption scale.
    Compact,
    /// A control at the end of a quiet tab, above its accent line.
    Tab,
}

impl Scale {
    fn target(self) -> f32 {
        match self {
            Self::Regular => design::PRIMARY_CONTROL_SIZE,
            Self::Compact => design::COMPACT_CONTROL_SIZE,
            Self::Tab => crate::ui_controls::TAB_END,
        }
    }

    fn glyph(self) -> u16 {
        match self {
            Self::Regular => design::ROW_ICON_SIZE,
            Self::Compact | Self::Tab => design::COMPACT_ICON_SIZE,
        }
    }
}

/// A centered, fixed-size icon target with a quiet selected surface.
///
/// The label is its tooltip, and its title is its accessible name. The native button
/// underneath keeps keyboard focus, accessibility and the enabled cursor.
pub struct IconButton<'a, Message> {
    icon: widget::icon::Handle,
    label: TipBody<'a>,
    scale: Scale,
    selected: bool,
    tone: Option<Tone>,
    on_press: Option<Message>,
    id: Option<widget::Id>,
}

pub fn icon_button<'a, Message>(
    icon: impl Into<widget::icon::Handle>,
    label: impl Into<TipBody<'a>>,
) -> IconButton<'a, Message> {
    IconButton {
        icon: icon.into(),
        label: label.into(),
        scale: Scale::default(),
        selected: false,
        tone: None,
        on_press: None,
        id: None,
    }
}

impl<'a, Message> IconButton<'a, Message> {
    /// A control without a press message is drawn and announced as disabled:
    /// whether it can be pressed and whether it looks pressable are one fact.
    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// Marks the control as the current choice of its group.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Draws the control at caption scale, for a control that belongs to a
    /// message rather than to a toolbar.
    pub fn compact(mut self) -> Self {
        self.scale = Scale::Compact;
        self
    }

    /// Sizes the control for the end of a quiet tab; see
    /// [`TabEnd::Control`](crate::ui_controls::TabEnd::Control).
    pub fn in_tab(mut self) -> Self {
        self.scale = Scale::Tab;
        self
    }

    /// Draws the glyph in `tone` instead of the neutral ink. A semantic tone
    /// is resolved from the drawing theme, so a row builder never locks the
    /// process-global theme to name a color.
    pub fn tone(mut self, tone: impl Into<Tone>) -> Self {
        self.tone = Some(tone.into());
        self
    }

    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }

    /// Shows the chord bound to `action` beside the tooltip's title, read
    /// from the user's bindings, so the tooltip follows a rebind and says
    /// nothing for an action left unbound.
    pub fn shortcut(
        self,
        action: crate::workspace_widget::GlobalShortcut,
        shortcuts: &crate::settings::KeyboardShortcuts,
    ) -> Self {
        self.chord(crate::workspace_widget::primary_shortcut(action, shortcuts))
    }

    /// Shows `chord` beside the tooltip's title, for a key the control's own
    /// surface handles, such as Escape, or a binding outside the workspace's
    /// table. Prefer [`Self::shortcut`] for a workspace action.
    pub fn chord(mut self, chord: Option<impl Into<crate::interaction::KeyChord<'a>>>) -> Self {
        self.label = self.label.shortcut(chord);
        self
    }
}

impl<'a, Message: Clone + 'a> From<IconButton<'a, Message>> for Element<'a, Message> {
    fn from(control: IconButton<'a, Message>) -> Self {
        let IconButton {
            icon,
            label,
            scale,
            selected,
            tone,
            on_press,
            id,
        } = control;
        let enabled = on_press.is_some();
        let selected = selected && enabled;
        let content = widget::container(widget::icon(icon).size(scale.glyph()))
            .class(design::transparent())
            .center(Length::Fill);
        let mut button = widget::button::custom(content)
            .name(label.title().to_owned())
            .selected(selected)
            .class(control_style(selected, tone))
            .width(scale.target())
            .height(scale.target())
            .padding(0)
            .on_press_maybe(on_press);
        if let Some(description) = label.description() {
            button = button.description(description);
        }
        if let Some(id) = id {
            button = button.id(id);
        }
        let button: Element<'a, Message> = if enabled {
            crate::interaction::hover(button)
        } else {
            button.into()
        };
        tooltip(button, label)
    }
}

/// Independent toolbar commands, grouped by spacing without a selector surface.
pub fn toolbar_actions<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::container(widget::row::with_children(controls).align_y(iced::Alignment::Center))
        .padding(space::XXS)
        .into()
}

/// A connected mode selector using the same compact targets as toolbar actions.
/// Pass [`icon_button`] children; each retains its own focus and tooltip.
pub fn segmented_controls<'a, Message: 'a>(
    controls: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::container(widget::row::with_children(controls).align_y(iced::Alignment::Center))
        .padding(space::XXS)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(
                    theme.current_container().component.base.into(),
                )),
                border: iced::Border {
                    // Concentric with the controls it wraps: their radius plus
                    // the inset between the two edges.
                    radius: (design::RADIUS_S + space::XXS).into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

/// The shell's flat control surface: no border, no fill until hovered.
///
/// Exposed so a surface that composes its own row - a transcript step, a
/// navigation entry - presses the same treatment as the icon controls beside
/// it instead of reaching for a stock button class.
pub fn control_style(selected: bool, tone: Option<Tone>) -> cosmic::theme::Button {
    styled_control(selected, tone, false)
}

/// [`control_style`] with a resting outline, for a control set among text
/// that would otherwise read as more text, such as a chip inside a row.
pub fn outlined_control_style(selected: bool) -> cosmic::theme::Button {
    styled_control(selected, None, true)
}

fn styled_control(selected: bool, tone: Option<Tone>, outlined: bool) -> cosmic::theme::Button {
    let appearance = move |focused: bool, theme: &cosmic::Theme| {
        let component = &theme.current_container().component;
        let border = if outlined {
            widget::button::Style {
                border_width: design::BORDER_WIDTH,
                border_color: component.divider.into(),
                ..design::button_style()
            }
        } else {
            design::button_style()
        };
        // Only selection raises the control. Keyboard focus rings it and
        // brings its glyph to full strength, so a focused peer never reads
        // as a second selection.
        focus_ring(
            widget::button::Style {
                background: selected.then(|| iced::Background::Color(selected_fill(theme))),
                icon_color: Some(match tone {
                    Some(tone) => tone.resolve(theme),
                    None if selected || focused => component.on.into(),
                    None => design::muted_icon_color(theme),
                }),
                ..border
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| widget::button::Style {
            icon_color: Some(disabled_icon_color(theme)),
            background: None,
            ..appearance(false, theme)
        }),
        hovered: Box::new(move |focused, theme| {
            let component = &theme.current_container().component;
            widget::button::Style {
                background: Some(iced::Background::Color(if selected {
                    selected_fill(theme)
                } else {
                    hover_fill(theme)
                })),
                icon_color: Some(tone.map_or(component.on.into(), |tone| tone.resolve(theme))),
                ..appearance(focused, theme)
            }
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(iced::Background::Color(
                theme.current_container().component.pressed.into(),
            )),
            ..appearance(focused, theme)
        }),
    }
}

/// A control floating over content that scrolls beneath it, such as the
/// jump to a transcript's latest activity: an opaque raised pill with a
/// hairline edge, so the rows passing under it never show through. Disabled,
/// it keeps its surface and mutes its label, rather than turning into bare
/// text over the content.
pub fn floating_control_style() -> cosmic::theme::Button {
    let appearance = |focused: bool, theme: &cosmic::Theme, fill: iced::Color| {
        focus_ring(
            widget::button::Style {
                background: Some(iced::Background::Color(fill)),
                border_radius: (design::COMPACT_CONTROL_SIZE).into(),
                border_width: design::BORDER_WIDTH,
                border_color: design::hairline(theme),
                text_color: Some(theme.current_container().component.on.into()),
                icon_color: Some(theme.current_container().component.on.into()),
                ..design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, theme, design::raised(theme))),
        disabled: Box::new(move |theme| widget::button::Style {
            text_color: Some(design::disabled_color(theme)),
            ..appearance(false, theme, design::raised(theme))
        }),
        hovered: Box::new(move |focused, theme| {
            appearance(
                focused,
                theme,
                design::mix(
                    design::raised(theme),
                    hover_fill(theme),
                    hover_fill(theme).a,
                ),
            )
        }),
        pressed: Box::new(move |focused, theme| {
            appearance(
                focused,
                theme,
                design::mix(
                    design::raised(theme),
                    theme.current_container().component.pressed.into(),
                    0.5,
                ),
            )
        }),
    }
}

/// The fill of the selected control in a group: the chosen tab or view, or
/// a toggle that is on.
pub fn selected_fill(theme: &cosmic::Theme) -> iced::Color {
    theme
        .current_container()
        .component
        .selected_state_color()
        .into()
}

/// The fill of a hovered control that is not selected.
///
/// COSMIC derives a component's selected color from the same overlay as its
/// hover color, so the two are identical. A hovered peer drawn with it reads
/// as a second selection beside the real one. Half the lift still answers
/// the pointer while leaving the selected control the strongest surface in
/// its group.
pub fn hover_fill(theme: &cosmic::Theme) -> iced::Color {
    let mut fill: iced::Color = theme.current_container().component.hover.into();
    fill.a *= 0.5;
    fill
}

/// `style` with the shell's keyboard focus ring: an accent outline outside
/// the control, the same on a selected surface as on a quiet one. Focus is
/// never drawn as a fill, which would make the focused control read as the
/// selected one.
pub fn focus_ring(
    style: widget::button::Style,
    focused: bool,
    theme: &cosmic::Theme,
) -> widget::button::Style {
    widget::button::Style {
        outline_width: if focused { design::BORDER_WIDTH } else { 0.0 },
        outline_color: if focused {
            design::accent_color(theme)
        } else {
            iced::Color::TRANSPARENT
        },
        ..style
    }
}

/// Symbolic SVG recoloring ignores alpha, so a disabled glyph is mixed toward
/// its surface instead of relying on `on_disabled` transparency.
fn disabled_icon_color(theme: &cosmic::Theme) -> iced::Color {
    let component = &theme.current_container().component;
    design::mix(component.base.into(), component.on.into(), 0.38)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_shows_on_a_selected_control_as_well_as_a_resting_one() {
        let theme = cosmic::Theme::dark();
        for selected in [false, true] {
            let cosmic::theme::Button::Custom { active, .. } = control_style(selected, None) else {
                panic!("a custom style");
            };
            let (rest, focused) = (active(false, &theme), active(true, &theme));
            assert_eq!(rest.outline_width, 0.0, "selected: {selected}");
            assert!(focused.outline_width > 0.0, "selected: {selected}");
            assert_eq!(focused.outline_color, design::accent_color(&theme));
        }
    }

    #[test]
    fn only_selection_draws_the_selected_fill() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let selected_fill = Some(iced::Background::Color(selected_fill(&theme)));
            for selected in [false, true] {
                let cosmic::theme::Button::Custom {
                    active, hovered, ..
                } = control_style(selected, None)
                else {
                    panic!("a custom style");
                };
                let expected = if selected { selected_fill } else { None };
                assert_eq!(active(false, &theme).background, expected);
                // Focus rings a control; it never raises it.
                assert_eq!(active(true, &theme).background, expected);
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
}
