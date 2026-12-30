// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: MPL-2.0

//! Contains stylesheet implementation for [`crate::widget::button`].

use cosmic_theme::Component;
use iced_core::{Background, Color};

use crate::theme::TRANSPARENT_COMPONENT;
use crate::widget::button::{Catalog, Style};

#[derive(Default)]
pub enum Button {
    AppletIcon,
    AppletMenu,
    Custom {
        active: Box<dyn Fn(bool, &crate::Theme) -> Style>,
        disabled: Box<dyn Fn(&crate::Theme) -> Style>,
        hovered: Box<dyn Fn(bool, &crate::Theme) -> Style>,
        pressed: Box<dyn Fn(bool, &crate::Theme) -> Style>,
    },
    Destructive,
    HeaderBar,
    Icon,
    IconVertical,
    Image,
    Link,
    ListItem([f32; 4]),
    MenuFolder,
    MenuItem,
    MenuRoot,
    NavToggle,
    #[default]
    Standard,
    Suggested,
    Text,
    Transparent,
}

pub fn appearance(
    theme: &crate::Theme,
    focused: bool,
    selected: bool,
    disabled: bool,
    style: &Button,
    color: impl Fn(&Component) -> (Color, Option<Color>, Option<Color>),
) -> Style {
    let cosmic = theme.cosmic();
    let mut corner_radii = &cosmic.corner_radii.radius_xl;
    let mut appearance = Style::new();
    let hc = theme.theme_type.is_high_contrast();
    match style {
        Button::Standard
        | Button::Text
        | Button::Suggested
        | Button::Destructive
        | Button::Transparent => {
            let style_component = match style {
                Button::Standard => &cosmic.button,
                Button::Text => &cosmic.text_button,
                Button::Suggested => &cosmic.accent_button,
                Button::Destructive => &cosmic.destructive_button,
                Button::Transparent => &TRANSPARENT_COMPONENT,
                _ => return appearance,
            };

            let (background, text, icon) = color(style_component);
            appearance.background = Some(Background::Color(background));
            if !matches!(style, Button::Standard) {
                appearance.text_color = text;
                appearance.icon_color = icon;
            } else if hc {
                appearance.border_color = style_component.border.into();
                appearance.border_width = 1.;
            }
        }

        Button::Icon | Button::IconVertical | Button::HeaderBar | Button::NavToggle => {
            if matches!(style, Button::IconVertical) {
                corner_radii = &cosmic.corner_radii.radius_m;
                if selected {
                    appearance.overlay = Some(Background::Color(Color::from(
                        cosmic.icon_button.selected_state_color(),
                    )));
                }
            }
            if matches!(style, Button::NavToggle) {
                corner_radii = &cosmic.corner_radii.radius_s;
            }

            let (background, text, icon) = color(&cosmic.icon_button);
            appearance.background = Some(Background::Color(background));
            // Only override icon button colors when it is disabled
            appearance.icon_color = if disabled { icon } else { None };
            appearance.text_color = if disabled { text } else { None };
        }

        Button::Image => {
            appearance.background = None;
            appearance.text_color = Some(cosmic.accent_text_color().into());
            appearance.icon_color = Some(cosmic.accent.base.into());

            corner_radii = &cosmic.corner_radii.radius_s;
            appearance.border_radius = (*corner_radii).into();

            if focused || selected {
                let on: Color = theme.current_container().on.into();
                appearance.border_width = 2.0;
                appearance.border_color = if hc {
                    on
                } else {
                    Color {
                        a: on.a * 0.36,
                        ..on
                    }
                };
            } else if hc {
                appearance.border_color = theme.current_container().component.divider.into();
                appearance.border_width = 1.;
            }

            return appearance;
        }

        Button::Link => {
            appearance.background = None;
            appearance.icon_color = Some(cosmic.accent_text_color().into());
            appearance.text_color = Some(cosmic.accent_text_color().into());
            corner_radii = &cosmic.corner_radii.radius_0;
        }

        Button::Custom { .. } => (),
        Button::AppletMenu => {
            let (background, _, _) = color(&cosmic.text_button);
            appearance.background = Some(Background::Color(background));

            appearance.icon_color = Some(cosmic.background(theme.transparent).on.into());
            appearance.text_color = Some(cosmic.background(theme.transparent).on.into());
            corner_radii = &cosmic.corner_radii.radius_0;
        }
        Button::AppletIcon => {
            let (background, _, _) = color(&cosmic.text_button);
            appearance.background = Some(Background::Color(background));

            appearance.icon_color = Some(cosmic.background(theme.transparent).on.into());
            appearance.text_color = Some(cosmic.background(theme.transparent).on.into());
        }
        Button::MenuFolder => {
            // Menu folders cannot be disabled, ignore customized icon and text color
            let component = &cosmic.background(theme.transparent).component;
            let (background, _, _) = color(component);
            appearance.background = Some(Background::Color(background));
            appearance.icon_color = Some(component.on.into());
            appearance.text_color = Some(component.on.into());
            corner_radii = &cosmic.corner_radii.radius_s;
        }
        Button::ListItem(radii) => {
            corner_radii = radii;
            let (background, text, icon) = color(&cosmic.list_button);

            if selected {
                appearance.background = Some(Background::Color(
                    cosmic.primary(theme.transparent).component.hover.into(),
                ));
                appearance.icon_color = Some(cosmic.accent.base.into());
                appearance.text_color = Some(cosmic.accent_text_color().into());
            } else {
                appearance.background = Some(Background::Color(background));
                appearance.icon_color = icon;
                appearance.text_color = text;
            }
        }
        Button::MenuItem => {
            let (background, text, icon) = color(&cosmic.background(theme.transparent).component);
            appearance.background = Some(Background::Color(background));
            appearance.icon_color = icon;
            appearance.text_color = text;
            corner_radii = &cosmic.corner_radii.radius_s;
        }
        Button::MenuRoot => {
            appearance.background = None;
            appearance.icon_color = None;
            appearance.text_color = None;
        }
    }

    appearance.border_radius = (*corner_radii).into();

    if focused {
        let on: Color = theme.current_container().on.into();
        let quiet_variant = matches!(
            style,
            Button::Text
                | Button::Transparent
                | Button::Icon
                | Button::IconVertical
                | Button::HeaderBar
                | Button::NavToggle
                | Button::Link
                | Button::MenuRoot
        );
        let transparent_bg = match appearance.background {
            None => true,
            Some(Background::Color(color)) => color.a == 0.0,
            Some(Background::Gradient(_)) => false,
        };
        if quiet_variant || transparent_bg {
            appearance.background = Some(Background::Color(Color {
                a: on.a * 0.18,
                ..on
            }));
            if hc {
                appearance.outline_width = 1.0;
                appearance.outline_color = on;
            }
        } else {
            appearance.outline_width = 1.0;
            appearance.outline_color = if hc {
                on
            } else {
                Color {
                    a: on.a * 0.36,
                    ..on
                }
            };
        }
    }

    appearance
}

