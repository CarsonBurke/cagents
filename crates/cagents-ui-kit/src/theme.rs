//! COSMIC theme resolution and shell palette adjustments for [`AppTheme`].
use crate::settings::{AppTheme, DEFAULT_ACCENT_ON_DARK, DEFAULT_ACCENT_ON_LIGHT};
use serde::Deserialize;

/// Extension methods resolving [`AppTheme`] into a `cosmic::Theme`.
pub trait AppThemeExt {
    /// App surfaces use their own selection; a chosen terminal palette or
    /// syntax palette stays as chosen. COSMIC derives the component
    /// states, which `component_states_toward_ink` keeps visible.
    fn resolve(self, system: &cosmic::Theme) -> cosmic::Theme;
}

impl AppThemeExt for AppTheme {
    fn resolve(self, system: &cosmic::Theme) -> cosmic::Theme {
        resolve_theme(self, system)
    }
}

/// Resolves `theme` against the desktop's `system` theme.
pub fn resolve_theme(theme: AppTheme, system: &cosmic::Theme) -> cosmic::Theme {
    use cosmic::cosmic_theme::{
        ThemeBuilder,
        palette::{Srgb, Srgba},
    };
    let Some(palette) = theme.terminal_theme().map(|terminal| terminal.palette()) else {
        return match theme {
            // Applying it passes it through `shell_palette`, which
            // `cosmic::theme::adjust_system_themes` registers, as it does
            // each theme the desktop sends later.
            AppTheme::System => cosmic::Theme::system(std::sync::Arc::new(system.cosmic().clone())),
            AppTheme::Dark => cosmic::Theme::custom(std::sync::Arc::new(shell_palette(
                with_default_accent(ThemeBuilder::dark()),
            ))),
            AppTheme::Light => cosmic::Theme::custom(std::sync::Arc::new(shell_palette(
                with_default_accent(ThemeBuilder::light()),
            ))),
            named => unreachable!("{named:?} is built from a terminal palette"),
        };
    };
    let rgb = |color: crate::terminal::ThemeColor| {
        let (r, g, b) = color.rgb();
        Srgb::new(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0)
    };
    let surface = |amount: f32| {
        let bg = rgb(palette.background);
        let fg = rgb(palette.foreground);
        Srgba::new(
            bg.red + (fg.red - bg.red) * amount,
            bg.green + (fg.green - bg.green) * amount,
            bg.blue + (fg.blue - bg.blue) * amount,
            1.0,
        )
    };
    let mut builder = if palette.light {
        ThemeBuilder::light()
    } else {
        ThemeBuilder::dark()
    };
    builder.bg_color = Some(surface(0.0));
    builder.primary_container_bg = Some(surface(0.035));
    builder.secondary_container_bg = Some(surface(0.07));
    builder.neutral_tint = Some(rgb(palette.background));
    builder.text_tint = Some(rgb(palette.foreground));
    builder.accent = Some(rgb(palette.ansi[4]));
    builder.success = Some(rgb(palette.ansi[2]));
    builder.warning = Some(rgb(palette.ansi[3]));
    builder.destructive = Some(rgb(palette.ansi[1]));
    cosmic::Theme::custom(std::sync::Arc::new(component_states_toward_ink(
        builder.build(),
    )))
}

fn default_accent(dark: bool) -> cosmic::cosmic_theme::palette::Srgb {
    let (r, g, b) = if dark {
        DEFAULT_ACCENT_ON_DARK
    } else {
        DEFAULT_ACCENT_ON_LIGHT
    };
    cosmic::cosmic_theme::palette::Srgb::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    )
}

/// The theme `builder` makes, in the default accent unless it names one.
/// COSMIC derives every accented part from it: buttons, links, focus rings,
/// selections and the accent's text.
fn with_default_accent(
    mut builder: cosmic::cosmic_theme::ThemeBuilder,
) -> cosmic::cosmic_theme::Theme {
    if builder.accent.is_none() {
        builder.accent = Some(default_accent(builder.palette.is_dark()));
    }
    builder.build()
}

