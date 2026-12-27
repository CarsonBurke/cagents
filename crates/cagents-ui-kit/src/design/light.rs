//! The light theme's own values, and how strongly each role paints on it.
//!
//! COSMIC's stock light theme puts the reading area on its darkest surface.
//! These values turn that around: what a person reads is the lightest
//! surface, what surrounds it steps down from there, and every tone that
//! says something is dark enough to read on all of them. They are used by
//! Light, and by System on a desktop whose light theme sets no surfaces of
//! its own.
//!
//! Views never name a value from here. They take a role from
//! [`design`](crate::design), which asks [`strengths`] how much of the ink or
//! of a tone it takes. `every_role_reads_on_the_light_theme` measures the
//! pairs.

use cosmic::{
    Theme,
    cosmic_theme::{Theme as CosmicTheme, ThemeBuilder},
    iced::Color,
};

/// The name the light theme goes by. It tells a theme with these values from
/// a desktop's own light theme and from a light terminal palette, which keep
/// theirs.
const NAME: &str = "cagents-light";

/// What is read: chats, code, diffs, documents and terminals.
const READING: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);
/// What stands beside it: the sidebar, inspectors and dialogs.
const BESIDE: (u8, u8, u8) = (0xF1, 0xF2, 0xF5);
/// A group set within either.
const WITHIN: (u8, u8, u8) = (0xE7, 0xE9, 0xEE);
/// The hue of the ink, a blue-black. COSMIC sets its lightness by the
/// surface it is on.
const INK: (u8, u8, u8) = (0x24, 0x26, 0x2D);
/// Added, passed, finished well.
const SUCCESS: (u8, u8, u8) = (0x11, 0x6B, 0x30);
/// Removed, failed, about to be lost.
const DESTRUCTIVE: (u8, u8, u8) = (0xB5, 0x1B, 0x26);
/// Merged.
pub(crate) const MERGED: (u8, u8, u8) = (0x6F, 0x42, 0xC1);

/// How much of the ink, or of a tone, each role lays on its surface.
///
/// A role on white needs more ink than the same role on a dark or mid-gray
/// surface to keep the same contrast, and less of a tone to be seen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Strengths {
    /// Text that recedes behind what the agent says, and muted glyphs.
    pub(crate) secondary: f32,
    /// A figure beside a secondary label.
    pub(crate) faint: f32,
    /// An empty field's words.
    pub(crate) placeholder: f32,
    /// A control that can't be used now.
    pub(crate) disabled: f32,
    /// The glyph of an icon button that can't be used now.
    pub(crate) disabled_icon: f32,
    /// Markdown's own marks and addresses in the editor, beside its words.
    pub(crate) markup: f32,
    /// A diff's line numbers.
    pub(crate) gutter: f32,
    /// The edge of a control a person types or chooses in, where it is drawn
    /// at a control's contrast. `None` leaves each control the edge it had,
    /// which for a checkbox's tile is none (#8851).
    pub(crate) control_edge: Option<f32>,
    /// The tone under a changed line.
    pub(crate) diff_row: f32,
    /// How far toward the ink the deepest plain ground lies that toned text
    /// must read on, such as a quote or a hovered row. `None` asks no more
    /// than the surface and a card.
    pub(crate) toned_text_ground: Option<f32>,
}

/// Every theme but the light one.
const STOCK: Strengths = Strengths {
    secondary: 0.72,
    faint: 0.62,
    placeholder: 0.5,
    disabled: 0.42,
    disabled_icon: 0.38,
    markup: 0.55,
    gutter: 0.48,
    control_edge: None,
    diff_row: 0.22,
    toned_text_ground: None,
};

const LIGHT: Strengths = Strengths {
    secondary: 0.8,
    faint: 0.73,
    placeholder: 0.72,
    disabled: 0.56,
    disabled_icon: 0.6,
    markup: 0.73,
    gutter: 0.74,
    control_edge: Some(0.56),
    diff_row: 0.15,
    toned_text_ground: Some(0.06),
};

/// The strengths `theme`'s roles are drawn at.
pub(crate) fn strengths(theme: &Theme) -> &'static Strengths {
    if is_own(theme.cosmic()) {
        &LIGHT
    } else {
        &STOCK
    }
}

