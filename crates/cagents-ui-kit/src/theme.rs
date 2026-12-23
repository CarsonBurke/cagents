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
                with_default_accent(crate::design::light::on_own_surfaces(ThemeBuilder::light())),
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
    let preferred_ink = [
        palette.foreground,
        palette.ansi[if palette.light { 0 } else { 7 }],
        palette.ansi[if palette.light { 8 } else { 15 }],
    ]
    .into_iter()
    .map(|color| {
        let rgb = rgb(color);
        Srgba::new(rgb.red, rgb.green, rgb.blue, 1.0)
    })
    .max_by(|a, b| {
        let score = |c: Srgba| {
            let lum = relative_luminance(c.into());
            if palette.light { -lum } else { lum }
        };
        score(*a).total_cmp(&score(*b))
    });
    cosmic::Theme::custom(std::sync::Arc::new(component_states_toward_ink_with_ink(
        builder.build(),
        preferred_ink,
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

/// A desktop theme with what the application gives it where nobody chose:
/// the default accent, and the light theme's surfaces and tones. What someone
/// did choose stays as it came.
fn defaults_unless_chosen(
    theme: cosmic::cosmic_theme::Theme,
    desktop: impl FnOnce(bool) -> Option<cosmic::cosmic_theme::ThemeBuilder>,
) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::{CosmicPalette, palette::Srgba};
    // Within half a step of an 8-bit channel, which a theme read from its RON
    // settings may be rounded by.
    let same = |a: Srgba, b: Srgba| {
        (a.red - b.red)
            .abs()
            .max((a.green - b.green).abs())
            .max((a.blue - b.blue).abs())
            <= 0.5 / 255.0
    };
    let stock_accent = same(theme.accent.base, theme.palette.accent_blue);
    let stock_light = !theme.is_dark
        && !crate::design::light::is_own(&theme)
        && same(theme.background(false).base, theme.palette.gray_1);
    if !stock_accent && !stock_light {
        return theme;
    }
    let mut builder = desktop(theme.is_dark).unwrap_or_default();
    let own_accent = stock_accent && builder.accent.is_none();
    let own_surfaces = stock_light
        && builder.bg_color.is_none()
        && builder.primary_container_bg.is_none()
        && builder.secondary_container_bg.is_none();
    if !own_accent && !own_surfaces {
        return theme;
    }
    // A theme can carry an accent its builder doesn't name, as one rebuilt
    // for the desktop portal's accent does.
    if !own_accent {
        builder.accent = Some(theme.accent.base.color);
    }
    let inner = theme.palette.clone();
    builder.palette = match (theme.is_dark, theme.is_high_contrast) {
        (true, false) => CosmicPalette::Dark(inner),
        (true, true) => CosmicPalette::HighContrastDark(inner),
        (false, false) => CosmicPalette::Light(inner),
        (false, true) => CosmicPalette::HighContrastLight(inner),
    };
    if own_surfaces {
        builder = crate::design::light::on_own_surfaces(builder);
    }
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
/// vanishes into white. It is as dark as a mark on the current row of a
/// project's group needs.
const ATTENTION_ON_LIGHT: (u8, u8, u8) = (0x83, 0x57, 0x00);

/// Every theme the shell applies: COSMIC's, as the shell adjusts it.
pub fn shell_palette(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    component_states_toward_ink(components_raised(warning_in_yellow(
        defaults_unless_chosen(theme, desktop_theme_builder),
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
const ROW_TEXT_CONTRAST_FLOOR: f32 = 4.5;
const ROW_TEXT_CONTRAST_TARGET: f32 = 4.52;

fn relative_luminance(color: cosmic::iced::Color) -> f32 {
    let channel = |c: f32| {
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.r) + 0.7152 * channel(color.g) + 0.0722 * channel(color.b)
}

fn composite_over(top: cosmic::iced::Color, bottom: cosmic::iced::Color) -> cosmic::iced::Color {
    let alpha = top.a + bottom.a * (1.0 - top.a);
    if alpha <= f32::EPSILON {
        return bottom;
    }
    let blend = |t: f32, b: f32| (t * top.a + b * bottom.a * (1.0 - top.a)) / alpha;
    cosmic::iced::Color {
        r: blend(top.r, bottom.r),
        g: blend(top.g, bottom.g),
        b: blend(top.b, bottom.b),
        a: alpha,
    }
}

fn lift_ink_for_rows(
    current: cosmic::cosmic_theme::palette::Srgba,
    is_dark: bool,
    preferred: Option<cosmic::cosmic_theme::palette::Srgba>,
    legible: impl Fn(cosmic::iced::Color, f32) -> bool,
) -> Option<cosmic::cosmic_theme::palette::Srgba> {
    use cosmic::cosmic_theme::palette::Srgba;
    use cosmic::iced::Color;

    let start: Color = current.into();
    if legible(start, ROW_TEXT_CONTRAST_FLOOR) {
        return None;
    }
    let search = |from: Color, to: Color| -> Option<Color> {
        if !legible(to, ROW_TEXT_CONTRAST_TARGET) {
            return None;
        }
        let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
        for _ in 0..12 {
            let mid = (lo + hi) / 2.0;
            if legible(crate::design::mix(from, to, mid), ROW_TEXT_CONTRAST_TARGET) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Some(crate::design::mix(from, to, hi))
    };
    let extreme = if is_dark { Color::WHITE } else { Color::BLACK };
    let lifted = if let Some(pref) = preferred {
        let pref: Color = pref.into();
        search(start, pref)
            .or_else(|| search(pref, extreme))
            .unwrap_or(extreme)
    } else {
        search(start, extreme).unwrap_or(extreme)
    };
    Some(Srgba::new(lifted.r, lifted.g, lifted.b, current.alpha))
}

/// The light theme's cards and rows, raised off their surface as a code block
/// is. COSMIC sets a component eight steps off a light surface, which on white
/// is a gray slab.
fn components_raised(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    if !crate::design::light::is_own(&theme) {
        return theme;
    }
    with_containers(theme, |_, container| {
        let ink = container.on.into();
        let surface = container.base.into();
        let component = &mut container.component;
        let alpha = component.base.alpha;
        let step = |from, share| {
            let color = crate::design::mix(from, ink, share);
            cosmic::cosmic_theme::palette::Srgba::new(color.r, color.g, color.b, alpha)
        };
        component.base = step(surface, crate::design::RAISED);
        component.hover = step(component.base.into(), COMPONENT_HOVER_SHARE);
        component.pressed = step(component.base.into(), COMPONENT_PRESSED_SHARE);
        true
    })
}

/// A theme's containers, by the names it is saved with.
const CONTAINERS: [&str; 6] = [
    "background",
    "primary",
    "secondary",
    "transparent_background",
    "transparent_primary",
    "transparent_secondary",
];

/// `theme` with `change` made to its containers, which COSMIC lets no
/// one else write; `change` says whether it changed one.
fn with_containers(
    theme: cosmic::cosmic_theme::Theme,
    mut change: impl FnMut(&str, &mut cosmic::cosmic_theme::Container) -> bool,
) -> cosmic::cosmic_theme::Theme {
    let mut serialized = match serde_json::to_value(&theme) {
        Ok(serialized) => serialized,
        Err(_) => return theme,
    };
    let mut changed = false;
    for key in CONTAINERS {
        let Ok(mut container) = serde_json::from_value(serialized[key].clone()) else {
            continue;
        };
        if change(key, &mut container)
            && let Ok(value) = serde_json::to_value(&container)
        {
            serialized[key] = value;
            changed = true;
        }
    }
    if !changed {
        return theme;
    }
    match cosmic::cosmic_theme::Theme::deserialize(&serialized) {
        Ok(changed) => changed,
        Err(error) => {
            debug_assert!(false, "a COSMIC theme reads back: {error}");
            theme
        }
    }
}

fn component_states_toward_ink(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    component_states_toward_ink_with_ink(theme, None)
}

fn component_states_toward_ink_with_ink(
    theme: cosmic::cosmic_theme::Theme,
    preferred_ink: Option<cosmic::cosmic_theme::palette::Srgba>,
) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::palette::Srgba;
    use cosmic::iced::Color;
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
    let window_bg: Color = theme.background(false).base.into();
    let accent: Color = theme.accent.base.into();
    let is_dark = theme.is_dark;
    with_containers(theme, |key, container| {
        let mut container_changed = false;
        let (base, ink) = (container.component.base, container.component.on);
        let lean = lean(base, container.component.hover, ink);
        let translucent = key.starts_with("transparent_");
        if !(translucent && lean == 0.0) {
            if lean <= 0.0 {
                container.component.hover = toward(base, ink, COMPONENT_HOVER_SHARE);
                container.component.pressed = toward(base, ink, COMPONENT_PRESSED_SHARE);
                container_changed = true;
            }
            let selected = beyond(base, container.component.hover, COMPONENT_SELECTED_STEPS);
            if selected != container.component.selected {
                container.component.selected = selected;
                container_changed = true;
            }
        }

        let floating = if is_dark {
            composite_over(container.component.base.into(), window_bg)
        } else {
            crate::design::mix(Color::WHITE, window_bg, 0.12)
        };
        let selected_tinted = crate::design::mix(
            composite_over(container.component.selected.into(), window_bg),
            accent,
            crate::design::CURRENT_ROW_ACCENT,
        );
        let row_legible = |candidate: Color, floor: f32| {
            let current_row = crate::design::mix(
                crate::design::mix(floating, candidate, crate::design::SELECTED_TINT),
                accent,
                crate::design::CURRENT_ROW_ACCENT,
            );
            crate::design::contrast(candidate, selected_tinted) >= floor
                && crate::design::contrast(candidate, current_row) >= floor
        };

        if let Some(lifted) =
            lift_ink_for_rows(container.component.on, is_dark, preferred_ink, row_legible)
        {
            container.component.on = lifted;
            container_changed = true;
        }
        if let Some(lifted) = lift_ink_for_rows(container.on, is_dark, preferred_ink, row_legible) {
            container.on = lifted;
            container_changed = true;
        }
        container_changed
    })
}

/// Tracks whether a desktop shell theme change has landed that open document
/// pages have not been re-rendered for yet.
///
/// The staleness flag is recorded on libcosmic's `system_theme_update` hook
/// (whose returned task libcosmic discards on theme changes) and cleared only
/// when the application flushes the active theme onto its open documents.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DocumentToneSync {
    stale: bool,
}

impl DocumentToneSync {
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    /// Marks open documents stale iff the application follows the desktop
    /// system theme, returning whether they are now stale.
    pub fn mark_stale_for(&mut self, app_theme: AppTheme) -> bool {
        self.stale = app_theme == AppTheme::System;
        self.stale
    }

    /// Clears the stale flag and returns the active theme to re-render open
    /// documents with, or `None` when documents are already current.
    pub fn take_stale_theme(&mut self) -> Option<cosmic::Theme> {
        if !std::mem::take(&mut self.stale) {
            return None;
        }
        Some(cosmic::theme::active())
    }
}

/// Watches the desktop shell's light/dark mode configuration so both
/// `cagents-ui` and `ceditor` receive a normal application message (whose
/// returned task libcosmic honours) when the system theme flips.
///
/// `message` must be a non-capturing closure (zero-sized) because iced's
/// `Subscription::map` asserts a zero-sized mapper at monomorphization time.
pub fn watch_system_theme_mode<M: 'static, F: Fn() -> M + Send + Clone + 'static>(
    core: &cosmic::Core,
    message: F,
) -> cosmic::iced::Subscription<M> {
    core.watch_config::<cosmic::cosmic_theme::ThemeMode>(cosmic::cosmic_theme::THEME_MODE_ID)
        .map(move |_| message())
}

/// Resolves the window's COSMIC theme, re-renders open documents for that
/// exact outgoing theme, and batches the theme and UI-scale commands.
pub fn apply_window_appearance<M: Send + 'static>(
    app_theme: AppTheme,
    system_theme: &cosmic::Theme,
    ui_scale: f32,
    retone: impl FnOnce(&cosmic::Theme) -> cosmic::app::Task<M>,
) -> cosmic::app::Task<M> {
    let theme = resolve_theme(app_theme, system_theme);
    let documents = retone(&theme);
    cosmic::app::Task::batch([
        cosmic::command::set_theme(theme),
        documents,
        cosmic::app::Task::done(cosmic::Action::Cosmic(cosmic::app::Action::ScaleFactor(
            ui_scale,
        ))),
    ])
}

#[cfg(test)]
mod document_tone_tests {
    use super::*;

    #[test]
    fn document_tone_sync_tracks_system_theme_staleness_and_clears_on_take() {
        let mut sync = DocumentToneSync::default();
        assert!(!sync.is_stale());
        assert!(sync.take_stale_theme().is_none());

        assert!(!sync.mark_stale_for(AppTheme::Dark));
        assert!(!sync.is_stale());

        assert!(sync.mark_stale_for(AppTheme::System));
        assert!(sync.is_stale());
        assert!(sync.take_stale_theme().is_some());
        assert!(!sync.is_stale());
        assert!(sync.take_stale_theme().is_none());

        assert!(sync.mark_stale_for(AppTheme::System));
        assert!(!sync.mark_stale_for(AppTheme::Light));
        assert!(!sync.is_stale());
    }

    #[test]
    fn watch_system_theme_mode_monomorphizes_with_non_capturing_closure() {
        let core = cosmic::Core::default();
        let _subscription = watch_system_theme_mode(&core, || ());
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
                // A list's current row is the darkest a mark is set on.
                let current = |surface| {
                    crate::design::mix(
                        surface,
                        cosmic.accent.base.into(),
                        crate::design::CURRENT_ROW_ACCENT,
                    )
                };
                let least = selected_grounds(cosmic)
                    .into_iter()
                    .map(current)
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
        let default = defaults_unless_chosen(dark.clone().build(), |_| None);
        assert_eq!(
            default.accent.base,
            with_default_accent(ThemeBuilder::dark()).accent.base,
            "an unchosen accent takes the default"
        );
        assert_ne!(default.accent.base, blue);
        let mut desktop = ThemeBuilder::dark();
        desktop.active_hint = 7;
        let kept = defaults_unless_chosen(desktop.clone().build(), |_| Some(desktop.clone()));
        assert_eq!(kept.active_hint, 7);
        assert_eq!(kept.accent.base, default.accent.base);
        let contrasted =
            defaults_unless_chosen(ThemeBuilder::dark_high_contrast().build(), |_| None);
        assert!(contrasted.is_high_contrast);
        assert_eq!(contrasted.accent.base, default.accent.base);
        let mut picked = ThemeBuilder::dark();
        picked.accent = Some(Srgb::new(blue.red, blue.green, blue.blue));
        let picked_theme = picked.clone().build();
        assert_eq!(
            defaults_unless_chosen(picked_theme, |_| Some(picked.clone()))
                .accent
                .base,
            blue
        );
        let purple = Srgb::new(0.6, 0.3, 0.8);
        let chosen = ThemeBuilder::dark().accent(purple).build();
        let expected = chosen.accent.base;
        let read = std::cell::Cell::new(false);
        let kept = defaults_unless_chosen(chosen, |_| {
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

    #[test]
    fn row_text_keeps_aa_contrast_in_every_theme_including_nord() {
        use crate::design::{CURRENT_ROW_ACCENT, SELECTED_TINT, contrast, floating_fill, mix};
        let system = cosmic::Theme::dark();
        let themes = stock_themes()
            .into_iter()
            .chain([
                ("Dark high-contrast", cosmic::Theme::dark_hc()),
                ("Light high-contrast", cosmic::Theme::light_hc()),
            ])
            .chain(
                AppTheme::ALL
                    .into_iter()
                    .filter(|theme| !matches!(theme, AppTheme::System))
                    .map(|theme| (theme.label(), theme.resolve(&system))),
            );
        for (name, resolved) in themes {
            let accent: cosmic::iced::Color = resolved.cosmic().accent.base.into();
            let window_bg: cosmic::iced::Color = resolved.cosmic().background(false).base.into();
            let surface = floating_fill(&resolved);
            let ink: cosmic::iced::Color = resolved.current_container().on.into();
            let current_row = mix(mix(surface, ink, SELECTED_TINT), accent, CURRENT_ROW_ACCENT);
            let on_current = contrast(ink, current_row);
            assert!(
                on_current >= 4.5,
                "{name}: container ink on floating current row at {on_current}"
            );
            if resolved.cosmic().is_high_contrast {
                continue;
            }
            for container in [
                resolved.cosmic().background(false),
                resolved.cosmic().primary(false),
                resolved.cosmic().secondary(false),
            ] {
                let selected_tinted = mix(
                    composite_over(container.component.selected.into(), window_bg),
                    accent,
                    CURRENT_ROW_ACCENT,
                );
                let on_selected = contrast(container.component.on.into(), selected_tinted);
                assert!(
                    on_selected >= 4.5,
                    "{name}: component ink on tinted selected state at {on_selected}"
                );
            }
        }
        // High-headroom themes keep their original container ink untouched
        // (within Theme's 8-bit serde round-trip).
        let dark = cosmic::cosmic_theme::Theme::dark_default();
        let kept = component_states_toward_ink(dark.clone());
        let same = |a: cosmic::cosmic_theme::palette::Srgba,
                    b: cosmic::cosmic_theme::palette::Srgba| {
            [
                (a.red, b.red),
                (a.green, b.green),
                (a.blue, b.blue),
                (a.alpha, b.alpha),
            ]
            .iter()
            .all(|(a, b)| (a - b).abs() <= 0.5 / 255.0 + f32::EPSILON)
        };
        assert!(same(kept.background(false).on, dark.background(false).on));
    }
}