/// A desktop theme in the default accent where nobody chose one, and as it
/// came where someone did.
fn default_accent_unless_chosen(
    theme: cosmic::cosmic_theme::Theme,
    desktop: impl FnOnce(bool) -> Option<cosmic::cosmic_theme::ThemeBuilder>,
) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::CosmicPalette;
    let accent = theme.accent.base;
    let own = theme.palette.accent_blue;
    let apart = (accent.red - own.red)
        .abs()
        .max((accent.green - own.green).abs())
        .max((accent.blue - own.blue).abs());
    // Half a step of an 8-bit channel, which a theme read from its RON
    // settings may be rounded by.
    if apart > 0.5 / 255.0 {
        return theme;
    }
    let mut builder = desktop(theme.is_dark).unwrap_or_default();
    if builder.accent.is_some() {
        return theme;
    }
    let inner = theme.palette.clone();
    builder.palette = match (theme.is_dark, theme.is_high_contrast) {
        (true, false) => CosmicPalette::Dark(inner),
        (true, true) => CosmicPalette::HighContrastDark(inner),
        (false, false) => CosmicPalette::Light(inner),
        (false, true) => CosmicPalette::HighContrastLight(inner),
    };
    with_default_accent(builder)
}

/// The builder COSMIC's settings keep for the desktop's dark or light theme,
/// if they keep one.
fn desktop_theme_builder(dark: bool) -> Option<cosmic::cosmic_theme::ThemeBuilder> {
    use cosmic::cosmic_config::CosmicConfigEntry as _;
    // A test sees the same themes on every machine, not this one's desktop.
    if cfg!(test) {
        return None;
    }
    use cosmic::cosmic_theme::ThemeBuilder;
    let config = if dark {
        ThemeBuilder::dark_config()
    } else {
        ThemeBuilder::light_config()
    }
    .ok()?;
    // Keys it lacks or can't read take their defaults, as libcosmic reads the
    // desktop's theme; a desktop that never saved one lacks them all.
    Some(ThemeBuilder::get_entry(&config).unwrap_or_else(|(_, builder)| builder))
}

/// The warning tone on a dark surface: COSMIC's own yellow.
const ATTENTION_ON_DARK: (u8, u8, u8) = (0xF7, 0xE0, 0x62);
/// The warning tone on a light surface: an amber, since a bright yellow
/// vanishes into white.
const ATTENTION_ON_LIGHT: (u8, u8, u8) = (0x8E, 0x5F, 0x00);

/// Every theme the shell applies: COSMIC's, as the shell adjusts it.
pub fn shell_palette(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    component_states_toward_ink(warning_in_yellow(default_accent_unless_chosen(
        theme,
        desktop_theme_builder,
    )))
}

/// [`shell_palette`], under the name the application registers for the
/// desktop's themes: the attention tone and the component states both.
pub fn attention_in_yellow(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    shell_palette(theme)
}

fn warning_in_yellow(mut theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::palette::Srgba;
    let (r, g, b) = if theme.is_dark {
        ATTENTION_ON_DARK
    } else {
        ATTENTION_ON_LIGHT
    };
    let yellow = Srgba::new(
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
        1.0,
    );
    recolor(&mut theme.warning, yellow);
    recolor(&mut theme.warning_button, yellow);
    theme
}

fn recolor(
    component: &mut cosmic::cosmic_theme::Component,
    base: cosmic::cosmic_theme::palette::Srgba,
) {
    let old = component.base;
    let shift = |color: &mut cosmic::cosmic_theme::palette::Srgba, share: f32| {
        color.red += (base.red - old.red) * share;
        color.green += (base.green - old.green) * share;
        color.blue += (base.blue - old.blue) * share;
    };
    shift(&mut component.hover, 0.8);
    shift(&mut component.selected, 0.8);
    shift(&mut component.pressed, 0.5);
    shift(&mut component.disabled, 1.0);
    shift(&mut component.border, 1.0);
    shift(&mut component.disabled_border, 1.0);
    component.base = base;
}

const COMPONENT_HOVER_SHARE: f32 = 0.1;
const COMPONENT_SELECTED_STEPS: f32 = 2.0;
const COMPONENT_PRESSED_SHARE: f32 = 0.2;