/// How strongly a menu row the pointer or keyboard is on, the one a click or
/// Enter takes, is tinted with the menu's ink, and one held down, in a dark
/// theme and in a light one (cagents: `design::chosen_tint` and
/// `design::pressed_tint`, which the application's own menus and lists use).
const MENU_ROW_TINT: [f32; 2] = [0.115, 0.105];
const MENU_ROW_PRESSED_TINT: [f32; 2] = [0.2, 0.18];

/// `component`'s surface tinted with its ink, for the row a click or Enter
/// takes.
fn menu_row_tint(theme: &crate::Theme, component: &Component, shares: [f32; 2]) -> Color {
    let [dark, light] = shares;
    let share = if theme.cosmic().is_dark { dark } else { light };
    let (base, ink) = (Color::from(component.base), Color::from(component.on));
    let mix = |under: f32, over: f32| under + (over - under) * share;
    Color {
        r: mix(base.r, ink.r),
        g: mix(base.g, ink.g),
        b: mix(base.b, ink.b),
        a: base.a,
    }
}

/// [`menu_row_tint`] of the row the pointer or keyboard is on.
pub(crate) fn menu_row_fill(theme: &crate::Theme, component: &Component) -> Color {
    menu_row_tint(theme, component, MENU_ROW_TINT)
}

fn is_menu_row(style: &Button) -> bool {
    matches!(style, Button::MenuItem | Button::MenuFolder)
}

impl crate::Theme {
    /// Whether the menu row the pointer is on is ringed as well as filled, as
    /// the keyboard's is: a high-contrast theme asks for an edge around it.
    fn edges_menu_row(&self, style: &Button) -> bool {
        is_menu_row(style) && self.theme_type.is_high_contrast()
    }
}

impl Catalog for crate::Theme {
    type Class = Button;

    fn active(&self, focused: bool, selected: bool, style: &Self::Class) -> Style {
        if let Button::Custom { active, .. } = style {
            return active(focused, self);
        }

        appearance(self, focused, selected, false, style, move |component| {
            let text_color = if matches!(
                style,
                Button::Icon | Button::IconVertical | Button::HeaderBar
            ) && selected
            {
                Some(self.cosmic().accent_text_color().into())
            } else {
                Some(component.on.into())
            };

            (component.base.into(), text_color, text_color)
        })
    }

    fn disabled(&self, style: &Self::Class) -> Style {
        if let Button::Custom { disabled, .. } = style {
            return disabled(self);
        }

        appearance(self, false, false, true, style, |component| {
            let mut background = Color::from(component.base);
            if !matches!(
                style,
                Button::MenuFolder | Button::MenuItem | Button::MenuRoot
            ) {
                background.a *= 0.5;
            }
            (
                background,
                Some(component.on_disabled.into()),
                Some(component.on_disabled.into()),
            )
        })
    }

    fn drop_target(&self, style: &Self::Class) -> Style {
        self.active(false, false, style)
    }

    fn hovered(&self, focused: bool, selected: bool, style: &Self::Class) -> Style {
        if let Button::Custom { hovered, .. } = style {
            return hovered(focused, self);
        }

        appearance(
            self,
            focused || matches!(style, Button::Image) || self.edges_menu_row(style),
            selected,
            false,
            style,
            |component| {
                let text_color = if matches!(
                    style,
                    Button::Icon | Button::IconVertical | Button::HeaderBar
                ) && selected
                {
                    Some(self.cosmic().accent_text_color().into())
                } else {
                    Some(component.on.into())
                };

                let background = if is_menu_row(style) {
                    menu_row_fill(self, component)
                } else {
                    component.hover.into()
                };
                (background, text_color, text_color)
            },
        )
    }

    fn pressed(&self, focused: bool, selected: bool, style: &Self::Class) -> Style {
        if let Button::Custom { pressed, .. } = style {
            return pressed(focused, self);
        }

        appearance(self, focused, selected, false, style, |component| {
            let text_color = if matches!(
                style,
                Button::Icon | Button::IconVertical | Button::HeaderBar
            ) && selected
            {
                Some(self.cosmic().accent_text_color().into())
            } else {
                Some(component.on.into())
            };

            let background = if is_menu_row(style) {
                menu_row_tint(self, component, MENU_ROW_PRESSED_TINT)
            } else {
                component.pressed.into()
            };
            (background, text_color, text_color)
        })
    }

    fn selection_background(&self) -> Background {
        Background::Color(self.cosmic().primary(self.transparent).base.into())
    }
}