/// Whether `theme` was built from these values.
pub(crate) fn is_own(theme: &CosmicTheme) -> bool {
    theme.name == NAME
}

/// `builder` with these surfaces and tones. An accent, a tint or a tone it
/// already names is a person's choice and stays.
pub(crate) fn on_own_surfaces(mut builder: ThemeBuilder) -> ThemeBuilder {
    use cosmic::cosmic_theme::palette::{Srgb, Srgba};
    let rgb = |color: (u8, u8, u8)| {
        let color: Color = Color::from_rgb8(color.0, color.1, color.2);
        Srgb::new(color.r, color.g, color.b)
    };
    let surface = |color| Some(Srgba::from(rgb(color)));
    builder.palette.as_mut().name = NAME.to_owned();
    builder.bg_color = surface(READING);
    builder.primary_container_bg = surface(BESIDE);
    builder.secondary_container_bg = surface(WITHIN);
    builder.text_tint.get_or_insert(rgb(INK));
    builder.success.get_or_insert(rgb(SUCCESS));
    builder.destructive.get_or_insert(rgb(DESTRUCTIVE));
    builder
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        design,
        settings::AppTheme,
        terminal::{PaneColors, TerminalTheme, ThemeColor},
    };
    use cosmic::cosmic_theme::Layer;

    /// Ordinary text, and what must be read as closely.
    const TEXT: f32 = 4.5;
    /// Icons, focus rings, control edges, and what can't be used now.
    const SHAPE: f32 = 3.0;

    type Role = (&'static str, fn(&Theme) -> Color);

    /// `role` as it is drawn over `ground`.
    fn over(ground: Color, role: Color) -> Color {
        design::mix(ground, Color { a: 1.0, ..role }, role.a)
    }

    fn ink(theme: &Theme) -> Color {
        theme.current_container().on.into()
    }

    /// The light theme as Light draws it, and as System does under each
    /// accent COSMIC's settings offer, in both contrasts.
    fn light_themes() -> Vec<(String, Theme)> {
        let system = Theme::light();
        let mut themes = vec![(
            "Light".to_owned(),
            crate::theme::resolve_theme(AppTheme::Light, &system),
        )];
        for (contrast, builder) in [
            ("", ThemeBuilder::light()),
            (" high contrast", ThemeBuilder::light_high_contrast()),
        ] {
            let palette = builder.palette.as_ref().clone();
            for (accent, color) in [
                ("unchosen", None),
                ("indigo", Some(palette.accent_indigo)),
                ("purple", Some(palette.accent_purple)),
                ("pink", Some(palette.accent_pink)),
                ("red", Some(palette.accent_red)),
                ("orange", Some(palette.accent_orange)),
                ("yellow", Some(palette.accent_yellow)),
                ("green", Some(palette.accent_green)),
                ("warm gray", Some(palette.accent_warm_grey)),
            ] {
                let mut builder = builder.clone();
                builder.accent = color.map(|color| color.color);
                let theme = crate::theme::shell_palette(builder.build());
                assert!(is_own(&theme), "System{contrast}, {accent} accent");
                themes.push((
                    format!("System{contrast}, {accent} accent"),
                    Theme::custom(std::sync::Arc::new(theme)),
                ));
            }
        }
        themes
    }

    /// Every pair a person has to read or find on the light theme, measured
    /// as it is drawn: each role over each ground it is set on, on the
    /// reading surface and on what stands beside it.
    ///
    /// A pair that fails here is fixed by its value above, not in a view.
    #[test]
    fn every_role_reads_on_the_light_theme() {
        let grounds: [Role; 6] = [
            ("the surface", design::base),
            ("a card", design::component_base),
            ("a raised block", design::raised),
            ("a sunken block", design::sunken),
            ("a popover", design::floating_fill),
            ("a hovered row", |theme| {
                over(
                    design::base(theme),
                    design::ink_tint(theme, design::HOVERED_TINT),
                )
            }),
        ];
        let chosen: [Role; 5] = [
            ("an inline code chip", design::code_chip),
            ("a message of the person's", design::accent_wash),
            ("a selected row", |theme| {
                over(
                    design::base(theme),
                    design::ink_tint(theme, design::SELECTED_TINT),
                )
            }),
            ("a keyboard-focused control", |theme| {
                over(design::base(theme), design::focus_fill(theme))
            }),
            ("the current row", |theme| {
                over(design::base(theme), design::current_row_fill(theme, 0.0))
            }),
        ];
        // A project's rows share a tray in the sidebar.
        let nested: [Role; 2] = [
            ("a selected row in a group", |theme| {
                over(
                    design::rail_tray(theme),
                    design::ink_tint(theme, design::SELECTED_TINT),
                )
            }),
            ("the current row in a group", |theme| {
                over(
                    design::rail_tray(theme),
                    design::current_row_fill(theme, 0.0),
                )
            }),
        ];
        let disabled: [Role; 2] = [
            ("a disabled control", design::disabled_color),
            ("a disabled icon", design::disabled_icon_color),
        ];
        let washes: [Role; 5] = [
            ("an added line", design::diff_added_color),
            ("a removed line", design::diff_removed_color),
            ("selected text", design::selection_wash),
            ("a find match", design::find_match_wash),
            ("the current find match", design::find_current_wash),
        ];
        let words: [Role; 10] = [
            ("text", ink),
            ("muted text", design::muted_color),
            ("timeline text", design::timeline_color),
            ("faint text", design::faint_color),
            ("a placeholder", design::field_placeholder_color),
            ("Markdown's marks", |theme| {
                design::mix(design::base(theme), ink(theme), design::markup_share(theme))
            }),
            ("a link", design::accent_color),
            ("added text", design::success_color),
            ("removed text", design::destructive_color),
            ("a warning's text", |theme| {
                design::tone_text_color(theme, design::warning_color(theme))
            }),
        ];
        let shapes: [Role; 6] = [
            ("a muted glyph", design::muted_icon_color),
            ("a focus edge", design::focus_edge),
            ("a passed mark", design::success_color),
            ("a failed mark", design::destructive_color),
            ("an attention mark", design::warning_color),
            ("a merged mark", design::merged_color),
        ];
        // What each kind of ground has set on it, and how well it must read.
        let mut failures = Vec::new();
        let mut measured = 0;
        for (name, mut theme) in light_themes() {
            for (layer, place) in [
                (Layer::Background, "the reading surface"),
                (Layer::Primary, "what stands beside it"),
            ] {
                theme.layer = layer;
                let mut measure = |roles: &[Role], grounds: &[Role], least: f32| {
                    for (role, color) in roles {
                        for (ground, surface) in grounds {
                            let surface = surface(&theme);
                            let ratio = design::contrast(over(surface, color(&theme)), surface);
                            measured += 1;
                            if ratio < least {
                                failures.push(format!(
                                    "{name}: {role} on {ground} of {place}: {ratio:.2} < {least}"
                                ));
                            }
                        }
                    }
                };
                measure(&words, &grounds, TEXT);
                measure(&words[..3], &chosen, TEXT);
                measure(&words[..1], &washes, TEXT);
                measure(&words[6..7], &washes[2..3], SHAPE);
                measure(&shapes, &grounds, SHAPE);
                measure(&shapes, &chosen, SHAPE);
                measure(
                    &[("a line number", |theme| {
                        let mut color = ink(theme);
                        color.a = design::diff_gutter_alpha(theme);
                        color
                    })],
                    &[grounds[0], washes[0], washes[1]],
                    TEXT,
                );
                measure(&[("its + sign", design::success_color)], &washes[..1], TEXT);
                measure(
                    &[("its - sign", design::destructive_color)],
                    &washes[1..2],
                    TEXT,
                );
                measure(
                    &[
                        ("a field's edge", design::field_edge),
                        ("a select's edge", design::control_surface_border),
                        ("a checkbox's edge", |theme| {
                            design::tile_edge(theme).expect("a light checkbox has an edge")
                        }),
                    ],
                    &grounds[..1],
                    SHAPE,
                );
                measure(&disabled, &grounds, SHAPE);
                if matches!(layer, Layer::Primary) {
                    measure(&words[..2], &nested, TEXT);
                    measure(&shapes, &nested, SHAPE);
                }
            }
            // A control set in a group on either, or on a card in one.
            theme.layer = Layer::Secondary;
            for (role, color) in &disabled {
                for (ground, surface) in &grounds[..2] {
                    let surface = surface(&theme);
                    let ratio = design::contrast(over(surface, color(&theme)), surface);
                    if ratio < SHAPE {
                        failures.push(format!(
                            "{name}: {role} on {ground} of a group: {ratio:.2} < {SHAPE}"
                        ));
                    }
                }
            }
        }
        assert!(measured > 0);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Match app's code colours read on every surface code is set on, and the
    /// terminal's own on its pane. ANSI's brightest white has no lighter
    /// surface to stand out from, so it is held to a mark's contrast.
    #[test]
    fn code_and_terminal_colours_read_on_the_light_theme() {
        let theme = crate::theme::resolve_theme(AppTheme::Light, &Theme::light());
        let syntax = crate::syntax_theme::syntect_theme(crate::settings::SyntaxTheme::Auto, false);
        let colors = syntax
            .scopes
            .iter()
            .filter_map(|item| item.style.foreground)
            .chain(syntax.settings.foreground);
        let mut measured = 0;
        for color in colors {
            let ink = Color::from_rgb8(color.r, color.g, color.b);
            for ground in [design::base, design::raised, design::sunken] {
                let ratio = design::contrast(ink, ground(&theme));
                assert!(ratio >= TEXT, "{color:?}: {ratio}");
                measured += 1;
            }
        }
        assert!(measured > 0);

        let hex = |color: Color| {
            let [r, g, b, _] = color.into_rgba8();
            ThemeColor::from_rgb(r, g, b)
        };
        let pane = PaneColors {
            background: hex(design::base(&theme)),
            foreground: hex(ink(&theme)),
        };
        let palette = TerminalTheme::Light.palette().on_pane(pane);
        for (index, color) in palette.ansi.iter().enumerate() {
            let least = if index == 15 { SHAPE } else { TEXT };
            let ratio = color.contrast(palette.background);
            assert!(ratio >= least, "ANSI {index}: {ratio}");
        }
    }

    /// The reading surface is the lightest, and each layer around it is a
    /// visible step darker than the one before.
    #[test]
    fn the_reading_surface_is_the_lightest() {
        for (name, theme) in light_themes() {
            let cosmic = theme.cosmic();
            let [reading, beside, within] = [
                cosmic.background(false),
                cosmic.primary(false),
                cosmic.secondary(false),
            ]
            .map(|container| Color::from(container.base));
            for (lighter, darker) in [(reading, beside), (beside, within)] {
                let step = design::contrast(lighter, darker);
                assert!(lighter.r > darker.r && step >= 1.07, "{name}: {step}");
            }
        }
    }

    /// The person's own choices on the desktop outlast these values: an
    /// accent is kept, and a light theme with surfaces of its own is not
    /// repainted.
    #[test]
    fn a_desktops_own_choices_are_kept() {
        let palette = ThemeBuilder::light().palette;
        let purple = palette.as_ref().accent_purple;
        let accented =
            crate::theme::shell_palette(ThemeBuilder::light().accent(purple.color).build());
        assert!(is_own(&accented));
        let kept: Color = accented.accent.base.into();
        let chosen: Color = purple.into();
        assert!(
            design::contrast(kept, chosen) < 1.01,
            "{kept:?} is not {chosen:?}"
        );

        let mut own = ThemeBuilder::light().accent(purple.color);
        // In whole bytes, which is how a theme is kept.
        let [red, green, blue] = [230.0, 217.0, 204.0].map(|byte: f32| byte / 255.0);
        own.bg_color = Some(cosmic::cosmic_theme::palette::Srgba::new(
            red, green, blue, 1.0,
        ));
        let own = own.build();
        let shown = crate::theme::shell_palette(own.clone());
        assert!(!is_own(&shown));
        let [kept, chosen] =
            [&shown, &own].map(|theme| Color::from(theme.background(false).base).into_rgba8());
        assert_eq!(kept, chosen);
    }

    /// Dark, the terminal palettes and a desktop's own surfaces are drawn at
    /// the strengths they always were.
    #[test]
    fn no_other_theme_takes_these_strengths() {
        let system = Theme::dark();
        for app in AppTheme::ALL {
            let theme = crate::theme::resolve_theme(app, &system);
            let expected = if app == AppTheme::Light { LIGHT } else { STOCK };
            assert_eq!(*strengths(&theme), expected, "{app:?}");
        }
        assert_eq!(*strengths(&Theme::light()), STOCK);
    }
}