fn component_states_toward_ink(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::{Component, palette::Srgba};
    fn lean(from: Srgba, to: Srgba, ink: Srgba) -> f32 {
        let step = [
            to.red - from.red,
            to.green - from.green,
            to.blue - from.blue,
        ];
        let toward = [
            ink.red - from.red,
            ink.green - from.green,
            ink.blue - from.blue,
        ];
        step.iter().zip(toward).map(|(a, b)| a * b).sum::<f32>()
    }
    fn toward(base: Srgba, ink: Srgba, share: f32) -> Srgba {
        let mix = |under: f32, over: f32| under + (over - under) * share;
        Srgba::new(
            mix(base.red, ink.red),
            mix(base.green, ink.green),
            mix(base.blue, ink.blue),
            base.alpha,
        )
    }
    fn beyond(base: Srgba, to: Srgba, steps: f32) -> Srgba {
        let step = |from: f32, to: f32| (from + (to - from) * steps).clamp(0.0, 1.0);
        Srgba::new(
            step(base.red, to.red),
            step(base.green, to.green),
            step(base.blue, to.blue),
            to.alpha,
        )
    }
    let mut serialized = match serde_json::to_value(&theme) {
        Ok(serialized) => serialized,
        Err(_) => return theme,
    };
    let mut changed = false;
    for key in [
        "background",
        "primary",
        "secondary",
        "transparent_background",
        "transparent_primary",
        "transparent_secondary",
    ] {
        let Ok(mut component) =
            serde_json::from_value::<Component>(serialized[key]["component"].clone())
        else {
            continue;
        };
        let (base, ink) = (component.base, component.on);
        let lean = lean(base, component.hover, ink);
        let translucent = key.starts_with("transparent_");
        if translucent && lean == 0.0 {
            continue;
        }
        if lean <= 0.0 {
            component.hover = toward(base, ink, COMPONENT_HOVER_SHARE);
            component.pressed = toward(base, ink, COMPONENT_PRESSED_SHARE);
        }
        let selected = beyond(base, component.hover, COMPONENT_SELECTED_STEPS);
        if selected == component.selected && lean > 0.0 {
            continue;
        }
        component.selected = selected;
        if let Ok(value) = serde_json::to_value(&component) {
            serialized[key]["component"] = value;
            changed = true;
        }
    }
    if !changed {
        return theme;
    }
    match cosmic::cosmic_theme::Theme::deserialize(&serialized) {
        Ok(repaired) => repaired,
        Err(error) => {
            debug_assert!(false, "a COSMIC theme reads back: {error}");
            theme
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied_system_theme(dark: bool) -> cosmic::Theme {
        cosmic::theme::adjust_system_themes(shell_palette);
        let desktop = if dark {
            cosmic::cosmic_theme::Theme::dark_default()
        } else {
            cosmic::cosmic_theme::Theme::light_default()
        };
        let mut applied = cosmic::Theme::default();
        applied.set_theme(
            AppTheme::System
                .resolve(&cosmic::Theme::system(std::sync::Arc::new(desktop)))
                .theme_type,
        );
        applied
    }

    fn stock_themes() -> [(&'static str, cosmic::Theme); 4] {
        let system = cosmic::Theme::dark();
        [
            ("Dark", AppTheme::Dark.resolve(&system)),
            ("Light", AppTheme::Light.resolve(&system)),
            ("System dark", applied_system_theme(true)),
            ("System light", applied_system_theme(false)),
        ]
    }

    fn surfaces(theme: &cosmic::cosmic_theme::Theme) -> Vec<cosmic::iced::Color> {
        containers(theme)
            .flat_map(|container| [container.base.into(), container.component.base.into()])
            .collect()
    }

    fn selected_grounds(theme: &cosmic::cosmic_theme::Theme) -> Vec<cosmic::iced::Color> {
        containers(theme)
            .flat_map(|container| {
                let ink: cosmic::iced::Color = container.on.into();
                [container.base.into(), container.component.base.into()].map(
                    |surface: cosmic::iced::Color| {
                        crate::design::mix(surface, ink, crate::design::SELECTED_TINT)
                    },
                )
            })
            .collect()
    }

    fn containers(
        theme: &cosmic::cosmic_theme::Theme,
    ) -> impl Iterator<Item = &cosmic::cosmic_theme::Container> {
        [
            theme.background(false),
            theme.primary(false),
            theme.secondary(false),
        ]
        .into_iter()
    }

    #[test]
    fn stock_themes_paint_attention_a_legible_yellow_apart_from_failure() {
        use crate::design::{contrast, tone_text_color};
        for (theme, resolved) in stock_themes() {
            let cosmic = resolved.cosmic();
            let warning = cosmic.warning.base;
            assert!(
                warning.blue < warning.green * 0.5 && (warning.red - warning.green).abs() < 0.3,
                "{theme} warning {warning:?} is not yellow"
            );
            let mark: cosmic::iced::Color = warning.into();
            let text = tone_text_color(&resolved, mark);
            for surface in surfaces(cosmic).into_iter().chain(selected_grounds(cosmic)) {
                assert!(
                    contrast(mark, surface) >= 3.0,
                    "{theme} warning is not seen on {surface:?}"
                );
            }
            let pane = resolved.current_container();
            for surface in [pane.base.into(), pane.component.base.into()] {
                assert!(
                    contrast(text, surface) >= 4.5,
                    "{theme} warning text is illegible on {surface:?}"
                );
            }
            if !cosmic.is_dark {
                let least = selected_grounds(cosmic)
                    .into_iter()
                    .map(|surface| contrast(mark, surface))
                    .fold(f32::INFINITY, f32::min);
                assert!(
                    least < 3.5,
                    "{theme} warning is darker than a mark needs: {least}"
                );
            }
            let red = cosmic.destructive.base;
            assert!(
                (warning.green - red.green).abs() > 0.2,
                "{theme} warning reads as the destructive red"
            );
            assert!(contrast(cosmic.warning.on.into(), mark) >= 4.5);
        }
    }

    #[test]
    fn stock_themes_take_a_legible_default_accent() {
        use crate::design::contrast;
        let ours = |dark: bool| {
            let (r, g, b) = if dark {
                DEFAULT_ACCENT_ON_DARK
            } else {
                DEFAULT_ACCENT_ON_LIGHT
            };
            cosmic::iced::Color::from_rgb8(r, g, b)
        };
        for (theme, resolved) in stock_themes() {
            let cosmic = resolved.cosmic();
            let accent: cosmic::iced::Color = cosmic.accent.base.into();
            let expected = ours(cosmic.is_dark);
            assert!(
                (accent.r - expected.r).abs() < 0.002
                    && (accent.g - expected.g).abs() < 0.002
                    && (accent.b - expected.b).abs() < 0.002,
                "{theme} accent {accent:?} is not the default {expected:?}"
            );
            let text: cosmic::iced::Color = cosmic.accent_text_color().into();
            for surface in surfaces(cosmic) {
                assert!(
                    contrast(text, surface) >= 4.5,
                    "{theme} accent text is illegible on {surface:?}"
                );
            }
            for surface in surfaces(cosmic).into_iter().chain(selected_grounds(cosmic)) {
                assert!(
                    contrast(accent, surface) >= 3.0,
                    "{theme} accent is not seen on {surface:?}"
                );
            }
            let button = &cosmic.accent_button;
            assert!(
                contrast(button.on.into(), button.base.into()) >= 4.5,
                "{theme} accent button label is illegible"
            );
        }
    }

    #[test]
    fn a_chosen_accent_is_kept() {
        use cosmic::cosmic_theme::{ThemeBuilder, palette::Srgb};
        let dark = ThemeBuilder::dark();
        let blue = dark.palette.as_ref().accent_blue;
        let default = default_accent_unless_chosen(dark.clone().build(), |_| None);
        assert_eq!(
            default.accent.base,
            with_default_accent(ThemeBuilder::dark()).accent.base,
            "an unchosen accent takes the default"
        );
        assert_ne!(default.accent.base, blue);
        let mut desktop = ThemeBuilder::dark();
        desktop.active_hint = 7;
        let kept = default_accent_unless_chosen(desktop.clone().build(), |_| Some(desktop.clone()));
        assert_eq!(kept.active_hint, 7);
        assert_eq!(kept.accent.base, default.accent.base);
        let contrasted =
            default_accent_unless_chosen(ThemeBuilder::dark_high_contrast().build(), |_| None);
        assert!(contrasted.is_high_contrast);
        assert_eq!(contrasted.accent.base, default.accent.base);
        let mut picked = ThemeBuilder::dark();
        picked.accent = Some(Srgb::new(blue.red, blue.green, blue.blue));
        let picked_theme = picked.clone().build();
        assert_eq!(
            default_accent_unless_chosen(picked_theme, |_| Some(picked.clone()))
                .accent
                .base,
            blue
        );
        let purple = Srgb::new(0.6, 0.3, 0.8);
        let chosen = ThemeBuilder::dark().accent(purple).build();
        let expected = chosen.accent.base;
        let read = std::cell::Cell::new(false);
        let kept = default_accent_unless_chosen(chosen, |_| {
            read.set(true);
            None
        });
        assert_eq!(kept.accent.base, expected);
        assert!(!read.get(), "a chosen accent needs no settings read");
        let system = cosmic::Theme::dark();
        let nord = AppTheme::Nord.resolve(&system);
        let (r, g, b) = AppTheme::Nord.terminal_theme().unwrap().palette().ansi[4].rgb();
        let accent = cosmic::iced::Color::from(nord.cosmic().accent.base);
        let blue = cosmic::iced::Color::from_rgb8(r, g, b);
        assert!(
            (accent.r - blue.r).abs() < 0.002
                && (accent.g - blue.g).abs() < 0.002
                && (accent.b - blue.b).abs() < 0.002,
            "Nord's accent {accent:?} is not its blue {blue:?}"
        );
    }

    #[test]
    fn component_states_stand_apart_from_the_component_fill() {
        use crate::design::contrast;
        let system = cosmic::Theme::dark();
        let themes = stock_themes().into_iter().chain(
            AppTheme::ALL
                .into_iter()
                .filter(|theme| !matches!(theme, AppTheme::System))
                .map(|theme| (theme.label(), theme.resolve(&system))),
        );
        for (theme, resolved) in themes {
            let cosmic = resolved.cosmic();
            for container in [
                cosmic.background(false),
                cosmic.primary(false),
                cosmic.secondary(false),
            ] {
                let component = &container.component;
                let base: cosmic::iced::Color = component.base.into();
                for (state, color, least) in [
                    ("hover", component.hover, 1.15),
                    ("selected", component.selected, 1.15),
                    ("pressed", component.pressed, 1.3),
                ] {
                    let ratio = contrast(color.into(), base);
                    assert!(
                        ratio >= least,
                        "{theme} {state} {color:?} on {base:?}: {ratio}"
                    );
                    let toward_ink = [
                        (color.red - component.base.red) * (component.on.red - component.base.red),
                        (color.green - component.base.green)
                            * (component.on.green - component.base.green),
                        (color.blue - component.base.blue)
                            * (component.on.blue - component.base.blue),
                    ]
                    .iter()
                    .sum::<f32>()
                        > 0.0;
                    assert!(toward_ink, "{theme} {state} leans away from the ink");
                }
            }
        }
    }

    #[test]
    fn component_states_that_lean_toward_the_ink_are_kept() {
        use cosmic::cosmic_theme::palette::Srgba;
        let same = |a: Srgba, b: Srgba| {
            [
                (a.red, b.red),
                (a.green, b.green),
                (a.blue, b.blue),
                (a.alpha, b.alpha),
            ]
            .iter()
            .all(|(a, b)| (a - b).abs() <= 0.5 / 255.0 + f32::EPSILON)
        };
        let dark = cosmic::cosmic_theme::Theme::dark_default();
        let kept = component_states_toward_ink(dark.clone());
        for (before, after) in [
            (dark.background(false), kept.background(false)),
            (dark.primary(false), kept.primary(false)),
        ] {
            let (before, after) = (&before.component, &after.component);
            assert!(
                same(after.hover, before.hover),
                "{:?} -> {:?}",
                before.hover,
                after.hover
            );
            assert!(
                same(after.pressed, before.pressed),
                "{:?} -> {:?}",
                before.pressed,
                after.pressed
            );
            assert!(!same(after.selected, after.hover));
        }
    }

    #[test]
    fn a_selected_component_stands_further_off_its_fill_than_a_hovered_one() {
        let distance = |from: cosmic::cosmic_theme::palette::Srgba,
                        to: cosmic::cosmic_theme::palette::Srgba| {
            (to.red - from.red).abs() + (to.green - from.green).abs() + (to.blue - from.blue).abs()
        };
        use cosmic::cosmic_theme::Theme;
        let desktop = [
            ("COSMIC dark", Theme::dark_default()),
            ("COSMIC light", Theme::light_default()),
            (
                "COSMIC high-contrast dark",
                Theme::high_contrast_dark_default(),
            ),
            (
                "COSMIC high-contrast light",
                Theme::high_contrast_light_default(),
            ),
        ];
        let system = cosmic::Theme::dark();
        let app = AppTheme::ALL
            .into_iter()
            .map(|theme| (theme.label(), theme.resolve(&system).cosmic().clone()));
        for (name, theme) in desktop.into_iter().chain(app) {
            let theme = component_states_toward_ink(theme);
            for container in [theme.background(false), theme.primary(false)] {
                let component = &container.component;
                let (hovered, selected) = (
                    distance(component.base, component.hover),
                    distance(component.base, component.selected),
                );
                assert!(
                    hovered > 0.0 && selected > hovered * 1.5,
                    "{name}: hovered {hovered}, selected {selected}"
                );
            }
        }
    }

    #[test]
    fn opaque_component_states_that_do_not_move_are_repaired() {
        let mut serialized =
            serde_json::to_value(cosmic::cosmic_theme::Theme::dark_default()).unwrap();
        let component = &mut serialized["primary"]["component"];
        let base = component["base"].clone();
        for state in ["hover", "selected", "pressed"] {
            component[state] = base.clone();
        }
        let flat: cosmic::cosmic_theme::Theme =
            cosmic::cosmic_theme::Theme::deserialize(&serialized).unwrap();
        let repaired = component_states_toward_ink(flat);
        let component = &repaired.primary(false).component;
        assert_ne!(component.hover, component.base);
        assert_ne!(component.pressed, component.base);
    }
}
