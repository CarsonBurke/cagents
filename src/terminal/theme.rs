//! Terminal palette presets from the MIT-licensed iTerm2 Color Schemes collection.
use serde::{Deserialize, Serialize};

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn presets_round_trip_through_settings_and_wire_protocol() {
        for &(theme, _, id) in TerminalTheme::PRESETS {
            assert_eq!(serde_json::to_value(theme).unwrap(), id);
            let wire = postcard::to_allocvec(&theme).unwrap();
            assert_eq!(postcard::from_bytes::<TerminalTheme>(&wire).unwrap(), theme);
            let palette = theme.palette();
            let custom = TerminalTheme::Custom(palette);
            assert_eq!(
                serde_json::from_value::<TerminalTheme>(serde_json::to_value(custom).unwrap())
                    .unwrap(),
                custom
            );
            assert_eq!(
                postcard::from_bytes::<TerminalTheme>(&postcard::to_allocvec(&custom).unwrap())
                    .unwrap(),
                custom
            );
        }
    }

    #[test]
    fn custom_colors_reject_invalid_hex_and_palette_lengths() {
        for invalid in ["red", "#fff", "#1234567", "#zz0000", "#é1234"] {
            assert!(serde_json::from_value::<ThemeColor>(serde_json::json!(invalid)).is_err());
        }
        let mut palette = serde_json::to_value(TerminalTheme::Dark.palette()).unwrap();
        palette["ansi"].as_array_mut().unwrap().pop();
        assert!(serde_json::from_value::<TerminalPalette>(palette).is_err());
    }

    fn hex(value: u32) -> ThemeColor {
        ThemeColor(value)
    }

    fn pane(background: u32, foreground: u32) -> PaneColors {
        PaneColors {
            background: hex(background),
            foreground: hex(foreground),
        }
    }

    /// COSMIC's own Dark and Light panes: the colors that keep their
    /// contrast on the pane stay, and the rest move only as far as the
    /// contrast they had on the preset's own background.
    #[test]
    fn presets_on_cosmic_panes_keep_their_colors_as_readable_as_designed() {
        let dark = TerminalTheme::Dark
            .palette()
            .on_pane(pane(0x1b1b1b, 0xe6e6e6));
        assert_eq!(
            dark.ansi.map(|color| color.0),
            [
                0x41495a, 0xca6771, 0xa3be8c, 0xebcb8b, 0x88a9cb, 0xbe96b7, 0x88c0d0, 0xe5e9f0,
                0x525d72, 0xdb8f77, 0xb1d196, 0xf0d399, 0x8fbcdb, 0xc5a0c0, 0x93ccdc, 0xeceff4,
            ]
        );
        let light = TerminalTheme::Light
            .palette()
            .on_pane(pane(0xd7d7d7, 0x1b1b1b));
        assert_eq!(
            light.ansi.map(|color| color.0),
            [
                0x24292f, 0xa31822, 0x0a4c1e, 0x5e3900, 0x0551ac, 0x663db1, 0x136167, 0x565e66,
                0x414850, 0x86091d, 0x126329, 0x7a5000, 0x033e8b, 0x4e2a91, 0x05494e, 0x727981,
            ]
        );
        for (moved, own, background, foreground) in [
            (dark, TerminalTheme::Dark.palette(), 0x1b1b1b, 0xe6e6e6),
            (light, TerminalTheme::Light.palette(), 0xd7d7d7, 0x1b1b1b),
        ] {
            assert_eq!(
                (
                    moved.background,
                    moved.foreground,
                    moved.cursor,
                    moved.light
                ),
                (hex(background), hex(foreground), hex(foreground), own.light)
            );
        }
    }

    #[test]
    fn a_preset_on_any_pane_reads_at_least_as_designed_up_to_the_panes_text() {
        for (preset, background, foreground) in [
            (TerminalTheme::Dark, 0x1b1b1b, 0xe6e6e6),
            (TerminalTheme::Dark, 0x050505, 0xe6e6e6),
            (TerminalTheme::Dark, 0x454545, 0xe6e6e6),
            (TerminalTheme::Light, 0xd7d7d7, 0x1b1b1b),
            (TerminalTheme::Light, 0xf6f6f6, 0x1b1b1b),
            (TerminalTheme::Light, 0x909090, 0x101010),
        ] {
            let own = preset.palette();
            let pane = pane(background, foreground);
            assert_eq!(pane.is_dark(), !own.light);
            let ceiling = pane
                .foreground
                .contrast(pane.background)
                .min(READABLE_CONTRAST);
            let moved = own.on_pane(pane);
            for (index, (was, now)) in own.ansi.into_iter().zip(moved.ansi).enumerate() {
                let wanted = was.contrast(own.background).min(ceiling);
                let had = was.contrast(pane.background);
                let reached = now.contrast(pane.background);
                let context = format!("{preset:?} on {background:06x}, color {index}");
                if had >= wanted {
                    assert_eq!(now, was, "{context} already read well enough");
                } else {
                    assert!(reached >= wanted, "{context}: {reached} < {wanted}");
                    // No further than the rounding of one 8-bit step.
                    assert!(reached < wanted + 0.1, "{context}: {reached} > {wanted}");
                }
            }
        }
    }

    #[test]
    fn a_moved_color_keeps_its_hue_either_way() {
        // Light's red on COSMIC's Light pane, and Dark's red on a lighter
        // dark pane than COSMIC's, where lightening has a long way to go.
        let darker = hex(0xcf222e).keeping_contrast(hex(0xd7d7d7), 5.0);
        let lighter = hex(0xbf616a).keeping_contrast(hex(0x454545), 4.6);
        for (moved, from) in [(darker, 0xcf222e), (lighter, 0xbf616a)] {
            let (r, g, b) = moved.rgb();
            assert_ne!(moved, hex(from));
            assert!(
                r > g.saturating_add(60) && r > b.saturating_add(50),
                "{moved:?}"
            );
        }
    }

    fn rgb(value: u32) -> crate::terminal::Rgb {
        hex(value).into()
    }

    /// Every preset's sixteen colors, and Dark and Light as drawn on
    /// COSMIC's panes, read as text on the background they are drawn on,
    /// and those that already did are untouched.
    #[test]
    fn every_palette_color_reads_as_text_on_its_background() {
        let presets = TerminalTheme::PRESETS
            .iter()
            .filter(|(theme, _, _)| *theme != TerminalTheme::Auto)
            .map(|&(theme, _, _)| (format!("{theme:?}"), theme.palette()));
        let panes = [
            (TerminalTheme::Dark, pane(0x1b1b1b, 0xe6e6e6)),
            (TerminalTheme::Light, pane(0xd7d7d7, 0x1b1b1b)),
        ]
        .map(|(theme, pane)| {
            (
                format!("{theme:?} on its pane"),
                theme.palette().on_pane(pane),
            )
        });
        let mut lifted = 0;
        for (name, palette) in presets.chain(panes) {
            let mut ink = LegibleInk::default();
            for (index, color) in palette.ansi.into_iter().enumerate() {
                let (drawn_rgb, faint) =
                    ink.ink("x", color.into(), palette.background.into(), true, false);
                assert!(!faint);
                let drawn = ThemeColor::from(drawn_rgb);
                let had = color.contrast(palette.background);
                let reached = drawn.contrast(palette.background);
                if had >= MINIMUM_TEXT_CONTRAST {
                    assert_eq!(drawn, color, "{name} color {index} already read");
                } else {
                    lifted += 1;
                    assert!(
                        reached >= MINIMUM_TEXT_CONTRAST,
                        "{name} color {index}: {reached}"
                    );
                    // No further than an 8-bit step's rounding past the floor.
                    assert!(
                        reached < MINIMUM_TEXT_CONTRAST + 0.1,
                        "{name} color {index}: {reached}"
                    );
                }
            }
        }
        assert!(lifted > 0);
        // The faint colors #7917 named: Dark's black (1.9:1) and bright black
        // (2.6:1), which carries autosuggestions and comments, keep their
        // blue-gray hue as they are lifted.
        let dark = TerminalTheme::Dark.palette();
        for slot in [0, 8] {
            let drawn = ThemeColor::from(
                LegibleInk::default()
                    .ink(
                        "x",
                        dark.ansi[slot].into(),
                        dark.background.into(),
                        true,
                        false,
                    )
                    .0,
            );
            let (r, g, b) = drawn.rgb();
            assert!(b > g && g > r, "{drawn:?}");
            assert!(drawn.contrast(dark.background) >= MINIMUM_TEXT_CONTRAST);
        }
    }

    /// Black and bright black stay as designed where a program paints them
    /// behind text, and text on a bright chip keeps the black that already
    /// reads there.
    #[test]
    fn faint_colors_keep_their_shade_as_backgrounds_and_where_they_read() {
        let dark = TerminalTheme::Dark.palette();
        let black = rgb(dark.ansi[0].0);
        let yellow = rgb(dark.ansi[3].0);
        let mut ink = LegibleInk::default();
        assert_eq!(ink.ink("x", black, yellow, true, false), (black, false));
        // White text on a black bar reads against the bar, not the screen.
        let white = rgb(dark.ansi[15].0);
        assert_eq!(ink.ink("x", white, black, true, false), (white, false));
        // The cache answers for the pair it was asked about only.
        assert_ne!(
            ink.ink("x", black, rgb(dark.background.0), true, false).0,
            black
        );
        assert_eq!(ink.ink("x", black, yellow, true, false), (black, false));
    }

    #[test]
    fn drawings_keep_their_colors_and_blank_cells_follow_the_text() {
        let (black, background) = (rgb(0x3b4252), rgb(0x101010));
        let mut ink = LegibleInk::default();
        for text in ["\u{2500}", "\u{2580}", "\u{2588}", "\u{e0b0}", "\u{1fb00}"] {
            assert_eq!(
                ink.ink(text, black, background, true, false),
                (black, false),
                "{text:?}"
            );
            // Faint box-drawing line art keeps its designed color and faint alpha.
            assert_eq!(
                ink.ink(text, black, background, true, true),
                (black, true),
                "faint {text:?}"
            );
        }
        // A space or an empty cell is lifted with the text around it, so a
        // selection, drawn in the foreground, stays one color across the
        // words it covers.
        for text in [
            "x",
            " ",
            "",
            "\u{2800}\u{28ff}",
            "\u{25a0}",
            "\u{e0a0}",
            "\u{1fbf7}",
        ] {
            assert_ne!(
                ink.ink(text, black, background, true, false).0,
                black,
                "{text:?}"
            );
        }
        // Text a program drew in its background's own color was hidden on
        // purpose; a theme color that is its background, as Solarized
        // Dark's bright black is, still reads.
        assert_eq!(
            ink.ink("~", background, background, false, false),
            (background, false)
        );
        assert_ne!(
            ink.ink("~", background, background, true, false).0,
            background
        );
    }

    #[test]
    fn minimum_contrast_levels_dim_text_and_box_drawing() {
        let dark_bg = rgb(0x101010);
        let dark_fg = rgb(0xd8d8d8);
        let faint_inlay = rgb(0x4c566a);
        let light_bg = rgb(0xffffff);
        let light_fg = rgb(0x24292f);

        // Off preserves exact foreground colors and faint alpha untouched.
        let mut off = LegibleInk::new(TerminalMinimumContrast::Off);
        assert_eq!(
            off.ink("x", faint_inlay, dark_bg, false, false),
            (faint_inlay, false)
        );
        assert_eq!(off.ink("x", dark_fg, dark_bg, true, true), (dark_fg, true));
        assert_eq!(
            off.ink("\u{2500}", faint_inlay, dark_bg, true, true),
            (faint_inlay, true)
        );

        // 3:1 (Standard) lifts faint truecolor and SGR 2 dim text to >= 3.0,
        // composites dim text into opaque RGB (faint = false), and leaves
        // already-legible dim text visibly dimmed without over-lifting.
        let mut std_ink = LegibleInk::new(TerminalMinimumContrast::Standard);
        let (inlay_std, inlay_faint) = std_ink.ink("x", faint_inlay, dark_bg, false, false);
        assert!(!inlay_faint);
        assert!(ThemeColor::from(inlay_std).contrast(dark_bg.into()) >= MINIMUM_TEXT_CONTRAST);

        let (dim_dark_std, keep_faint) = std_ink.ink("x", dark_fg, dark_bg, true, true);
        assert!(!keep_faint);
        let full_dark_contrast = ThemeColor::from(dark_fg).contrast(dark_bg.into());
        let dim_dark_contrast = ThemeColor::from(dim_dark_std).contrast(dark_bg.into());
        assert_eq!(dim_dark_std, blend_faint(dark_fg, dark_bg));
        assert!(
            dim_dark_contrast >= MINIMUM_TEXT_CONTRAST
                && dim_dark_contrast < full_dark_contrast * 0.6,
            "dim dark text should stay visibly dimmer than full foreground: {dim_dark_contrast} vs {full_dark_contrast}"
        );

        let (dim_inlay_std, keep_faint) = std_ink.ink("x", faint_inlay, dark_bg, false, true);
        assert!(!keep_faint);
        assert!(ThemeColor::from(dim_inlay_std).contrast(dark_bg.into()) >= MINIMUM_TEXT_CONTRAST);

        // 4.5:1 (High) reaches >= 4.5 even for SGR 2 dim text on pure white
        // light backgrounds where 50% alpha alone could never exceed ~3.95:1.
        let mut high = LegibleInk::new(TerminalMinimumContrast::High);
        for (fg, bg) in [
            (faint_inlay, dark_bg),
            (dark_fg, dark_bg),
            (light_fg, light_bg),
        ] {
            for faint in [false, true] {
                let (drawn, keep_faint) = high.ink("x", fg, bg, true, faint);
                assert!(!keep_faint);
                let reached = ThemeColor::from(drawn).contrast(bg.into());
                assert!(
                    reached >= ENHANCED_TEXT_CONTRAST,
                    "fg={fg:?} bg={bg:?} faint={faint} reached={reached}"
                );
            }
        }
        // Box-drawing stays untouched even under 4.5:1 + faint.
        assert_eq!(
            high.ink("\u{256d}", faint_inlay, dark_bg, true, true),
            (faint_inlay, true)
        );
        // Program-hidden text (fg == bg, !themed) stays hidden under all modes.
        assert_eq!(
            high.ink("~", dark_bg, dark_bg, false, true),
            (dark_bg, true)
        );
    }

    /// On a mid-tone ground, where either side could reach the ratio, a
    /// color exactly as light as the ground goes to the side with more room
    /// rather than always lightening.
    #[test]
    fn a_color_as_light_as_its_ground_leaves_toward_the_side_with_room() {
        for (gray, lighter) in [(0x666666, true), (0x888888, false)] {
            let ground = hex(gray);
            let moved = ground.keeping_contrast(ground, 3.0);
            assert!(moved.contrast(ground) >= 3.0, "{gray:06x}: {moved:?}");
            assert_eq!(
                moved.luminance() > ground.luminance(),
                lighter,
                "{gray:06x}: {moved:?}"
            );
        }
    }

    #[test]
    fn a_moved_color_stays_on_its_side_of_the_pane() {
        // Dark's black is lighter than its own background but darker than
        // this pane: it gets darker, as a black meant for bars should.
        let black = hex(0x3b4252);
        let pane = hex(0x454545);
        let moved = black.keeping_contrast(pane, 1.9);
        assert!(moved.luminance() < black.luminance(), "{moved:?}");
        assert!(moved.contrast(pane) >= 1.9);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalTheme {
    Dark,
    Light,
    SolarizedDark,
    Dracula,
    CatppuccinMocha,
    CatppuccinMacchiato,
    CatppuccinFrappe,
    CatppuccinLatte,
    Nord,
    GruvboxDark,
    GruvboxLight,
    TokyoNight,
    TokyoNightStorm,
    TokyoNightDay,
    RosePine,
    RosePineMoon,
    RosePineDawn,
    KanagawaWave,
    KanagawaLotus,
    OneDark,
    GithubDark,
    GithubLight,
    EverforestDark,
    EverforestLight,
    SolarizedLight,
    Custom(TerminalPalette),
    /// Resolved by the UI before crossing the terminal-host boundary.
    #[default]
    Auto,
}

/// Unknown keys are ignored rather than refused: a newer build may add a
/// color, and settings keep what this build does not know.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalPalette {
    pub foreground: ThemeColor,
    pub background: ThemeColor,
    pub cursor: ThemeColor,
    pub ansi: [ThemeColor; 16],
    #[serde(default)]
    pub light: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeColor(pub(crate) u32);
impl ThemeColor {
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self((r as u32) << 16 | (g as u32) << 8 | b as u32)
    }

    pub fn rgb(self) -> (u8, u8, u8) {
        ((self.0 >> 16) as u8, (self.0 >> 8) as u8, self.0 as u8)
    }

    fn linear(self) -> [f32; 3] {
        let (r, g, b) = self.rgb();
        [r, g, b].map(linear_channel)
    }

    /// Rounds each channel up or down, so that a color moved to a contrast
    /// keeps at least that contrast once it is stored in 8 bits.
    fn from_linear(linear: [f32; 3], round_up: bool) -> Self {
        let [r, g, b] = linear.map(|c| {
            let c = c.clamp(0.0, 1.0);
            let encoded = if c <= 0.003_130_8 {
                c * 12.92
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
            let scaled = encoded * 255.0;
            (if round_up {
                scaled.ceil()
            } else {
                scaled.floor()
            })
            .clamp(0.0, 255.0) as u8
        });
        Self::from_rgb(r, g, b)
    }

    /// The WCAG relative luminance.
    fn luminance(self) -> f32 {
        let [r, g, b] = self.linear();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    /// The WCAG contrast ratio against `other`.
    pub fn contrast(self, other: Self) -> f32 {
        contrast_of(self.luminance(), other.luminance())
    }

    /// This color moved away from `ground` just far enough to read at
    /// `ratio` against it, or itself when it already does. It stays on the
    /// side of the ground it is on, darker or lighter, unless only the other
    /// side can reach the ratio; when neither can, it goes as far as the
    /// side with more room allows.
    fn keeping_contrast(self, ground: Self, ratio: f32) -> Self {
        let luminance = self.luminance();
        let ground = ground.luminance();
        if contrast_of(luminance, ground) >= ratio {
            return self;
        }
        let darker = (ground + 0.05) / ratio - 0.05;
        let lighter = ratio * (ground + 0.05) - 0.05;
        let darken = match (darker >= 0.0, lighter <= 1.0) {
            // A color as light as its ground, such as a black that is the
            // background itself, leaves toward the side with more room.
            (true, true) if luminance == ground => {
                contrast_of(0.0, ground) > contrast_of(1.0, ground)
            }
            (true, true) => luminance < ground,
            (reaches_darker, reaches_lighter) if reaches_darker != reaches_lighter => {
                reaches_darker
            }
            _ => contrast_of(0.0, ground) >= contrast_of(1.0, ground),
        };
        if darken {
            self.darkened_to(darker.max(0.0))
        } else {
            self.lightened_to(lighter.min(1.0))
        }
    }

    /// Scales the light the color emits down to `luminance`, which keeps
    /// its hue and saturation. Rounds down, so it ends no lighter.
    fn darkened_to(self, luminance: f32) -> Self {
        let own = self.luminance();
        if own <= luminance {
            return self;
        }
        let scale = luminance / own;
        Self::from_linear(self.linear().map(|c| c * scale), false)
    }

    /// Scales the light the color emits up to `luminance`, which keeps its
    /// hue and saturation, until a channel is full; past that only mixing
    /// in white makes it lighter. Rounds up, so it ends no darker.
    fn lightened_to(self, luminance: f32) -> Self {
        let linear = self.linear();
        let brightest = linear.into_iter().fold(0.0_f32, f32::max);
        let own = self.luminance();
        let scale = if own > 0.0 {
            (luminance / own).min(1.0 / brightest)
        } else {
            1.0
        };
        let scaled = linear.map(|c| c * scale);
        let reached = own * scale;
        let share = if reached < luminance {
            (luminance - reached) / (1.0 - reached)
        } else {
            0.0
        };
        Self::from_linear(scaled.map(|c| c + (1.0 - c) * share), true)
    }
}

fn contrast_of(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The light an 8-bit sRGB channel emits, from a table: a terminal checks
/// the contrast of every cell it captures.
fn linear_channel(channel: u8) -> f32 {
    static TABLE: std::sync::LazyLock<[f32; 256]> = std::sync::LazyLock::new(|| {
        std::array::from_fn(|channel| {
            let c = channel as f32 / 255.0;
            if c <= 0.040_45 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    TABLE[usize::from(channel)]
}

/// The least contrast a terminal's text keeps against the cell it is drawn
/// on: WCAG's floor for large text and marks. Faint palette colors, such as
/// the bright black that carries autosuggestions and comments or a black
/// that is the background itself, are lifted to it wherever they are text,
/// while every color stays as designed where it is a cell's background.
pub const MINIMUM_TEXT_CONTRAST: f32 = 3.0;

/// WCAG AA contrast floor for ordinary body text, offered as the higher
/// terminal minimum-contrast setting.
pub const ENHANCED_TEXT_CONTRAST: f32 = 4.5;

/// Alpha applied to SGR 2 (dim/faint) cells when rendered uncomposited
/// (for example when minimum text contrast is Off, or on box-drawing glyphs).
pub const FAINT_ALPHA: u8 = 128;

/// User-selectable minimum contrast floor applied to terminal text cells
/// against their own background color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalMinimumContrast {
    /// Show exact theme and truecolor foregrounds (including SGR 2 dim alpha).
    Off,
    /// Lift low-contrast text to at least 3:1 (WCAG large-text floor).
    #[default]
    Standard,
    /// Lift low-contrast text to at least 4.5:1 (WCAG body-text floor).
    High,
}

impl TerminalMinimumContrast {
    pub const ALL: [Self; 3] = [Self::Off, Self::Standard, Self::High];

    pub const fn ratio(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Standard => Some(MINIMUM_TEXT_CONTRAST),
            Self::High => Some(ENHANCED_TEXT_CONTRAST),
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::High => "high",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Standard => "3:1",
            Self::High => "4.5:1",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "off" => Some(Self::Off),
            "standard" => Some(Self::Standard),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// Composite an SGR 2 (dim/faint) foreground over `background` at [`FAINT_ALPHA`]
/// in linear light (matching GPU alpha blending on sRGB render targets) so
/// composited dim text matches uncomposited faint box-drawing glyphs and the
/// minimum contrast floor is evaluated against what the reader actually sees.
fn blend_faint(foreground: super::Rgb, background: super::Rgb) -> super::Rgb {
    let fg = ThemeColor::from(foreground).linear();
    let bg = ThemeColor::from(background).linear();
    let alpha = f32::from(FAINT_ALPHA) / 255.0;
    let inv = 1.0 - alpha;
    let encode = |channel: f32| -> u8 {
        let linear = channel.clamp(0.0, 1.0);
        let srgb = if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (srgb * 255.0).round().clamp(0.0, 255.0) as u8
    };
    super::Rgb {
        red: encode(fg[0] * alpha + bg[0] * inv),
        green: encode(fg[1] * alpha + bg[1] * inv),
        blue: encode(fg[2] * alpha + bg[2] * inv),
    }
}

impl From<super::Rgb> for ThemeColor {
    fn from(color: super::Rgb) -> Self {
        Self::from_rgb(color.red, color.green, color.blue)
    }
}

impl From<ThemeColor> for super::Rgb {
    fn from(color: ThemeColor) -> Self {
        let (red, green, blue) = color.rgb();
        Self { red, green, blue }
    }
}

/// The ink a terminal draws each cell's text with: its own color where that
/// reads at the configured [`TerminalMinimumContrast`] floor against the cell's
/// background, and otherwise that color moved, keeping its hue, just far enough
/// to. A color that is too faint as text is unchanged as a background, so a
/// black bar stays black while black text on it can be read, and dark text on
/// a bright chip keeps its contrast.
///
/// SGR 2 (dim/faint) text is composited against its cell background at
/// [`FAINT_ALPHA`] *before* applying the contrast floor, returning an opaque
/// legible ink (`keep_faint_alpha = false`) so half-alpha cannot drag dim text
/// back below the configured floor (including 4.5:1 on light themes).
///
/// Text a program drew in exactly its background's color is left hidden,
/// as it meant, unless the theme rather than the program put the two
/// together: one of the theme's sixteen colors on the terminal's own
/// background, as Solarized Dark's bright black, which fish draws its
/// autosuggestions in, is that theme's background.
///
/// Block, box-drawing and Powerline glyphs are drawings whose edges meet
/// the cells beside them, such as a half block pairing two colors into an
/// image's pixels, so they keep their designed colors and faint alpha.
///
/// Neighbouring cells almost always share their colors, so the last answer
/// is kept for the next cell.
#[derive(Debug, Default)]
pub struct LegibleInk {
    minimum_contrast: TerminalMinimumContrast,
    last: Option<(super::Rgb, super::Rgb, bool, super::Rgb)>,
}

impl LegibleInk {
    pub fn new(minimum_contrast: TerminalMinimumContrast) -> Self {
        Self {
            minimum_contrast,
            last: None,
        }
    }

    /// Returns `(drawn_foreground, keep_faint_alpha)`.
    ///
    /// `themed` says the text's color is one of the theme's sixteen ANSI
    /// colors and the cell's background is the terminal's own, so the theme
    /// rather than the program chose both.
    pub fn ink(
        &mut self,
        text: &str,
        foreground: super::Rgb,
        background: super::Rgb,
        themed: bool,
        faint: bool,
    ) -> (super::Rgb, bool) {
        let Some(ratio) = self.minimum_contrast.ratio() else {
            return (foreground, faint);
        };
        // A space or an empty cell, such as a wide glyph's second half, is
        // lifted with its neighbours, because a selection and an underline
        // are drawn in a cell's foreground. Text a program drew in its own
        // background's color is hidden on purpose, as an editor hides the
        // filler past a buffer's end.
        if text.chars().next().is_some_and(is_cell_drawing) || (foreground == background && !themed)
        {
            return (foreground, faint);
        }
        if let Some((from, on, was_faint, ink)) = self.last
            && (from, on, was_faint) == (foreground, background, faint)
        {
            return (ink, false);
        }
        let base = if faint {
            blend_faint(foreground, background)
        } else {
            foreground
        };
        let ink = ThemeColor::from(base)
            .keeping_contrast(background.into(), ratio)
            .into();
        self.last = Some((foreground, background, faint, ink));
        (ink, false)
    }
}

/// Glyphs drawn to fill their cell edge to edge and join their neighbours.
fn is_cell_drawing(glyph: char) -> bool {
    matches!(
        u32::from(glyph),
        // Box drawing and block elements.
        0x2500..=0x259f
            // Powerline separators and their Nerd Font extensions, after
            // its branch, line-number and padlock symbols, which are text.
            | 0xe0b0..=0xe0d7
            // Symbols for Legacy Computing: sextants, octants and wedges,
            // before its segmented digits.
            | 0x1fb00..=0x1fbef
    )
}

/// The colors of the app pane a terminal sits on when it follows an app
/// theme whose colors COSMIC supplies: the pane's surface and its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneColors {
    pub background: ThemeColor,
    pub foreground: ThemeColor,
}

impl PaneColors {
    /// Whether the pane is light text on a dark surface.
    pub fn is_dark(self) -> bool {
        self.background.luminance() < self.foreground.luminance()
    }
}

/// Contrast at which a color needs no more to be read, WCAG's enhanced
/// level for body text. A preset color that had more on its own ground may
/// lose some on the pane's, down to this.
const READABLE_CONTRAST: f32 = 7.0;

impl TerminalPalette {
    /// This palette drawn on `pane`: its background and default text become
    /// the pane's, and each ANSI color that would read worse there than on
    /// the palette's own background is moved until it reads as well again.
    /// None is asked to read better than [`READABLE_CONTRAST`] or than the
    /// pane's own text, which on a mid-tone pane would otherwise leave
    /// colors only black or white. Colors that gain contrast are left as
    /// they are, as is the palette's tone.
    pub fn on_pane(self, pane: PaneColors) -> Self {
        let ceiling = pane
            .foreground
            .contrast(pane.background)
            .min(READABLE_CONTRAST);
        Self {
            foreground: pane.foreground,
            background: pane.background,
            cursor: pane.foreground,
            ansi: self.ansi.map(|color| {
                let ratio = color.contrast(self.background).min(ceiling);
                color.keeping_contrast(pane.background, ratio)
            }),
            light: self.light,
        }
    }
}
impl Serialize for ThemeColor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("#{:06x}", self.0))
    }
}
impl<'de> Deserialize<'de> for ThemeColor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let hex = value
            .strip_prefix('#')
            .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| serde::de::Error::custom("expected #RRGGBB color"))?;
        Ok(Self(
            u32::from_str_radix(hex, 16).map_err(serde::de::Error::custom)?,
        ))
    }
}

impl TerminalTheme {
    pub const PRESETS: &'static [(Self, &'static str, &'static str)] = &[
        (Self::Auto, "Follow app theme", "auto"),
        (Self::Dark, "Dark", "dark"),
        (Self::Light, "Light", "light"),
        (Self::SolarizedDark, "Solarized dark", "solarized_dark"),
        (Self::Dracula, "Dracula", "dracula"),
        (
            Self::CatppuccinMocha,
            "Catppuccin Mocha",
            "catppuccin_mocha",
        ),
        (
            Self::CatppuccinMacchiato,
            "Catppuccin Macchiato",
            "catppuccin_macchiato",
        ),
        (
            Self::CatppuccinFrappe,
            "Catppuccin Frappe",
            "catppuccin_frappe",
        ),
        (
            Self::CatppuccinLatte,
            "Catppuccin Latte",
            "catppuccin_latte",
        ),
        (Self::Nord, "Nord", "nord"),
        (Self::GruvboxDark, "Gruvbox Dark", "gruvbox_dark"),
        (Self::GruvboxLight, "Gruvbox Light", "gruvbox_light"),
        (Self::TokyoNight, "TokyoNight", "tokyo_night"),
        (
            Self::TokyoNightStorm,
            "TokyoNight Storm",
            "tokyo_night_storm",
        ),
        (Self::TokyoNightDay, "TokyoNight Day", "tokyo_night_day"),
        (Self::RosePine, "Rose Pine", "rose_pine"),
        (Self::RosePineMoon, "Rose Pine Moon", "rose_pine_moon"),
        (Self::RosePineDawn, "Rose Pine Dawn", "rose_pine_dawn"),
        (Self::KanagawaWave, "Kanagawa Wave", "kanagawa_wave"),
        (Self::KanagawaLotus, "Kanagawa Lotus", "kanagawa_lotus"),
        (Self::OneDark, "Atom One Dark", "one_dark"),
        (Self::GithubDark, "GitHub Dark Default", "github_dark"),
        (Self::GithubLight, "GitHub Light Default", "github_light"),
        (
            Self::EverforestDark,
            "Everforest Dark Hard",
            "everforest_dark",
        ),
        (
            Self::EverforestLight,
            "Everforest Light Med",
            "everforest_light",
        ),
        (
            Self::SolarizedLight,
            "iTerm2 Solarized Light",
            "solarized_light",
        ),
    ];
    pub fn id(self) -> &'static str {
        Self::PRESETS
            .iter()
            .find(|(theme, _, _)| *theme == self)
            .map_or("custom", |(_, _, id)| *id)
    }
    pub fn palette(self) -> TerminalPalette {
        let (foreground, background, ansi, light) = match self {
            Self::Auto => return Self::Dark.palette(),
            Self::Dark => (
                0xd8d8d8,
                0x101010,
                [
                    0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
                    0x4c566a, 0xd08770, 0xb1d196, 0xf0d399, 0x8fbcdb, 0xc5a0c0, 0x93ccdc, 0xeceff4,
                ],
                false,
            ),
            Self::Light => (
                0x24292f,
                0xffffff,
                [
                    0x24292f, 0xcf222e, 0x116329, 0x7d4e00, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
                    0x57606a, 0xa40e26, 0x1a7f37, 0x9a6700, 0x0550ae, 0x6639ba, 0x0a6269, 0x8c959f,
                ],
                true,
            ),
            Self::SolarizedDark => (
                0x839496,
                0x002b36,
                [
                    0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
                    0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
                ],
                false,
            ),
            Self::Dracula => (
                0xf8f8f2,
                0x282a36,
                [
                    0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
                    0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
                ],
                false,
            ),
            Self::CatppuccinMocha => (
                0xcdd6f4,
                0x1e1e2e,
                [
                    0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xa6adc8,
                    0x585b70, 0xf37799, 0x89d88b, 0xebd391, 0x74a8fc, 0xf2aede, 0x6bd7ca, 0xbac2de,
                ],
                false,
            ),
            Self::CatppuccinMacchiato => (
                0xcad3f5,
                0x24273a,
                [
                    0x494d64, 0xed8796, 0xa6da95, 0xeed49f, 0x8aadf4, 0xf5bde6, 0x8bd5ca, 0xa5adcb,
                    0x5b6078, 0xec7486, 0x8ccf7f, 0xe1c682, 0x78a1f6, 0xf2a9dd, 0x63cbc0, 0xb8c0e0,
                ],
                false,
            ),
            Self::CatppuccinFrappe => (
                0xc6d0f5,
                0x303446,
                [
                    0x51576d, 0xe78284, 0xa6d189, 0xe5c890, 0x8caaee, 0xf4b8e4, 0x81c8be, 0xa5adce,
                    0x626880, 0xe67172, 0x8ec772, 0xd9ba73, 0x7b9ef0, 0xf2a4db, 0x5abfb5, 0xb5bfe2,
                ],
                false,
            ),
            Self::CatppuccinLatte => (
                0x4c4f69,
                0xeff1f5,
                [
                    0x5c5f77, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xacb0be,
                    0x6c6f85, 0xde293e, 0x49af3d, 0xeea02d, 0x456eff, 0xfe85d8, 0x2d9fa8, 0xbcc0cc,
                ],
                true,
            ),
            Self::Nord => (
                0xd8dee9,
                0x2e3440,
                [
                    0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
                    0x596377, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x8fbcbb, 0xeceff4,
                ],
                false,
            ),
            Self::GruvboxDark => (
                0xebdbb2,
                0x282828,
                [
                    0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
                    0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
                ],
                false,
            ),
            Self::GruvboxLight => (
                0x3c3836,
                0xfbf1c7,
                [
                    0xfbf1c7, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0x7c6f64,
                    0x928374, 0x9d0006, 0x79740e, 0xb57614, 0x076678, 0x8f3f71, 0x427b58, 0x3c3836,
                ],
                true,
            ),
            Self::TokyoNight => (
                0xc0caf5,
                0x1a1b26,
                [
                    0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
                    0x414868, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
                ],
                false,
            ),
            Self::TokyoNightStorm => (
                0xc0caf5,
                0x24283b,
                [
                    0x1d202f, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
                    0x4e5575, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xc0caf5,
                ],
                false,
            ),
            Self::TokyoNightDay => (
                0x3760bf,
                0xe1e2e7,
                [
                    0xe9e9ed, 0xf52a65, 0x587539, 0x8c6c3e, 0x2e7de9, 0x9854f1, 0x007197, 0x6172b0,
                    0xa1a6c5, 0xf52a65, 0x587539, 0x8c6c3e, 0x2e7de9, 0x9854f1, 0x007197, 0x3760bf,
                ],
                true,
            ),
            Self::RosePine => (
                0xe0def4,
                0x191724,
                [
                    0x26233a, 0xeb6f92, 0x31748f, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xebbcba, 0xe0def4,
                    0x6e6a86, 0xeb6f92, 0x31748f, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xebbcba, 0xe0def4,
                ],
                false,
            ),
            Self::RosePineMoon => (
                0xe0def4,
                0x232136,
                [
                    0x393552, 0xeb6f92, 0x3e8fb0, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xea9a97, 0xe0def4,
                    0x6e6a86, 0xeb6f92, 0x3e8fb0, 0xf6c177, 0x9ccfd8, 0xc4a7e7, 0xea9a97, 0xe0def4,
                ],
                false,
            ),
            Self::RosePineDawn => (
                0x575279,
                0xfaf4ed,
                [
                    0xf2e9e1, 0xb4637a, 0x286983, 0xea9d34, 0x56949f, 0x907aa9, 0xd7827e, 0x575279,
                    0x9893a5, 0xb4637a, 0x286983, 0xea9d34, 0x56949f, 0x907aa9, 0xd7827e, 0x575279,
                ],
                true,
            ),
            Self::KanagawaWave => (
                0xdcd7ba,
                0x1f1f28,
                [
                    0x090618, 0xc34043, 0x76946a, 0xc0a36e, 0x7e9cd8, 0x957fb8, 0x6a9589, 0xc8c093,
                    0x727169, 0xe82424, 0x98bb6c, 0xe6c384, 0x7fb4ca, 0x938aa9, 0x7aa89f, 0xdcd7ba,
                ],
                false,
            ),
            Self::KanagawaLotus => (
                0x545464,
                0xf2ecbc,
                [
                    0x1f1f28, 0xc84053, 0x6f894e, 0x77713f, 0x4d699b, 0xb35b79, 0x597b75, 0x545464,
                    0x8a8980, 0xd7474b, 0x6e915f, 0x836f4a, 0x6693bf, 0x624c83, 0x5e857a, 0x43436c,
                ],
                true,
            ),
            Self::OneDark => (
                0xabb2bf,
                0x21252b,
                [
                    0x21252b, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
                    0x767676, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
                ],
                false,
            ),
            Self::GithubDark => (
                0xe6edf3,
                0x0d1117,
                [
                    0x484f58, 0xff7b72, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4,
                    0x6e7681, 0xffa198, 0x56d364, 0xe3b341, 0x79c0ff, 0xd2a8ff, 0x56d4dd, 0xffffff,
                ],
                false,
            ),
            Self::GithubLight => (
                0x1f2328,
                0xffffff,
                [
                    0x24292f, 0xcf222e, 0x116329, 0x4d2d00, 0x0969da, 0x8250df, 0x1b7c83, 0x6e7781,
                    0x57606a, 0xa40e26, 0x1a7f37, 0x633c01, 0x218bff, 0xa475f9, 0x3192aa, 0x8c959f,
                ],
                true,
            ),
            Self::EverforestDark => (
                0xd3c6aa,
                0x1e2326,
                [
                    0x7a8478, 0xe67e80, 0xa7c080, 0xdbbc7f, 0x7fbbb3, 0xd699b6, 0x83c092, 0xf2efdf,
                    0xa6b0a0, 0xf85552, 0x8da101, 0xdfa000, 0x3a94c5, 0xdf69ba, 0x35a77c, 0xfffbef,
                ],
                false,
            ),
            Self::EverforestLight => (
                0x5c6a72,
                0xefebd4,
                [
                    0x7a8478, 0xe67e80, 0x9ab373, 0xc1a266, 0x7fbbb3, 0xd699b6, 0x83c092, 0xb2af9f,
                    0xa6b0a0, 0xf85552, 0x8da101, 0xdfa000, 0x3a94c5, 0xdf69ba, 0x35a77c, 0xfffbef,
                ],
                true,
            ),
            Self::SolarizedLight => (
                0x657b83,
                0xfdf6e3,
                [
                    0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xbbb5a2,
                    0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
                ],
                true,
            ),
            Self::Custom(palette) => return palette,
        };
        TerminalPalette {
            foreground: ThemeColor(foreground),
            background: ThemeColor(background),
            cursor: ThemeColor(foreground),
            ansi: ansi.map(ThemeColor),
            light,
        }
    }
}
