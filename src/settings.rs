use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub use cagents_repository::DEFAULT_MANAGED_WORKTREE_DIRECTORY;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    instance, layout_metrics,
    layout_metrics::{
        NAVIGATION_MAX_WIDTH as EXPANDED_WIDTH_MAX, NAVIGATION_MIN_WIDTH as EXPANDED_WIDTH_MIN,
    },
    secure_file::reject_symlink_components,
};

pub const SETTINGS_SCHEMA_VERSION: u32 = 3;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const MAX_TOML_INTEGER: u64 = i64::MAX as u64;

pub const MAX_TERMINAL_SCROLLBACK_MIB: usize = 1024;
const MAX_LEGACY_TERMINAL_SCROLLBACK_LINES: usize = 1_000_000;
pub const MAX_TERMINAL_SCROLL_SIZE: usize = 10;
/// The longest terminal font family name, in bytes.
pub const MAX_TERMINAL_FONT_FAMILY_BYTES: usize = 128;
const LEGACY_SETTINGS_SCHEMA_VERSION: u32 = 1;
const PREVIOUS_SETTINGS_SCHEMA_VERSION: u32 = 2;
const LEGACY_SIDEBAR_WIDTH_MIN: f32 = 180.0;
const LEGACY_SIDEBAR_WIDTH_MAX: f32 = 480.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppTheme {
    #[default]
    System,
    Dark,
    Light,
    CatppuccinMocha,
    CatppuccinLatte,
    Dracula,
    Nord,
    TokyoNight,
    GruvboxDark,
    SolarizedLight,
}

impl AppTheme {
    pub const ALL: [Self; 10] = [
        Self::System,
        Self::Dark,
        Self::Light,
        Self::CatppuccinMocha,
        Self::CatppuccinLatte,
        Self::Dracula,
        Self::Nord,
        Self::TokyoNight,
        Self::GruvboxDark,
        Self::SolarizedLight,
    ];
    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
            Self::CatppuccinMocha => "catppuccin_mocha",
            Self::CatppuccinLatte => "catppuccin_latte",
            Self::Dracula => "dracula",
            Self::Nord => "nord",
            Self::TokyoNight => "tokyo_night",
            Self::GruvboxDark => "gruvbox_dark",
            Self::SolarizedLight => "solarized_light",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::CatppuccinLatte => "Catppuccin Latte",
            Self::Dracula => "Dracula",
            Self::Nord => "Nord",
            Self::TokyoNight => "Tokyo Night",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::SolarizedLight => "Solarized Light",
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.key() == key)
    }

    /// The terminal palette a named theme is built from, which terminals
    /// set to follow the app theme also use. `None` for System, Dark and
    /// Light, whose colors COSMIC supplies.
    pub const fn terminal_theme(self) -> Option<crate::terminal::TerminalTheme> {
        use crate::terminal::TerminalTheme;
        match self {
            Self::System | Self::Dark | Self::Light => None,
            Self::CatppuccinMocha => Some(TerminalTheme::CatppuccinMocha),
            Self::CatppuccinLatte => Some(TerminalTheme::CatppuccinLatte),
            Self::Dracula => Some(TerminalTheme::Dracula),
            Self::Nord => Some(TerminalTheme::Nord),
            Self::TokyoNight => Some(TerminalTheme::TokyoNight),
            Self::GruvboxDark => Some(TerminalTheme::GruvboxDark),
            Self::SolarizedLight => Some(TerminalTheme::SolarizedLight),
        }
    }

    /// App surfaces use their own selection; a chosen terminal palette or
    /// syntax palette stays as chosen. COSMIC derives the component
    /// states, which `component_states_toward_ink` keeps visible.
    #[cfg(feature = "ui")]
    pub fn resolve(self, system: &cosmic::Theme) -> cosmic::Theme {
        use cosmic::cosmic_theme::{
            ThemeBuilder,
            palette::{Srgb, Srgba},
        };
        let Some(palette) = self.terminal_theme().map(|terminal| terminal.palette()) else {
            return match self {
                // Applying it passes it through `shell_palette`, which
                // `cosmic::theme::adjust_system_themes` registers, as it does
                // each theme the desktop sends later.
                Self::System => cosmic::Theme::system(std::sync::Arc::new(system.cosmic().clone())),
                Self::Dark => cosmic::Theme::custom(std::sync::Arc::new(shell_palette(
                    with_default_accent(ThemeBuilder::dark()),
                ))),
                Self::Light => cosmic::Theme::custom(std::sync::Arc::new(shell_palette(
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
}

/// The accent on a dark surface where nobody chose one: a soft periwinkle
/// blue, `oklch(0.80 0.10 272)`. COSMIC's own default is a cyan. This keeps
/// that cyan's lightness, so it reads as well everywhere the cyan did: 9.1:1
/// on the window, 7.9:1 on a pane and 5.8:1 on a selected row there, past
/// the 4.5:1 its text needs and the 3:1 of a focus ring or a gauge.
#[cfg(feature = "ui")]
pub const DEFAULT_ACCENT_ON_DARK: (u8, u8, u8) = (0xA7, 0xBA, 0xFF);
/// The same hue on a light surface, `oklch(0.44 0.13 272)`: a little lighter
/// than COSMIC's light accent, and fuller, so it reads as the same blue and
/// not a slate. 5.6:1 on the window, 6.7:1 on a pane and 5.4:1 on a selected row
/// there, and 8:1 for white text on a button it fills.
#[cfg(feature = "ui")]
pub const DEFAULT_ACCENT_ON_LIGHT: (u8, u8, u8) = (0x3B, 0x4A, 0x99);

#[cfg(feature = "ui")]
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
#[cfg(feature = "ui")]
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
///
/// A theme whose accent is not its palette's own blue has one chosen for it:
/// by the user in COSMIC's settings, by the desktop's accent portal, or by
/// this function already. One in its palette's blue is rebuilt from the
/// builder `desktop` read from COSMIC's settings, unless that builder names
/// the accent itself, as it does when the user picked that same blue. The
/// rebuilt theme takes the palette the desktop sent, so a high-contrast one
/// stays high-contrast.
#[cfg(feature = "ui")]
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
#[cfg(feature = "ui")]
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
#[cfg(feature = "ui")]
const ATTENTION_ON_DARK: (u8, u8, u8) = (0xF7, 0xE0, 0x62);
/// The warning tone on a light surface: an amber, since a bright yellow
/// vanishes into white. It marks with glyphs, frames and gauges, which need
/// 3:1 against what they are drawn on: about 3.9:1 on the pane's #D7D7D7 and
/// 3:1 on a selected tab or row there, and 5.5:1 for white text on it. The
/// darker gold before it, chosen to read as text everywhere, read as olive
/// in a 14px glyph; text in this tone takes `design::tone_text_color`, which
/// darkens it as far as it needs.
#[cfg(feature = "ui")]
const ATTENTION_ON_LIGHT: (u8, u8, u8) = (0x8E, 0x5F, 0x00);

/// Every theme the shell applies: COSMIC's, as the shell adjusts it.
#[cfg(feature = "ui")]
pub fn shell_palette(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    component_states_toward_ink(warning_in_yellow(default_accent_unless_chosen(
        theme,
        desktop_theme_builder,
    )))
}

/// [`shell_palette`], under the name the application registers for the
/// desktop's themes: the attention tone and the component states both.
#[cfg(feature = "ui")]
pub fn attention_in_yellow(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    shell_palette(theme)
}

/// COSMIC's warning is a salmon orange that, on a dark theme, is hard to tell
/// from its destructive red, so a row waiting on the user read as an error.
/// The shell keeps warning for what needs the user and paints it yellow,
/// leaving red to failures alone. The terminal palettes already take warning
/// from their own yellow.
#[cfg(feature = "ui")]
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

/// Moves a colored component onto a new base, as COSMIC would have derived it
/// from that base: its hover and pressed states are its base under a 20% and a
/// 50% overlay, so they keep that share of the base's change.
#[cfg(feature = "ui")]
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

/// How far COSMIC moves a component's hover and selected states off the
/// component's fill.
#[cfg(feature = "ui")]
const COMPONENT_HOVER_SHARE: f32 = 0.1;
/// How many hover steps a selected component sits off its fill. COSMIC
/// gives selected the hover's own color, so in a menu the toolkit draws the
/// item under the pointer looked chosen; the shell's controls keep selected
/// at twice hover's step, and the toolkit's follow them.
#[cfg(feature = "ui")]
const COMPONENT_SELECTED_STEPS: f32 = 2.0;
/// How far COSMIC moves a component's pressed state off its fill.
#[cfg(feature = "ui")]
const COMPONENT_PRESSED_SHARE: f32 = 0.2;

/// COSMIC derives a container's component hover, selected and pressed
/// states by laying one end of its neutral ramp over the component's fill,
/// choosing the end from how light the container is. A light theme's
/// component fill is nearly white and it chose the white end for it, so the
/// states landed on the fill itself: a hovered menu item or a selected row
/// on a popover looked like the rest. Where a component's states lean away
/// from its ink, or do not move off an opaque fill at all, they are moved
/// toward the ink instead, by COSMIC's own shares. Selected then moves a
/// step past hover in every theme, as the shell's controls do. A dark theme's lean
/// toward it and are kept, as are a translucent container's states that do
/// not move, which COSMIC makes with clear overlays; a theme with nothing to
/// change is returned as it came.
///
/// The states are made for the component's fill. A widget that lays one on
/// the container's own surface instead, as the editor's tabs did, takes the
/// shell's translucent fills in `ui_controls`, which read on either.
#[cfg(feature = "ui")]
fn component_states_toward_ink(theme: cosmic::cosmic_theme::Theme) -> cosmic::cosmic_theme::Theme {
    use cosmic::cosmic_theme::{Component, palette::Srgba};
    /// How far the step from `from` to `to` goes toward `ink`: positive
    /// toward it, negative away and zero for no step at all.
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
    /// `steps` of the step from `base` to `to`, past `to` when above one.
    fn beyond(base: Srgba, to: Srgba, steps: f32) -> Srgba {
        let step = |from: f32, to: f32| (from + (to - from) * steps).clamp(0.0, 1.0);
        Srgba::new(
            step(base.red, to.red),
            step(base.green, to.green),
            step(base.blue, to.blue),
            to.alpha,
        )
    }
    // The containers are private to cosmic_theme; their serialized form is
    // the only way to set them, as the theme fade in `interaction` does. The
    // theme's colors serialize as hex, so a theme that changes comes back
    // rounded to 8 bits a channel, which no display shows.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalCursorStyle {
    Application,
    Block,
    #[default]
    Beam,
    Underline,
}

/// Whether a budget's labels and gauges describe what remains or what was
/// used: an account's allowances, and a conversation's context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountUsageDisplay {
    #[default]
    Left,
    Used,
}

impl AccountUsageDisplay {
    pub const ALL: [Self; 2] = [Self::Left, Self::Used];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Used => "used",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Used => "Used",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|display| display.key() == key)
    }
}

/// What copying pull requests puts on the clipboard unless the copy asks
/// for something else: their numbers, their links, or Markdown links.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestCopyFormat {
    #[default]
    Number,
    Link,
    Markdown,
}

impl PullRequestCopyFormat {
    pub const ALL: [Self; 3] = [Self::Number, Self::Link, Self::Markdown];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Number => "number",
            Self::Link => "link",
            Self::Markdown => "markdown",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Number => "Numbers",
            Self::Link => "Links",
            Self::Markdown => "Markdown links",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.key() == key)
    }
}

const fn default_ui_scale() -> f32 {
    1.0
}
const fn default_terminal_line_height() -> f32 {
    1.286
}
const fn default_terminal_padding() -> f32 {
    8.0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkOpenDestination {
    #[default]
    IntegratedBrowser,
    SystemDefault,
}

impl LinkOpenDestination {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IntegratedBrowser => "integrated_browser",
            Self::SystemDefault => "system_default",
        }
    }
}

/// What choosing a pull request in the sidebar does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestOpenTarget {
    /// Opens the review pane: the changed files, their diffs, and viewed marks.
    #[default]
    Review,
    /// Opens the pull request's page through the link preference.
    Link,
}

impl PullRequestOpenTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Link => "link",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkOpenGesture {
    #[default]
    ControlClick,
    ControlShiftClick,
}

impl LinkOpenGesture {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ControlClick => "control_click",
            Self::ControlShiftClick => "control_shift_click",
        }
    }
}

/// The chords bound to each action.
///
/// A list rather than a single chord because an action can be reachable by
/// more than one gesture: column navigation answers to both a letter chord and
/// the arrow keys, and binding one must not cost the other. Every chord in the
/// table, across all actions, must be distinct, and a chord bound here is also
/// reserved - the workspace consumes it instead of forwarding it to the
/// process inside a card, except where the action's scope leaves it to a
/// focused terminal (see `workspace_widget::ShortcutScope`).
///
/// Workspace defaults include `Ctrl+W` to close a pane and `Alt+Q`/`Alt+R`
/// to focus the previous/next pane, including while a terminal has focus. These chords belong to
/// the workspace rather than the program inside it. A default that changes
/// bumps [`SHORTCUT_DEFAULTS_REVISION`] and records the chords it
/// replaces in [`RETIRED_SHORTCUT_DEFAULTS`], so a file still holding them
/// moves to the new ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardShortcuts {
    pub new_terminal: Vec<String>,
    pub new_channel: Vec<String>,
    pub clone_pane: Vec<String>,
    pub close_focused_column: Vec<String>,
    pub search_projects: Vec<String>,
    pub find_in_pane: Vec<String>,
    pub previous_column: Vec<String>,
    pub next_column: Vec<String>,
    pub cycle_pane_width: Vec<String>,
    pub previous_workspace: Vec<String>,
    pub next_workspace: Vec<String>,
    /// Flips the viewed mark on the file a review pane shows.
    pub review_toggle_viewed: Vec<String>,
    pub review_next_file: Vec<String>,
    pub review_previous_file: Vec<String>,
    pub review_next_unviewed: Vec<String>,
    pub review_next_change: Vec<String>,
    pub review_previous_change: Vec<String>,
    pub command_palette: Vec<String>,
    pub new_native_thread: Vec<String>,
    pub chat_permissions: Vec<String>,
    pub chat_model: Vec<String>,
    pub chat_account: Vec<String>,
    pub toggle_inspector: Vec<String>,
    pub open_settings: Vec<String>,
    pub move_pane_left: Vec<String>,
    pub move_pane_right: Vec<String>,
    pub reopen_pane: Vec<String>,
    pub focus_pane_1: Vec<String>,
    pub focus_pane_2: Vec<String>,
    pub focus_pane_3: Vec<String>,
    pub focus_pane_4: Vec<String>,
    pub focus_pane_5: Vec<String>,
    pub focus_pane_6: Vec<String>,
    pub focus_pane_7: Vec<String>,
    pub focus_pane_8: Vec<String>,
    pub focus_pane_9: Vec<String>,
    pub toggle_projects: Vec<String>,
    pub rename_pane: Vec<String>,
    /// Opens the Work pane on its Worktrees view.
    pub open_worktrees: Vec<String>,
    /// Starts or stops dictating into a chat's composer; held, it dictates
    /// until it is let go.
    pub dictate: Vec<String>,
    /// Narrows the Projects sidebar to the projects needing attention, or
    /// shows them all again.
    pub filter_attention: Vec<String>,
    /// Opens a folder as a new project.
    pub open_project: Vec<String>,
    /// Shows or hides every project's checkouts in the sidebar. Unbound by
    /// default: it changes a lasting preference rather than the moment's
    /// view.
    pub toggle_checkouts: Vec<String>,
    /// Opens the palette on the saved commands, to run one. A focused
    /// terminal keeps it, as its shell's previous-history.
    pub run_command: Vec<String>,
    /// Gives the panes of the workspace equal widths, as many side by side
    /// as fit at a readable width, up to `panes_side_by_side`.
    pub fit_panes: Vec<String>,
    /// Opens or closes the inspector of every pane in the strip at once.
    pub toggle_all_inspectors: Vec<String>,
    /// Enters the workspace of slots, or leaves it, while the workspace
    /// experiment is on.
    pub toggle_workspace: Vec<String>,
    /// Puts the keyboard-focused channel or pane row, or else the focused
    /// pane, in slot 1 of the workspace while it shows.
    pub assign_slot_1: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 2.
    pub assign_slot_2: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 3.
    pub assign_slot_3: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 4.
    pub assign_slot_4: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 5.
    pub assign_slot_5: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 6.
    pub assign_slot_6: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 7.
    pub assign_slot_7: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 8.
    pub assign_slot_8: Vec<String>,
    /// [`Self::assign_slot_1`], for slot 9.
    pub assign_slot_9: Vec<String>,
    /// Opens the Work pane on its Candidates view, while
    /// [`AppSettings::candidates_enabled`] offers it.
    pub open_candidates: Vec<String>,
}

impl Default for KeyboardShortcuts {
    fn default() -> Self {
        Self::for_platform(ShortcutPlatform::CURRENT)
    }
}

impl KeyboardShortcuts {
    /// The built-in table for `platform`.
    ///
    /// On macOS, Command is the application's own modifier: no terminal
    /// program receives it, and text fields use it only for well-known
    /// chords. Option composes characters on many layouts (`@`, `[`, `{` on
    /// German ones) and moves by word, and bare Control reaches a terminal as
    /// a control character, so the macOS table binds neither alone where the
    /// Linux one binds Alt. Tab is the exception: Option+Tab types nothing.
    pub fn for_platform(platform: ShortcutPlatform) -> Self {
        fn chords(chords: &[&str]) -> Vec<String> {
            chords.iter().map(|chord| (*chord).to_owned()).collect()
        }
        match platform {
            ShortcutPlatform::Linux => Self {
                new_terminal: chords(&["Ctrl+Shift+T"]),
                new_channel: chords(&["Ctrl+Shift+G"]),
                clone_pane: chords(&["Ctrl+Shift+D"]),
                close_focused_column: chords(&["Ctrl+W"]),
                search_projects: chords(&["Ctrl+Shift+F"]),
                find_in_pane: chords(&["Ctrl+F"]),
                previous_column: chords(&["Alt+Q", "Ctrl+PageUp"]),
                next_column: chords(&["Alt+R", "Ctrl+PageDown"]),
                cycle_pane_width: chords(&["Alt+W"]),
                previous_workspace: chords(&["Alt+Shift+Tab", "Ctrl+Alt+PageUp"]),
                next_workspace: chords(&["Alt+Tab", "Ctrl+Alt+PageDown"]),
                review_toggle_viewed: chords(&["Alt+V"]),
                review_next_file: chords(&["Alt+Down"]),
                review_previous_file: chords(&["Alt+Up"]),
                review_next_unviewed: chords(&["Alt+Shift+Down"]),
                review_next_change: chords(&["Alt+J"]),
                review_previous_change: chords(&["Alt+K"]),
                command_palette: chords(&["Ctrl+Shift+P"]),
                new_native_thread: chords(&["Ctrl+T", "Ctrl+Shift+N"]),
                chat_permissions: chords(&["Ctrl+O"]),
                chat_model: chords(&["Ctrl+M"]),
                // `Ctrl+A` stays Select All; `Ctrl+E` acts only in a chat
                // pane, so a shell still gets its end of line.
                chat_account: chords(&["Ctrl+E"]),
                toggle_inspector: chords(&["Alt+I"]),
                open_settings: chords(&["Ctrl+Comma"]),
                move_pane_left: chords(&["Alt+Shift+Left"]),
                move_pane_right: chords(&["Alt+Shift+Right"]),
                reopen_pane: chords(&["Ctrl+Shift+Z"]),
                focus_pane_1: chords(&["Alt+1"]),
                focus_pane_2: chords(&["Alt+2"]),
                focus_pane_3: chords(&["Alt+3"]),
                focus_pane_4: chords(&["Alt+4"]),
                focus_pane_5: chords(&["Alt+5"]),
                focus_pane_6: chords(&["Alt+6"]),
                focus_pane_7: chords(&["Alt+7"]),
                focus_pane_8: chords(&["Alt+8"]),
                focus_pane_9: chords(&["Alt+9"]),
                toggle_projects: chords(&["Ctrl+Shift+B"]),
                rename_pane: chords(&["F2"]),
                open_worktrees: chords(&["Ctrl+Shift+E"]),
                dictate: chords(&["Ctrl+Shift+Space"]),
                // `Alt` letters are the workspace's own, as for the inspector.
                filter_attention: chords(&["Alt+A"]),
                // `Ctrl+O` is the chat's permissions and a shell's own, so
                // opening a project takes the `Ctrl+Shift` form the other
                // workspace commands use.
                open_project: chords(&["Ctrl+Shift+O"]),
                toggle_checkouts: Vec::new(),
                run_command: chords(&["Ctrl+P"]),
                // Beside `Alt+W`, which cycles one pane's width.
                fit_panes: chords(&["Alt+Shift+W"]),
                toggle_all_inspectors: chords(&["Alt+Shift+I"]),
                toggle_workspace: chords(&["Alt+Shift+S"]),
                assign_slot_1: chords(&["Alt+Shift+1"]),
                assign_slot_2: chords(&["Alt+Shift+2"]),
                assign_slot_3: chords(&["Alt+Shift+3"]),
                assign_slot_4: chords(&["Alt+Shift+4"]),
                assign_slot_5: chords(&["Alt+Shift+5"]),
                assign_slot_6: chords(&["Alt+Shift+6"]),
                assign_slot_7: chords(&["Alt+Shift+7"]),
                assign_slot_8: chords(&["Alt+Shift+8"]),
                assign_slot_9: chords(&["Alt+Shift+9"]),
                // Beside `Ctrl+Shift+E`, which opens the Worktrees view.
                open_candidates: chords(&["Ctrl+Shift+K"]),
            },
            ShortcutPlatform::MacOs => Self {
                new_terminal: chords(&["Cmd+Shift+T"]),
                new_channel: chords(&["Cmd+Shift+G"]),
                clone_pane: chords(&["Cmd+Shift+D"]),
                close_focused_column: chords(&["Cmd+W"]),
                search_projects: chords(&["Cmd+Shift+F"]),
                find_in_pane: chords(&["Cmd+F"]),
                previous_column: chords(&["Cmd+Option+Left"]),
                next_column: chords(&["Cmd+Option+Right"]),
                cycle_pane_width: chords(&["Cmd+Option+R"]),
                previous_workspace: chords(&["Option+Shift+Tab", "Cmd+Option+PageUp"]),
                next_workspace: chords(&["Option+Tab", "Cmd+Option+PageDown"]),
                review_toggle_viewed: chords(&["Cmd+Option+V"]),
                review_next_file: chords(&["Cmd+Option+Down"]),
                review_previous_file: chords(&["Cmd+Option+Up"]),
                review_next_unviewed: chords(&["Cmd+Option+Shift+Down"]),
                review_next_change: chords(&["Cmd+Option+J"]),
                review_previous_change: chords(&["Cmd+Option+K"]),
                command_palette: chords(&["Cmd+Shift+P"]),
                new_native_thread: chords(&["Cmd+T", "Cmd+Shift+N"]),
                // Command+M minimizes the window and Command+O opens; Shift
                // keeps the pickers off both.
                chat_permissions: chords(&["Cmd+Shift+O"]),
                chat_model: chords(&["Cmd+Shift+M"]),
                // Command+A stays Select All, as on Linux.
                chat_account: chords(&["Cmd+E"]),
                toggle_inspector: chords(&["Cmd+Option+I"]),
                open_settings: chords(&["Cmd+Comma"]),
                move_pane_left: chords(&["Cmd+Option+Shift+Left"]),
                move_pane_right: chords(&["Cmd+Option+Shift+Right"]),
                reopen_pane: chords(&["Cmd+Shift+Z"]),
                focus_pane_1: chords(&["Cmd+1"]),
                focus_pane_2: chords(&["Cmd+2"]),
                focus_pane_3: chords(&["Cmd+3"]),
                focus_pane_4: chords(&["Cmd+4"]),
                focus_pane_5: chords(&["Cmd+5"]),
                focus_pane_6: chords(&["Cmd+6"]),
                focus_pane_7: chords(&["Cmd+7"]),
                focus_pane_8: chords(&["Cmd+8"]),
                focus_pane_9: chords(&["Cmd+9"]),
                toggle_projects: chords(&["Cmd+Shift+B"]),
                rename_pane: chords(&["F2"]),
                open_worktrees: chords(&["Cmd+Shift+E"]),
                dictate: chords(&["Cmd+Shift+Space"]),
                filter_attention: chords(&["Cmd+Option+A"]),
                // Command+O is the platform's Open.
                open_project: chords(&["Cmd+O"]),
                toggle_checkouts: Vec::new(),
                run_command: chords(&["Cmd+P"]),
                // Beside `Cmd+Option+R`, which cycles one pane's width.
                fit_panes: chords(&["Cmd+Option+Shift+R"]),
                toggle_all_inspectors: chords(&["Cmd+Option+Shift+I"]),
                toggle_workspace: chords(&["Cmd+Option+Shift+S"]),
                assign_slot_1: chords(&["Cmd+Option+1"]),
                assign_slot_2: chords(&["Cmd+Option+2"]),
                assign_slot_3: chords(&["Cmd+Option+3"]),
                assign_slot_4: chords(&["Cmd+Option+4"]),
                assign_slot_5: chords(&["Cmd+Option+5"]),
                assign_slot_6: chords(&["Cmd+Option+6"]),
                assign_slot_7: chords(&["Cmd+Option+7"]),
                assign_slot_8: chords(&["Cmd+Option+8"]),
                assign_slot_9: chords(&["Cmd+Option+9"]),
                open_candidates: chords(&["Cmd+Shift+K"]),
            },
        }
    }
}

/// The platform whose shortcut conventions a table follows. Both tables are
/// available everywhere, so either can be checked on any build host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutPlatform {
    Linux,
    MacOs,
}

impl ShortcutPlatform {
    /// The platform this build runs on.
    pub const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Linux
    };

    /// The chords native surfaces handle themselves on this platform.
    pub const fn fixed_shortcuts(self) -> &'static [FixedShortcut] {
        match self {
            Self::Linux => LINUX_FIXED_SHORTCUTS,
            Self::MacOs => MACOS_FIXED_SHORTCUTS,
        }
    }

    /// Chords the system or the application menu takes before the window
    /// sees them, with why a binding to one could never run.
    const fn system_chords(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Linux => &[],
            Self::MacOs => MACOS_SYSTEM_CHORDS,
        }
    }
}

/// The app menu's and Window menu's key equivalents, and the system-wide
/// chords macOS sets by default. Each would be taken before the window saw it.
const MACOS_SYSTEM_CHORDS: &[(&str, &str)] = &[
    ("Cmd+Q", "Cmd+Q quits cagents"),
    ("Cmd+H", "Cmd+H hides cagents"),
    ("Cmd+Option+H", "Cmd+Option+H hides other applications"),
    ("Cmd+M", "Cmd+M minimizes the window"),
    ("Cmd+Ctrl+F", "Cmd+Ctrl+F enters full screen"),
    ("Cmd+Tab", "Cmd+Tab switches applications"),
    ("Cmd+Shift+Tab", "Cmd+Shift+Tab switches applications"),
    ("Cmd+Space", "Cmd+Space opens Spotlight"),
    ("Cmd+Option+Space", "Cmd+Option+Space opens a Finder search"),
    (
        "Cmd+Ctrl+Space",
        "Cmd+Ctrl+Space opens the character viewer",
    ),
    ("Cmd+Ctrl+Q", "Cmd+Ctrl+Q locks the screen"),
    ("Cmd+Shift+Q", "Cmd+Shift+Q logs out"),
    ("Cmd+Option+Shift+Q", "Cmd+Option+Shift+Q logs out"),
    ("Cmd+Option+D", "Cmd+Option+D shows and hides the Dock"),
    ("Ctrl+Up", "Ctrl+Up opens Mission Control"),
    ("Ctrl+Down", "Ctrl+Down shows the application's windows"),
    ("Ctrl+Left", "Ctrl+Left moves to the previous space"),
    ("Ctrl+Right", "Ctrl+Right moves to the next space"),
    ("Ctrl+Space", "Ctrl+Space switches the input source"),
    (
        "Ctrl+Option+Space",
        "Ctrl+Option+Space switches the input source",
    ),
    ("Cmd+Shift+3", "Cmd+Shift+3 takes a screenshot"),
    ("Cmd+Shift+4", "Cmd+Shift+4 takes a screenshot"),
    ("Cmd+Shift+5", "Cmd+Shift+5 takes a screenshot"),
];

/// Whether held modifiers are this platform's primary shortcut modifier,
/// with or without Shift: Command on macOS and Control elsewhere, the key
/// iced's `Modifiers::command()` names, held without Alt or the other of the
/// two.
pub const fn primary_alone(control: bool, alt: bool, logo: bool) -> bool {
    !alt && match ShortcutPlatform::CURRENT {
        ShortcutPlatform::Linux => control && !logo,
        ShortcutPlatform::MacOs => logo && !control,
    }
}

/// How a chord spells each modifier, in the order a chord writes them. The
/// recorder writes these names and shortcut search reads them, so a recorded
/// chord and a typed one compare equal. Every name parses on every platform.
#[derive(Debug, Clone, Copy)]
pub struct ModifierNames {
    pub control: &'static str,
    pub alt: &'static str,
    pub logo: &'static str,
    pub shift: &'static str,
    /// The application's own modifier: Ctrl on Linux, Cmd on macOS.
    pub primary: &'static str,
    /// Whether the logo key leads, as Command does on macOS.
    logo_first: bool,
}

impl ModifierNames {
    pub const LINUX: Self = Self {
        control: "Ctrl",
        alt: "Alt",
        logo: "Super",
        shift: "Shift",
        primary: "Ctrl",
        logo_first: false,
    };
    pub const MACOS: Self = Self {
        control: "Ctrl",
        alt: "Option",
        logo: "Cmd",
        shift: "Shift",
        primary: "Cmd",
        logo_first: true,
    };
    pub const CURRENT: Self = match ShortcutPlatform::CURRENT {
        ShortcutPlatform::Linux => Self::LINUX,
        ShortcutPlatform::MacOs => Self::MACOS,
    };

    /// The names of the held modifiers, in chord order.
    pub fn held(
        self,
        control: bool,
        alt: bool,
        logo: bool,
        shift: bool,
    ) -> impl Iterator<Item = &'static str> {
        let logo = (logo, self.logo);
        let (first, last) = if self.logo_first {
            (Some(logo), None)
        } else {
            (None, Some(logo))
        };
        first
            .into_iter()
            .chain([(control, self.control), (alt, self.alt)])
            .chain(last)
            .chain([(shift, self.shift)])
            .filter_map(|(held, name)| held.then_some(name))
    }
}

/// Separates chords in the one-line form the settings pane edits.
pub const CHORD_SEPARATOR: &str = ", ";

impl KeyboardShortcuts {
    pub fn action_names() -> &'static [&'static str] {
        &SHORTCUT_ACTIONS
    }

    /// Every action's chord list, in the order the dialog presents them.
    pub fn actions(&self) -> [&Vec<String>; 57] {
        [
            &self.new_terminal,
            &self.new_channel,
            &self.clone_pane,
            &self.close_focused_column,
            &self.search_projects,
            &self.find_in_pane,
            &self.previous_column,
            &self.next_column,
            &self.cycle_pane_width,
            &self.previous_workspace,
            &self.next_workspace,
            &self.review_toggle_viewed,
            &self.review_next_file,
            &self.review_previous_file,
            &self.review_next_unviewed,
            &self.review_next_change,
            &self.review_previous_change,
            &self.command_palette,
            &self.new_native_thread,
            &self.chat_permissions,
            &self.chat_model,
            &self.chat_account,
            &self.toggle_inspector,
            &self.open_settings,
            &self.move_pane_left,
            &self.move_pane_right,
            &self.reopen_pane,
            &self.focus_pane_1,
            &self.focus_pane_2,
            &self.focus_pane_3,
            &self.focus_pane_4,
            &self.focus_pane_5,
            &self.focus_pane_6,
            &self.focus_pane_7,
            &self.focus_pane_8,
            &self.focus_pane_9,
            &self.toggle_projects,
            &self.rename_pane,
            &self.open_worktrees,
            &self.dictate,
            &self.filter_attention,
            &self.open_project,
            &self.toggle_checkouts,
            &self.run_command,
            &self.fit_panes,
            &self.toggle_all_inspectors,
            &self.toggle_workspace,
            &self.assign_slot_1,
            &self.assign_slot_2,
            &self.assign_slot_3,
            &self.assign_slot_4,
            &self.assign_slot_5,
            &self.assign_slot_6,
            &self.assign_slot_7,
            &self.assign_slot_8,
            &self.assign_slot_9,
            &self.open_candidates,
        ]
    }

    /// Replaces one registered action's chords; call the full validator before saving.
    pub fn set_action(&mut self, index: usize, chords: Vec<String>) {
        match index {
            0 => self.new_terminal = chords,
            1 => self.new_channel = chords,
            2 => self.clone_pane = chords,
            3 => self.close_focused_column = chords,
            4 => self.search_projects = chords,
            5 => self.find_in_pane = chords,
            6 => self.previous_column = chords,
            7 => self.next_column = chords,
            8 => self.cycle_pane_width = chords,
            9 => self.previous_workspace = chords,
            10 => self.next_workspace = chords,
            11 => self.review_toggle_viewed = chords,
            12 => self.review_next_file = chords,
            13 => self.review_previous_file = chords,
            14 => self.review_next_unviewed = chords,
            15 => self.review_next_change = chords,
            16 => self.review_previous_change = chords,
            17 => self.command_palette = chords,
            18 => self.new_native_thread = chords,
            19 => self.chat_permissions = chords,
            20 => self.chat_model = chords,
            21 => self.chat_account = chords,
            22 => self.toggle_inspector = chords,
            23 => self.open_settings = chords,
            24 => self.move_pane_left = chords,
            25 => self.move_pane_right = chords,
            26 => self.reopen_pane = chords,
            27 => self.focus_pane_1 = chords,
            28 => self.focus_pane_2 = chords,
            29 => self.focus_pane_3 = chords,
            30 => self.focus_pane_4 = chords,
            31 => self.focus_pane_5 = chords,
            32 => self.focus_pane_6 = chords,
            33 => self.focus_pane_7 = chords,
            34 => self.focus_pane_8 = chords,
            35 => self.focus_pane_9 = chords,
            36 => self.toggle_projects = chords,
            37 => self.rename_pane = chords,
            38 => self.open_worktrees = chords,
            39 => self.dictate = chords,
            40 => self.filter_attention = chords,
            41 => self.open_project = chords,
            42 => self.toggle_checkouts = chords,
            43 => self.run_command = chords,
            44 => self.fit_panes = chords,
            45 => self.toggle_all_inspectors = chords,
            46 => self.toggle_workspace = chords,
            47 => self.assign_slot_1 = chords,
            48 => self.assign_slot_2 = chords,
            49 => self.assign_slot_3 = chords,
            50 => self.assign_slot_4 = chords,
            51 => self.assign_slot_5 = chords,
            52 => self.assign_slot_6 = chords,
            53 => self.assign_slot_7 = chords,
            54 => self.assign_slot_8 = chords,
            55 => self.assign_slot_9 = chords,
            56 => self.open_candidates = chords,
            _ => panic!("unknown shortcut action"),
        }
    }

    fn yield_conflicts_to(&mut self, preferred: &KeyboardShortcuts) {
        while let Some(ShortcutFault {
            action,
            conflicts_with: Some(owner),
            ..
        }) = self.fault()
        {
            let mut changed = false;
            for index in [action, owner] {
                if self.actions()[index] != preferred.actions()[index] {
                    self.set_action(index, preferred.actions()[index].clone());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            // Each continuing pass makes at least one more action equal to
            // preferred and never changes it again, so the loop terminates.
        }
    }

    fn validate(&self) -> Result<(), SettingsError> {
        self.fault().map_or(Ok(()), |fault| Err(fault.error))
    }

    /// Drops the chords of the action at `index` that another action holds,
    /// so an action the person cannot see never refuses them a chord.
    fn yield_chords_of(&mut self, index: usize) {
        let held = self.held_by_others(index);
        let mut chords = self.actions()[index].clone();
        chords
            .retain(|chord| parse_shortcut(chord).map_or(true, |binding| !held.contains(&binding)));
        if chords != *self.actions()[index] {
            self.set_action(index, chords);
        }
    }

    /// Binds the action at `index` to its default chords that no other
    /// action holds.
    fn restore_default_where_free(&mut self, index: usize) {
        let held = self.held_by_others(index);
        let chords = Self::default().actions()[index]
            .iter()
            .filter(|chord| parse_shortcut(chord).is_ok_and(|binding| !held.contains(&binding)))
            .cloned()
            .collect();
        self.set_action(index, chords);
    }

    /// The chords every action but the one at `index` holds.
    fn held_by_others(&self, index: usize) -> Vec<ShortcutBinding> {
        self.actions()
            .into_iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .flat_map(|(_, chords)| chords.iter())
            .filter_map(|chord| parse_shortcut(chord).ok())
            .collect()
    }

    /// The first action this table cannot bind, and why: by index into
    /// `actions()`, and for a conflict, the earlier action whose chord it
    /// repeats.
    pub fn fault(&self) -> Option<ShortcutFault> {
        self.fault_on(ShortcutPlatform::CURRENT)
    }

    fn fault_on(&self, platform: ShortcutPlatform) -> Option<ShortcutFault> {
        let mut parsed: Vec<(ShortcutBinding, usize)> = Vec::new();
        for (index, chords) in self.actions().into_iter().enumerate() {
            let fault = |error, conflicts_with| {
                Some(ShortcutFault {
                    action: index,
                    conflicts_with,
                    error: SettingsError::InvalidShortcut(error),
                })
            };
            if chords.is_empty() && !INTRODUCED_SHORTCUT_ACTIONS.contains(&SHORTCUT_ACTIONS[index])
            {
                // Newly introduced actions may remain unbound so migration
                // never steals a user's existing custom chord.
                return fault("every keyboard shortcut needs at least one chord", None);
            }
            for chord in chords {
                let binding = match parse_shortcut(chord) {
                    Ok(binding) => binding,
                    Err(error) => return fault(error, None),
                };
                if let Some(message) = shortcut_chord_refusal_on(binding, platform) {
                    return fault(message, None);
                }
                if let Some(&(_, owner)) = parsed.iter().find(|(other, _)| *other == binding) {
                    return fault("keyboard shortcuts must not conflict", Some(owner));
                }
                parsed.push((binding, index));
            }
        }
        None
    }
}

/// The serialized name of each action, in `KeyboardShortcuts::actions` order.
const SHORTCUT_ACTIONS: [&str; 57] = [
    "new_terminal",
    "new_channel",
    "clone_pane",
    "close_focused_column",
    "search_projects",
    "find_in_pane",
    "previous_column",
    "next_column",
    "cycle_pane_width",
    "previous_workspace",
    "next_workspace",
    "review_toggle_viewed",
    "review_next_file",
    "review_previous_file",
    "review_next_unviewed",
    "review_next_change",
    "review_previous_change",
    "command_palette",
    "new_native_thread",
    "chat_permissions",
    "chat_model",
    "chat_account",
    "toggle_inspector",
    "open_settings",
    "move_pane_left",
    "move_pane_right",
    "reopen_pane",
    "focus_pane_1",
    "focus_pane_2",
    "focus_pane_3",
    "focus_pane_4",
    "focus_pane_5",
    "focus_pane_6",
    "focus_pane_7",
    "focus_pane_8",
    "focus_pane_9",
    "toggle_projects",
    "rename_pane",
    "open_worktrees",
    "dictate",
    "filter_attention",
    "open_project",
    "toggle_checkouts",
    "run_command",
    "fit_panes",
    "toggle_all_inspectors",
    "toggle_workspace",
    "assign_slot_1",
    "assign_slot_2",
    "assign_slot_3",
    "assign_slot_4",
    "assign_slot_5",
    "assign_slot_6",
    "assign_slot_7",
    "assign_slot_8",
    "assign_slot_9",
    "open_candidates",
];

/// The shortcut action that opens the Candidates view, which
/// [`AppSettings::candidates_enabled`] offers.
const OPEN_CANDIDATES: &str = "open_candidates";

fn is_candidates_shortcut(index: usize) -> bool {
    SHORTCUT_ACTIONS.get(index) == Some(&OPEN_CANDIDATES)
}

/// Whether a window offers the shortcut action at `index` in
/// `KeyboardShortcuts::actions`, given which experiments are on and whether
/// candidates are: not one whose experiment is off, nor Open candidates while
/// candidates are off. One it does not offer is hidden in Settings, does
/// nothing when pressed, and yields its chords to any action the person binds
/// them to.
pub fn offers_shortcut_action(
    index: usize,
    experiment: impl Fn(Experiment) -> bool,
    candidates: bool,
) -> bool {
    Experiment::of_shortcut_action(index).is_none_or(experiment)
        && (candidates || !is_candidates_shortcut(index))
}

/// An action a shortcut table cannot bind.
#[derive(Debug)]
pub struct ShortcutFault {
    pub action: usize,
    pub conflicts_with: Option<usize>,
    pub error: SettingsError,
}

/// A chord handled directly by a native surface rather than the action table.
#[derive(Debug, Clone, Copy)]
pub struct FixedShortcut {
    pub label: &'static str,
    pub chords: &'static [&'static str],
    pub scope: &'static str,
    pub refusal: &'static str,
    /// Native font zoom also accepts logical keypad keys. Its filter uses the
    /// same handler instead of the configurable number-row binding policy.
    pub font_zoom_delta: Option<i8>,
}

/// The chords native surfaces handle on this build's platform.
pub const FIXED_SHORTCUTS: &[FixedShortcut] = ShortcutPlatform::CURRENT.fixed_shortcuts();

const LINUX_FIXED_SHORTCUTS: &[FixedShortcut] = &[
    FixedShortcut {
        label: "Cycle recent panes",
        chords: &["Ctrl+Tab", "Ctrl+Shift+Tab"],
        scope: "Navigation",
        refusal: "This chord is reserved for Cycle recent panes",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Increase font size",
        chords: &["Ctrl+=", "Ctrl+Plus", "Ctrl+Shift+=", "Ctrl+Shift+Plus"],
        scope: "Editor",
        refusal: "This chord is reserved for Increase font size",
        font_zoom_delta: Some(1),
    },
    FixedShortcut {
        label: "Decrease font size",
        chords: &["Ctrl+-"],
        scope: "Editor",
        refusal: "This chord is reserved for Decrease font size",
        font_zoom_delta: Some(-1),
    },
    FixedShortcut {
        label: "Reset font size",
        chords: &["Ctrl+0"],
        scope: "Editor",
        refusal: "This chord is reserved for Reset font size",
        font_zoom_delta: Some(0),
    },
    FixedShortcut {
        label: "Save file",
        chords: &["Ctrl+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Save file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Stage / unstage selected lines",
        chords: &["Ctrl+Shift+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Stage / unstage selected lines",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Copy terminal selection",
        chords: &["Ctrl+Shift+C"],
        scope: "Panes",
        refusal: "This chord is reserved for Copy terminal selection",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Paste into terminal",
        chords: &["Ctrl+Shift+V"],
        scope: "Panes",
        refusal: "This chord is reserved for Paste into terminal",
        font_zoom_delta: None,
    },
];

/// macOS keeps Control+Tab for recent panes, as its tabbed apps do, and moves
/// the rest to Command. A terminal copies and pastes with Command+C and
/// Command+V, leaving every Control chord to the program inside it.
const MACOS_FIXED_SHORTCUTS: &[FixedShortcut] = &[
    FixedShortcut {
        label: "Cycle recent panes",
        chords: &["Ctrl+Tab", "Ctrl+Shift+Tab"],
        scope: "Navigation",
        refusal: "This chord is reserved for Cycle recent panes",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Increase font size",
        chords: &["Cmd+=", "Cmd+Plus", "Cmd+Shift+=", "Cmd+Shift+Plus"],
        scope: "Editor",
        refusal: "This chord is reserved for Increase font size",
        font_zoom_delta: Some(1),
    },
    FixedShortcut {
        label: "Decrease font size",
        chords: &["Cmd+-"],
        scope: "Editor",
        refusal: "This chord is reserved for Decrease font size",
        font_zoom_delta: Some(-1),
    },
    FixedShortcut {
        label: "Reset font size",
        chords: &["Cmd+0"],
        scope: "Editor",
        refusal: "This chord is reserved for Reset font size",
        font_zoom_delta: Some(0),
    },
    FixedShortcut {
        label: "Save file",
        chords: &["Cmd+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Save file",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Stage / unstage selected lines",
        chords: &["Cmd+Shift+S"],
        scope: "Editor",
        refusal: "This chord is reserved for Stage / unstage selected lines",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Copy terminal selection",
        chords: &["Cmd+C"],
        scope: "Panes",
        refusal: "This chord is reserved for Copy terminal selection",
        font_zoom_delta: None,
    },
    FixedShortcut {
        label: "Paste into terminal",
        chords: &["Cmd+V"],
        scope: "Panes",
        refusal: "This chord is reserved for Paste into terminal",
        font_zoom_delta: None,
    },
];

/// The same refusal is used by the recorder, typed edits and file validation.
pub fn shortcut_chord_refusal(binding: ShortcutBinding) -> Option<&'static str> {
    shortcut_chord_refusal_on(binding, ShortcutPlatform::CURRENT)
}

fn shortcut_chord_refusal_on(
    binding: ShortcutBinding,
    platform: ShortcutPlatform,
) -> Option<&'static str> {
    if let Some(reason) = withheld_from_the_card(binding) {
        return Some(reason);
    }
    if let Some((_, reason)) = platform
        .system_chords()
        .iter()
        .find(|(chord, _)| parse_shortcut(chord).is_ok_and(|system| system == binding))
    {
        return Some(reason);
    }
    platform
        .fixed_shortcuts()
        .iter()
        .find(|fixed| {
            fixed
                .chords
                .iter()
                .any(|chord| parse_shortcut(chord).is_ok_and(|fixed| fixed == binding))
        })
        .map(|fixed| fixed.refusal)
}

/// Legacy actions that must retain a route back to the workspace.
pub fn shortcut_required(index: usize) -> bool {
    !INTRODUCED_SHORTCUT_ACTIONS.contains(&SHORTCUT_ACTIONS[index])
}

/// Why a chord must not be bound, or `None` when binding it is safe.
///
/// A bound chord is also a reserved one: the card widget captures it and never
/// forwards it to the process inside the card. That is the point for
/// `Ctrl+Shift+W`, but the control characters that carry a signal or end
/// input are how a user stops a runaway program, and a card that swallows
/// them offers no clue that it is doing so.
fn withheld_from_the_card(binding: ShortcutBinding) -> Option<&'static str> {
    if !binding.control || binding.alt || binding.shift || binding.logo {
        // Only the bare `Ctrl` chord reaches a child as a control character.
        // `Ctrl+Shift+C` is the conventional copy gesture and sends nothing,
        // and adding Alt or Super makes it an escape sequence instead.
        return None;
    }
    match binding.key {
        ShortcutKey::Character('c') => Some("Ctrl+C interrupts the program in a card"),
        ShortcutKey::Character('d') => Some("Ctrl+D ends input to the program in a card"),
        ShortcutKey::Character('z') => Some("Ctrl+Z suspends the program in a card"),
        ShortcutKey::Character('s') | ShortcutKey::Character('q') => {
            Some("Ctrl+S and Ctrl+Q control the flow of output in a card")
        }
        _ => None,
    }
}

/// Renders a chord list as the single line the settings pane edits.
pub fn format_chords(chords: &[String]) -> String {
    chords.join(CHORD_SEPARATOR)
}

/// Reads back the line `format_chords` writes.
///
/// Empty entries are dropped rather than kept as blanks, so a trailing
/// separator left mid-edit does not read as an unparsable chord; a line with no
/// chord at all is rejected by [`KeyboardShortcuts::validate`].
pub fn parse_chords(raw: &str) -> Vec<String> {
    let mut chords = Vec::new();
    let mut start = 0;
    for (index, ch) in raw.char_indices() {
        if ch == ',' && !raw[..index].ends_with('+') {
            let chord = raw[start..index].trim();
            if !chord.is_empty() {
                chords.push(chord.to_owned());
            }
            start = index + 1;
        }
    }
    let chord = raw[start..].trim();
    if !chord.is_empty() {
        chords.push(chord.to_owned());
    }
    chords
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub key: ShortcutKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutKey {
    Character(char),
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Tab,
    Space,
    PageUp,
    PageDown,
    Function(u8),
}

pub fn parse_shortcut(raw: &str) -> Result<ShortcutBinding, &'static str> {
    let (chord, key) = lex_chord(raw, true)?;
    let key = match key {
        Some(ShownKey::Bound(key)) => Some(key),
        Some(_) => return Err(UNBINDABLE_KEY),
        None => None,
    };
    if !(chord.control || chord.alt || chord.logo) && !matches!(key, Some(ShortcutKey::Function(_)))
    {
        return Err(if cfg!(target_os = "macos") {
            "keyboard shortcut must include Cmd, Ctrl, or Option"
        } else {
            "keyboard shortcut must include Ctrl, Alt, or Super"
        });
    }
    Ok(ShortcutBinding {
        control: chord.control,
        alt: chord.alt,
        shift: chord.shift,
        logo: chord.logo,
        key: key.ok_or("keyboard shortcut must contain a key")?,
    })
}

const UNBINDABLE_KEY: &str = "keyboard shortcut key must be a letter, digit, punctuation, arrow, Tab, Space, PageUp, PageDown, or F1-F12 (use Comma and Plus for separator keys)";

/// Reads a chord in the grammar shortcuts are written in, without asking
/// whether a binding could take it: `Shift+Enter` is a find field's chord,
/// though no action may be bound to it.
fn parse_chord(raw: &str) -> Result<ShownChord, &'static str> {
    let (chord, key) = lex_chord(raw, false)?;
    Ok(ShownChord {
        key: key.ok_or("keyboard shortcut must contain a key")?,
        ..chord
    })
}

/// [`parse_chord`]'s modifiers, with its key where it names one; the chord
/// returned holds a placeholder key. With `bindable`, a key no binding takes
/// is refused where it is read, ahead of any later error in the chord.
fn lex_chord(raw: &str, bindable: bool) -> Result<(ShownChord, Option<ShownKey>), &'static str> {
    let mut control = false;
    let mut alt = false;
    let mut shift = false;
    let mut logo = false;
    let mut key = None;
    for token in raw.trim().split('+').map(str::trim) {
        let modifier =
            if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
                Some(&mut control)
            } else if token.eq_ignore_ascii_case("alt")
                || token.eq_ignore_ascii_case("option")
                || token.eq_ignore_ascii_case("opt")
            {
                Some(&mut alt)
            } else if token.eq_ignore_ascii_case("shift") {
                Some(&mut shift)
            } else if ["super", "meta", "cmd", "command"]
                .iter()
                .any(|name| token.eq_ignore_ascii_case(name))
            {
                Some(&mut logo)
            } else {
                None
            };
        if let Some(held) = modifier {
            if std::mem::replace(held, true) {
                return Err("keyboard shortcut repeats a modifier");
            }
            continue;
        }
        if key.is_some() {
            return Err("keyboard shortcut must contain exactly one key");
        }
        key = match parse_key(token) {
            Some(ShownKey::Bound(key)) => Some(ShownKey::Bound(key)),
            Some(key) if !bindable => Some(key),
            _ => return Err(UNBINDABLE_KEY),
        };
    }
    let chord = ShownChord {
        control,
        alt,
        shift,
        logo,
        key: ShownKey::Escape,
    };
    Ok((chord, key))
}

/// One key of a chord by the name it is written with.
fn parse_key(token: &str) -> Option<ShownKey> {
    let named = |name: &str| token.eq_ignore_ascii_case(name);
    let bound = if named("left") {
        ShortcutKey::ArrowLeft
    } else if named("right") {
        ShortcutKey::ArrowRight
    } else if named("up") {
        ShortcutKey::ArrowUp
    } else if named("down") {
        ShortcutKey::ArrowDown
    } else if named("tab") {
        ShortcutKey::Tab
    } else if named("space") {
        ShortcutKey::Space
    } else if named("pageup") {
        ShortcutKey::PageUp
    } else if named("pagedown") {
        ShortcutKey::PageDown
    } else if named("comma") {
        ShortcutKey::Character(',')
    } else if named("plus") {
        ShortcutKey::Character('+')
    } else if named("enter") || named("return") {
        return Some(ShownKey::Enter);
    } else if named("escape") || named("esc") {
        return Some(ShownKey::Escape);
    } else if named("backspace") {
        return Some(ShownKey::Backspace);
    } else if named("delete") {
        return Some(ShownKey::Delete);
    } else if let Some(number) = token
        .to_ascii_lowercase()
        .strip_prefix('f')
        .and_then(|number| number.parse::<u8>().ok())
        .filter(|number| (1..=12).contains(number))
    {
        ShortcutKey::Function(number)
    } else {
        let mut characters = token.chars();
        match (characters.next(), characters.next()) {
            (Some(character), None) => {
                ShortcutKey::Character(normalize_shortcut_character(character)?)
            }
            _ => return None,
        }
    };
    Some(ShownKey::Bound(bound))
}

/// A chord as people read it: the modifiers held and the key pressed with
/// them. Beside every chord a binding can take, it covers the fixed ones
/// controls answer, such as Enter or Escape in a find field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShownChord {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    pub key: ShownKey,
}

/// The key of a [`ShownChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownKey {
    /// A key a shortcut can be bound to.
    Bound(ShortcutKey),
    Enter,
    Escape,
    Backspace,
    Delete,
}

impl ShownChord {
    /// Reads `raw` in the grammar shortcuts are written in, such as
    /// `Ctrl+Shift+T`, `cmd+comma` or `Shift+Enter`.
    pub fn parse(raw: &str) -> Option<Self> {
        parse_chord(raw).ok()
    }

    /// The keys as `platform`'s keyboards print them, one per key cap, in the
    /// order its menus give them: `Ctrl`, `Shift`, `T` on Linux, and `⇧`,
    /// `⌘`, `T` on macOS.
    pub fn keys(self, platform: ShortcutPlatform) -> Vec<&'static str> {
        let mut keys: Vec<&'static str> = match platform {
            ShortcutPlatform::Linux => [
                (self.control, "Ctrl"),
                (self.alt, "Alt"),
                (self.logo, "Super"),
                (self.shift, "Shift"),
            ]
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect(),
            // Apple's order: Control, Option, Shift, Command.
            ShortcutPlatform::MacOs => [
                (self.control, "⌃"),
                (self.alt, "⌥"),
                (self.shift, "⇧"),
                (self.logo, "⌘"),
            ]
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect(),
        };
        keys.push(self.key.name(platform));
        keys
    }

    /// The chord as one line of text, as a menu prints it: `Ctrl+Shift+T` on
    /// Linux and `⇧⌘T` on macOS.
    pub fn label(self, platform: ShortcutPlatform) -> String {
        let keys = self.keys(platform);
        match platform {
            ShortcutPlatform::Linux => keys.join("+"),
            ShortcutPlatform::MacOs => keys.concat(),
        }
    }
}

impl From<ShortcutBinding> for ShownChord {
    fn from(binding: ShortcutBinding) -> Self {
        Self {
            control: binding.control,
            alt: binding.alt,
            shift: binding.shift,
            logo: binding.logo,
            key: ShownKey::Bound(binding.key),
        }
    }
}

impl ShownKey {
    /// The key as `platform`'s keyboards print it.
    pub fn name(self, platform: ShortcutPlatform) -> &'static str {
        let mac = platform == ShortcutPlatform::MacOs;
        match self {
            Self::Bound(ShortcutKey::Character(character)) => {
                character_name(character).unwrap_or("?")
            }
            Self::Bound(ShortcutKey::ArrowLeft) => "←",
            Self::Bound(ShortcutKey::ArrowRight) => "→",
            Self::Bound(ShortcutKey::ArrowUp) => "↑",
            Self::Bound(ShortcutKey::ArrowDown) => "↓",
            Self::Bound(ShortcutKey::Tab) if mac => "⇥",
            Self::Bound(ShortcutKey::Tab) => "Tab",
            Self::Bound(ShortcutKey::Space) => "Space",
            Self::Bound(ShortcutKey::PageUp) if mac => "⇞",
            Self::Bound(ShortcutKey::PageUp) => "Page Up",
            Self::Bound(ShortcutKey::PageDown) if mac => "⇟",
            Self::Bound(ShortcutKey::PageDown) => "Page Down",
            Self::Bound(ShortcutKey::Function(number)) => FUNCTION_KEYS
                .get(usize::from(number).wrapping_sub(1))
                .copied()
                .unwrap_or("F?"),
            Self::Enter if mac => "↩",
            Self::Enter => "Enter",
            Self::Escape => "Esc",
            Self::Backspace if mac => "⌫",
            Self::Backspace => "Backspace",
            Self::Delete if mac => "⌦",
            Self::Delete => "Delete",
        }
    }
}

const FUNCTION_KEYS: [&str; 12] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12",
];

// The printable characters used by the standard US and French AZERTY
// layouts. Keep recording, matching and key-cap labels in the same grammar.
const SHORTCUT_CHARACTERS: &str =
    "!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`{|}~ÀÇÈÉÙ§°£µ²";

/// The canonical character stored in a binding, if it can be bound.
pub fn normalize_shortcut_character(character: char) -> Option<char> {
    if character.is_ascii_graphic() {
        return Some(character.to_ascii_lowercase());
    }
    let cap = character_name(character)?;
    cap.chars().next()?.to_lowercase().next()
}

/// A printable key as its key cap prints it: letters in capitals.
fn character_name(character: char) -> Option<&'static str> {
    // Some symbols (such as µ) have an uppercase letter in Unicode.
    let index = SHORTCUT_CHARACTERS.find(character).or_else(|| {
        let mut upper = character.to_uppercase();
        let first = upper.next()?;
        upper
            .next()
            .is_none()
            .then(|| SHORTCUT_CHARACTERS.find(first))?
    })?;
    let tail = &SHORTCUT_CHARACTERS[index..];
    tail.get(..tail.chars().next()?.len_utf8())
}

/// Canonical keys for searching bindings accepted with aliases, whitespace or
/// reordered modifiers. Display text remains exactly as the user entered it.
pub fn shortcut_search_keywords(value: &str) -> String {
    parse_chords(value)
        .iter()
        .filter_map(|chord| parse_shortcut(chord).ok())
        .map(|binding| {
            let mut parts: Vec<String> = ModifierNames::CURRENT
                .held(binding.control, binding.alt, binding.logo, binding.shift)
                .map(str::to_owned)
                .collect();
            parts.push(match binding.key {
                ShortcutKey::Character(',') => "Comma".into(),
                ShortcutKey::Character('+') => "Plus".into(),
                ShortcutKey::Character(character) => {
                    character_name(character).unwrap_or("?").into()
                }
                ShortcutKey::ArrowLeft => "Left".into(),
                ShortcutKey::ArrowRight => "Right".into(),
                ShortcutKey::ArrowUp => "Up".into(),
                ShortcutKey::ArrowDown => "Down".into(),
                ShortcutKey::Tab => "Tab".into(),
                ShortcutKey::Space => "Space".into(),
                ShortcutKey::PageUp => "PageUp".into(),
                ShortcutKey::PageDown => "PageDown".into(),
                ShortcutKey::Function(number) => format!("F{number}"),
            });
            parts.join("+")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Approximate the old line preference at 1 KiB per requested line, rounded
/// up to MiB. Its former direct use as bytes retained almost no history.
const fn legacy_scrollback_mib(lines: usize) -> usize {
    if lines > MAX_LEGACY_TERMINAL_SCROLLBACK_LINES {
        return MAX_TERMINAL_SCROLLBACK_MIB + 1;
    }
    lines.div_ceil(1024)
}

const fn default_legacy_terminal_scrollback_lines() -> usize {
    10_000
}

const fn default_terminal_scrollback_mib() -> usize {
    16
}

const fn default_terminal_scroll_size() -> usize {
    2
}

const fn default_terminal_scroll_speed() -> f32 {
    1.0
}

fn default_managed_worktree_directory() -> String {
    DEFAULT_MANAGED_WORKTREE_DIRECTORY.to_owned()
}

const fn default_focus_follows_mouse() -> bool {
    true
}

const fn default_editor_auto_save() -> bool {
    true
}

const fn default_diff_hide_unchanged() -> bool {
    true
}

const fn default_editor_wrap_prose() -> bool {
    true
}

/// Which buffers the editor wraps to its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EditorWrap {
    /// Every buffer.
    pub lines: bool,
    /// Markdown and plain text.
    pub prose: bool,
}

impl EditorWrap {
    /// Whether a buffer wraps, given whether it is prose.
    pub fn wraps(self, prose: bool) -> bool {
        self.lines || (self.prose && prose)
    }
}

const fn default_confirm_terminal_close() -> bool {
    true
}
fn default_browser_search_url() -> String {
    "https://duckduckgo.com/?q={query}".into()
}

/// The width a new pane takes until the person sets their own, as a
/// fraction of the workspace.
pub const DEFAULT_PANE_FRACTION: f32 = 0.5;

const fn default_native_fraction() -> f32 {
    DEFAULT_PANE_FRACTION
}

/// The most panes Fit panes puts side by side, and the narrowest width
/// preset, 1/N of the workspace, until the person sets their own.
pub const DEFAULT_PANES_SIDE_BY_SIDE: u32 = 6;

/// The range the side-by-side preference accepts: one pane is no layout,
/// and past eight even a very wide window has no readable pane left.
pub const PANES_SIDE_BY_SIDE: std::ops::RangeInclusive<u32> = 2..=8;

const fn default_panes_side_by_side() -> u32 {
    DEFAULT_PANES_SIDE_BY_SIDE
}

const fn default_chat_enter_sends() -> bool {
    true
}

const fn default_show_status_bar() -> bool {
    true
}

const fn default_show_worktree_changes_icons() -> bool {
    true
}

const fn default_inspector_open_by_default() -> bool {
    true
}

const fn default_inspector_show_activity() -> bool {
    true
}

const fn default_inspector_show_work() -> bool {
    true
}

const fn default_relaunch_agents_on_upgrade() -> bool {
    true
}

/// One boolean preference, `key`, from the settings file at `path`, or
/// `default` when the file or the key is missing. Only that key is read, so
/// the CLI and the daemon need none of the UI's settings model. A file that
/// exists but cannot be read, or a value that is not a boolean, is an error
/// rather than the default, because it may be the one saying otherwise.
pub fn boolean_preference(path: &Path, key: &str, default: bool) -> Result<bool, String> {
    let failed = |error: &dyn std::fmt::Display| format!("cannot read {}: {error}", path.display());
    let document = match std::fs::read_to_string(path) {
        Ok(document) => document,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(default),
        Err(error) => return Err(failed(&error)),
    };
    let table = toml::from_str::<toml::Table>(&document).map_err(|error| failed(&error))?;
    match table.get(key) {
        None => Ok(default),
        Some(toml::Value::Boolean(value)) => Ok(*value),
        Some(_) => Err(failed(&format_args!("`{key}` is not true or false"))),
    }
}

/// The `resume_sessions_after_reboot` preference from the settings file at
/// `path`, which is off unless the file says otherwise.
pub fn resume_sessions_after_reboot(path: &Path) -> Result<bool, String> {
    boolean_preference(path, "resume_sessions_after_reboot", false)
}

/// Sets `resume_sessions_after_reboot` in the settings file at `path` and
/// leaves every other setting as the file has it, including ones a newer
/// build wrote that this one does not know.
pub fn save_resume_sessions_after_reboot(
    path: impl AsRef<Path>,
    enabled: bool,
) -> Result<(), SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    let mut settings = load_unlocked(path)?.settings;
    settings.resume_sessions_after_reboot = enabled;
    save_unlocked(path, &settings)
}

const fn default_work_stale_after_days() -> u16 {
    crate::work::DEFAULT_STALE_AFTER_DAYS
}

const fn default_provider_cli_storage_limit_mib() -> u32 {
    8192
}

const fn default_check_for_updates() -> bool {
    true
}

const fn default_candidates_enabled() -> bool {
    true
}

const fn default_shortcut_defaults_revision() -> u32 {
    SHORTCUT_DEFAULTS_REVISION
}

/// A conversation's context figure and gauge show how much is taken.
pub const fn default_context_usage_display() -> AccountUsageDisplay {
    AccountUsageDisplay::Used
}

/// Checkouts start hidden, with each open pane listed under its project.
const fn default_sidebar_worktrees() -> SidebarWorktrees {
    SidebarWorktrees::Hidden
}

const fn default_preference_defaults_revision() -> u32 {
    PREFERENCE_DEFAULTS_REVISION
}

const fn default_composer_status_bar_shown() -> bool {
    true
}

/// An individually configurable item in the status bar beneath a chat composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComposerStatusBarItem {
    Branch,
    Account,
    Model,
    Permissions,
    Context,
    Cost,
    Schedule,
}

impl ComposerStatusBarItem {
    /// Every item the composer status bar can show or hide, in display order.
    pub const ALL: [Self; 7] = [
        Self::Branch,
        Self::Account,
        Self::Model,
        Self::Permissions,
        Self::Context,
        Self::Cost,
        Self::Schedule,
    ];

    /// Stable TOML / field key for this item.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Account => "account",
            Self::Model => "model",
            Self::Permissions => "permissions",
            Self::Context => "context",
            Self::Cost => "cost",
            Self::Schedule => "schedule",
        }
    }

    /// Person-facing label shown in Settings and the status bar's context menu.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Branch => "Branch",
            Self::Account => "Account",
            Self::Model => "Model",
            Self::Permissions => "Permissions",
            Self::Context => "Context",
            Self::Cost => "Cost",
            Self::Schedule => "Schedule",
        }
    }

    /// Short description shown in Settings.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Branch => "Show the worktree's current Git branch in the composer status bar.",
            Self::Account => {
                "Show the conversation's account and usage ring, or the account picker in a new draft."
            }
            Self::Model => "Show the model and reasoning effort picker.",
            Self::Permissions => {
                "Show the permission mode picker. Blocked-permission alerts still appear when needed."
            }
            Self::Context => "Show the context usage ring and percentage.",
            Self::Cost => "Show the conversation's dollar cost or estimate beside context usage.",
            Self::Schedule => {
                "Show when a scheduled chat runs next. A missed run that needs a decision shows either way."
            }
        }
    }

    /// Whether this item is shown in the default composer status bar.
    pub const fn default_shown(self) -> bool {
        match self {
            Self::Branch | Self::Cost | Self::Schedule => false,
            Self::Account | Self::Model | Self::Permissions | Self::Context => true,
        }
    }
}

/// Which items appear in the status bar beneath a chat composer.
///
/// Branch, cost and schedule are hidden by default to keep the bar concise;
/// every item can be toggled individually in Settings or from the bar's
/// context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerStatusBar {
    #[serde(default)]
    pub branch: bool,
    #[serde(default = "default_composer_status_bar_shown")]
    pub account: bool,
    #[serde(default = "default_composer_status_bar_shown")]
    pub model: bool,
    #[serde(default = "default_composer_status_bar_shown")]
    pub permissions: bool,
    #[serde(default = "default_composer_status_bar_shown")]
    pub context: bool,
    #[serde(default)]
    pub cost: bool,
    #[serde(default)]
    pub schedule: bool,
}

impl Default for ComposerStatusBar {
    fn default() -> Self {
        Self {
            branch: ComposerStatusBarItem::Branch.default_shown(),
            account: ComposerStatusBarItem::Account.default_shown(),
            model: ComposerStatusBarItem::Model.default_shown(),
            permissions: ComposerStatusBarItem::Permissions.default_shown(),
            context: ComposerStatusBarItem::Context.default_shown(),
            cost: ComposerStatusBarItem::Cost.default_shown(),
            schedule: ComposerStatusBarItem::Schedule.default_shown(),
        }
    }
}

impl ComposerStatusBar {
    /// Whether `item` is currently shown in the composer status bar.
    pub const fn shows(self, item: ComposerStatusBarItem) -> bool {
        match item {
            ComposerStatusBarItem::Branch => self.branch,
            ComposerStatusBarItem::Account => self.account,
            ComposerStatusBarItem::Model => self.model,
            ComposerStatusBarItem::Permissions => self.permissions,
            ComposerStatusBarItem::Context => self.context,
            ComposerStatusBarItem::Cost => self.cost,
            ComposerStatusBarItem::Schedule => self.schedule,
        }
    }

    /// Sets whether `item` is shown in the composer status bar.
    pub fn set(&mut self, item: ComposerStatusBarItem, shown: bool) {
        match item {
            ComposerStatusBarItem::Branch => self.branch = shown,
            ComposerStatusBarItem::Account => self.account = shown,
            ComposerStatusBarItem::Model => self.model = shown,
            ComposerStatusBarItem::Permissions => self.permissions = shown,
            ComposerStatusBarItem::Context => self.context = shown,
            ComposerStatusBarItem::Cost => self.cost = shown,
            ComposerStatusBarItem::Schedule => self.schedule = shown,
        }
    }
}

/// Main stays first; imported worktrees without creation evidence sort by path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeSort {
    #[default]
    Newest,
    Oldest,
    Alphabetical,
}

/// Which work the Worktrees and Candidates views list by its pull request:
/// all of it, only what already has one, or only what has none yet, the
/// work still to triage. Both views share the choice, and it outlives the
/// window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestFilter {
    #[default]
    Any,
    With,
    Without,
}

impl PullRequestFilter {
    pub const ALL: [Self; 3] = [Self::Any, Self::With, Self::Without];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "With or without a pull request",
            Self::With => "With a pull request",
            Self::Without => "Without a pull request",
        }
    }

    /// Whether work that has a pull request (`has`) is listed.
    pub const fn admits(self, has: bool) -> bool {
        match self {
            Self::Any => true,
            Self::With => has,
            Self::Without => !has,
        }
    }
}

/// How a project's checkouts appear beside its channels: the repository's
/// root checkout and its linked worktrees. Hidden draws none of them; each
/// pane open in one gets a row of its own instead.
///
/// The type's default is the visible mode checkouts show in until another is
/// chosen. The sidebar itself starts with them hidden; see
/// [`default_sidebar_worktrees`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarWorktrees {
    #[default]
    Grouped,
    Expanded,
    Hidden,
}

impl SidebarWorktrees {
    pub const ALL: [Self; 3] = [Self::Grouped, Self::Expanded, Self::Hidden];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Grouped => "Grouped",
            Self::Expanded => "Expanded",
            Self::Hidden => "Hidden",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Grouped => "grouped",
            Self::Expanded => "expanded",
            Self::Hidden => "hidden",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == key)
    }

    pub const fn shows_checkouts(self) -> bool {
        !matches!(self, Self::Hidden)
    }
}

/// Syntax colors for native editors and diffs, as chosen. `Auto` follows the
/// app theme; [`EditorSyntaxTheme::resolve`] says how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorSyntaxTheme {
    #[default]
    Auto,
    SolarizedDark,
    Mocha,
    Ocean,
    Eighties,
    // snake_case would split the acronym into `inspired_git_hub`; keep the file
    // spelling identical to `key()` and still read files written that way.
    #[serde(rename = "inspired_github", alias = "inspired_git_hub")]
    InspiredGitHub,
}

impl EditorSyntaxTheme {
    pub const ALL: &'static [Self] = &[
        Self::Auto,
        Self::SolarizedDark,
        Self::Mocha,
        Self::Ocean,
        Self::Eighties,
        Self::InspiredGitHub,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Match app",
            Self::SolarizedDark => "Solarized Dark",
            Self::Mocha => "Mocha",
            Self::Ocean => "Ocean",
            Self::Eighties => "Eighties",
            Self::InspiredGitHub => "Inspired GitHub",
        }
    }

    /// The stable identifier the settings surface round-trips. Deliberately
    /// hand-written rather than derived from the serde rename, so renaming a
    /// variant cannot silently change the value the UI parses.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::SolarizedDark => "solarized_dark",
            Self::Mocha => "mocha",
            Self::Ocean => "ocean",
            Self::Eighties => "eighties",
            Self::InspiredGitHub => "inspired_github",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|theme| theme.key() == key)
    }

    /// The palette code is drawn in under `app`. Match app takes a named app
    /// theme's own palette, and otherwise follows the appearance's light or
    /// dark tone; any other choice is drawn as chosen.
    pub fn resolve(self, app: AppTheme) -> SyntaxTheme {
        match self {
            Self::Auto if app.terminal_theme().is_some() => SyntaxTheme::App(app),
            Self::Auto => SyntaxTheme::Auto,
            Self::SolarizedDark => SyntaxTheme::SolarizedDark,
            Self::Mocha => SyntaxTheme::Mocha,
            Self::Ocean => SyntaxTheme::Ocean,
            Self::Eighties => SyntaxTheme::Eighties,
            Self::InspiredGitHub => SyntaxTheme::InspiredGitHub,
        }
    }
}

/// The palette code is drawn in: the [`EditorSyntaxTheme`] setting resolved
/// against the app theme by [`AppSettings::syntax_theme`]. Highlights are
/// cached under this value, so a change of either setting that changes the
/// palette is seen as a change of theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SyntaxTheme {
    /// A built-in palette for each tone, which the appearance picks between:
    /// Match app under System, Dark or Light.
    #[default]
    Auto,
    SolarizedDark,
    Mocha,
    Ocean,
    Eighties,
    InspiredGitHub,
    /// Generated from a named app theme's terminal palette ([`AppTheme::terminal_theme`]),
    /// in both tones. Only [`EditorSyntaxTheme::resolve`] makes one, so the
    /// theme is always named.
    App(AppTheme),
}

impl From<EditorSyntaxTheme> for SyntaxTheme {
    /// A choice as drawn under an app theme without a palette of its own.
    fn from(theme: EditorSyntaxTheme) -> Self {
        theme.resolve(AppTheme::System)
    }
}

/// A routine question the person may choose not to be asked again: its
/// action is common and what it ends can be reopened. Questions about
/// something that can't be undone are not listed, so they always ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Confirmation {
    /// Closing a chat that may still be working; its conversation stays in
    /// history.
    StopWorkingChat,
    /// Closing a terminal whose processes are still running.
    CloseActiveTerminal,
}

impl Confirmation {
    pub const ALL: [Self; 2] = [Self::StopWorkingChat, Self::CloseActiveTerminal];

    /// The question's stable name: its key under `[confirmations]`, and in
    /// widget ids. The terminal question is stored in the older top-level
    /// `confirm_terminal_close` instead, which builds before this table
    /// still read, so `close_active_terminal` never appears in the file.
    pub const fn key(self) -> &'static str {
        match self {
            Self::StopWorkingChat => "stop_working_chat",
            Self::CloseActiveTerminal => "close_active_terminal",
        }
    }
}

/// A feature still being shaped, off until the person turns it on in
/// Settings > Experimental. Each one is retired by deleting its variant: a
/// graduated feature keeps its behaviour for everyone, a dropped one loses
/// it. See docs/experiments.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Experiment {
    /// One window lists the channels of every connected computer (#5592).
    MultiDeviceWindow,
    /// A workspace of panes from any channel, side by side (#7692).
    WorkspaceView,
    /// Each project's checkouts listed in the sidebar, with the header's
    /// toggle to show or hide them.
    SidebarCheckouts,
}

impl Experiment {
    /// Every experiment this build offers, in the order Settings lists them.
    /// Settings hides its Experimental page when this is empty.
    pub const ALL: &'static [Self] = &[
        Self::MultiDeviceWindow,
        Self::WorkspaceView,
        Self::SidebarCheckouts,
    ];

    /// The experiment's stable name: its key under `[experiments]` in
    /// settings.toml. Never reuse a retired key for a different experiment.
    pub const fn key(self) -> &'static str {
        match self {
            Self::MultiDeviceWindow => "multi_device_window",
            Self::WorkspaceView => "workspace_view",
            Self::SidebarCheckouts => "sidebar_checkouts",
        }
    }

    /// What Settings calls it.
    pub const fn title(self) -> &'static str {
        match self {
            Self::MultiDeviceWindow => "Show several computers in one window",
            Self::WorkspaceView => "Workspace view",
            Self::SidebarCheckouts => "Checkouts in the sidebar",
        }
    }

    /// One sentence on what turning it on changes, in the person's terms.
    pub const fn description(self) -> &'static str {
        match self {
            Self::MultiDeviceWindow => {
                "List the channels of every connected computer in one sidebar, each marked with its computer, instead of opening a window per computer."
            }
            Self::WorkspaceView => {
                "Keep a set of panes from any channel side by side, and change them one at a time."
            }
            Self::SidebarCheckouts => {
                "List each project's checkouts in the sidebar, with a button to show or hide them."
            }
        }
    }

    /// The shortcut actions, by their names in settings.toml, that belong
    /// to it. While it is off, Settings hides them and each yields its
    /// chords to any action the person binds them to.
    pub const fn shortcut_actions(self) -> &'static [&'static str] {
        match self {
            Self::MultiDeviceWindow => &[],
            Self::SidebarCheckouts => &["toggle_checkouts"],
            Self::WorkspaceView => &[
                "toggle_workspace",
                "assign_slot_1",
                "assign_slot_2",
                "assign_slot_3",
                "assign_slot_4",
                "assign_slot_5",
                "assign_slot_6",
                "assign_slot_7",
                "assign_slot_8",
                "assign_slot_9",
            ],
        }
    }

    /// The experiment the shortcut action at `index` in
    /// `KeyboardShortcuts::actions` belongs to, if any.
    pub fn of_shortcut_action(index: usize) -> Option<Self> {
        let name = SHORTCUT_ACTIONS.get(index)?;
        Self::ALL
            .iter()
            .copied()
            .find(|experiment| experiment.shortcut_actions().contains(name))
    }

    /// Whether turning it on or off waits for cagents to restart. Prefer an
    /// experiment that applies at once; Settings says when one does not.
    pub const fn requires_restart(self) -> bool {
        match self {
            Self::MultiDeviceWindow | Self::WorkspaceView | Self::SidebarCheckouts => false,
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|experiment| experiment.key() == key)
    }
}

/// The pane opened when visiting an empty worktree or channel.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultPane {
    #[default]
    NativeChat,
    Terminal,
}

impl DefaultPane {
    pub const ALL: [Self; 2] = [Self::NativeChat, Self::Terminal];

    pub const fn label(self) -> &'static str {
        match self {
            Self::NativeChat => "Native chat",
            Self::Terminal => "Terminal",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::NativeChat => "native_chat",
            Self::Terminal => "terminal",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|pane| pane.key() == key)
    }
}

/// Settings are forward compatible, because mixed builds share one file and an
/// older one must neither refuse to start nor erase what a newer one wrote. A
/// key this build does not know is ignored, and a value it cannot read - a
/// preset a newer build added - is replaced by its default; both are logged
/// on load and written back on save (see `keep_foreign_settings`). A change
/// that an older build cannot read that way bumps `SETTINGS_SCHEMA_VERSION`,
/// and a build never saves over a newer schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
    pub schema_version: u32,
    /// Stable palette entry keys, newest first. Old settings default to empty.
    #[serde(default)]
    pub palette_recents: Vec<String>,
    pub max_hot_cards: usize,
    pub hibernation_delay_ms: u64,
    #[serde(default = "default_focus_follows_mouse")]
    pub focus_follows_mouse: bool,
    #[serde(default)]
    pub app_theme: AppTheme,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    #[serde(default = "default_terminal_line_height")]
    pub terminal_line_height: f32,
    #[serde(default = "default_terminal_scroll_speed")]
    pub terminal_scroll_speed: f32,
    #[serde(default = "default_terminal_padding")]
    pub terminal_padding: f32,
    #[serde(default = "default_terminal_scroll_size")]
    pub terminal_scroll_size: usize,
    #[serde(default)]
    pub terminal_cursor_style: TerminalCursorStyle,
    #[serde(default)]
    pub terminal_theme: crate::terminal::TerminalTheme,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_terminal_theme: Option<crate::terminal::TerminalPalette>,
    pub terminal_font_size: f32,
    /// The terminal font family, or empty for the system monospace default.
    #[serde(default)]
    pub terminal_font_family: String,
    pub sidebar_width: f32,
    pub inspector_width: f32,
    /// The width every new pane takes beside others, as a fraction of the
    /// workspace. The storage name predates native panes, which now share it.
    pub default_column_fraction: f32,
    #[serde(default = "default_terminal_scrollback_mib")]
    pub terminal_scrollback_mib: usize,
    #[serde(default)]
    pub link_open_destination: LinkOpenDestination,
    #[serde(default)]
    pub link_open_gesture: LinkOpenGesture,
    #[serde(default)]
    pub pull_request_open_target: PullRequestOpenTarget,
    /// Absolute, or resolved relative to the repository root.
    #[serde(default = "default_managed_worktree_directory")]
    pub managed_worktree_directory: String,
    /// Opt-in merged-worktree notices retain files until explicit deletion.
    /// The legacy storage key remains compatible with existing settings.
    #[serde(default)]
    pub auto_delete_merged_worktrees: bool,
    #[serde(default)]
    pub worktree_sort: WorktreeSort,
    #[serde(default = "default_sidebar_worktrees")]
    pub sidebar_worktrees: SidebarWorktrees,
    #[serde(default)]
    pub sidebar_worktree_overrides: BTreeMap<crate::model::ProjectId, SidebarWorktrees>,
    /// The visible mode [`Self::sidebar_worktrees`] last had, which showing
    /// checkouts again from the sidebar returns to. Never Hidden.
    #[serde(default)]
    pub sidebar_worktrees_when_shown: SidebarWorktrees,
    #[serde(default)]
    pub default_worktree_pane: DefaultPane,
    #[serde(default)]
    pub default_channel_pane: DefaultPane,
    #[serde(default = "default_editor_auto_save")]
    pub editor_auto_save: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_font_size: Option<f32>,
    #[serde(default = "default_confirm_terminal_close")]
    pub confirm_multiline_paste: bool,
    #[serde(default = "default_browser_search_url")]
    pub browser_search_url: String,
    #[serde(default)]
    pub editor_wrap_lines: bool,
    /// Wraps Markdown and plain-text buffers even when
    /// [`Self::editor_wrap_lines`] leaves code unwrapped: prose is written in
    /// paragraphs a line long, which a horizontal scrollbar makes unreadable.
    #[serde(default = "default_editor_wrap_prose")]
    pub editor_wrap_prose: bool,
    #[serde(default = "default_diff_hide_unchanged")]
    pub diff_hide_unchanged: bool,
    #[serde(default)]
    pub editor_syntax_theme: EditorSyntaxTheme,
    #[serde(default = "default_confirm_terminal_close")]
    pub confirm_terminal_close: bool,
    /// Whether a bare Enter in the chat composer sends the message.
    ///
    /// Sending is the default because it is what every chat surface a user
    /// arrives from does, and because the alternative made the common action
    /// the harder chord. Turning this off restores Enter as a line break and
    /// moves sending to Ctrl+Enter, which suits composing long prompts.
    #[serde(default = "default_chat_enter_sends")]
    pub chat_enter_sends: bool,
    /// The speech model dictation uses, by its catalog id; none is the
    /// recommended one.
    #[serde(default)]
    pub dictation_model: Option<String>,
    /// Whether the message is sent when dictation stops, rather than left
    /// in the composer to read over first.
    #[serde(default)]
    pub dictation_sends: bool,
    #[serde(default)]
    pub chat_expand_tool_groups: bool,
    /// Legacy preference retained for settings-file compatibility. Native chat
    /// columns now fit their pane up to the shared readable measure.
    #[serde(default = "default_native_fraction")]
    pub chat_content_fraction: f32,
    /// The most panes that share the workspace's width: Fit panes puts up to
    /// this many side by side, and the narrowest width preset is one of this
    /// many. Fewer fit where the workspace is too narrow to keep each one
    /// readable. Earlier builds kept a separate width for new native panes
    /// in `default_native_pane_fraction`; loading moves it into
    /// [`Self::default_column_fraction`], which now sizes every new pane.
    #[serde(default = "default_panes_side_by_side")]
    pub panes_side_by_side: u32,
    /// Whether the window keeps a status bar along its bottom edge, which
    /// reports each signed-in provider account's usage limits.
    /// Hiding it also stops the account probes that feed it while
    /// no Accounts pane is open.
    #[serde(default = "default_show_status_bar")]
    pub show_status_bar: bool,
    /// What account allowance labels and gauges show throughout the app.
    #[serde(default)]
    pub account_usage_display: AccountUsageDisplay,
    /// What a conversation's context figure and gauge show: the context
    /// used, or the room left before auto-compaction (or a full window).
    #[serde(default = "default_context_usage_display")]
    pub context_usage_display: AccountUsageDisplay,
    /// Which items appear in the status bar beneath a chat composer.
    #[serde(default)]
    pub composer_status_bar: ComposerStatusBar,
    /// Preview rows by provider: `window:<provider key>` or `credits`.
    /// An absent provider retains its automatic headline; an empty list
    /// deliberately shows only the provider control.
    #[serde(default)]
    pub usage_preview_rows: HashMap<String, Vec<String>>,
    /// Dirty-worktree badges in the Projects sidebar; hiding them leaves
    /// source-control data and agent activity indicators intact.
    #[serde(default = "default_show_worktree_changes_icons")]
    pub show_worktree_changes_icons: bool,
    /// Whether the inspector lists the pull requests a channel only
    /// mentioned, below those it worked on. Off, because a mention says
    /// little about what the channel did.
    #[serde(default)]
    pub show_mentioned_pull_requests: bool,
    /// What the inspector's copy control puts on the clipboard for the
    /// pull requests it copies.
    #[serde(default)]
    pub pull_request_copy_format: PullRequestCopyFormat,
    /// Whether a pane's inspector opens with it, unless the user closed
    /// that pane's. On: the inspector shows what the agent does and where.
    #[serde(default = "default_inspector_open_by_default")]
    pub inspector_open_by_default: bool,
    /// Legacy preference retained for settings-file compatibility, and read
    /// by nothing: an inspector no longer leads with an activity block that
    /// it could hide. What its agent is doing shows on the pane's tab, its
    /// Projects row and the inspector's collapsed rail.
    #[serde(default = "default_inspector_show_activity")]
    pub inspector_show_activity: bool,
    /// Whether a chat's inspector lists the pull requests and worktrees its
    /// conversation worked on.
    #[serde(default = "default_inspector_show_work")]
    pub inspector_show_work: bool,
    /// Whether a daemon upgrade relaunches an agent whose conversation cannot
    /// be resumed exactly - into its provider's resume picker, or a fresh
    /// conversation when it had none yet - rather than refusing to upgrade
    /// until it is closed. `cagents daemon prepare-upgrade` reads it
    /// from this file too; see `crate::upgrade::relaunch_agents_by_default`.
    #[serde(default = "default_relaunch_agents_on_upgrade")]
    pub relaunch_agents_on_upgrade: bool,
    /// Whether the first daemon after this computer starts resumes every
    /// stopped conversation an earlier boot ran, without waiting for a
    /// window. Off by default. The daemon reads it from this file too, and
    /// `cagents daemon boot enable --resume-sessions` sets it; see
    /// [`resume_sessions_after_reboot`].
    #[serde(default)]
    pub resume_sessions_after_reboot: bool,
    /// Whether commits that agents on this computer make credit cagents as
    /// co-author. Off by default. The daemon reads it from this file when it
    /// starts an agent; see [`crate::agent::coauthor`].
    #[serde(default)]
    pub credit_cagents_in_commits: bool,
    /// Whether windows look for a new release on their own, at startup and
    /// every few hours. A check the user asks for runs either way.
    #[serde(default = "default_check_for_updates")]
    pub check_for_updates: bool,
    /// Schedule updates for provider CLIs enrolled in this cagents instance.
    #[serde(default = "default_check_for_updates")]
    pub update_providers_automatically: bool,
    /// Upper bound on published executables in a managed provider install.
    #[serde(default = "default_provider_cli_storage_limit_mib")]
    pub provider_cli_storage_limit_mib: u32,
    /// Days without activity after which a Work board card is stale. The
    /// daemon reads it from this file too; see `crate::work::stale_after_days`.
    #[serde(default = "default_work_stale_after_days")]
    pub work_stale_after_days: u16,
    /// Whether the Worktrees and Candidates views list work by whether it
    /// has a pull request.
    #[serde(default)]
    pub work_pull_request_filter: PullRequestFilter,
    /// Whether the window offers candidates, the work agents file for review
    /// with `cagents candidates create`: the Work pane's Candidates view, the
    /// header's button, the links to them and their shortcut. While off, the
    /// window neither shows nor reads them, and their shortcut yields its
    /// chords; see [`Self::set_candidates_enabled`]. On by default.
    #[serde(default = "default_candidates_enabled")]
    pub candidates_enabled: bool,
    /// The revision of the built-in shortcut defaults `keyboard_shortcuts`
    /// has been brought up to; see [`SHORTCUT_DEFAULTS_REVISION`]. A file
    /// without it is read as revision 1, and loading records the revision it
    /// was upgraded to, so a chord chosen afterwards is never taken for an
    /// old default again. A newer build's revision is kept as it is.
    #[serde(default = "default_shortcut_defaults_revision")]
    pub shortcut_defaults_revision: u32,
    /// The revision of the built-in preference defaults this file has been
    /// brought up to; see [`PREFERENCE_DEFAULTS_REVISION`]. Like
    /// `shortcut_defaults_revision`, it lets a changed default reach a file
    /// that wrote the old one out without a choice behind it, and keeps a
    /// value chosen afterwards.
    #[serde(default = "default_preference_defaults_revision")]
    pub preference_defaults_revision: u32,
    /// Seconds to keep a language server warm after its last document closes.
    #[serde(default = "default_lsp_idle_timeout")]
    pub lsp_idle_timeout_seconds: u64,
    /// Maximum admitted servers; active documents are never evicted.
    #[serde(default = "default_lsp_max_sessions")]
    pub lsp_max_sessions: usize,
    #[serde(default)]
    pub editor_replace_preserve_case: bool,
    /// External language servers, in declaration order. The first server whose
    /// language claims a file extension handles that file. An empty list
    /// disables LSP entirely.
    ///
    /// Declared after every scalar because it serialises as an array of
    /// tables, and TOML admits no scalar key after the first table. Declared
    /// before `keyboard_shortcuts` because an empty list serialises as the
    /// value `language_servers = []`, which after a `[keyboard_shortcuts]`
    /// header would read as a key inside that table.
    #[serde(default = "default_language_servers")]
    pub language_servers: Vec<LanguageServerSettings>,
    #[serde(default)]
    pub editor_find_options: EditorFindOptions,
    #[serde(default, deserialize_with = "deserialize_keyboard_shortcuts")]
    pub keyboard_shortcuts: KeyboardShortcuts,
    #[serde(default)]
    pub notifications: crate::notifications::Preferences,
    /// Routine questions the person chose not to be asked again, by
    /// [`Confirmation::key`]; an absent key asks. Read through
    /// [`AppSettings::asks`]. A table rather than a list, so windows that
    /// each skip a different question merge by key instead of the last save
    /// replacing the others, and a newer build's keys survive an older one.
    /// Always written, even empty, so turning the last question back on
    /// removes only its own key from what another window saved.
    #[serde(default)]
    pub confirmations: BTreeMap<String, bool>,
    /// Providers turned off, by [`Provider::executable`] key: the app neither
    /// offers nor checks one that is `false`; an absent provider is on. Read
    /// through [`AppSettings::uses_provider`]. A table, like
    /// `confirmations`, so windows that each turn off a different provider
    /// merge by key, and a newer build's providers survive an older one.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default)]
    pub providers: BTreeMap<String, bool>,
    /// Experiments turned on, by [`Experiment::key`]; an absent experiment
    /// is off. Read through [`AppSettings::experiment`]. A table, like
    /// `confirmations`, so windows that each turn on a different experiment
    /// merge by key, and an experiment a newer build offers, or an older one
    /// retired, survives this build's saves untouched.
    #[serde(default)]
    pub experiments: BTreeMap<String, bool>,
    /// The permission mode each provider's new agents start in, by
    /// [`Provider::executable`] key: the one last chosen in a conversation of
    /// it, or the one chosen for new agents, as [`NewAgents::start_with`]
    /// says. Read through [`AppSettings::chat_permission_mode`]. A table, like
    /// `providers`, so windows that each choose for a different provider
    /// merge by key, and a newer build's providers survive an older one.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default)]
    pub chat_permission_modes: BTreeMap<String, String>,
    /// The model and effort each provider's new agents start with, by
    /// executable name, chosen as for `chat_permission_modes`. Windows merge
    /// this table by provider, with each model and its effort saved together.
    #[serde(default)]
    pub chat_model_preferences: BTreeMap<String, ChatModelPreference>,
    /// Which harness new agents start on, and whether a choice made in a
    /// conversation changes what they start with.
    #[serde(default)]
    pub new_agents: NewAgents,
}

/// What new agents start with, beyond each provider's own model, effort and
/// permission mode ([`AppSettings::chat_model_preferences`] and
/// [`AppSettings::chat_permission_modes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAgents {
    #[serde(default)]
    pub start_with: StartWith,
    /// The harness new agents start on, by [`Provider::executable`] key: the
    /// one last chosen, or the one chosen for them. A key this build doesn't
    /// know reads as none and is kept on save.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Whether new agents start with what was last chosen in a conversation, or
/// with what Settings chose for them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartWith {
    /// A choice made in any conversation becomes what new ones start with
    /// (#6600).
    #[default]
    LastUsed,
    /// Only Settings, or a conversation's "Make default", changes what new
    /// agents start with.
    Fixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatModelPreference {
    model: String,
    #[serde(default)]
    reasoning: Option<String>,
}

impl ChatModelPreference {
    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn reasoning(&self) -> Option<&str> {
        self.reasoning.as_deref()
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            notifications: crate::notifications::Preferences::default(),
            confirmations: BTreeMap::new(),
            providers: BTreeMap::new(),
            experiments: BTreeMap::new(),
            chat_permission_modes: BTreeMap::new(),
            chat_model_preferences: BTreeMap::new(),
            new_agents: NewAgents::default(),
            schema_version: SETTINGS_SCHEMA_VERSION,
            palette_recents: Vec::new(),
            max_hot_cards: 6,
            hibernation_delay_ms: 30_000,
            focus_follows_mouse: default_focus_follows_mouse(),
            app_theme: AppTheme::default(),
            terminal_scroll_speed: default_terminal_scroll_speed(),
            ui_scale: default_ui_scale(),
            terminal_line_height: default_terminal_line_height(),
            terminal_padding: default_terminal_padding(),
            terminal_scroll_size: default_terminal_scroll_size(),
            terminal_cursor_style: TerminalCursorStyle::default(),
            terminal_theme: crate::terminal::TerminalTheme::default(),
            custom_terminal_theme: None,
            terminal_font_size: 14.0,
            terminal_font_family: String::new(),
            sidebar_width: layout_metrics::NAVIGATION_DEFAULT_WIDTH,
            inspector_width: layout_metrics::INSPECTOR_DEFAULT_WIDTH,
            default_column_fraction: DEFAULT_PANE_FRACTION,
            terminal_scrollback_mib: default_terminal_scrollback_mib(),
            link_open_destination: LinkOpenDestination::default(),
            link_open_gesture: LinkOpenGesture::default(),
            pull_request_open_target: PullRequestOpenTarget::default(),
            managed_worktree_directory: default_managed_worktree_directory(),
            auto_delete_merged_worktrees: false,
            worktree_sort: WorktreeSort::default(),
            sidebar_worktrees: default_sidebar_worktrees(),
            sidebar_worktree_overrides: BTreeMap::new(),
            sidebar_worktrees_when_shown: SidebarWorktrees::default(),
            default_worktree_pane: DefaultPane::default(),
            default_channel_pane: DefaultPane::default(),
            editor_auto_save: default_editor_auto_save(),
            editor_font_family: None,
            editor_font_size: None,
            confirm_multiline_paste: true,
            browser_search_url: default_browser_search_url(),
            editor_wrap_lines: false,
            editor_wrap_prose: default_editor_wrap_prose(),
            diff_hide_unchanged: default_diff_hide_unchanged(),
            editor_syntax_theme: EditorSyntaxTheme::default(),
            confirm_terminal_close: default_confirm_terminal_close(),
            chat_enter_sends: default_chat_enter_sends(),
            dictation_model: None,
            dictation_sends: false,
            chat_expand_tool_groups: false,
            chat_content_fraction: default_native_fraction(),
            panes_side_by_side: default_panes_side_by_side(),
            show_status_bar: default_show_status_bar(),
            account_usage_display: AccountUsageDisplay::default(),
            context_usage_display: default_context_usage_display(),
            composer_status_bar: ComposerStatusBar::default(),
            usage_preview_rows: HashMap::new(),
            show_worktree_changes_icons: default_show_worktree_changes_icons(),
            show_mentioned_pull_requests: false,
            pull_request_copy_format: PullRequestCopyFormat::default(),
            inspector_open_by_default: default_inspector_open_by_default(),
            inspector_show_activity: default_inspector_show_activity(),
            inspector_show_work: default_inspector_show_work(),
            relaunch_agents_on_upgrade: default_relaunch_agents_on_upgrade(),
            resume_sessions_after_reboot: false,
            credit_cagents_in_commits: false,
            check_for_updates: default_check_for_updates(),
            update_providers_automatically: default_check_for_updates(),
            provider_cli_storage_limit_mib: default_provider_cli_storage_limit_mib(),
            work_stale_after_days: default_work_stale_after_days(),
            work_pull_request_filter: PullRequestFilter::Any,
            candidates_enabled: default_candidates_enabled(),
            shortcut_defaults_revision: SHORTCUT_DEFAULTS_REVISION,
            preference_defaults_revision: PREFERENCE_DEFAULTS_REVISION,
            lsp_idle_timeout_seconds: default_lsp_idle_timeout(),
            lsp_max_sessions: default_lsp_max_sessions(),
            editor_find_options: EditorFindOptions::default(),
            editor_replace_preserve_case: false,
            language_servers: default_language_servers(),
            keyboard_shortcuts: KeyboardShortcuts::default(),
        }
    }
}

fn default_lsp_idle_timeout() -> u64 {
    600
}
fn default_lsp_max_sessions() -> usize {
    8
}

/// Persisted matching preferences shared by editor find surfaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorFindOptions {
    pub case_sensitive: bool,
    pub regex: bool,
    pub whole_word: bool,
}

/// One language a server handles, and the file extensions that select it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageServerLanguage {
    /// LSP `languageId` sent in `textDocument/didOpen`.
    pub language_id: String,
    /// Lowercase file extensions without a leading dot.
    pub extensions: Vec<String>,
}

/// One external language server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageServerSettings {
    /// Stable unique identifier, also used as the session key prefix.
    pub id: String,
    pub languages: Vec<LanguageServerLanguage>,
    /// argv; never a shell command line. `command[0]` is the executable.
    pub command: Vec<String>,
    /// Relative marker names that identify a project root.
    #[serde(default)]
    pub root_markers: Vec<String>,
    /// Sent in initialize before the server begins loading its workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialization_options: Option<serde_json::Value>,
}

/// The plain name of a built-in server, for a sentence such as "TypeScript
/// language server isn't installed". rust-analyzer, gopls and clangd are
/// those programs' own names; a server the settings add is called by its id.
pub fn language_server_name(id: &str) -> &str {
    match id {
        "pyright" => "Pyright",
        "typescript-language-server" => "TypeScript language server",
        "lua-language-server" => "Lua language server",
        "bash-language-server" => "Bash language server",
        other => other,
    }
}

/// The built-in language-server list. A `language_servers` key in the settings
/// file replaces this list wholesale rather than merging with it. Give a new
/// entry a plain name in [`language_server_name`] when its id isn't one.
pub fn default_language_servers() -> Vec<LanguageServerSettings> {
    fn server(
        id: &str,
        command: &[&str],
        languages: &[(&str, &[&str])],
        root_markers: &[&str],
    ) -> LanguageServerSettings {
        LanguageServerSettings {
            initialization_options: None,
            id: id.to_owned(),
            languages: languages
                .iter()
                .map(|(language_id, extensions)| LanguageServerLanguage {
                    language_id: (*language_id).to_owned(),
                    extensions: extensions.iter().map(|value| (*value).to_owned()).collect(),
                })
                .collect(),
            command: command.iter().map(|value| (*value).to_owned()).collect(),
            root_markers: root_markers
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
        }
    }

    vec![
        server(
            "rust-analyzer",
            &["rust-analyzer"],
            &[("rust", &["rs"])],
            &["Cargo.toml", "rust-project.json", ".git"],
        ),
        server(
            "pyright",
            &["pyright-langserver", "--stdio"],
            &[("python", &["py"])],
            &[
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
                "requirements.txt",
                ".git",
            ],
        ),
        server(
            "typescript-language-server",
            &["typescript-language-server", "--stdio"],
            &[
                ("javascript", &["js", "mjs", "cjs"]),
                ("javascriptreact", &["jsx"]),
                ("typescript", &["ts", "mts", "cts"]),
                ("typescriptreact", &["tsx"]),
            ],
            &["tsconfig.json", "jsconfig.json", "package.json", ".git"],
        ),
        server(
            "gopls",
            &["gopls"],
            &[("go", &["go"])],
            &["go.work", "go.mod", ".git"],
        ),
        server(
            "clangd",
            &["clangd"],
            &[
                ("c", &["c", "h"]),
                ("cpp", &["cc", "cpp", "cxx", "hh", "hpp", "hxx"]),
            ],
            &["compile_commands.json", "compile_flags.txt", ".git"],
        ),
        server(
            "lua-language-server",
            &["lua-language-server"],
            &[("lua", &["lua"])],
            &[".luarc.json", ".luarc.jsonc", ".git"],
        ),
        server(
            "bash-language-server",
            &["bash-language-server", "start"],
            &[("shellscript", &["sh", "bash"])],
            &[".git"],
        ),
    ]
}

#[derive(Debug, Deserialize)]
struct SettingsHeader {
    schema_version: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V1TomlSettings {
    schema_version: u32,
    max_hot_cards: usize,
    hibernation_delay_ms: u64,
    terminal_font_size: f32,
    #[serde(default)]
    terminal_font_family: String,
    sidebar_width: f32,
    default_column_fraction: f32,
}

/// The complete version-2 shape. Keeping the previous schema explicit makes
/// the inspector-width addition a real versioned migration instead of
/// silently changing the meaning of an existing schema number.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct V2TomlSettings {
    schema_version: u32,
    max_hot_cards: usize,
    hibernation_delay_ms: u64,
    terminal_font_size: f32,
    #[serde(default)]
    terminal_font_family: String,
    sidebar_width: f32,
    default_column_fraction: f32,
    #[serde(default = "default_legacy_terminal_scrollback_lines")]
    terminal_scrollback_lines: usize,
    #[serde(default)]
    link_open_destination: LinkOpenDestination,
    #[serde(default)]
    link_open_gesture: LinkOpenGesture,
    #[serde(default, deserialize_with = "deserialize_v2_keyboard_shortcuts")]
    keyboard_shortcuts: KeyboardShortcuts,
}

/// The revision of the built-in shortcut defaults this build writes.
///
/// A file records the revision its shortcut table was last upgraded to as
/// `shortcut_defaults_revision`; one without it predates the first change of
/// defaults and is at revision 1. Loading a file at an older revision moves
/// every action still bound to that revision's default onto this build's.
pub const SHORTCUT_DEFAULTS_REVISION: u32 = 10;

/// The first revision, and the one a file without a recorded revision is at.
const FIRST_SHORTCUT_DEFAULTS_REVISION: u32 = 1;

/// The revision of the built-in preference defaults this build writes.
///
/// Every save used to write each preference out, so a file holding an old
/// default cannot say whether anyone chose it. A file records the revision
/// its preferences were last brought up to as `preference_defaults_revision`;
/// one without it is at revision 1. Loading a file at an older revision
/// replaces each preference still holding a default that a later revision
/// changed with this build's default.
///
/// Revision 2 turned on `focus_follows_mouse`; revision 3 hid the sidebar's
/// checkouts by default; revision 4 showed context usage as the share used.
pub const PREFERENCE_DEFAULTS_REVISION: u32 = 4;

/// The revision a file without `preference_defaults_revision` is at.
const FIRST_PREFERENCE_DEFAULTS_REVISION: u32 = 1;

/// A preference default that a later revision changed: the key, the first
/// revision with the new default, and the default it replaced.
const RETIRED_PREFERENCE_DEFAULTS: &[(&str, u32, RetiredPreference)] = &[
    ("focus_follows_mouse", 2, RetiredPreference::Bool(false)),
    (
        "sidebar_worktrees",
        3,
        RetiredPreference::String(SidebarWorktrees::Grouped.key()),
    ),
    (
        "context_usage_display",
        4,
        RetiredPreference::String(AccountUsageDisplay::Left.key()),
    ),
];

/// A retired default, as the file wrote it.
#[derive(Clone, Copy)]
enum RetiredPreference {
    Bool(bool),
    String(&'static str),
}

impl RetiredPreference {
    fn written_as(self, value: &toml::Value) -> bool {
        match (self, value) {
            (Self::Bool(retired), toml::Value::Boolean(value)) => retired == *value,
            (Self::String(retired), toml::Value::String(value)) => retired == value,
            _ => false,
        }
    }
}

/// A built-in default that a later revision replaced.
struct RetiredShortcutDefault {
    /// The serialized action name.
    action: &'static str,
    /// The first revision whose default is no longer `chords`.
    retired_in: u32,
    chords: &'static [&'static str],
}

/// Every default a revision replaced, oldest revision first.
///
/// Revision 2 moved the workspace chords off keys a shell already uses:
/// `Ctrl+W` deleted a word in readline and fish but closed the pane, and
/// `Ctrl+T` and the `Alt` letters and arrows are readline, fish, vim, and
/// agent CLI keys. `search_projects` kept `Ctrl+F`; a focused terminal now
/// receives it instead.
/// Revision 3 adds the conventional new-tab chord to native threads.
/// Revision 4 restores `Ctrl+W` to close a pane and `Alt+R` to cycle its width.
/// Revision 5 separates project search from find in the focused pane.
/// Revision 6 drops Shift from the chat model and permission pickers: their
/// chords act only in a chat pane, so they never reach a shell, and neither
/// `Ctrl+M` nor `Ctrl+O` edits the message.
/// Revision 7 puts pane navigation under the left hand, on `Alt+Q` and
/// `Alt+R` beside `Ctrl+PageUp`/`Ctrl+PageDown`, and moves width cycling to
/// `Alt+Shift+R`.
/// Revision 8 drops Shift where it kept a chord apart from nothing: width
/// cycling and the inspector join the workspace's `Alt` letters on `Alt+W`
/// and `Alt+I`, and the account picker joins `Ctrl+M` and `Ctrl+O` on
/// `Ctrl+U`. Creating a terminal, clone or channel keeps `Ctrl+Shift`, as a
/// family beside `Ctrl+T` for a thread.
/// Revision 9 moves the account picker to `Ctrl+A`, which the workspace
/// leaves to a focused text field or editor first.
/// Revision 10 moves the account picker to `Ctrl+E`, returning `Ctrl+A` to
/// Select All everywhere.
const LINUX_RETIRED_SHORTCUT_DEFAULTS: &[RetiredShortcutDefault] = &[
    RetiredShortcutDefault {
        action: "new_terminal",
        retired_in: 2,
        chords: &["Ctrl+T"],
    },
    RetiredShortcutDefault {
        action: "new_channel",
        retired_in: 2,
        chords: &["Alt+G"],
    },
    RetiredShortcutDefault {
        action: "clone_pane",
        retired_in: 2,
        chords: &["Alt+E"],
    },
    RetiredShortcutDefault {
        action: "close_focused_column",
        retired_in: 2,
        chords: &["Ctrl+W"],
    },
    RetiredShortcutDefault {
        action: "previous_column",
        retired_in: 2,
        chords: &["Alt+Q", "Alt+Left"],
    },
    RetiredShortcutDefault {
        action: "next_column",
        retired_in: 2,
        chords: &["Alt+W", "Alt+Right"],
    },
    RetiredShortcutDefault {
        action: "cycle_pane_width",
        retired_in: 2,
        chords: &["Alt+R"],
    },
    RetiredShortcutDefault {
        action: "new_native_thread",
        retired_in: 3,
        chords: &["Ctrl+Shift+N"],
    },
    RetiredShortcutDefault {
        action: "close_focused_column",
        retired_in: 4,
        chords: &["Ctrl+Shift+W"],
    },
    RetiredShortcutDefault {
        action: "cycle_pane_width",
        retired_in: 4,
        chords: &["Ctrl+Shift+R"],
    },
    RetiredShortcutDefault {
        action: "search_projects",
        retired_in: 5,
        chords: &["Ctrl+F"],
    },
    RetiredShortcutDefault {
        action: "chat_permissions",
        retired_in: 6,
        chords: &["Ctrl+Shift+O"],
    },
    RetiredShortcutDefault {
        action: "chat_model",
        retired_in: 6,
        chords: &["Ctrl+Shift+M"],
    },
    RetiredShortcutDefault {
        action: "previous_column",
        retired_in: 7,
        chords: &["Ctrl+PageUp"],
    },
    RetiredShortcutDefault {
        action: "next_column",
        retired_in: 7,
        chords: &["Ctrl+PageDown"],
    },
    RetiredShortcutDefault {
        action: "cycle_pane_width",
        retired_in: 7,
        chords: &["Alt+R"],
    },
    RetiredShortcutDefault {
        action: "cycle_pane_width",
        retired_in: 8,
        chords: &["Alt+Shift+R"],
    },
    RetiredShortcutDefault {
        action: "chat_account",
        retired_in: 8,
        chords: &["Ctrl+Shift+A"],
    },
    RetiredShortcutDefault {
        action: "toggle_inspector",
        retired_in: 8,
        chords: &["Ctrl+Shift+I"],
    },
    RetiredShortcutDefault {
        action: "chat_account",
        retired_in: 9,
        chords: &["Ctrl+U"],
    },
    RetiredShortcutDefault {
        action: "chat_account",
        retired_in: 10,
        chords: &["Ctrl+A"],
    },
];

/// macOS's table first shipped with revision 6, so no file holds an earlier
/// macOS default to move off. A revision that changes it records the chords it
/// replaces here, as Linux's history does.
///
/// Revision 9 moves the account picker to `Cmd+A`, and revision 10 to
/// `Cmd+E`, as on Linux.
const MACOS_RETIRED_SHORTCUT_DEFAULTS: &[RetiredShortcutDefault] = &[
    RetiredShortcutDefault {
        action: "chat_account",
        retired_in: 9,
        chords: &["Cmd+Shift+A"],
    },
    RetiredShortcutDefault {
        action: "chat_account",
        retired_in: 10,
        chords: &["Cmd+A"],
    },
];

/// Every default a revision replaced on this platform, oldest revision first.
const RETIRED_SHORTCUT_DEFAULTS: &[RetiredShortcutDefault] = match ShortcutPlatform::CURRENT {
    ShortcutPlatform::Linux => LINUX_RETIRED_SHORTCUT_DEFAULTS,
    ShortcutPlatform::MacOs => MACOS_RETIRED_SHORTCUT_DEFAULTS,
};

/// Column navigation's defaults while each action took a single chord, before
/// the arrow chords joined them. Only a version-2 file can hold these, and
/// only Linux ever wrote one.
const SINGLE_CHORD_DEFAULTS: &[(&str, &[&str])] = match ShortcutPlatform::CURRENT {
    ShortcutPlatform::Linux => &[("previous_column", &["Alt+Q"]), ("next_column", &["Alt+W"])],
    ShortcutPlatform::MacOs => &[],
};

/// The default `action` had at `revision`, when a later revision replaced it.
fn retired_default(action: &str, revision: u32) -> Option<&'static [&'static str]> {
    RETIRED_SHORTCUT_DEFAULTS
        .iter()
        .find(|retired| retired.action == action && retired.retired_in > revision)
        .map(|retired| retired.chords)
}

/// This build's default chords for the serialized `action`.
fn default_chords(action: &str) -> Vec<String> {
    let defaults = KeyboardShortcuts::default();
    SHORTCUT_ACTIONS
        .iter()
        .position(|name| *name == action)
        .map(|index| defaults.actions()[index].clone())
        .unwrap_or_default()
}

/// The chords of a shortcut table entry, parsed; `None` when the entry is not
/// a list of chords this build reads.
fn parsed_chords(value: &toml::Value) -> Option<Vec<ShortcutBinding>> {
    value
        .as_array()?
        .iter()
        .map(|chord| parse_shortcut(chord.as_str()?).ok())
        .collect()
}

/// Every chord the table binds, other than those of the `excluded` actions.
fn bound_chords(shortcuts: &toml::Table, excluded: &[&str]) -> Vec<ShortcutBinding> {
    shortcuts
        .iter()
        .filter(|(action, _)| !excluded.contains(&action.as_str()))
        .filter_map(|(_, chords)| chords.as_array())
        .flatten()
        .filter_map(toml::Value::as_str)
        .filter_map(|chord| parse_shortcut(chord).ok())
        .collect()
}

/// Of `chords`, those that are not in `bound`.
fn free_defaults(chords: Vec<String>, bound: &[ShortcutBinding]) -> Vec<String> {
    chords
        .into_iter()
        .filter(|chord| parse_shortcut(chord).is_ok_and(|binding| !bound.contains(&binding)))
        .collect()
}

/// Moves every action a table at `revision` still binds to that revision's
/// default onto this build's default.
///
/// Only an action whose chords are exactly the old default, or one of the
/// `also_retired` chord sets the caller knows its table held by default,
/// moves, compared as parsed chords in any order; one a user changed,
/// extended, or emptied stays as it is. A new chord another action already
/// binds is not taken from it; an action whose new chords are all taken keeps
/// what it had, which may in turn keep another action from a chord it would
/// have moved to.
///
/// An action the table lacks was on its default too, and the user chose the
/// table's chords around it, so it takes part as if it held its old default:
/// it moves where its new chords are free and keeps the old ones where they
/// are not, rather than ending up unbound. It is not implied onto a chord the
/// table gives another action, and one whose old chords the table gives away
/// entirely, like one the build that wrote the table may not have had, is
/// left to `preserve_existing_shortcut`.
fn adopt_shortcut_defaults(
    shortcuts: &mut toml::Table,
    revision: u32,
    also_retired: &[(&str, &[&str])],
) {
    let parse = |chords: &[&str]| -> Vec<ShortcutBinding> {
        chords
            .iter()
            .map(|chord| parse_shortcut(chord).expect("retired defaults parse"))
            .collect()
    };
    let same = |left: &[ShortcutBinding], right: &[ShortcutBinding]| {
        left.len() == right.len()
            && left.iter().all(|chord| right.contains(chord))
            && right.iter().all(|chord| left.contains(chord))
    };
    let listed = bound_chords(shortcuts, &[]);
    let mut implied = Vec::new();
    for action in SHORTCUT_ACTIONS {
        if !shortcuts.contains_key(action)
            && every_table_had(action, revision)
            && let Some(retired) = retired_default(action, revision)
        {
            // A chord the table gives another action was the user's choice
            // over this default, so it is not implied back.
            let free = free_defaults(
                retired.iter().map(|chord| (*chord).to_owned()).collect(),
                &listed,
            );
            if !free.is_empty() {
                shortcuts.insert(action.into(), free.into());
                implied.push(action);
            }
        }
    }
    let mut moving: Vec<&str> = SHORTCUT_ACTIONS
        .into_iter()
        .filter(|action| {
            if implied.contains(action) {
                return true;
            }
            let Some(chords) = shortcuts.get(*action).and_then(parsed_chords) else {
                return false;
            };
            retired_default(action, revision)
                .into_iter()
                .chain(
                    also_retired
                        .iter()
                        .filter(|(name, _)| name == action)
                        .map(|(_, retired)| *retired),
                )
                .any(|retired| same(&chords, &parse(retired)))
        })
        .collect();
    let adopted = loop {
        let bound = bound_chords(shortcuts, &moving);
        let (adopted, stuck): (Vec<_>, Vec<_>) = moving
            .iter()
            .map(|action| (*action, free_defaults(default_chords(action), &bound)))
            .partition(|(_, chords)| !chords.is_empty());
        if stuck.is_empty() {
            break adopted;
        }
        moving.retain(|action| !stuck.iter().any(|(stuck, _)| stuck == action));
    };
    for (action, chords) in adopted {
        if implied.contains(&action) && chords == default_chords(action) {
            // Absent, it reads as that default anyway; the file stays as
            // sparse as it was.
            shortcuts.remove(action);
        } else {
            shortcuts.insert(action.into(), chords.into());
        }
    }
}

/// Gives an action a table lacks, one introduced after the table was written,
/// the default chords no other action in it binds. One whose defaults are all
/// taken stays unbound rather than steal a user's chord or invalidate the
/// table; an empty list says so, and is written, so that it still holds once
/// the chord is free.
fn preserve_existing_shortcut(shortcuts: &mut toml::Table, action: &str) {
    if shortcuts.contains_key(action) {
        return;
    }
    let defaults = default_chords(action);
    let free = free_defaults(defaults.clone(), &bound_chords(shortcuts, &[]));
    if free != defaults {
        shortcuts.insert(action.into(), free.into());
    }
}

/// The actions added after the shortcut table was introduced, each of which
/// an older table may lack.
const INTRODUCED_SHORTCUT_ACTIONS: [&str; 52] = [
    "find_in_pane",
    "toggle_projects",
    "rename_pane",
    "command_palette",
    "new_native_thread",
    "chat_permissions",
    "chat_model",
    "chat_account",
    "toggle_inspector",
    "open_settings",
    "move_pane_left",
    "move_pane_right",
    "reopen_pane",
    "focus_pane_1",
    "focus_pane_2",
    "focus_pane_3",
    "focus_pane_4",
    "focus_pane_5",
    "focus_pane_6",
    "focus_pane_7",
    "focus_pane_8",
    "focus_pane_9",
    "cycle_pane_width",
    "new_channel",
    "clone_pane",
    "previous_workspace",
    "next_workspace",
    "review_toggle_viewed",
    "review_next_file",
    "review_previous_file",
    "review_next_unviewed",
    "review_next_change",
    "review_previous_change",
    "open_worktrees",
    "dictate",
    "filter_attention",
    "open_project",
    "toggle_checkouts",
    "run_command",
    "fit_panes",
    "toggle_all_inspectors",
    "toggle_workspace",
    "assign_slot_1",
    "assign_slot_2",
    "assign_slot_3",
    "assign_slot_4",
    "assign_slot_5",
    "assign_slot_6",
    "assign_slot_7",
    "assign_slot_8",
    "assign_slot_9",
    "open_candidates",
];

/// Introduced actions that every build writing a table at the paired
/// revision or later had: the revision after the one their builds started at.
/// A table there that lacks one left it on that revision's default.
const SHORTCUT_ACTIONS_IN_EVERY_TABLE_FROM: &[(&str, u32)] = &[
    ("cycle_pane_width", 2),
    ("clone_pane", 2),
    ("new_channel", 2),
    ("new_native_thread", 3),
    ("toggle_inspector", 3),
    ("chat_permissions", 5),
    ("chat_model", 5),
    ("chat_account", 5),
];

/// Whether every build that wrote a table at `revision` had `action`, so one
/// the table lacks was on its default rather than unknown to it.
fn every_table_had(action: &str, revision: u32) -> bool {
    !INTRODUCED_SHORTCUT_ACTIONS.contains(&action)
        || SHORTCUT_ACTIONS_IN_EVERY_TABLE_FROM
            .iter()
            .any(|(name, from)| *name == action && revision >= *from)
}

fn preserve_introduced_shortcuts(shortcuts: &mut toml::Table) {
    for action in INTRODUCED_SHORTCUT_ACTIONS {
        preserve_existing_shortcut(shortcuts, action);
    }
}

/// Accepts the pre-rename spelling of the channel-creation shortcut.
///
/// The action was stored as `new_thread` before the project-level container
/// became a channel, so an existing table would otherwise lose its binding
/// rather than migrate. The legacy key is moved rather than copied because
/// leaving it behind would let two spellings of one action disagree; a table
/// already carrying the new spelling keeps it and discards the stale one.
fn adopt_legacy_channel_shortcut(shortcuts: &mut toml::Table) {
    if let Some(legacy) = shortcuts.remove("new_thread")
        && !shortcuts.contains_key("new_channel")
    {
        shortcuts.insert("new_channel".into(), legacy);
    }
}

/// Decodes a current-schema shortcut table, which `normalize_current` has
/// already brought up to this build's defaults revision.
fn deserialize_keyboard_shortcuts<'de, D>(deserializer: D) -> Result<KeyboardShortcuts, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut shortcuts = toml::Table::deserialize(deserializer)?;
    adopt_legacy_channel_shortcut(&mut shortcuts);
    preserve_introduced_shortcuts(&mut shortcuts);
    toml::Value::Table(shortcuts)
        .try_into()
        .map_err(serde::de::Error::custom)
}

fn deserialize_v2_keyboard_shortcuts<'de, D>(deserializer: D) -> Result<KeyboardShortcuts, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut shortcuts = toml::Table::deserialize(deserializer)?;
    adopt_legacy_channel_shortcut(&mut shortcuts);
    let scalar: Vec<String> = shortcuts
        .iter()
        .filter(|(_, binding)| binding.is_str())
        .map(|(action, _)| action.clone())
        .collect();
    for (_, binding) in &mut shortcuts {
        if let toml::Value::String(chord) = binding {
            *binding = toml::Value::Array(vec![toml::Value::String(std::mem::take(chord))]);
        }
    }
    // A version-2 file predates every change of defaults. One that spells a
    // shortcut as a single string predates chord lists as well, when column
    // navigation had no arrow chord beside its letter; a list with the letter
    // alone was chosen, since lists shipped with both.
    adopt_shortcut_defaults(
        &mut shortcuts,
        FIRST_SHORTCUT_DEFAULTS_REVISION,
        &SINGLE_CHORD_DEFAULTS
            .iter()
            .copied()
            .filter(|(action, _)| scalar.iter().any(|name| name == action))
            .collect::<Vec<_>>(),
    );
    preserve_introduced_shortcuts(&mut shortcuts);
    toml::Value::Table(shortcuts)
        .try_into()
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LegacySettings {
    schema_version: u32,
    max_hot_cards: usize,
    hibernation_delay_ms: u64,
    terminal_font_size: f32,
    terminal_font_family: String,
    sidebar_width: f32,
    default_column_fraction: f32,
}

impl Default for LegacySettings {
    fn default() -> Self {
        let defaults = AppSettings::default();
        Self {
            schema_version: LEGACY_SETTINGS_SCHEMA_VERSION,
            max_hot_cards: defaults.max_hot_cards,
            hibernation_delay_ms: defaults.hibernation_delay_ms,
            terminal_font_size: defaults.terminal_font_size,
            terminal_font_family: defaults.terminal_font_family,
            sidebar_width: defaults.sidebar_width,
            default_column_fraction: defaults.default_column_fraction,
        }
    }
}

impl From<LegacySettings> for AppSettings {
    fn from(legacy: LegacySettings) -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            max_hot_cards: legacy.max_hot_cards,
            hibernation_delay_ms: legacy.hibernation_delay_ms,
            terminal_font_size: legacy.terminal_font_size,
            terminal_font_family: legacy.terminal_font_family,
            sidebar_width: normalize_legacy_sidebar_width(legacy.sidebar_width),
            default_column_fraction: legacy.default_column_fraction,
            ..Self::default()
        }
    }
}

impl From<V1TomlSettings> for AppSettings {
    fn from(legacy: V1TomlSettings) -> Self {
        debug_assert_eq!(legacy.schema_version, LEGACY_SETTINGS_SCHEMA_VERSION);
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            max_hot_cards: legacy.max_hot_cards,
            hibernation_delay_ms: legacy.hibernation_delay_ms,
            terminal_font_size: legacy.terminal_font_size,
            terminal_font_family: legacy.terminal_font_family,
            sidebar_width: normalize_legacy_sidebar_width(legacy.sidebar_width),
            default_column_fraction: legacy.default_column_fraction,
            ..Self::default()
        }
    }
}

impl From<V2TomlSettings> for AppSettings {
    fn from(previous: V2TomlSettings) -> Self {
        debug_assert_eq!(previous.schema_version, PREVIOUS_SETTINGS_SCHEMA_VERSION);
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            max_hot_cards: previous.max_hot_cards,
            hibernation_delay_ms: previous.hibernation_delay_ms,
            terminal_font_size: previous.terminal_font_size,
            terminal_font_family: previous.terminal_font_family,
            sidebar_width: previous.sidebar_width,
            inspector_width: layout_metrics::INSPECTOR_DEFAULT_WIDTH,
            default_column_fraction: previous.default_column_fraction,
            terminal_scrollback_mib: legacy_scrollback_mib(previous.terminal_scrollback_lines),
            link_open_destination: previous.link_open_destination,
            link_open_gesture: previous.link_open_gesture,
            // A version-2 file predates language servers, so it can hold no
            // preference to carry: migration adopts the built-in list, which
            // is what a file that omits the key gets as well.
            language_servers: default_language_servers(),
            keyboard_shortcuts: previous.keyboard_shortcuts,
            ..Self::default()
        }
    }
}

fn normalize_legacy_sidebar_width(width: f32) -> f32 {
    if (LEGACY_SIDEBAR_WIDTH_MIN..=LEGACY_SIDEBAR_WIDTH_MAX).contains(&width) {
        width.clamp(EXPANDED_WIDTH_MIN, EXPANDED_WIDTH_MAX)
    } else {
        width
    }
}

impl AppSettings {
    /// The palette terminals draw with. `Auto` takes a named app theme's own
    /// palette. Under an app theme whose colors COSMIC supplies, it takes
    /// Dark or Light, whichever matches the tone of `app_pane`, drawn on that
    /// pane so the terminal shares its surface; `app_pane` is only asked
    /// then. A chosen terminal theme always wins.
    pub fn effective_terminal_theme(
        &self,
        app_pane: impl FnOnce() -> crate::terminal::PaneColors,
    ) -> crate::terminal::TerminalTheme {
        use crate::terminal::TerminalTheme;
        match self.terminal_theme {
            TerminalTheme::Auto => self.app_theme.terminal_theme().unwrap_or_else(|| {
                let pane = app_pane();
                let preset = if pane.is_dark() {
                    TerminalTheme::Dark
                } else {
                    TerminalTheme::Light
                };
                TerminalTheme::Custom(preset.palette().on_pane(pane))
            }),
            chosen => chosen,
        }
    }

    /// The palette code is drawn in, from the syntax theme setting and the
    /// app theme; see [`EditorSyntaxTheme::resolve`]. Every surface that
    /// highlights code takes its palette from here.
    pub fn syntax_theme(&self) -> SyntaxTheme {
        self.editor_syntax_theme.resolve(self.app_theme)
    }

    /// Whether to ask before the routine action `confirmation` guards.
    pub fn asks(&self, confirmation: Confirmation) -> bool {
        match confirmation {
            // Older builds read this field, which predates the table, so it
            // stays the one place this answer is kept.
            Confirmation::CloseActiveTerminal => self.confirm_terminal_close,
            _ => self
                .confirmations
                .get(confirmation.key())
                .copied()
                .unwrap_or(true),
        }
    }

    pub fn set_asks(&mut self, confirmation: Confirmation, ask: bool) {
        match confirmation {
            Confirmation::CloseActiveTerminal => self.confirm_terminal_close = ask,
            _ if ask => {
                self.confirmations.remove(confirmation.key());
            }
            _ => {
                self.confirmations
                    .insert(confirmation.key().to_owned(), false);
            }
        }
    }

    /// Whether `experiment` is turned on. Experiments are off until the
    /// person turns them on in Settings.
    pub fn experiment(&self, experiment: Experiment) -> bool {
        self.experiments
            .get(experiment.key())
            .copied()
            .unwrap_or(false)
    }

    /// Turns `experiment` on or off. Off removes its key, so the file only
    /// names experiments someone chose.
    ///
    /// Turning it on gives each of its shortcuts left unbound, as one is
    /// after yielding its chord while the experiment was off, its default
    /// chords that no other action holds.
    pub fn set_experiment(&mut self, experiment: Experiment, enabled: bool) {
        if enabled {
            if !self.experiment(experiment) {
                self.restore_unbound_shortcuts_of(experiment);
            }
            self.experiments.insert(experiment.key().to_owned(), true);
        } else {
            self.experiments.remove(experiment.key());
        }
    }

    /// Takes the experiments another window chose, with what turning each
    /// on does here, as [`Self::set_experiment`] says.
    pub fn adopt_experiments(&mut self, from: &AppSettings) {
        let turned_on: Vec<Experiment> = Experiment::ALL
            .iter()
            .copied()
            .filter(|experiment| !self.experiment(*experiment) && from.experiment(*experiment))
            .collect();
        self.experiments = from.experiments.clone();
        for experiment in turned_on {
            self.restore_unbound_shortcuts_of(experiment);
        }
    }

    fn restore_unbound_shortcuts_of(&mut self, experiment: Experiment) {
        self.restore_unbound_shortcuts(|index| {
            Experiment::of_shortcut_action(index) == Some(experiment)
        });
    }

    /// Gives each shortcut action `belongs` names that is left unbound its
    /// default chords that no other action holds.
    fn restore_unbound_shortcuts(&mut self, belongs: impl Fn(usize) -> bool) {
        for index in 0..SHORTCUT_ACTIONS.len() {
            if belongs(index) && self.keyboard_shortcuts.actions()[index].is_empty() {
                self.keyboard_shortcuts.restore_default_where_free(index);
            }
        }
    }

    /// Turns candidates on or off, here or as another window chose.
    ///
    /// Turning them on gives their shortcut, left unbound as it is after
    /// yielding its chords while they were off, its default chords that no
    /// other action holds, as turning an experiment on does.
    pub fn set_candidates_enabled(&mut self, enabled: bool) {
        if enabled && !self.candidates_enabled {
            self.restore_unbound_shortcuts(is_candidates_shortcut);
        }
        self.candidates_enabled = enabled;
    }

    /// Whether the window offers the shortcut action at `index`; see
    /// [`offers_shortcut_action`].
    pub fn offers_shortcut(&self, index: usize) -> bool {
        offers_shortcut_action(
            index,
            |experiment| self.experiment(experiment),
            self.candidates_enabled,
        )
    }

    /// Whether `provider` is in use: offered for new work, listed with its
    /// accounts, and checked for usage. Every provider is until turned off.
    pub fn uses_provider(&self, provider: crate::agent::Provider) -> bool {
        self.providers
            .get(provider.executable())
            .copied()
            .unwrap_or(true)
    }

    pub fn set_uses_provider(&mut self, provider: crate::agent::Provider, used: bool) {
        if used {
            self.providers.remove(provider.executable());
        } else {
            self.providers
                .insert(provider.executable().to_owned(), false);
        }
    }

    /// The permission mode last chosen in a conversation of `provider`,
    /// which a new one starts in where the provider still offers it.
    pub fn chat_permission_mode(&self, provider: crate::agent::Provider) -> Option<&str> {
        self.chat_permission_modes
            .get(provider.executable())
            .map(String::as_str)
    }

    /// Records `mode` as chosen for `provider`; whether that changed what
    /// was recorded.
    pub fn set_chat_permission_mode(
        &mut self,
        provider: crate::agent::Provider,
        mode: &str,
    ) -> bool {
        if self.chat_permission_mode(provider) == Some(mode) {
            return false;
        }
        self.chat_permission_modes
            .insert(provider.executable().to_owned(), mode.to_owned());
        true
    }

    /// Whether a choice made in a conversation changes what new agents
    /// start with.
    pub fn remembers_chat_choices(&self) -> bool {
        self.new_agents.start_with == StartWith::LastUsed
    }

    /// The harness new agents start on, where one is named that this build
    /// knows.
    pub fn new_agent_harness(&self) -> Option<crate::agent::Provider> {
        let key = self.new_agents.harness.as_deref()?;
        crate::agent::Provider::ALL
            .into_iter()
            .find(|provider| provider.executable() == key)
    }

    /// Records `provider` as the harness new agents start on, or none; whether
    /// that changed what was recorded.
    pub fn set_new_agent_harness(&mut self, provider: Option<crate::agent::Provider>) -> bool {
        let key = provider.map(|provider| provider.executable().to_owned());
        if self.new_agents.harness == key {
            return false;
        }
        self.new_agents.harness = key;
        true
    }

    /// The model and effort new conversations of `provider` prefer.
    pub fn chat_model_preference(
        &self,
        provider: crate::agent::Provider,
    ) -> Option<(&str, Option<&str>)> {
        self.chat_model_preferences
            .get(provider.executable())
            .map(|choice| (choice.model.as_str(), choice.reasoning.as_deref()))
    }

    /// Records a model and effort for future conversations, or clears the
    /// preference when the provider's default is chosen.
    pub fn set_chat_model_preference(
        &mut self,
        provider: crate::agent::Provider,
        model: Option<String>,
        reasoning: Option<String>,
    ) -> bool {
        if self.chat_model_preference(provider)
            == model.as_deref().map(|model| (model, reasoning.as_deref()))
        {
            return false;
        }
        if let Some(model) = model {
            self.chat_model_preferences.insert(
                provider.executable().to_owned(),
                ChatModelPreference { model, reasoning },
            );
        } else {
            self.chat_model_preferences.remove(provider.executable());
        }
        true
    }

    /// Sets how every project shows its checkouts. Hiding them remembers the
    /// visible mode they had, which [`Self::toggled_sidebar_worktrees`]
    /// returns to.
    pub fn set_sidebar_worktrees(&mut self, mode: SidebarWorktrees) {
        if !mode.shows_checkouts() && self.sidebar_worktrees.shows_checkouts() {
            self.sidebar_worktrees_when_shown = self.sidebar_worktrees;
        }
        self.sidebar_worktrees = mode;
    }

    /// The mode the sidebar's checkouts toggle switches the default to:
    /// Hidden while checkouts show, otherwise the visible mode they had.
    pub fn toggled_sidebar_worktrees(&self) -> SidebarWorktrees {
        if self.sidebar_worktrees.shows_checkouts() {
            SidebarWorktrees::Hidden
        } else if self.sidebar_worktrees_when_shown.shows_checkouts() {
            self.sidebar_worktrees_when_shown
        } else {
            SidebarWorktrees::default()
        }
    }

    pub fn editor_wrap(&self) -> EditorWrap {
        EditorWrap {
            lines: self.editor_wrap_lines,
            prose: self.editor_wrap_prose,
        }
    }

    pub fn editor_font_size(&self) -> f32 {
        self.editor_font_size.unwrap_or(self.terminal_font_size)
    }

    pub fn editor_font_family(&self) -> &str {
        self.editor_font_family
            .as_deref()
            .unwrap_or(&self.terminal_font_family)
    }

    /// A modified click explicitly selects a browser; ordinary links use the preference.
    pub fn link_destination(&self, gesture: Option<LinkOpenGesture>) -> LinkOpenDestination {
        match gesture {
            None => self.link_open_destination,
            Some(gesture) if gesture == self.link_open_gesture => {
                LinkOpenDestination::SystemDefault
            }
            Some(_) => LinkOpenDestination::IntegratedBrowser,
        }
    }
    pub fn validate(mut self) -> Result<Self, SettingsError> {
        let mut seen = std::collections::HashSet::new();
        self.palette_recents
            .retain(|key| !key.is_empty() && key.len() <= 128 && seen.insert(key.clone()));
        self.palette_recents.truncate(24);
        adopt_current_preview_rows(&mut self.usage_preview_rows);
        let search_url = url::Url::parse(&self.browser_search_url.replace("{query}", "test"));
        if !self.browser_search_url.contains("{query}")
            || !search_url
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        {
            return Err(SettingsError::Invalid(
                "browser_search_url must be an HTTP(S) URL containing {query}",
            ));
        }
        if let crate::terminal::TerminalTheme::Custom(palette) = self.terminal_theme {
            // Keep custom colors when selecting another preset, and refresh
            // the active palette after the configuration file is edited.
            let palette = *self.custom_terminal_theme.get_or_insert(palette);
            self.terminal_theme = crate::terminal::TerminalTheme::Custom(palette);
        }
        if self.schema_version != SETTINGS_SCHEMA_VERSION {
            return Err(SettingsError::UnsupportedSchema(self.schema_version));
        }
        if self.max_hot_cards == 0
            || u64::try_from(self.max_hot_cards).map_or(true, |value| value > MAX_TOML_INTEGER)
        {
            return Err(SettingsError::Invalid(
                "max_hot_cards must be between 1 and 9223372036854775807",
            ));
        }
        if self.hibernation_delay_ms > MAX_TOML_INTEGER {
            return Err(SettingsError::Invalid(
                "hibernation_delay_ms must not exceed 9223372036854775807",
            ));
        }
        if !(1..=crate::work::MAX_STALE_AFTER_DAYS).contains(&self.work_stale_after_days) {
            return Err(SettingsError::Invalid(
                "work_stale_after_days must be between 1 and 365",
            ));
        }
        if !(0.8..=1.5).contains(&self.ui_scale) {
            return Err(SettingsError::Invalid(
                "ui_scale must be between 0.8 and 1.5",
            ));
        }
        if !(1.0..=2.0).contains(&self.terminal_line_height) {
            return Err(SettingsError::Invalid(
                "terminal_line_height must be between 1.0 and 2.0",
            ));
        }
        if !(0.0..=24.0).contains(&self.terminal_padding) {
            return Err(SettingsError::Invalid(
                "terminal_padding must be between 0 and 24",
            ));
        }
        if !(1..=MAX_TERMINAL_SCROLL_SIZE).contains(&self.terminal_scroll_size) {
            return Err(SettingsError::Invalid(
                "terminal_scroll_size must be between 1 and 10",
            ));
        }
        if !(0.25..=4.0).contains(&self.terminal_scroll_speed) {
            return Err(SettingsError::Invalid(
                "terminal_scroll_speed must be between 0.25 and 4",
            ));
        }
        if !(8.0..=40.0).contains(&self.terminal_font_size) {
            return Err(SettingsError::Invalid(
                "terminal_font_size must be between 8 and 40",
            ));
        }
        if self
            .editor_font_size
            .is_some_and(|size| !(8.0..=40.0).contains(&size))
        {
            return Err(SettingsError::Invalid(
                "editor_font_size must be between 8 and 40",
            ));
        }
        if self.terminal_font_family.len() > MAX_TERMINAL_FONT_FAMILY_BYTES {
            return Err(SettingsError::Invalid(
                "terminal_font_family must not exceed 128 bytes",
            ));
        }
        if self
            .editor_font_family
            .as_ref()
            .is_some_and(|family| family.len() > 128)
        {
            return Err(SettingsError::Invalid(
                "editor_font_family must not exceed 128 bytes",
            ));
        }
        if !self.terminal_font_family.is_empty() && self.terminal_font_family.trim().is_empty() {
            return Err(SettingsError::Invalid(
                "terminal_font_family must be a family name or empty",
            ));
        }
        if !(EXPANDED_WIDTH_MIN..=EXPANDED_WIDTH_MAX).contains(&self.sidebar_width) {
            return Err(SettingsError::SidebarWidth {
                min: EXPANDED_WIDTH_MIN,
                max: EXPANDED_WIDTH_MAX,
            });
        }
        if !(layout_metrics::INSPECTOR_MIN_WIDTH..=layout_metrics::INSPECTOR_MAX_WIDTH)
            .contains(&self.inspector_width)
        {
            return Err(SettingsError::Invalid(
                "inspector_width must be between 320 and 480",
            ));
        }
        if !(0.25..=1.0).contains(&self.chat_content_fraction) {
            return Err(SettingsError::Invalid(
                "chat_content_fraction must be between 0.25 and 1.0",
            ));
        }
        if !PANES_SIDE_BY_SIDE.contains(&self.panes_side_by_side) {
            return Err(SettingsError::Invalid(
                "panes_side_by_side must be between 2 and 8",
            ));
        }
        if !(0.25..=1.0).contains(&self.default_column_fraction) {
            return Err(SettingsError::Invalid(
                "default_column_fraction must be between 0.25 and 1.0",
            ));
        }
        if self.terminal_scrollback_mib > MAX_TERMINAL_SCROLLBACK_MIB {
            return Err(SettingsError::Invalid(
                "terminal_scrollback_mib must be between 0 and 1024",
            ));
        }
        if self.managed_worktree_directory.trim().is_empty()
            || self
                .managed_worktree_directory
                .chars()
                .any(char::is_control)
        {
            return Err(SettingsError::Invalid(
                "managed_worktree_directory must be a nonempty path without control characters",
            ));
        }
        if !(1..=64).contains(&self.lsp_max_sessions) {
            return Err(SettingsError::Invalid(
                "lsp_max_sessions must be between 1 and 64",
            ));
        }
        if !(1..=604800).contains(&self.lsp_idle_timeout_seconds) {
            return Err(SettingsError::Invalid(
                "lsp_idle_timeout_seconds must be between 1 and 604800",
            ));
        }
        for index in 0..SHORTCUT_ACTIONS.len() {
            if !self.offers_shortcut(index) {
                self.keyboard_shortcuts.yield_chords_of(index);
            }
        }
        self.keyboard_shortcuts.validate()?;
        validate_language_servers(&self.language_servers)?;
        Ok(self)
    }
}

/// Validates the flattened language-server mapping. An empty list is valid and
/// disables LSP. Nothing here touches the filesystem, resolves an executable,
/// or invokes a shell.
/// Renames the status-bar rows a selection saved against a window key that
/// Claude has since renamed, so the bar keeps showing the window chosen.
/// Two names for the same window become one row, in the place of its first.
fn adopt_current_preview_rows(rows: &mut HashMap<String, Vec<String>>) {
    let Some(rows) = rows.get_mut(crate::agent::Provider::Claude.executable()) else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    *rows = std::mem::take(rows)
        .into_iter()
        .map(|row| match row.strip_prefix("window:") {
            Some(key) => format!("window:{}", crate::account::claude::stable_window_key(key)),
            None => row,
        })
        .filter(|row| seen.insert(row.clone()))
        .collect();
}

fn validate_language_servers(servers: &[LanguageServerSettings]) -> Result<(), SettingsError> {
    let mut identifiers: HashSet<&str> = HashSet::new();
    let mut extension_owners: HashMap<&str, &str> = HashMap::new();

    for server in servers {
        if server.initialization_options.as_ref().is_some_and(|value| {
            serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > 1024 * 1024)
        }) {
            return Err(SettingsError::LanguageServer(format!(
                "language server {} initialization_options exceed 1 MiB",
                server.id
            )));
        }
        let id = server.id.as_str();
        if id.is_empty() {
            return Err(SettingsError::LanguageServer(
                "language_servers entry has an empty id".to_owned(),
            ));
        }
        if !identifiers.insert(id) {
            return Err(SettingsError::LanguageServer(format!(
                "language server id {id} is declared more than once"
            )));
        }
        if server.command.is_empty() {
            return Err(SettingsError::LanguageServer(format!(
                "language server {id} must declare a non-empty command"
            )));
        }
        if server.command[0].is_empty() {
            return Err(SettingsError::LanguageServer(format!(
                "language server {id} must name an executable in command[0]"
            )));
        }
        if server.languages.is_empty() {
            return Err(SettingsError::LanguageServer(format!(
                "language server {id} must declare at least one language"
            )));
        }
        for marker in &server.root_markers {
            if !is_relative_marker(marker) {
                return Err(SettingsError::LanguageServer(format!(
                    "language server {id} root marker {marker:?} must be a relative path without empty, . or .. components"
                )));
            }
        }
        for language in &server.languages {
            let language_id = language.language_id.as_str();
            if language_id.is_empty() {
                return Err(SettingsError::LanguageServer(format!(
                    "language server {id} has a language with an empty language_id"
                )));
            }
            if language.extensions.is_empty() {
                return Err(SettingsError::LanguageServer(format!(
                    "language server {id} language {language_id} must declare at least one extension"
                )));
            }
            for extension in &language.extensions {
                if extension.is_empty() {
                    return Err(SettingsError::LanguageServer(format!(
                        "language server {id} language {language_id} has an empty extension"
                    )));
                }
                if extension.starts_with('.') {
                    return Err(SettingsError::LanguageServer(format!(
                        "language server {id} extension {extension} must not start with a dot"
                    )));
                }
                // `is_uppercase` is the Unicode `Uppercase` property, which
                // excludes titlecase characters such as U+01C5. Comparing the
                // scalar-wise lowercase mapping is the exact test and, unlike
                // `str::to_lowercase`, allocates nothing.
                if !extension
                    .chars()
                    .flat_map(char::to_lowercase)
                    .eq(extension.chars())
                {
                    return Err(SettingsError::LanguageServer(format!(
                        "language server {id} extension {extension} must be lowercase"
                    )));
                }
                // Repeating an extension under one server is redundant but
                // unambiguous: the first declaration wins. Two servers claiming
                // it is genuinely ambiguous and is rejected.
                if let Some(owner) = extension_owners.insert(extension.as_str(), id)
                    && owner != id
                {
                    return Err(SettingsError::LanguageServer(format!(
                        "extension {extension} is claimed by both {owner} and {id}"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// A root marker names a relative path below the project root. Splitting on the
/// separator rejects an empty marker, an absolute path, a trailing or doubled
/// separator, and any `.` or `..` segment, so discovery can never be pointed
/// out of the worktree.
fn is_relative_marker(marker: &str) -> bool {
    marker
        .split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("cagents configuration directory is unavailable")]
    DirectoryUnavailable,
    #[error("failed to access settings: {0}")]
    Io(#[from] io::Error),
    #[error("failed to decode TOML settings: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("TOML settings are not valid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("failed to encode TOML settings: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("failed to decode legacy JSON settings: {0}")]
    LegacyJson(#[from] serde_json::Error),
    #[error("settings use unsupported schema version {0}; expected 3")]
    UnsupportedSchema(u32),
    #[error("invalid settings: {0}")]
    Invalid(&'static str),
    #[error("invalid settings: {0}")]
    InvalidShortcut(&'static str),
    /// Quotes the sidebar's own bounds rather than repeating them, because a
    /// width this accepted used to render clamped to a narrower range.
    #[error("invalid settings: sidebar_width must be between {min} and {max}")]
    SidebarWidth { min: f32, max: f32 },
    #[error("invalid settings: {0}")]
    LanguageServer(String),
}

pub fn default_path() -> Result<PathBuf, SettingsError> {
    instance::settings_path().ok_or(SettingsError::DirectoryUnavailable)
}

fn settings_lock(path: &Path) -> Result<crate::instance::OwnedLock, SettingsError> {
    let parent = settings_parent(path)?;
    prepare_private_directory(parent)?;
    let lock_path = path.with_extension("toml.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock_path)?;
    validate_owned_regular_file(&lock_path, &lock.metadata()?)?;
    // The returned lock unlocks as its scope ends, even if a concurrent fork
    // copied the descriptor before exec; closing the file alone would not.
    Ok(crate::instance::owned_file_lock(lock, libc::LOCK_EX)?)
}

/// A provider preference the reader chose explicitly, even if it equals the
/// window's last observation of the settings file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChatPreference {
    Model(crate::agent::Provider),
    PermissionMode(crate::agent::Provider),
    /// The harness new agents start on.
    Harness,
}

/// Applies only fields this window changed since its last successful save.
/// Nested shortcut tables merge by action. List-valued preferences, terminal
/// themes and each provider's chat model preference are replaced whole.
/// A chord this window bound replaces another window's conflicting binding.
pub fn save_merged(
    path: impl AsRef<Path>,
    base: &AppSettings,
    desired: &AppSettings,
) -> Result<(), SettingsError> {
    save_merged_with_chat_preferences(path, base, desired, std::iter::empty())
}

/// Merges explicit chat choices with the regular settings edits under the
/// same file lock. The selected provider's value follows the explicit choice.
pub fn save_merged_with_chat_preferences(
    path: impl AsRef<Path>,
    base: &AppSettings,
    desired: &AppSettings,
    preferences: impl IntoIterator<Item = ChatPreference>,
) -> Result<(), SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    let current = load_unlocked(path)?.settings;
    let mut current = toml::Value::try_from(current)?;
    merge_changed_fields(
        &toml::Value::try_from(base)?,
        &toml::Value::try_from(desired)?,
        &mut current,
        MergePolicy::Settings,
    );
    let mut merged = current.try_into::<AppSettings>()?;
    for preference in preferences {
        match preference {
            ChatPreference::Model(provider) => copy_chat_preference(
                &mut merged.chat_model_preferences,
                &desired.chat_model_preferences,
                provider,
            ),
            ChatPreference::PermissionMode(provider) => copy_chat_preference(
                &mut merged.chat_permission_modes,
                &desired.chat_permission_modes,
                provider,
            ),
            ChatPreference::Harness => {
                merged
                    .new_agents
                    .harness
                    .clone_from(&desired.new_agents.harness);
            }
        }
    }
    merged
        .keyboard_shortcuts
        .yield_conflicts_to(&desired.keyboard_shortcuts);
    save_unlocked(path, &merged.validate()?)
}

fn copy_chat_preference<T: Clone>(
    merged: &mut BTreeMap<String, T>,
    desired: &BTreeMap<String, T>,
    provider: crate::agent::Provider,
) {
    let key = provider.executable();
    if let Some(choice) = desired.get(key) {
        merged.insert(key.to_owned(), choice.clone());
    } else {
        merged.remove(key);
    }
}

#[derive(Clone, Copy)]
enum MergePolicy {
    Settings,
    ChatModelPreferences,
    Nested,
}

impl MergePolicy {
    fn child(self, key: &str) -> Option<Self> {
        match (self, key) {
            // Each palette and each provider's model/effort pair are chosen
            // together. Merging their fields could invent a choice.
            (Self::Settings, "terminal_theme" | "custom_terminal_theme")
            | (Self::ChatModelPreferences, _) => None,
            (Self::Settings, "chat_model_preferences") => Some(Self::ChatModelPreferences),
            _ => Some(Self::Nested),
        }
    }
}

/// Writes into `current` what changed from `base` to `desired`. A changed
/// entry that `current` lacks is written whole. Even when a window edits
/// only one field of a table, the other fields may be required to load it.
fn merge_changed_fields(
    base: &toml::Value,
    desired: &toml::Value,
    current: &mut toml::Value,
    policy: MergePolicy,
) {
    if base == desired {
        return;
    }
    if let (Some(base), Some(desired), Some(current)) =
        (base.as_table(), desired.as_table(), current.as_table_mut())
    {
        for (key, value) in desired {
            let previous = base.get(key);
            // An entry this window left alone says nothing about the file,
            // even when another window has since removed it there.
            if previous == Some(value) {
                continue;
            }
            match (previous, current.get_mut(key), policy.child(key)) {
                (Some(previous), Some(current), Some(policy)) => {
                    merge_changed_fields(previous, value, current, policy);
                }
                _ => {
                    current.insert(key.clone(), value.clone());
                }
            }
        }
        for key in base.keys().filter(|key| !desired.contains_key(*key)) {
            current.remove(key);
        }
    } else {
        *current = desired.clone();
    }
}

pub fn load(path: impl AsRef<Path>) -> Result<AppSettings, SettingsError> {
    load_detailed(path).map(|loaded| loaded.settings)
}

/// Loads settings along with what the file holds that this build set aside.
pub fn load_detailed(path: impl AsRef<Path>) -> Result<Loaded, SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    let loaded = load_unlocked(path)?;
    for setting in &loaded.foreign {
        setting.warn();
    }
    Ok(loaded)
}

fn load_unlocked(path: &Path) -> Result<Loaded, SettingsError> {
    reject_symlink_components(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => load_toml(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            migrate_legacy(path).map(Loaded::complete)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn save(path: impl AsRef<Path>, settings: &AppSettings) -> Result<(), SettingsError> {
    let path = path.as_ref();
    let _lock = settings_lock(path)?;
    save_unlocked(path, settings)
}

fn save_unlocked(path: &Path, settings: &AppSettings) -> Result<(), SettingsError> {
    let settings = settings.clone().validate()?;
    let parent = settings_parent(path)?;
    prepare_private_directory(parent)?;
    let directory = open_private_directory(parent)?;
    reject_unsafe_destination(path)?;

    let mut document = written(&settings)?;
    // Whatever a newer build wrote, and this one cannot represent, survives.
    if let Some(current) = current_document(path)? {
        keep_foreign_settings(&current, &mut document);
    }
    let mut document = toml::to_string_pretty(&document)?;
    if !document.ends_with('\n') {
        document.push('\n');
    }

    let mut temporary = tempfile::Builder::new()
        .prefix(".settings.toml.")
        .tempfile_in(parent)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    validate_owned_regular_file(path, &temporary.as_file().metadata()?)?;
    temporary.as_file_mut().write_all(document.as_bytes())?;
    temporary.as_file_mut().sync_all()?;

    // Check again immediately before the replacement. A pre-existing symbolic
    // link is never accepted as a settings destination.
    reject_unsafe_destination(path)?;
    temporary
        .persist(path)
        .map_err(|error| SettingsError::Io(error.error))?;
    directory.sync_all()?;
    Ok(())
}

/// Reads the storage limit from a single TOML snapshot. Legacy JSON predates
/// this setting, so an absent TOML file supplies the default.
pub(crate) fn provider_cli_storage_limit_mib(path: &Path) -> Result<u32, SettingsError> {
    reject_symlink_components(path)?;
    let read = validate_owned_directory(settings_parent(path)?)
        .and_then(|()| crate::secure_file::open_owned_regular_file_readonly(path));
    let mut file = match read {
        Ok((file, _)) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(default_provider_cli_storage_limit_mib());
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(parse_toml(&bytes)?.settings.provider_cli_storage_limit_mib)
}

fn load_toml(path: &Path) -> Result<Loaded, SettingsError> {
    parse_toml(&read_private_file(path)?)
}

fn parse_toml(bytes: &[u8]) -> Result<Loaded, SettingsError> {
    let document = std::str::from_utf8(bytes)?;
    let settings = match toml::from_str::<SettingsHeader>(document)?.schema_version {
        LEGACY_SETTINGS_SCHEMA_VERSION => {
            AppSettings::from(toml::from_str::<V1TomlSettings>(document)?)
        }
        PREVIOUS_SETTINGS_SCHEMA_VERSION => {
            AppSettings::from(toml::from_str::<V2TomlSettings>(document)?)
        }
        SETTINGS_SCHEMA_VERSION => return load_current_toml(document),
        version => return Err(SettingsError::UnsupportedSchema(version)),
    };
    Ok(Loaded::complete(settings.validate()?))
}

/// Brings a current-schema document up to what this build reads: moves the
/// pre-rename channel shortcut, upgrades a shortcut table written against
/// older defaults (see [`adopt_shortcut_defaults`]), and renames the
/// short-lived scroll-speed key from the first implementation of that
/// preference. Its value represented lines per wheel notch, so it is the same
/// setting; the old default of one is promoted to the new default of two.
fn normalize_current(table: &mut toml::Table) {
    if let Some(legacy) = table.remove("terminal_scrollback_lines") {
        // An explicit current value wins, even when it is unreadable. Retain
        // invalid legacy input under the current key so normal per-setting
        // diagnostics/preservation apply rather than silently dropping it.
        table
            .entry("terminal_scrollback_mib")
            .or_insert_with(|| match legacy {
                toml::Value::Integer(lines)
                    if (0..=MAX_LEGACY_TERMINAL_SCROLLBACK_LINES as i64).contains(&lines) =>
                {
                    usize::try_from(lines).map_or(toml::Value::Integer(lines), |lines| {
                        toml::Value::Integer(legacy_scrollback_mib(lines) as i64)
                    })
                }
                value => value,
            });
    }
    // Decoding moves it too; moving it first lets a setting set aside or
    // kept be found under the name this build writes.
    if let Some(toml::Value::Table(shortcuts)) = table.get_mut("keyboard_shortcuts") {
        adopt_legacy_channel_shortcut(shortcuts);
    }
    // A revision that is not a number this build reads is set aside by
    // decoding, like any unreadable value, and the table left as it is.
    let revision = match table.get("shortcut_defaults_revision") {
        None => Some(FIRST_SHORTCUT_DEFAULTS_REVISION),
        Some(value) => value
            .as_integer()
            .and_then(|revision| u32::try_from(revision).ok()),
    };
    if let Some(revision) = revision.filter(|revision| *revision < SHORTCUT_DEFAULTS_REVISION) {
        if let Some(toml::Value::Table(shortcuts)) = table.get_mut("keyboard_shortcuts") {
            adopt_shortcut_defaults(shortcuts, revision, &[]);
        }
        table.insert(
            "shortcut_defaults_revision".to_owned(),
            i64::from(SHORTCUT_DEFAULTS_REVISION).into(),
        );
    }
    adopt_preference_defaults(table);
    adopt_native_pane_fraction(table);
    if !table.contains_key("terminal_scroll_size")
        && matches!(
            table.get("terminal_scroll_speed"),
            Some(toml::Value::Integer(_))
        )
        && let Some(value) = table.remove("terminal_scroll_speed")
    {
        let value = match value {
            toml::Value::Integer(1) => toml::Value::Integer(2),
            value => value,
        };
        table.insert("terminal_scroll_size".to_owned(), value);
    }
}

/// Folds the retired width for new native panes into the one width every new
/// pane now takes. Native panes are where most new panes come from, so a
/// width the person chose for them is the one they meet most and wins over
/// the terminal width; the default, or a value no build could have accepted,
/// leaves the shared width as it was. The old key goes either way, so it is
/// not kept as a setting this build does not know.
fn adopt_native_pane_fraction(table: &mut toml::Table) {
    let Some(native) = table.remove("default_native_pane_fraction") else {
        return;
    };
    // An integer can only be the whole workspace, which is exact as a float.
    let native = match native {
        toml::Value::Integer(value) => toml::Value::Float(value as f64),
        value => value,
    };
    let Some(fraction) = native.as_float().map(|value| value as f32) else {
        return;
    };
    if (0.25..=1.0).contains(&fraction) && fraction != DEFAULT_PANE_FRACTION {
        table.insert("default_column_fraction".to_owned(), native);
    }
}

/// Brings preferences written against older defaults up to this build's; see
/// [`PREFERENCE_DEFAULTS_REVISION`]. A preference still holding a retired
/// default is removed, so decoding fills in the current one and saving keeps
/// it out of the file. A newer build's revision is left as it is.
fn adopt_preference_defaults(table: &mut toml::Table) {
    let revision = match table.get("preference_defaults_revision") {
        None => FIRST_PREFERENCE_DEFAULTS_REVISION,
        Some(value) => match value
            .as_integer()
            .and_then(|revision| u32::try_from(revision).ok())
        {
            Some(revision) => revision,
            // Unreadable: decoding sets it aside like any other value.
            None => return,
        },
    };
    if revision >= PREFERENCE_DEFAULTS_REVISION {
        return;
    }
    for (key, changed_at, retired) in RETIRED_PREFERENCE_DEFAULTS {
        if revision < *changed_at
            && table
                .get(*key)
                .is_some_and(|value| retired.written_as(value))
        {
            table.remove(*key);
            // Checkouts the file showed grouped are hidden now; showing them
            // again returns to the mode they were in.
            if *key == "sidebar_worktrees" {
                table.insert(
                    "sidebar_worktrees_when_shown".to_owned(),
                    SidebarWorktrees::Grouped.key().into(),
                );
            }
        }
    }
    table.insert(
        "preference_defaults_revision".to_owned(),
        i64::from(PREFERENCE_DEFAULTS_REVISION).into(),
    );
}

fn load_current_toml(document: &str) -> Result<Loaded, SettingsError> {
    let mut table = toml::from_str::<toml::Table>(document)?;
    normalize_current(&mut table);
    let decoded = decode_current(table)?;
    Ok(Loaded {
        settings: decoded.settings,
        foreign: decoded.foreign,
    })
}

/// Settings as this build writes them: the serializer's own text, read back.
/// A `Value` built directly widens each `f32` to `f64`, so `1.286` would be
/// written, and compared, as `1.2860000133514404`.
fn written(settings: &AppSettings) -> Result<toml::Value, SettingsError> {
    Ok(toml::Value::Table(toml::from_str(&toml::to_string(
        settings,
    )?)?))
}

/// Settings as loaded, with what the file holds that this build left alone.
pub struct Loaded {
    pub settings: AppSettings,
    foreign: Vec<Foreign>,
}

impl Loaded {
    fn complete(settings: AppSettings) -> Self {
        Self {
            settings,
            foreign: Vec::new(),
        }
    }

    /// One line per value in the file that this build could not use, for the
    /// reader. A key this build does not know is expected of a newer build's
    /// file and only logged; a value it knows but cannot use changes what the
    /// app does, so it is said.
    pub fn set_aside(&self) -> impl Iterator<Item = String> + '_ {
        self.foreign
            .iter()
            .filter_map(|setting| match &setting.reason {
                ForeignReason::UnknownKey => None,
                ForeignReason::UnreadableValue(error) => Some(format!(
                    "settings.toml: “{}” was not used ({error}), so its default is in effect. The file keeps the value until the setting is changed here.",
                    dotted(&setting.path)
                )),
            })
    }
}

/// A setting in the file this build could not use, which it leaves as it
/// found it.
#[derive(Clone, Debug, PartialEq)]
struct Foreign {
    path: Vec<Segment>,
    reason: ForeignReason,
}

#[derive(Clone, Debug, PartialEq)]
enum ForeignReason {
    /// A key the settings model has no field for.
    UnknownKey,
    /// A value this build cannot read, such as a preset a newer build added,
    /// or one it reads but does not accept, such as a wider range. The build
    /// uses its own default in its place.
    UnreadableValue(String),
}

impl Foreign {
    fn warn(&self) {
        let setting = dotted(&self.path);
        match &self.reason {
            ForeignReason::UnknownKey => tracing::warn!(
                %setting,
                "settings.toml has a setting this build does not know; it is ignored and kept on save"
            ),
            ForeignReason::UnreadableValue(error) => tracing::warn!(
                %setting,
                %error,
                "settings.toml has a value this build cannot use; the default is used and the value is kept on save"
            ),
        }
    }
}

/// One step of a path into the settings document.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
}

fn dotted(path: &[Segment]) -> String {
    let mut dotted = String::new();
    for segment in path {
        match segment {
            Segment::Key(key) => {
                if !dotted.is_empty() {
                    dotted.push('.');
                }
                dotted.push_str(key);
            }
            Segment::Index(index) => {
                let _ = write!(dotted, "[{index}]");
            }
        }
    }
    dotted
}

/// A current-schema document as this build understood it.
struct Decoded {
    /// Validated.
    settings: AppSettings,
    foreign: Vec<Foreign>,
    /// Settings the file lacks, each the path to a setting this build filled
    /// in: a top-level setting, or one action of the shortcut table.
    absent: Vec<Vec<Segment>>,
}

/// Decodes and validates a current-schema document, setting aside every key
/// the settings model has no field for and every value it cannot use.
///
/// A setting the file lacks, such as one a newer build dropped, takes its
/// default. A value that does not decode is replaced by its default where the
/// error points, one at a time, and decoding retried; within a list, where a
/// default entry at the same index would describe another entry, an optional
/// key is dropped instead, and otherwise the whole list falls back. A value
/// that decodes but fails validation, such as a range a newer build widened
/// or a chord naming a key it added, falls back the same way; each shortcut
/// action is a setting of its own. Anything else still fails the document.
fn decode_current(table: toml::Table) -> Result<Decoded, SettingsError> {
    let defaults = written(&AppSettings::default())?;
    let mut read = toml::Value::Table(table);
    let mut foreign: Vec<Foreign> = Vec::new();
    let mut absent = Vec::new();
    if let (Some(read), Some(defaults)) = (read.as_table_mut(), defaults.as_table()) {
        for (key, default) in defaults {
            if !read.contains_key(key) {
                absent.push(vec![Segment::Key(key.clone())]);
                read.insert(key.clone(), default.clone());
            }
        }
    }
    // The shortcut table is decoded whole by its own migration, so an action
    // that is not a list of chords is set aside here, before it can cost the
    // table, and an action the file lacks is noted.
    if let Some(toml::Value::Table(shortcuts)) = read.get_mut("keyboard_shortcuts") {
        let defaults = &defaults["keyboard_shortcuts"];
        for action in SHORTCUT_ACTIONS {
            let path = vec![
                Segment::Key("keyboard_shortcuts".into()),
                Segment::Key(action.into()),
            ];
            match shortcuts.get_mut(action) {
                None => absent.push(path),
                Some(value)
                    if !value
                        .as_array()
                        .is_some_and(|chords| chords.iter().all(toml::Value::is_str)) =>
                {
                    *value = defaults[action].clone();
                    foreign.push(Foreign {
                        path,
                        reason: ForeignReason::UnreadableValue("expected a list of chords".into()),
                    });
                }
                Some(_) => {}
            }
        }
    }
    for path in &absent {
        tracing::debug!(setting = %dotted(path), "settings.toml lacks a setting; this build fills it in and writes it only if that is not the plain default");
    }
    let settings = loop {
        let mut unknown = Vec::new();
        let decoded: Result<AppSettings, _> = serde_path_to_error::deserialize(
            serde_ignored::Deserializer::new(read.clone(), &mut |path: serde_ignored::Path<'_>| {
                unknown.extend(ignored_path(&path, &read));
            }),
        );
        // Where a value failed to decode: one that fails around what was just
        // set aside inside it fails because of that, not for its own reason.
        let failed_at = decoded
            .as_ref()
            .err()
            .and_then(|error| error_path(error.path()));
        let (path, reason, error) = match decoded {
            Ok(settings) => {
                let fault = settings.keyboard_shortcuts.fault();
                match (settings.validate(), fault) {
                    (Ok(settings), _) => {
                        foreign.extend(unknown.into_iter().map(|path| Foreign {
                            path,
                            reason: ForeignReason::UnknownKey,
                        }));
                        break settings;
                    }
                    (Err(_), Some(fault)) => (
                        blamed_action(&read, &defaults, &fault),
                        fault.error.to_string(),
                        fault.error,
                    ),
                    (Err(error), None) => (
                        invalid_setting(&read, &defaults, &error),
                        error.to_string(),
                        error,
                    ),
                }
            }
            Err(error) => (
                error_path(error.path()),
                error.inner().to_string(),
                error.into_inner().into(),
            ),
        };
        let Some(path) = path.and_then(|path| set_aside_value(&mut read, &defaults, &path)) else {
            return Err(error);
        };
        // A setting that falls back whole takes with it what was set aside
        // inside it; when setting that aside is why it fell back, its reason
        // is the reason.
        let inside = |setting: &Foreign| setting.path.starts_with(&path);
        let reason = foreign
            .last()
            .filter(|last| {
                inside(last)
                    && failed_at
                        .as_ref()
                        .is_some_and(|failed_at| last.path.starts_with(failed_at))
                    && matches!(last.reason, ForeignReason::UnreadableValue(_))
            })
            .map_or(ForeignReason::UnreadableValue(reason), |last| {
                last.reason.clone()
            });
        foreign.retain(|setting| !inside(setting));
        foreign.push(Foreign { path, reason });
    };

    if let Some(toml::Value::Table(shortcuts)) = read.get("keyboard_shortcuts") {
        foreign.extend(
            shortcuts
                .keys()
                .filter(|key| !SHORTCUT_ACTIONS.contains(&key.as_str()))
                .map(|key| Foreign {
                    path: vec![
                        Segment::Key("keyboard_shortcuts".into()),
                        Segment::Key(key.clone()),
                    ],
                    reason: ForeignReason::UnknownKey,
                }),
        );
    }
    Ok(Decoded {
        settings,
        foreign,
        absent,
    })
}

/// The action a shortcut `fault` is set aside from. Of two actions that share
/// a chord, the one the file set is blamed rather than one this build filled
/// in or fell back to: that one holds its default, which is no way forward.
fn blamed_action(
    read: &toml::Value,
    defaults: &toml::Value,
    fault: &ShortcutFault,
) -> Option<Vec<Segment>> {
    std::iter::once(fault.action)
        .chain(fault.conflicts_with)
        .map(|action| {
            vec![
                Segment::Key("keyboard_shortcuts".into()),
                Segment::Key(SHORTCUT_ACTIONS[action].into()),
            ]
        })
        .find(|path| get(read, path).is_some_and(|value| get(defaults, path) != Some(value)))
}

/// Where serde stopped, as a path into the document. `None` when the error is
/// not about any one value.
fn error_path(path: &serde_path_to_error::Path) -> Option<Vec<Segment>> {
    use serde_path_to_error::Segment as Step;
    let path = path
        .iter()
        .map(|step| match step {
            Step::Map { key } => Some(Segment::Key(key.clone())),
            Step::Seq { index } => Some(Segment::Index(*index)),
            // An externally tagged variant is a key of its own table.
            Step::Enum { variant } => Some(Segment::Key(variant.clone())),
            Step::Unknown => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (!path.is_empty()).then_some(path)
}

/// The one top-level setting that fails validation with `error`: the first
/// whose default in its place clears the error or turns it into another.
/// Only a setting that differs from its default can be the cause, and each
/// setting fails validation with a message of its own. The shortcut table
/// says itself which action fails; see `blamed_action`.
fn invalid_setting(
    read: &toml::Value,
    defaults: &toml::Value,
    error: &SettingsError,
) -> Option<Vec<Segment>> {
    let failure = error.to_string();
    read.as_table()?
        .keys()
        .filter(|key| !matches!(key.as_str(), "schema_version" | "keyboard_shortcuts"))
        .map(|key| vec![Segment::Key(key.clone())])
        .filter(|path| get(defaults, path).is_some_and(|default| get(read, path) != Some(default)))
        .find(|path| {
            let mut trial = read.clone();
            if let (Some(value), Some(default)) = (get_mut(&mut trial, path), get(defaults, path)) {
                *value = default.clone();
            }
            trial
                .try_into::<AppSettings>()
                .map_err(SettingsError::from)
                .and_then(AppSettings::validate)
                .map_or_else(|error| error.to_string() != failure, |_| true)
        })
}

/// Takes the value at `path` out of `read` and returns the path of what was
/// set aside. Outside any list, the value's default takes its place; inside
/// one, a default entry at the same index would describe another entry, so an
/// optional key is dropped instead; failing both, the top-level setting that
/// holds the value falls back whole.
fn set_aside_value(
    read: &mut toml::Value,
    defaults: &toml::Value,
    path: &[Segment],
) -> Option<Vec<Segment>> {
    let in_list = path
        .iter()
        .any(|segment| matches!(segment, Segment::Index(_)));
    if !in_list && let Some(default) = get(defaults, path) {
        let value = get_mut(read, path)?;
        // A default that does not read either is no way forward.
        if value == default {
            return None;
        }
        *value = default.clone();
        return Some(path.to_vec());
    }
    if let Some((Segment::Key(key), parent)) = path.split_last()
        && get_mut(read, parent)
            .and_then(toml::Value::as_table_mut)
            .is_some_and(|table| table.remove(key).is_some())
    {
        return Some(path.to_vec());
    }
    let setting = path.get(..1).filter(|setting| setting.len() < path.len())?;
    set_aside_value(read, defaults, setting)
}

/// Where serde ignored a key, as a path into `read`, the document it was
/// decoding. An externally tagged variant's name is the one key of its table.
fn ignored_path(path: &serde_ignored::Path<'_>, read: &toml::Value) -> Option<Vec<Segment>> {
    use serde_ignored::Path;
    match path {
        Path::Root => Some(Vec::new()),
        Path::Map { parent, key } => {
            let mut path = ignored_path(parent, read)?;
            path.push(Segment::Key(key.clone()));
            Some(path)
        }
        Path::Seq { parent, index } => {
            let mut path = ignored_path(parent, read)?;
            path.push(Segment::Index(*index));
            Some(path)
        }
        Path::Some { parent } | Path::NewtypeStruct { parent } => ignored_path(parent, read),
        Path::NewtypeVariant { parent } => {
            let mut path = ignored_path(parent, read)?;
            let variant = get(read, &path)?
                .as_table()
                .filter(|table| table.len() == 1)?
                .keys()
                .next()?
                .clone();
            path.push(Segment::Key(variant));
            Some(path)
        }
    }
}

/// The settings document on disk, when it is one this build writes.
fn current_document(path: &Path) -> Result<Option<toml::Table>, SettingsError> {
    let bytes = match read_private_file(path) {
        Ok(bytes) => bytes,
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        // A file this user may not read, or that does not parse, holds
        // nothing this build could keep, and saving over it is how a user
        // recovers from it. The save itself still refuses an unsafe
        // destination, and any other failure to read, which may pass, still
        // fails the save rather than risk writing over a newer schema.
        Err(SettingsError::Io(error)) if error.raw_os_error() == Some(libc::EACCES) => {
            tracing::warn!(%error, "replacing a settings.toml that could not be read");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(SettingsError::from)
        .and_then(|text| Ok(toml::from_str::<toml::Table>(text)?));
    let mut table = match parsed {
        Ok(table) => table,
        Err(error) => {
            tracing::warn!(%error, "replacing a settings.toml that could not be read");
            return Ok(None);
        }
    };
    let version = table
        .get("schema_version")
        .and_then(toml::Value::as_integer);
    if version.is_some_and(|version| version > i64::from(SETTINGS_SCHEMA_VERSION)) {
        // Writing this build's schema over a newer one would erase it.
        return Err(SettingsError::UnsupportedSchema(
            version
                .and_then(|version| u32::try_from(version).ok())
                .unwrap_or(u32::MAX),
        ));
    }
    if version != Some(i64::from(SETTINGS_SCHEMA_VERSION)) {
        return Ok(None);
    }
    normalize_current(&mut table);
    Ok(Some(table))
}

/// Copies every foreign setting in `current` into `document`, the settings
/// this build is about to write, and leaves out what this build only filled
/// in.
///
/// A setting this build replaced with its default keeps the file's value only
/// while this build still holds that default: a user who then chose a value
/// here meant it. A key inside a list entry follows the entry by its `id`, so
/// it survives entries being removed or reordered around it; an entry without
/// one keeps its keys only while it is unchanged at the same position. A
/// setting the file lacks stays out of it while this build still holds the
/// plain default it filled in.
fn keep_foreign_settings(current: &toml::Table, document: &mut toml::Value) {
    // What this build made of the file, as it would write it: `document`
    // differs from it exactly where a setting has changed since.
    let (baseline, decoded) = match decode_current(current.clone())
        .and_then(|decoded| Ok((written(&decoded.settings)?, decoded)))
    {
        Ok(decoded) => decoded,
        Err(error) => {
            tracing::warn!(%error, "settings.toml could not be read back; settings this build does not know are not kept");
            return;
        }
    };
    let current = toml::Value::Table(current.clone());
    let kept: Vec<(Vec<Segment>, toml::Value)> = decoded
        .foreign
        .iter()
        .filter_map(|setting| {
            let value = get(&current, &setting.path)?.clone();
            let target = locate(&baseline, document, &setting.path)?;
            (matches!(target.last(), Some(Segment::Key(_)))
                && get(document, &target) == get(&baseline, &setting.path))
            .then_some((target, value))
        })
        .collect();
    // Only a plain default stays out: a value a migration filled in, such as
    // an action left unbound because the file gave its chord to another, is
    // written so that it still holds once that chord is free.
    let defaults = written(&AppSettings::default()).ok();
    for path in &decoded.absent {
        if get(document, path) == get(&baseline, path)
            && defaults
                .as_ref()
                .is_some_and(|defaults| get(defaults, path) == get(&baseline, path))
            && let Some((Segment::Key(key), parent)) = path.split_last()
            && let Some(toml::Value::Table(table)) = get_mut(document, parent)
        {
            table.remove(key);
        }
    }
    // Chords the file will bind apart from what is kept. A newer build rejects
    // a file in which two actions share one, so a kept action gives up any
    // chord this build has bound since; kept actions never cost each other,
    // since the file already held them together. A kept action left with no
    // chord is not kept, so the file binds this build's chords for it instead,
    // which other kept actions must then give up in turn.
    let shortcuts = Segment::Key("keyboard_shortcuts".into());
    let is_action =
        |target: &[Segment]| matches!(target, [table, Segment::Key(_)] if *table == shortcuts);
    let mut unkept: Vec<&[Segment]> = Vec::new();
    let bound = loop {
        let bound: Vec<ShortcutBinding> = document
            .get("keyboard_shortcuts")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
            .filter(|(action, _)| {
                !kept.iter().any(|(target, _)| {
                    !unkept.contains(&target.as_slice())
                        && *target == [shortcuts.clone(), Segment::Key((*action).clone())]
                })
            })
            .filter_map(|(_, chords)| chords.as_array())
            .flatten()
            .filter_map(toml::Value::as_str)
            .filter_map(|chord| parse_shortcut(chord).ok())
            .collect();
        let emptied: Vec<&[Segment]> = kept
            .iter()
            .filter(|(target, value)| {
                is_action(target)
                    && !unkept.contains(&target.as_slice())
                    && value
                        .as_array()
                        .is_some_and(|chords| !chords.is_empty() && free(chords, &bound).is_empty())
            })
            .map(|(target, _)| target.as_slice())
            .collect();
        if emptied.is_empty() {
            break bound;
        }
        unkept.extend(emptied);
    };
    for (target, mut value) in kept.iter().cloned() {
        // An action left with no chord is left to the newer build to bind
        // again, which it may insist on.
        if unkept.contains(&target.as_slice()) {
            continue;
        }
        let Some((Segment::Key(key), parent)) = target.split_last() else {
            continue;
        };
        if is_action(&target)
            && let toml::Value::Array(chords) = &mut value
        {
            *chords = free(chords, &bound);
        }
        if let Some(toml::Value::Table(table)) = get_mut(document, parent) {
            table.insert(key.clone(), value);
        }
    }
}

/// The chords of `chords` that nothing in `bound` holds; one this build cannot
/// read is kept, since only a newer build can tell what it binds.
fn free(chords: &[toml::Value], bound: &[ShortcutBinding]) -> Vec<toml::Value> {
    chords
        .iter()
        .filter(|chord| {
            chord
                .as_str()
                .and_then(|chord| parse_shortcut(chord).ok())
                .is_none_or(|binding| !bound.contains(&binding))
        })
        .cloned()
        .collect()
}

/// `path`, a path into `baseline`, as the path to the same setting in
/// `document`.
fn locate(
    baseline: &toml::Value,
    document: &toml::Value,
    path: &[Segment],
) -> Option<Vec<Segment>> {
    let (last, parent) = path.split_last()?;
    let mut located = Vec::with_capacity(path.len());
    let (mut read, mut document) = (baseline, document);
    for segment in parent {
        let (next_read, next_document, segment) = match segment {
            Segment::Key(key) => (
                read.get(key.as_str())?,
                document.get(key.as_str())?,
                segment.clone(),
            ),
            Segment::Index(index) => {
                let entry = read.get(*index)?;
                let entries = document.as_array()?;
                let position = match entry.get("id") {
                    Some(id) => entries
                        .iter()
                        .position(|other| other.get("id") == Some(id))?,
                    None => (entries.get(*index)? == entry).then_some(*index)?,
                };
                (entry, &entries[position], Segment::Index(position))
            }
        };
        read = next_read;
        document = next_document;
        located.push(segment);
    }
    located.push(last.clone());
    Some(located)
}

fn get<'a>(value: &'a toml::Value, path: &[Segment]) -> Option<&'a toml::Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get(key.as_str()),
        Segment::Index(index) => value.get(*index),
    })
}

fn get_mut<'a>(value: &'a mut toml::Value, path: &[Segment]) -> Option<&'a mut toml::Value> {
    path.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get_mut(key.as_str()),
        Segment::Index(index) => value.get_mut(*index),
    })
}

fn migrate_legacy(path: &Path) -> Result<AppSettings, SettingsError> {
    let legacy_path = path.with_file_name("settings.json");
    reject_symlink_components(&legacy_path)?;
    match fs::symlink_metadata(&legacy_path) {
        Ok(_) => {
            let bytes = read_private_file(&legacy_path)?;
            let legacy = serde_json::from_slice::<LegacySettings>(&bytes)?;
            if legacy.schema_version != LEGACY_SETTINGS_SCHEMA_VERSION {
                return Err(SettingsError::UnsupportedSchema(legacy.schema_version));
            }
            let settings = AppSettings::from(legacy).validate()?;
            save_unlocked(path, &settings)?;
            let _ = fs::remove_file(legacy_path);
            Ok(settings)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AppSettings::default()),
        Err(error) => Err(error.into()),
    }
}

fn settings_parent(path: &Path) -> Result<&Path, SettingsError> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or(SettingsError::DirectoryUnavailable)
}

fn read_private_file(path: &Path) -> Result<Vec<u8>, SettingsError> {
    let parent = settings_parent(path)?;
    prepare_private_directory(parent)?;
    reject_symlink_components(path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    validate_owned_regular_file(path, &file.metadata()?)?;
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn prepare_private_directory(path: &Path) -> io::Result<()> {
    reject_symlink_components(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(PRIVATE_DIRECTORY_MODE);
            builder.create(path)?;
        }
        Err(error) => return Err(error),
    }
    reject_symlink_components(path)?;
    validate_owned_directory(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE))?;
    validate_owned_directory(path)
}

fn open_private_directory(path: &Path) -> io::Result<File> {
    reject_symlink_components(path)?;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() {
        return Err(unsafe_path_error(path, "expected a real directory"));
    }
    validate_owner(path, &metadata)?;
    Ok(directory)
}

fn reject_unsafe_destination(path: &Path) -> io::Result<()> {
    reject_symlink_components(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(unsafe_path_error(path, "symbolic links are not allowed"))
        }
        Ok(metadata) => validate_owned_regular_file(path, &metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn validate_owned_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(unsafe_path_error(path, "expected a real directory"));
    }
    validate_owner(path, &metadata)
}

fn validate_owned_regular_file(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(unsafe_path_error(path, "expected a regular file"));
    }
    validate_owner(path, metadata)
}

fn validate_owner(path: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let expected_uid = effective_uid();
    if metadata.uid() != expected_uid {
        return Err(unsafe_path_error(
            path,
            format!(
                "path is owned by uid {}, expected {expected_uid}",
                metadata.uid()
            ),
        ));
    }
    Ok(())
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and does not modify memory.
    unsafe { libc::geteuid() }
}

fn unsafe_path_error(path: &Path, message: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("unsafe settings path {}: {message}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    /// The desktop's theme, light or dark, as libcosmic applies it, both when
    /// the app first sets it and whenever the desktop sends another.
    #[cfg(feature = "ui")]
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

    /// The stock themes and the desktop's, as the shell applies them.
    #[cfg(feature = "ui")]
    fn stock_themes() -> [(&'static str, cosmic::Theme); 4] {
        let system = cosmic::Theme::dark();
        [
            ("Dark", AppTheme::Dark.resolve(&system)),
            ("Light", AppTheme::Light.resolve(&system)),
            ("System dark", applied_system_theme(true)),
            ("System light", applied_system_theme(false)),
        ]
    }

    /// Every opaque surface a stock theme paints: its three containers and
    /// the component fill on each.
    #[cfg(feature = "ui")]
    fn surfaces(theme: &cosmic::cosmic_theme::Theme) -> Vec<cosmic::iced::Color> {
        containers(theme)
            .flat_map(|container| [container.base.into(), container.component.base.into()])
            .collect()
    }

    /// The ground under a selected tab, toggle or row on each surface: the
    /// surface with the selected fill's share of its container's ink.
    #[cfg(feature = "ui")]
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

    #[cfg(feature = "ui")]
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
    fn azerty_shortcut_symbols_round_trip_through_labels_and_search() {
        for (input, canonical, cap) in [
            ('Ù', 'ù', "Ù"),
            ('é', 'é', "É"),
            ('§', '§', "§"),
            ('°', '°', "°"),
            ('£', '£', "£"),
            ('µ', 'µ', "µ"),
        ] {
            let input = format!("Ctrl+Shift+{input}");
            let binding = parse_shortcut(&input).unwrap();
            assert_eq!(binding.key, ShortcutKey::Character(canonical));
            let label = ShownChord::from(binding).label(ShortcutPlatform::Linux);
            assert_eq!(label, format!("Ctrl+Shift+{cap}"));
            assert_eq!(parse_shortcut(&label), Ok(binding));
            assert!(shortcut_search_keywords(&input).ends_with(cap));
        }
    }

    /// Attention is yellow in the stock themes, amber on a light one, seen on
    /// every surface, legible as text and never mistakable for the
    /// destructive red failures keep to themselves.
    #[cfg(feature = "ui")]
    #[test]
    fn stock_themes_paint_attention_a_legible_yellow_apart_from_failure() {
        use crate::design::{contrast, tone_text_color};
        for (theme, resolved) in stock_themes() {
            let cosmic = resolved.cosmic();
            let warning = cosmic.warning.base;
            // Yellow: red and green both well above blue, and close together.
            assert!(
                warning.blue < warning.green * 0.5 && (warning.red - warning.green).abs() < 0.3,
                "{theme} warning {warning:?} is not yellow"
            );
            let mark: cosmic::iced::Color = warning.into();
            let text = tone_text_color(&resolved, mark);
            // A glyph, frame or gauge needs the 3:1 of non-text UI, on a
            // bare surface and on a selected row or tab alike.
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
                // No darker than a mark needs: a gold darkened to read as text
                // on the pane read as olive in a 14px glyph.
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

    /// Where nobody chose an accent, the stock themes take the default soft
    /// blue in place of COSMIC's cyan, and it reads: as text on every
    /// surface, and as a focus ring, gauge or selection mark on a bare or
    /// selected one.
    #[cfg(feature = "ui")]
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
            // A suggested button's label on its accent fill.
            let button = &cosmic.accent_button;
            assert!(
                contrast(button.on.into(), button.base.into()) >= 4.5,
                "{theme} accent button label is illegible"
            );
        }
    }

    /// An accent someone chose stays: the desktop's, whether set in its
    /// settings or sent by its accent portal, even when it is the palette's
    /// own blue, and a named theme's.
    #[cfg(feature = "ui")]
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
        // Unchosen on a desktop that keeps other settings: they stay.
        let mut desktop = ThemeBuilder::dark();
        desktop.active_hint = 7;
        let kept = default_accent_unless_chosen(desktop.clone().build(), |_| Some(desktop.clone()));
        assert_eq!(kept.active_hint, 7);
        assert_eq!(kept.accent.base, default.accent.base);
        // A high-contrast palette stays high-contrast.
        let contrasted =
            default_accent_unless_chosen(ThemeBuilder::dark_high_contrast().build(), |_| None);
        assert!(contrasted.is_high_contrast);
        assert_eq!(contrasted.accent.base, default.accent.base);
        // Chosen in the desktop's settings, as the palette's own blue.
        let mut picked = ThemeBuilder::dark();
        picked.accent = Some(Srgb::new(blue.red, blue.green, blue.blue));
        let picked_theme = picked.clone().build();
        assert_eq!(
            default_accent_unless_chosen(picked_theme, |_| Some(picked.clone()))
                .accent
                .base,
            blue
        );
        // Chosen anywhere else: a portal's accent, or another colour.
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
        // A named theme keeps its palette's blue.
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

    /// A component's hover, selected and pressed states stand apart from its
    /// fill and lean toward its ink, in every theme the shell applies: a
    /// hovered menu item or a selected row on a popover is seen.
    #[cfg(feature = "ui")]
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

    /// A theme whose component states already lean toward the ink, as
    /// COSMIC's dark theme's do, keeps its hover and pressed states; only
    /// selected, which COSMIC gives the hover's color, moves a step on.
    #[cfg(feature = "ui")]
    #[test]
    fn component_states_that_lean_toward_the_ink_are_kept() {
        use cosmic::cosmic_theme::palette::Srgba;
        // The theme comes back through its serialized form, whose hex
        // colors round each channel to a 255th.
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

    /// In every theme, a selected component stands further off its fill than
    /// a hovered one, so a menu's chosen item and the item under the pointer
    /// never look alike.
    #[cfg(feature = "ui")]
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

    /// An opaque component whose states sit on its fill, as a desktop theme
    /// that lays a white overlay on a white fill makes them, has them moved
    /// toward the ink.
    #[cfg(feature = "ui")]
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
    fn language_server_initialization_options_round_trip_and_are_bounded() {
        let mut settings = AppSettings::default();
        let options = serde_json::json!({
            "checkOnSave": false,
            "cargo": {"extraArgs": ["--locked", "--offline"]}
        });
        settings.language_servers[0].initialization_options = Some(options.clone());
        let text = toml::to_string(&settings).unwrap();
        let decoded: AppSettings = toml::from_str(&text).unwrap();
        assert_eq!(
            decoded.language_servers[0].initialization_options,
            Some(options)
        );
        assert!(decoded.validate().is_ok());
        settings.language_servers[0].initialization_options =
            Some(serde_json::json!({"oversized": "x".repeat(1024 * 1024)}));
        assert!(settings.validate().is_err());
    }

    #[test]
    fn lsp_lifecycle_settings_reject_unbounded_or_zero_values() {
        for cap in [0, 65, usize::MAX] {
            let settings = AppSettings {
                lsp_max_sessions: cap,
                ..AppSettings::default()
            };
            assert!(settings.validate().is_err());
        }
        for timeout in [0, 604801, u64::MAX] {
            let settings = AppSettings {
                lsp_idle_timeout_seconds: timeout,
                ..AppSettings::default()
            };
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn editor_find_options_round_trip_with_disabled_language_servers() {
        let settings = AppSettings {
            language_servers: Vec::new(),
            editor_find_options: EditorFindOptions {
                case_sensitive: true,
                regex: true,
                whole_word: true,
            },
            editor_replace_preserve_case: true,
            ..AppSettings::default()
        };
        let serialized = toml::to_string(&settings).unwrap();
        let restored: AppSettings = toml::from_str(&serialized).unwrap();
        assert!(restored.language_servers.is_empty());
        assert_eq!(restored.editor_find_options, settings.editor_find_options);
        assert!(restored.editor_replace_preserve_case);
    }

    #[test]
    fn account_usage_display_defaults_to_left_and_round_trips_both_choices() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.account_usage_display, AccountUsageDisplay::Left);
        let mut legacy = toml::Value::try_from(&defaults).unwrap();
        legacy
            .as_table_mut()
            .unwrap()
            .remove("account_usage_display");
        let legacy: AppSettings = legacy.try_into().unwrap();
        assert_eq!(legacy.account_usage_display, AccountUsageDisplay::Left);

        for display in AccountUsageDisplay::ALL {
            let settings = AppSettings {
                account_usage_display: display,
                ..defaults.clone()
            };
            let encoded = toml::to_string(&settings).unwrap();
            assert!(encoded.contains(&format!("account_usage_display = {:?}", display.key())));
            let restored: AppSettings = toml::from_str(&encoded).unwrap();
            assert_eq!(restored.account_usage_display, display);
        }
    }

    #[test]
    fn account_usage_display_survives_another_windows_unrelated_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        save(&path, &base).unwrap();
        let mut first = base.clone();
        first.account_usage_display = AccountUsageDisplay::Used;
        save_merged(&path, &base, &first).unwrap();
        let mut second = base.clone();
        second.terminal_font_size = 18.0;
        save_merged(&path, &base, &second).unwrap();
        save_merged(&path, &base, &base).unwrap();
        let restored = load(&path).unwrap();
        assert_eq!(restored.account_usage_display, AccountUsageDisplay::Used);
        assert_eq!(restored.terminal_font_size, 18.0);
    }

    #[test]
    fn composer_status_bar_hides_branch_cost_and_schedule_by_default_and_round_trips() {
        let defaults = AppSettings::default();
        assert!(!defaults.composer_status_bar.branch);
        assert!(defaults.composer_status_bar.account);
        assert!(defaults.composer_status_bar.model);
        assert!(defaults.composer_status_bar.permissions);
        assert!(defaults.composer_status_bar.context);
        assert!(!defaults.composer_status_bar.cost);
        assert!(!defaults.composer_status_bar.schedule);
        for item in ComposerStatusBarItem::ALL {
            assert_eq!(
                defaults.composer_status_bar.shows(item),
                item.default_shown(),
                "{item:?}"
            );
        }

        // Absent table in older settings files falls back to defaults.
        let mut legacy = toml::Value::try_from(&defaults).unwrap();
        legacy.as_table_mut().unwrap().remove("composer_status_bar");
        let legacy: AppSettings = legacy.try_into().unwrap();
        assert_eq!(legacy.composer_status_bar, ComposerStatusBar::default());

        // Partial table preserves unspecified defaults.
        let mut partial_value = toml::Value::try_from(&defaults).unwrap();
        let mut partial_table = toml::map::Map::new();
        partial_table.insert("cost".into(), toml::Value::Boolean(true));
        partial_value.as_table_mut().unwrap().insert(
            "composer_status_bar".into(),
            toml::Value::Table(partial_table),
        );
        let partial: AppSettings = partial_value.try_into().unwrap();
        assert!(!partial.composer_status_bar.branch);
        assert!(partial.composer_status_bar.account);
        assert!(partial.composer_status_bar.model);
        assert!(partial.composer_status_bar.permissions);
        assert!(partial.composer_status_bar.context);
        assert!(partial.composer_status_bar.cost);
        assert!(!partial.composer_status_bar.schedule);

        // Every item toggles and round-trips through TOML.
        let mut custom = defaults.clone();
        for item in ComposerStatusBarItem::ALL {
            custom.composer_status_bar.set(item, !item.default_shown());
        }
        let encoded = toml::to_string(&custom).unwrap();
        let restored: AppSettings = toml::from_str(&encoded).unwrap();
        assert_eq!(restored.composer_status_bar, custom.composer_status_bar);

        // Survives another window's unrelated merged save.
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        save(&path, &defaults).unwrap();
        let mut first = defaults.clone();
        first.composer_status_bar.branch = true;
        first.composer_status_bar.cost = true;
        first.composer_status_bar.schedule = true;
        save_merged(&path, &defaults, &first).unwrap();
        let mut second = defaults.clone();
        second.terminal_font_size = 18.0;
        save_merged(&path, &defaults, &second).unwrap();
        let merged = load(&path).unwrap();
        assert!(merged.composer_status_bar.branch);
        assert!(merged.composer_status_bar.cost);
        assert!(merged.composer_status_bar.schedule);
        assert_eq!(merged.terminal_font_size, 18.0);
    }

    #[test]
    fn usage_preview_selection_round_trips_without_changing_legacy_defaults() {
        let mut previous_schema = toml::Value::try_from(AppSettings::default()).unwrap();
        previous_schema
            .as_table_mut()
            .unwrap()
            .remove("usage_preview_rows");
        let legacy: AppSettings = previous_schema.try_into().unwrap();
        assert!(legacy.usage_preview_rows.is_empty());
        let mut settings = AppSettings::default();
        settings.usage_preview_rows.insert(
            "claude".into(),
            vec![
                "window:five_hour".into(),
                "window:seven_day".into(),
                "window:seven_day_fable".into(),
            ],
        );
        settings
            .usage_preview_rows
            .insert("codex".into(), Vec::new());
        let decoded: AppSettings = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
        assert_eq!(decoded.usage_preview_rows, settings.usage_preview_rows);
    }

    /// Settings saved before Claude's live Fable window was renamed hold
    /// its retired key; loading them keeps that window in the status bar.
    #[test]
    fn loading_renames_retired_claude_preview_rows() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut document = toml::Value::try_from(AppSettings::default()).unwrap();
        document.as_table_mut().unwrap().insert(
            "usage_preview_rows".into(),
            toml::toml! {
                claude = [
                    "window:weekly_overage",
                    "window:session",
                    "window:weekly_scoped:Fable 5.1",
                    "credits",
                ]
                codex = ["window:weekly_overage"]
            }
            .into(),
        );
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .unwrap()
            .write_all(toml::to_string(&document).unwrap().as_bytes())
            .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.usage_preview_rows["claude"],
            ["window:weekly_scoped:Fable", "window:session", "credits"]
        );
        // Another provider's keys are its own.
        assert_eq!(
            loaded.usage_preview_rows["codex"],
            ["window:weekly_overage"]
        );
        save(&path, &loaded).unwrap();
        assert_eq!(
            load(&path).unwrap().usage_preview_rows,
            loaded.usage_preview_rows
        );
    }

    #[test]
    fn automatic_worktree_cleanup_is_opt_in_for_old_and_new_settings() {
        let defaults = super::AppSettings::default();
        assert!(!defaults.auto_delete_merged_worktrees);
        let mut table = toml::Value::try_from(defaults).unwrap();
        table
            .as_table_mut()
            .unwrap()
            .remove("auto_delete_merged_worktrees");
        let legacy: super::AppSettings = table.try_into().unwrap();
        assert!(!legacy.auto_delete_merged_worktrees);
        let mut enabled = legacy;
        enabled.auto_delete_merged_worktrees = true;
        let saved = toml::to_string(&enabled).unwrap();
        let restored: super::AppSettings = toml::from_str(&saved).unwrap();
        assert!(restored.auto_delete_merged_worktrees);
    }

    #[test]
    fn editor_font_inherits_terminal_until_overridden() {
        let mut settings = super::AppSettings {
            terminal_font_family: "Test Mono".into(),
            terminal_font_size: 19.0,
            ..super::AppSettings::default()
        };
        assert_eq!(settings.editor_font_family(), "Test Mono");
        assert_eq!(settings.editor_font_size(), 19.0);
        settings.editor_font_family = Some("Editor Mono".into());
        settings.editor_font_size = Some(16.0);
        assert_eq!(settings.editor_font_family(), "Editor Mono");
        assert_eq!(settings.editor_font_size(), 16.0);
        assert!(settings.confirm_multiline_paste);
        assert_eq!(
            settings.terminal_theme,
            crate::terminal::TerminalTheme::Auto
        );
        assert!(settings.validate().is_ok());
    }
    use super::*;

    #[test]
    fn native_chat_preferences_default_and_round_trip() {
        let mut table = toml::Value::try_from(AppSettings::default())
            .unwrap()
            .as_table()
            .unwrap()
            .clone();
        for key in [
            "chat_expand_tool_groups",
            "chat_content_fraction",
            "panes_side_by_side",
        ] {
            table.remove(key);
        }
        let legacy: AppSettings = toml::Value::Table(table).try_into().unwrap();
        assert!(!legacy.chat_expand_tool_groups);
        assert_eq!(legacy.chat_content_fraction, 0.5);
        assert_eq!(legacy.panes_side_by_side, DEFAULT_PANES_SIDE_BY_SIDE);
        let customized = AppSettings {
            chat_expand_tool_groups: true,
            chat_content_fraction: 0.75,
            panes_side_by_side: 4,
            ..legacy
        };
        let decoded: AppSettings = toml::from_str(&toml::to_string(&customized).unwrap()).unwrap();
        assert_eq!(decoded, customized);
        for invalid in [f32::NAN, 0.0, 1.1] {
            assert!(
                AppSettings {
                    chat_content_fraction: invalid,
                    ..customized.clone()
                }
                .validate()
                .is_err()
            );
        }
        for invalid in [0, 1, 9] {
            assert!(
                AppSettings {
                    panes_side_by_side: invalid,
                    ..customized.clone()
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn invalid_pane_preferences_fall_back_without_losing_other_settings() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = path_in(&directory);
        let defaults = AppSettings::default();
        let mut document = toml::Table::try_from(AppSettings {
            default_column_fraction: 0.6,
            ..defaults.clone()
        })
        .unwrap();
        document.insert("chat_content_fraction".into(), 1.5.into());
        document.insert("panes_side_by_side".into(), 12.into());
        fs::write(&path, toml::to_string(&document).unwrap()).unwrap();

        let loaded = load_detailed(&path).unwrap();
        assert_eq!(
            loaded.settings.chat_content_fraction,
            defaults.chat_content_fraction
        );
        assert_eq!(
            loaded.settings.panes_side_by_side,
            defaults.panes_side_by_side
        );
        assert_eq!(loaded.settings.default_column_fraction, 0.6);
        let notes = loaded.set_aside().collect::<Vec<_>>();
        assert_eq!(notes.len(), 2, "{notes:?}");
        for (key, reason) in [
            (
                "chat_content_fraction",
                "chat_content_fraction must be between 0.25 and 1.0",
            ),
            (
                "panes_side_by_side",
                "panes_side_by_side must be between 2 and 8",
            ),
        ] {
            assert!(
                notes
                    .iter()
                    .any(|note| note.contains(&format!("“{key}”")) && note.contains(reason)),
                "{notes:?}"
            );
        }
    }

    /// Earlier builds kept one width for new terminals and browsers and
    /// another for new native panes. Every new pane now takes the one width:
    /// a native width the person chose wins, since native panes are the ones
    /// they open most, and the retired key leaves the file.
    #[test]
    fn the_native_pane_width_folds_into_the_one_new_pane_width() {
        let load_with = |column: f64, native: Option<toml::Value>| {
            let directory = tempfile::tempdir_in("/var/tmp").unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("default_column_fraction".into(), column.into());
            if let Some(native) = native {
                document.insert("default_native_pane_fraction".into(), native);
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.set_aside().count(), 0);
            save(&path, &loaded.settings).unwrap();
            let written = fs::read_to_string(&path).unwrap();
            assert!(
                !written.contains("default_native_pane_fraction"),
                "{written}"
            );
            assert_eq!(load(&path).unwrap(), loaded.settings);
            loaded.settings.default_column_fraction
        };

        assert_eq!(load_with(0.7, None), 0.7);
        assert_eq!(load_with(0.7, Some(0.5.into())), 0.7, "the default yields");
        assert_eq!(load_with(0.5, Some(0.65.into())), 0.65);
        assert_eq!(
            load_with(0.7, Some(0.4.into())),
            0.4,
            "a chosen native width wins"
        );
        assert_eq!(load_with(0.5, Some(1.into())), 1.0);
        assert_eq!(load_with(0.7, Some(1.5.into())), 0.7, "never a valid width");
        assert_eq!(load_with(0.7, Some("wide".into())), 0.7);
    }

    #[test]
    fn notification_preferences_default_for_existing_files_and_roundtrip() {
        let mut settings = AppSettings::default();
        let mut old: toml::Table = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
        old.remove("notifications");
        let restored: AppSettings = toml::from_str(&toml::to_string(&old).unwrap()).unwrap();
        assert_eq!(
            restored.notifications,
            crate::notifications::Preferences::default()
        );
        settings.notifications.enabled = false;
        settings.notifications.while_focused = true;
        let restored: AppSettings = toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.notifications, settings.notifications);
    }
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn path_in(directory: &tempfile::TempDir) -> PathBuf {
        directory.path().join("settings.toml")
    }

    #[test]
    fn default_panes_are_independent_and_roundtrip_with_stable_keys() {
        for worktree in DefaultPane::ALL {
            for channel in DefaultPane::ALL {
                let settings = AppSettings {
                    default_worktree_pane: worktree,
                    default_channel_pane: channel,
                    ..AppSettings::default()
                };
                let written = toml::to_string(&settings).unwrap();
                assert!(
                    written.contains(&format!("default_worktree_pane = \"{}\"", worktree.key()))
                );
                assert!(written.contains(&format!("default_channel_pane = \"{}\"", channel.key())));
                assert_eq!(toml::from_str::<AppSettings>(&written).unwrap(), settings);
                assert_eq!(DefaultPane::from_key(worktree.key()), Some(worktree));
            }
        }
    }

    #[test]
    fn settings_without_default_panes_open_native_chat_in_both_contexts() {
        let mut previous = toml::Value::try_from(AppSettings::default()).unwrap();
        let table = previous.as_table_mut().unwrap();
        table.remove("default_worktree_pane");
        table.remove("default_channel_pane");
        let restored: AppSettings = previous.try_into().unwrap();
        assert_eq!(restored.default_worktree_pane, DefaultPane::NativeChat);
        assert_eq!(restored.default_channel_pane, DefaultPane::NativeChat);
    }

    #[test]
    fn app_themes_roundtrip_without_changing_editor_or_terminal_palettes() {
        for app_theme in AppTheme::ALL {
            let settings = AppSettings {
                app_theme,
                ..AppSettings::default()
            };
            let restored: AppSettings =
                toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
            assert_eq!(restored, settings);
            assert_eq!(AppTheme::from_key(app_theme.key()), Some(app_theme));
        }
    }

    #[test]
    fn terminals_following_the_app_theme_take_a_named_themes_palette() {
        use crate::terminal::{PaneColors, TerminalTheme, ThemeColor};
        let named = [
            (AppTheme::CatppuccinMocha, TerminalTheme::CatppuccinMocha),
            (AppTheme::CatppuccinLatte, TerminalTheme::CatppuccinLatte),
            (AppTheme::Dracula, TerminalTheme::Dracula),
            (AppTheme::Nord, TerminalTheme::Nord),
            (AppTheme::TokyoNight, TerminalTheme::TokyoNight),
            (AppTheme::GruvboxDark, TerminalTheme::GruvboxDark),
            (AppTheme::SolarizedLight, TerminalTheme::SolarizedLight),
        ];
        for app_theme in AppTheme::ALL {
            let expected = named
                .iter()
                .find(|(named, _)| *named == app_theme)
                .map(|(_, terminal)| *terminal);
            assert_eq!(app_theme.terminal_theme(), expected, "{app_theme:?}");
        }

        let settings = |app_theme, terminal_theme| AppSettings {
            app_theme,
            terminal_theme,
            ..AppSettings::default()
        };
        let color = |hex: u32| ThemeColor::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
        let dark_pane = PaneColors {
            background: color(0x1b1b1b),
            foreground: color(0xe6e6e6),
        };
        let light_pane = PaneColors {
            background: color(0xd7d7d7),
            foreground: color(0x1b1b1b),
        };
        assert_eq!(AppSettings::default().terminal_theme, TerminalTheme::Auto);
        for (app_theme, palette) in named {
            let auto = settings(app_theme, TerminalTheme::Auto);
            for pane in [dark_pane, light_pane] {
                assert_eq!(
                    auto.effective_terminal_theme(|| pane),
                    palette,
                    "{app_theme:?}"
                );
            }
        }
        for app_theme in [AppTheme::System, AppTheme::Dark, AppTheme::Light] {
            let auto = settings(app_theme, TerminalTheme::Auto);
            for (pane, preset) in [
                (dark_pane, TerminalTheme::Dark),
                (light_pane, TerminalTheme::Light),
            ] {
                assert_eq!(
                    auto.effective_terminal_theme(|| pane),
                    TerminalTheme::Custom(preset.palette().on_pane(pane)),
                    "{app_theme:?}"
                );
            }
        }

        let custom = TerminalTheme::Custom(TerminalTheme::Nord.palette());
        let chosen = TerminalTheme::PRESETS
            .iter()
            .map(|(theme, _, _)| *theme)
            .filter(|theme| *theme != TerminalTheme::Auto)
            .chain([custom]);
        for terminal_theme in chosen {
            for app_theme in AppTheme::ALL {
                for pane in [dark_pane, light_pane] {
                    assert_eq!(
                        settings(app_theme, terminal_theme).effective_terminal_theme(|| pane),
                        terminal_theme,
                        "{app_theme:?} with {terminal_theme:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn editor_syntax_themes_are_written_with_their_key_and_read_either_spelling() {
        for &theme in EditorSyntaxTheme::ALL {
            let settings = AppSettings {
                editor_syntax_theme: theme,
                ..AppSettings::default()
            };
            let written = toml::to_string(&settings).unwrap();
            assert!(
                written.contains(&format!("editor_syntax_theme = \"{}\"", theme.key())),
                "{written}"
            );
            let restored: AppSettings = toml::from_str(&written).unwrap();
            assert_eq!(restored.editor_syntax_theme, theme);
        }
        let earlier = toml::to_string(&AppSettings::default()).unwrap().replace(
            "editor_syntax_theme = \"auto\"",
            "editor_syntax_theme = \"inspired_git_hub\"",
        );
        let restored: AppSettings = toml::from_str(&earlier).unwrap();
        assert_eq!(
            restored.editor_syntax_theme,
            EditorSyntaxTheme::InspiredGitHub
        );
    }

    #[test]
    fn match_app_syntax_takes_a_named_app_themes_palette_and_choices_stay_as_chosen() {
        let chosen = [
            (EditorSyntaxTheme::SolarizedDark, SyntaxTheme::SolarizedDark),
            (EditorSyntaxTheme::Mocha, SyntaxTheme::Mocha),
            (EditorSyntaxTheme::Ocean, SyntaxTheme::Ocean),
            (EditorSyntaxTheme::Eighties, SyntaxTheme::Eighties),
            (
                EditorSyntaxTheme::InspiredGitHub,
                SyntaxTheme::InspiredGitHub,
            ),
        ];
        assert_eq!(chosen.len() + 1, EditorSyntaxTheme::ALL.len());
        for app_theme in AppTheme::ALL {
            let settings = |editor_syntax_theme| AppSettings {
                app_theme,
                editor_syntax_theme,
                ..AppSettings::default()
            };
            let auto = settings(EditorSyntaxTheme::Auto).syntax_theme();
            match app_theme {
                AppTheme::System | AppTheme::Dark | AppTheme::Light => {
                    assert_eq!(auto, SyntaxTheme::Auto, "{app_theme:?}");
                }
                named => {
                    assert!(named.terminal_theme().is_some(), "{named:?}");
                    assert_eq!(auto, SyntaxTheme::App(named));
                }
            }
            for (setting, expected) in chosen {
                assert_eq!(
                    settings(setting).syntax_theme(),
                    expected,
                    "{app_theme:?} {setting:?}"
                );
            }
        }
        assert_eq!(
            SyntaxTheme::from(EditorSyntaxTheme::default()),
            SyntaxTheme::default()
        );
    }

    #[test]
    fn settings_lock_releases_despite_a_copied_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let lock_path = path.with_extension("toml.lock");
        let probe = || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
        };
        let lock = settings_lock(&path).unwrap();
        // A fork that has not reached exec yet holds a copy of this
        // description; closing the owner's file alone would leave the lock
        // held by that copy until the child execs or exits.
        let copied = lock.try_clone().unwrap();
        assert!(probe().is_err(), "the held lock must refuse a probe");
        drop(lock);
        assert!(
            probe().is_ok(),
            "ending the scope must release the lock despite the copied descriptor"
        );
        drop(copied);
    }

    #[test]
    fn palette_recents_survive_save_and_old_settings_default_to_empty() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut settings = AppSettings {
            palette_recents: vec!["command:open_settings".into(), "pane:original".into()],
            ..AppSettings::default()
        };
        save(&path, &settings).unwrap();
        assert_eq!(
            load(&path).unwrap().palette_recents,
            settings.palette_recents
        );
        let mut legacy = toml::Value::try_from(&settings).unwrap();
        legacy.as_table_mut().unwrap().remove("palette_recents");
        let restored: AppSettings = legacy.try_into().unwrap();
        assert!(restored.palette_recents.is_empty());
        settings.palette_recents = vec![
            String::new(),
            "command:open_settings".into(),
            "command:open_settings".into(),
            "x".repeat(129),
        ];
        settings
            .palette_recents
            .extend((0..30).map(|i| format!("pane:{i}")));
        let validated = settings.validate().unwrap();
        assert_eq!(validated.palette_recents.len(), 24);
        assert_eq!(validated.palette_recents[0], "command:open_settings");
        assert_eq!(validated.palette_recents[1], "pane:0");
    }

    #[test]
    fn browser_preference_and_both_gestures_are_independent_and_persist() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for destination in [
            LinkOpenDestination::SystemDefault,
            LinkOpenDestination::IntegratedBrowser,
        ] {
            for system_gesture in [
                LinkOpenGesture::ControlClick,
                LinkOpenGesture::ControlShiftClick,
            ] {
                let settings = AppSettings {
                    link_open_destination: destination,
                    link_open_gesture: system_gesture,
                    ..AppSettings::default()
                };
                save(&path, &settings).unwrap();
                let settings = load(&path).unwrap();
                assert_eq!(settings.link_destination(None), destination);
                assert_eq!(
                    settings.link_destination(Some(system_gesture)),
                    LinkOpenDestination::SystemDefault
                );
                let other = match system_gesture {
                    LinkOpenGesture::ControlClick => LinkOpenGesture::ControlShiftClick,
                    LinkOpenGesture::ControlShiftClick => LinkOpenGesture::ControlClick,
                };
                assert_eq!(
                    settings.link_destination(Some(other)),
                    LinkOpenDestination::IntegratedBrowser
                );
            }
        }
    }

    #[test]
    fn custom_terminal_palette_survives_preset_switches_and_file_edits() {
        use crate::terminal::{TerminalTheme, ThemeColor};
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let palette = TerminalTheme::Dracula.palette();
        let mut settings = AppSettings {
            terminal_theme: TerminalTheme::Custom(palette),
            ..AppSettings::default()
        }
        .validate()
        .unwrap();
        save(&path, &settings).unwrap();
        settings = load(&path).unwrap();
        assert_eq!(settings.custom_terminal_theme, Some(palette));
        settings.terminal_theme = TerminalTheme::Nord;
        save(&path, &settings).unwrap();
        settings = load(&path).unwrap();
        assert_eq!(settings.custom_terminal_theme, Some(palette));
        settings.terminal_theme = TerminalTheme::Custom(settings.custom_terminal_theme.unwrap());
        save(&path, &settings).unwrap();
        let mut document: toml::Value =
            toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        document["custom_terminal_theme"]["background"] = toml::Value::String("#112233".into());
        fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
        let reloaded = load(&path).unwrap();
        let mut edited = palette;
        edited.background = ThemeColor(0x112233);
        assert_eq!(reloaded.terminal_theme, TerminalTheme::Custom(edited));
        assert_eq!(reloaded.custom_terminal_theme, Some(edited));
    }

    #[test]
    fn concurrent_windows_merge_unrelated_preferences_and_stale_close_is_inert() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        save(&path, &base).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            for (font, theme) in [(Some(19.0), None), (None, Some(AppTheme::Light))] {
                let base = &base;
                let path = &path;
                let barrier = barrier.clone();
                scope.spawn(move || {
                    let mut edited = base.clone();
                    if let Some(font) = font {
                        edited.terminal_font_size = font;
                    }
                    if let Some(theme) = theme {
                        edited.app_theme = theme;
                    }
                    barrier.wait();
                    save_merged(path, base, &edited).unwrap();
                });
            }
        });
        save_merged(&path, &base, &base).unwrap();
        let restored = load(&path).unwrap();
        assert_eq!(restored.terminal_font_size, 19.0);
        assert_eq!(restored.app_theme, AppTheme::Light);
    }

    #[test]
    fn a_stale_windows_shortcut_save_wins_the_chord_another_window_bound() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        save(&path, &base).unwrap();

        let mut a = base.clone();
        a.keyboard_shortcuts.command_palette = vec!["Ctrl+K".into()];
        // An unrelated binding of A's must survive B winning the chord.
        a.keyboard_shortcuts.cycle_pane_width = vec!["Alt+Shift+X".into()];
        save_merged(&path, &base, &a).unwrap();

        let mut b = base.clone();
        b.keyboard_shortcuts.search_projects = vec!["Ctrl+K".into()];
        save_merged(&path, &base, &b).unwrap();

        let restored = load(&path).unwrap();
        assert_eq!(restored.keyboard_shortcuts.search_projects, ["Ctrl+K"]);
        assert_eq!(
            restored.keyboard_shortcuts.command_palette,
            base.keyboard_shortcuts.command_palette
        );
        assert_eq!(
            restored.keyboard_shortcuts.cycle_pane_width,
            ["Alt+Shift+X"]
        );
    }

    #[test]
    fn after_winning_a_chord_a_windows_unrelated_save_still_succeeds() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        save(&path, &base).unwrap();

        let mut a = base.clone();
        a.keyboard_shortcuts.command_palette = vec!["Ctrl+K".into()];
        save_merged(&path, &base, &a).unwrap();

        let mut b = base.clone();
        b.keyboard_shortcuts.search_projects = vec!["Ctrl+K".into()];
        save_merged(&path, &base, &b).unwrap();
        let won = load(&path).unwrap();

        let mut b2 = b.clone();
        b2.terminal_font_size = 19.0;
        save_merged(&path, &b, &b2).unwrap();

        let restored = load(&path).unwrap();
        assert_eq!(restored.terminal_font_size, 19.0);
        assert_eq!(restored.keyboard_shortcuts, won.keyboard_shortcuts);
        assert_eq!(restored.keyboard_shortcuts.search_projects, ["Ctrl+K"]);
        assert_eq!(
            restored.keyboard_shortcuts.command_palette,
            base.keyboard_shortcuts.command_palette
        );
    }

    #[test]
    fn a_conflict_inside_one_windows_own_table_is_still_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        save(&path, &base).unwrap();
        let before = fs::read(&path).unwrap();

        let mut desired = base.clone();
        desired.keyboard_shortcuts.command_palette = vec!["Ctrl+K".into()];
        desired.keyboard_shortcuts.search_projects = vec!["Ctrl+K".into()];
        assert!(matches!(
            save_merged(&path, &base, &desired),
            Err(SettingsError::InvalidShortcut(
                "keyboard shortcuts must not conflict"
            ))
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn yielding_reaches_a_conflict_free_table_through_chained_conflicts() {
        let preferred = KeyboardShortcuts::default();
        let mut merged = preferred.clone();
        merged.new_terminal = vec!["Ctrl+K".into()];
        merged.new_channel = vec!["Ctrl+K".into()];
        merged.clone_pane = preferred.new_channel.clone();

        merged.yield_conflicts_to(&preferred);

        assert!(merged.fault().is_none());
        assert_eq!(merged.new_terminal, preferred.new_terminal);
        assert_eq!(merged.new_channel, preferred.new_channel);
        assert_eq!(merged.clone_pane, preferred.clone_pane);
    }

    #[test]
    fn unrelated_save_from_a_stale_window_keeps_another_windows_cleared_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let project = crate::model::ProjectId::new();
        let other_project = crate::model::ProjectId::new();
        let mut base = AppSettings {
            editor_font_size: Some(18.0),
            ..AppSettings::default()
        };
        base.sidebar_worktree_overrides
            .insert(project, SidebarWorktrees::Expanded);
        save(&path, &base).unwrap();

        let mut cleared = base.clone();
        cleared.editor_font_size = None;
        cleared.sidebar_worktree_overrides.remove(&project);
        save_merged(&path, &base, &cleared).unwrap();

        let mut stale = base.clone();
        stale.app_theme = AppTheme::Light;
        stale
            .sidebar_worktree_overrides
            .insert(other_project, SidebarWorktrees::Hidden);
        save_merged(&path, &base, &stale).unwrap();

        let restored = load(&path).unwrap();
        assert_eq!(restored.editor_font_size, None);
        assert!(!restored.sidebar_worktree_overrides.contains_key(&project));
        assert_eq!(restored.app_theme, AppTheme::Light);
        assert_eq!(
            restored.sidebar_worktree_overrides.get(&other_project),
            Some(&SidebarWorktrees::Hidden)
        );
    }

    #[test]
    fn a_value_this_window_sets_replaces_another_windows_clear() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings {
            editor_font_size: Some(18.0),
            ..AppSettings::default()
        };
        save(&path, &base).unwrap();
        let cleared = AppSettings {
            editor_font_size: None,
            ..base.clone()
        };
        save_merged(&path, &base, &cleared).unwrap();
        let resized = AppSettings {
            editor_font_size: Some(14.0),
            ..base.clone()
        };
        save_merged(&path, &base, &resized).unwrap();
        assert_eq!(load(&path).unwrap().editor_font_size, Some(14.0));
    }

    #[test]
    fn a_palette_is_saved_whole_rather_than_merged_color_by_color() {
        use crate::terminal::{TerminalTheme, ThemeColor};
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let palette = TerminalTheme::Dracula.palette();
        let base = AppSettings {
            terminal_theme: TerminalTheme::Custom(palette),
            ..AppSettings::default()
        }
        .validate()
        .unwrap();
        save(&path, &base).unwrap();

        let mut first = palette;
        first.background = ThemeColor(0x112233);
        let first = AppSettings {
            terminal_theme: TerminalTheme::Custom(first),
            custom_terminal_theme: Some(first),
            ..base.clone()
        };
        save_merged(&path, &base, &first).unwrap();
        let mut second = palette;
        second.foreground = ThemeColor(0x445566);
        let second = AppSettings {
            terminal_theme: TerminalTheme::Custom(second),
            custom_terminal_theme: Some(second),
            ..base.clone()
        };
        save_merged(&path, &base, &second).unwrap();

        let restored = load(&path).unwrap();
        assert_eq!(restored.terminal_theme, second.terminal_theme);
        assert_eq!(restored.custom_terminal_theme, second.custom_terminal_theme);
    }

    #[test]
    fn a_changed_entry_another_window_removed_is_written_whole() {
        let base: toml::Value = toml::toml! {
            [entries.kept]
            size = 1
            shape = "round"
        }
        .into();
        let mut desired = base.clone();
        desired["entries"]["kept"]["size"] = 2.into();
        let mut current: toml::Value = toml::toml! { [entries] }.into();
        merge_changed_fields(&base, &desired, &mut current, MergePolicy::Nested);
        assert_eq!(current, desired);
    }

    #[test]
    fn sidebar_worktree_preferences_round_trip_default_and_merge_per_project() {
        use SidebarWorktrees::*;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let first = crate::model::ProjectId::new();
        let second = crate::model::ProjectId::new();
        let base = AppSettings::default();
        let mut legacy = toml::Value::try_from(&base).unwrap();
        legacy.as_table_mut().unwrap().remove("sidebar_worktrees");
        legacy
            .as_table_mut()
            .unwrap()
            .remove("sidebar_worktree_overrides");
        let legacy: AppSettings = legacy.try_into().unwrap();
        assert_eq!(legacy.sidebar_worktrees, Hidden);
        assert_eq!(legacy.sidebar_worktrees_when_shown, Grouped);
        assert!(legacy.sidebar_worktree_overrides.is_empty());
        save(&path, &base).unwrap();
        let mut one = base.clone();
        one.sidebar_worktrees = Expanded;
        one.sidebar_worktree_overrides.insert(first, Expanded);
        save_merged(&path, &base, &one).unwrap();
        let mut two = base.clone();
        two.sidebar_worktree_overrides.insert(second, Grouped);
        save_merged(&path, &base, &two).unwrap();
        let saved = load(&path).unwrap();
        assert_eq!(saved.sidebar_worktrees, Expanded);
        assert_eq!(
            saved.sidebar_worktree_overrides.get(&first),
            Some(&Expanded)
        );
        assert_eq!(
            saved.sidebar_worktree_overrides.get(&second),
            Some(&Grouped)
        );
        one.sidebar_worktree_overrides.remove(&first);
        let mut one_base = base.clone();
        one_base.sidebar_worktrees = Expanded;
        one_base.sidebar_worktree_overrides.insert(first, Expanded);
        save_merged(&path, &one_base, &one).unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.sidebar_worktree_overrides.contains_key(&first));
        assert_eq!(
            saved.sidebar_worktree_overrides.get(&second),
            Some(&Grouped)
        );
        assert_eq!(saved.sidebar_worktrees, Expanded);
    }

    #[test]
    fn absent_settings_use_defaults_without_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);

        assert_eq!(load(&path).unwrap(), AppSettings::default());
        assert_eq!(load(&path).unwrap().default_column_fraction, 0.5);
        assert!(!path.exists());
    }

    #[test]
    fn toml_round_trip_preserves_every_value() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let settings = AppSettings {
            max_hot_cards: 9,
            hibernation_delay_ms: 1_234,
            app_theme: AppTheme::Light,
            ui_scale: 1.2,
            terminal_line_height: 1.5,
            terminal_padding: 12.0,
            terminal_scroll_size: 4,
            terminal_scroll_speed: 1.75,
            terminal_cursor_style: TerminalCursorStyle::Beam,
            terminal_theme: crate::terminal::TerminalTheme::Light,
            terminal_font_size: 16.5,
            terminal_font_family: "Fira Code".to_owned(),
            sidebar_width: 360.0,
            inspector_width: 404.0,
            default_column_fraction: 0.55,
            managed_worktree_directory: "../managed trees/".to_owned(),
            worktree_sort: WorktreeSort::Oldest,
            focus_follows_mouse: true,
            confirm_terminal_close: false,
            relaunch_agents_on_upgrade: false,
            ..AppSettings::default()
        };

        save(&path, &settings).unwrap();

        assert_eq!(load(&path).unwrap(), settings);
        let decoded: AppSettings = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(decoded, settings);
    }
    #[test]
    fn settings_without_interaction_preferences_keep_defaults_and_custom_width() {
        let mut old = toml::Value::try_from(AppSettings {
            default_column_fraction: 0.65,
            ..AppSettings::default()
        })
        .unwrap();
        let table = old.as_table_mut().unwrap();
        table.remove("confirm_terminal_close");
        table.remove("focus_follows_mouse");
        table.remove("relaunch_agents_on_upgrade");
        let decoded: AppSettings = old.try_into().unwrap();
        assert!(decoded.confirm_terminal_close);
        assert!(decoded.focus_follows_mouse);
        assert!(decoded.relaunch_agents_on_upgrade);
        assert_eq!(decoded.default_column_fraction, 0.65);
    }

    #[test]
    fn the_daemon_reads_only_whether_to_resume_after_a_reboot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        assert_eq!(resume_sessions_after_reboot(&path), Ok(false));
        fs::write(&path, "terminal_font_size = 12.0\n").unwrap();
        assert_eq!(resume_sessions_after_reboot(&path), Ok(false));
        let settings = AppSettings {
            resume_sessions_after_reboot: true,
            ..AppSettings::default()
        };
        save(&path, &settings).unwrap();
        assert_eq!(resume_sessions_after_reboot(&path), Ok(true));
        fs::write(&path, "resume_sessions_after_reboot = \"yes\"\n").unwrap();
        assert!(resume_sessions_after_reboot(&path).is_err());
        fs::write(&path, "resume_sessions_after_reboot = true\n[").unwrap();
        assert!(resume_sessions_after_reboot(&path).is_err());
        assert!(resume_sessions_after_reboot(directory.path()).is_err());
    }

    #[test]
    fn the_daemon_reads_the_saved_commit_credit_setting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let read = || boolean_preference(&path, crate::agent::coauthor::SETTING, false);
        assert_eq!(read(), Ok(false));
        save(&path, &AppSettings::default()).unwrap();
        assert_eq!(read(), Ok(false));
        let settings = AppSettings {
            credit_cagents_in_commits: true,
            ..AppSettings::default()
        };
        save(&path, &settings).unwrap();
        assert_eq!(read(), Ok(true));
    }

    /// `cagents daemon boot enable --resume-sessions` changes that one
    /// setting: the others, and ones a newer build wrote, stay as they were.
    #[test]
    fn saving_whether_to_resume_after_a_reboot_keeps_every_other_setting() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut chosen = AppSettings {
            show_status_bar: false,
            terminal_font_size: 15.0,
            ..AppSettings::default()
        };
        chosen.providers.insert("future_agent".into(), false);
        save(&path, &chosen).unwrap();
        let mut document: toml::Table =
            toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        document.insert("future_preference".into(), "kept".into());
        fs::write(&path, toml::to_string(&document).unwrap()).unwrap();

        save_resume_sessions_after_reboot(&path, true).unwrap();
        assert_eq!(resume_sessions_after_reboot(&path), Ok(true));
        let saved = load(&path).unwrap();
        assert_eq!(
            saved,
            AppSettings {
                resume_sessions_after_reboot: true,
                ..chosen.clone()
            }
        );
        let written: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.get("future_preference"), Some(&"kept".into()));

        save_resume_sessions_after_reboot(&path, false).unwrap();
        assert_eq!(resume_sessions_after_reboot(&path), Ok(false));
        assert_eq!(load(&path).unwrap(), chosen);
        let written: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.get("future_preference"), Some(&"kept".into()));

        // Without a file, it starts one this build reads whole.
        let fresh = directory.path().join("fresh").join("settings.toml");
        save_resume_sessions_after_reboot(&fresh, true).unwrap();
        assert_eq!(
            load(&fresh).unwrap(),
            AppSettings {
                resume_sessions_after_reboot: true,
                ..AppSettings::default()
            }
        );
        // A file it cannot read is left alone rather than replaced.
        fs::write(&path, "schema_version = 3\n[").unwrap();
        assert!(save_resume_sessions_after_reboot(&path, true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "schema_version = 3\n[");
    }

    #[test]
    fn managed_directory_remains_backward_compatible_and_rejects_unusable_paths() {
        let defaults = AppSettings::default();
        let mut old = toml::Value::try_from(&defaults).unwrap();
        old.as_table_mut()
            .unwrap()
            .remove("managed_worktree_directory");
        let decoded: AppSettings = old.try_into().unwrap();
        assert_eq!(decoded.managed_worktree_directory, ".worktrees/");
        for path in ["", "  ", "trees\nelsewhere", "trees\0elsewhere"] {
            assert!(
                AppSettings {
                    managed_worktree_directory: path.into(),
                    ..defaults.clone()
                }
                .validate()
                .is_err()
            );
        }
        let absolute = AppSettings {
            managed_worktree_directory: "/srv/managed trees/".into(),
            ..defaults
        }
        .validate()
        .unwrap();
        let encoded = toml::to_string(&absolute).unwrap();
        assert_eq!(toml::from_str::<AppSettings>(&encoded).unwrap(), absolute);
    }

    #[test]
    fn prose_wraps_by_default_and_code_only_when_every_line_wraps() {
        let wrap = AppSettings::default().editor_wrap();
        assert!(wrap.wraps(true));
        assert!(!wrap.wraps(false));
        let everything = EditorWrap {
            lines: true,
            prose: false,
        };
        assert!(everything.wraps(true) && everything.wraps(false));
        assert!(!EditorWrap::default().wraps(true));
    }

    #[test]
    fn old_settings_keep_lines_unwrapped_and_wrap_choice_survives_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let defaults = AppSettings::default();
        save(&path, &defaults).unwrap();
        let mut old = toml::Value::try_from(&defaults).unwrap();
        old.as_table_mut().unwrap().remove("editor_wrap_lines");
        old.as_table_mut().unwrap().remove("editor_wrap_prose");
        old.as_table_mut().unwrap().remove("diff_hide_unchanged");
        fs::write(&path, toml::to_string(&old).unwrap()).unwrap();
        let mut settings = load(&path).unwrap();
        assert!(!settings.editor_wrap_lines);
        // Prose wraps for a settings file from before the choice existed.
        assert!(settings.editor_wrap_prose);
        assert!(settings.diff_hide_unchanged);
        settings.editor_wrap_lines = true;
        settings.editor_wrap_prose = false;
        settings.diff_hide_unchanged = false;
        save(&path, &settings).unwrap();
        assert!(load(&path).unwrap().editor_wrap_lines);
        assert!(!load(&path).unwrap().editor_wrap_prose);
        assert!(!load(&path).unwrap().diff_hide_unchanged);
    }

    #[test]
    fn a_file_written_before_the_font_family_key_existed_loads_with_the_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let document = toml::to_string(&AppSettings::default()).unwrap();
        let without_family: String = document
            .lines()
            .filter(|line| !line.starts_with("terminal_font_family"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert!(!without_family.contains("terminal_font_family"));
        fs::write(&path, without_family).unwrap();

        assert_eq!(load(&path).unwrap(), AppSettings::default());
    }

    #[test]
    fn worktree_changes_icons_default_on_and_persist_when_disabled() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let defaults = AppSettings::default();
        let document = toml::to_string(&defaults).unwrap();
        let legacy = document
            .lines()
            .filter(|line| !line.starts_with("show_worktree_changes_icons"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, legacy).unwrap();
        assert!(load(&path).unwrap().show_worktree_changes_icons);
        let disabled = AppSettings {
            show_worktree_changes_icons: false,
            ..defaults
        };
        fs::write(&path, toml::to_string(&disabled).unwrap()).unwrap();
        assert!(!load(&path).unwrap().show_worktree_changes_icons);
    }

    #[test]
    fn existing_settings_keep_preferences_when_appearance_keys_are_absent() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let settings = AppSettings {
            terminal_font_size: 19.0,
            sidebar_width: 350.0,
            ..AppSettings::default()
        };
        let document = toml::to_string(&settings).unwrap();
        let document = document
            .lines()
            .filter(|line| {
                ![
                    "app_theme",
                    "ui_scale",
                    "terminal_line_height",
                    "terminal_padding",
                    "terminal_cursor_style",
                    "terminal_theme",
                ]
                .iter()
                .any(|key| line.starts_with(key))
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, document).unwrap();
        assert_eq!(load(&path).unwrap(), settings);
    }

    #[test]
    fn appearance_rejects_nonfinite_and_out_of_range_geometry() {
        for invalid in [f32::NAN, f32::INFINITY, -1.0, 100.0] {
            assert!(
                AppSettings {
                    ui_scale: invalid,
                    ..AppSettings::default()
                }
                .validate()
                .is_err()
            );
            assert!(
                AppSettings {
                    terminal_line_height: invalid,
                    ..AppSettings::default()
                }
                .validate()
                .is_err()
            );
            assert!(
                AppSettings {
                    terminal_padding: invalid,
                    ..AppSettings::default()
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn version_one_toml_is_upgraded_and_legacy_sidebar_widths_are_normalized() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        // Derived from the constants, not restated: the legacy window strictly
        // contains the rendered range, so its extremes must land on the
        // rendered extremes however either bound is later moved.
        for (legacy_width, expected_width) in [
            (LEGACY_SIDEBAR_WIDTH_MIN, EXPANDED_WIDTH_MIN),
            (LEGACY_SIDEBAR_WIDTH_MAX, EXPANDED_WIDTH_MAX),
        ] {
            fs::write(
                &path,
                format!(
                    "schema_version = 1\nmax_hot_cards = 6\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = {legacy_width}\ndefault_column_fraction = 0.72\n"
                ),
            )
            .unwrap();

            let loaded = load(&path).unwrap();
            assert_eq!(loaded.schema_version, SETTINGS_SCHEMA_VERSION);
            assert_eq!(loaded.sidebar_width, expected_width);
            assert_eq!(loaded.default_column_fraction, 0.72);
            assert!(loaded.focus_follows_mouse);
            assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        }
    }

    /// Derives the version-2 document from today's shape rather than pasting a
    /// literal, so a key added to version 3 later cannot pass this test by
    /// simply not appearing in it: the writer has to strip the key here, which
    /// is where the migration decision gets stated.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn version_two_migration_preserves_custom_appearance() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        fs::write(
            &path,
            r#"schema_version = 2
max_hot_cards = 6
hibernation_delay_ms = 30000
terminal_font_size = 15.0
sidebar_width = 376.0
default_column_fraction = 0.72
[keyboard_shortcuts]
new_terminal = ["Ctrl+T"]
close_focused_column = ["Ctrl+W"]
search_projects = ["Ctrl+F"]
previous_column = ["Alt+Q", "Alt+Left"]
next_column = ["Alt+W", "Alt+Right"]
cycle_pane_width = ["Alt+R"]
"#,
        )
        .unwrap();
        let migrated = load(&path).unwrap();
        assert_eq!(migrated.schema_version, SETTINGS_SCHEMA_VERSION);
        assert_eq!(migrated.sidebar_width, 376.0);
        assert_eq!(migrated.terminal_font_size, 15.0);
        assert_eq!(migrated.default_column_fraction, 0.72);
        assert!(migrated.focus_follows_mouse);
        // Every shortcut the file held was a default then, so each takes
        // today's default.
        assert_eq!(migrated.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(
            migrated.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION
        );
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn version_two_scalar_shortcuts_migrate_without_losing_custom_bindings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        fs::write(
            &path,
            r#"schema_version = 2
max_hot_cards = 6
hibernation_delay_ms = 30000
terminal_font_size = 14.0
sidebar_width = 280.0
default_column_fraction = 0.72
[keyboard_shortcuts]
new_terminal = "Ctrl+Shift+T"
previous_column = "Alt+Q"
next_column = ["Alt+W", "Alt+Right"]
"#,
        )
        .unwrap();
        let migrated = load(&path).unwrap();
        assert_eq!(migrated.keyboard_shortcuts.new_terminal, ["Ctrl+Shift+T"]);
        assert_eq!(migrated.keyboard_shortcuts.new_channel, ["Ctrl+Shift+G"]);
        assert_eq!(migrated.keyboard_shortcuts.clone_pane, ["Ctrl+Shift+D"]);
        // A single-string Alt+Q was the default then, and the list was the
        // default later; both move.
        assert_eq!(
            migrated.keyboard_shortcuts.previous_column,
            ["Alt+Q", "Ctrl+PageUp"]
        );
        assert_eq!(
            migrated.keyboard_shortcuts.next_column,
            ["Alt+R", "Ctrl+PageDown"]
        );
        assert!(migrated.editor_auto_save);
        assert_eq!(migrated.keyboard_shortcuts.cycle_pane_width, ["Alt+W"]);
        save(&path, &migrated).unwrap();
        assert_eq!(load(&path).unwrap(), migrated);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn separating_project_search_migrates_defaults_and_preserves_custom_chords() {
        for (search, occupied, expected_search, expected_find) in [
            (
                vec!["Ctrl+F"],
                "Alt+S",
                vec!["Ctrl+Shift+F"],
                vec!["Ctrl+F"],
            ),
            (vec!["Alt+F"], "Ctrl+F", vec!["Alt+F"], vec![]),
            (
                vec!["Ctrl+F", "Alt+S"],
                "Alt+T",
                vec!["Ctrl+F", "Alt+S"],
                vec![],
            ),
            (vec!["Ctrl+F"], "Ctrl+Shift+F", vec!["Ctrl+F"], vec![]),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 4.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("find_in_pane");
            shortcuts.insert("search_projects".into(), search.into());
            shortcuts.insert("new_terminal".into(), vec![occupied].into());
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            assert_eq!(loaded.keyboard_shortcuts.search_projects, expected_search);
            assert_eq!(loaded.keyboard_shortcuts.find_in_pane, expected_find);
            assert_eq!(loaded.keyboard_shortcuts.new_terminal, [occupied]);
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
        }
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn revision_6_moves_chat_pickers_still_on_their_default_off_shift() {
        for (model, permissions, occupied, expected_model, expected_permissions) in [
            (
                vec!["Ctrl+Shift+M"],
                vec!["Ctrl+Shift+O"],
                "Alt+S",
                vec!["Ctrl+M"],
                vec!["Ctrl+O"],
            ),
            (
                vec!["Alt+M"],
                vec!["Ctrl+Shift+O", "Alt+O"],
                "Alt+S",
                vec!["Alt+M"],
                vec!["Ctrl+Shift+O", "Alt+O"],
            ),
            (
                vec!["Ctrl+Shift+M"],
                vec!["Ctrl+Shift+O"],
                "Ctrl+M",
                vec!["Ctrl+Shift+M"],
                vec!["Ctrl+O"],
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 5.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            // A revision-5 table predates the sidebar's actions.
            for action in ["filter_attention", "open_project", "toggle_checkouts"] {
                shortcuts.remove(action);
            }
            shortcuts.insert("chat_model".into(), model.into());
            shortcuts.insert("chat_permissions".into(), permissions.into());
            shortcuts.insert("new_terminal".into(), vec![occupied].into());
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            assert_eq!(loaded.keyboard_shortcuts.chat_model, expected_model);
            assert_eq!(
                loaded.keyboard_shortcuts.chat_permissions,
                expected_permissions
            );
            assert_eq!(loaded.keyboard_shortcuts.new_terminal, [occupied]);
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
        }
    }

    /// Revision 8 moves the chords that held Shift without needing it, and
    /// only those still on their revision-7 default.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn revision_8_moves_shortcuts_still_on_their_default_off_shift() {
        let revision_7 = [
            ("cycle_pane_width", "Alt+Shift+R", "Alt+W"),
            ("chat_account", "Ctrl+Shift+A", "Ctrl+E"),
            ("toggle_inspector", "Ctrl+Shift+I", "Alt+I"),
        ];
        let load_revision_7 = |extend: &dyn Fn(&mut toml::Table)| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 7.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            for (action, old, _) in revision_7 {
                shortcuts.insert(action.into(), vec![old].into());
            }
            extend(shortcuts);
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        // Every action on its old default moves.
        let loaded = load_revision_7(&|_| {});
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(
            loaded.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION
        );

        // A chord the user changed or added to stays as they set it.
        let loaded = load_revision_7(&|shortcuts| {
            shortcuts.insert("chat_account".into(), vec!["Ctrl+Shift+A", "Alt+U"].into());
            shortcuts.insert("toggle_inspector".into(), vec!["F12"].into());
        });
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.chat_account, ["Ctrl+Shift+A", "Alt+U"]);
        assert_eq!(shortcuts.toggle_inspector, ["F12"]);
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+W"]);

        // A new chord another action holds stays with it, and the action
        // that would have moved onto it keeps its old chord.
        let loaded = load_revision_7(&|shortcuts| {
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+E"].into());
            shortcuts.insert("open_settings".into(), vec!["Alt+I"].into());
        });
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Ctrl+E"]);
        assert_eq!(shortcuts.chat_account, ["Ctrl+Shift+A"]);
        assert_eq!(shortcuts.open_settings, ["Alt+I"]);
        assert_eq!(shortcuts.toggle_inspector, ["Ctrl+Shift+I"]);
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+W"]);
    }

    /// A revision-8 table moves the account picker off `Ctrl+U`, past
    /// revision 9's `Ctrl+A`, to `Ctrl+E` when it is still on that default,
    /// keeps a chord the user chose, and gives the sidebar's new actions
    /// their defaults only where no action holds them.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_revision_8_table_moves_the_account_picker_off_ctrl_u() {
        let load_revision_8 = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 8.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            // What a revision-8 build wrote: no sidebar actions yet.
            for action in ["filter_attention", "open_project", "toggle_checkouts"] {
                shortcuts.remove(action);
            }
            shortcuts.insert("chat_account".into(), vec!["Ctrl+U"].into());
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        // On its old default, with nothing else changed, the table reads as
        // this build's defaults.
        let loaded = load_revision_8(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["Ctrl+E"]);
        assert_eq!(loaded.keyboard_shortcuts.filter_attention, ["Alt+A"]);
        assert_eq!(loaded.keyboard_shortcuts.open_project, ["Ctrl+Shift+O"]);
        assert!(loaded.keyboard_shortcuts.toggle_checkouts.is_empty());
        assert_eq!(
            loaded.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION
        );

        // A rebind stays as the user set it.
        let loaded = load_revision_8(&[("chat_account", &["F9"])]);
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["F9"]);

        // Another action the user put on `Ctrl+E` keeps it, and the picker
        // keeps `Ctrl+U`; one on `Alt+A` or `Ctrl+Shift+O` keeps that, and
        // the new action starts unbound rather than take it.
        let loaded = load_revision_8(&[
            ("new_terminal", &["Ctrl+E"]),
            ("clone_pane", &["Alt+A"]),
            ("new_channel", &["Ctrl+Shift+O"]),
        ]);
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Ctrl+E"]);
        assert_eq!(shortcuts.chat_account, ["Ctrl+U"]);
        assert_eq!(shortcuts.clone_pane, ["Alt+A"]);
        assert!(shortcuts.filter_attention.is_empty());
        assert_eq!(shortcuts.new_channel, ["Ctrl+Shift+O"]);
        assert!(shortcuts.open_project.is_empty());
    }

    /// Revision 10 moves the account picker from `Ctrl+A` back off Select All
    /// to `Ctrl+E` when it is still on that default, and otherwise leaves the
    /// user's choice and any action already on `Ctrl+E` alone.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn revision_10_moves_the_account_picker_off_select_all() {
        let load_revision_9 = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 9.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("chat_account".into(), vec!["Ctrl+A"].into());
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        // Still on the revision-9 default, the picker moves, and nothing
        // binds `Ctrl+A` any more.
        let loaded = load_revision_9(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["Ctrl+E"]);
        assert!(
            loaded
                .keyboard_shortcuts
                .actions()
                .iter()
                .all(|chords| !chords.iter().any(|chord| chord == "Ctrl+A")),
            "Ctrl+A is Select All again"
        );
        assert_eq!(
            loaded.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION
        );

        // A chord the user added to the default stays as they set it.
        let loaded = load_revision_9(&[("chat_account", &["Ctrl+A", "F9"])]);
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["Ctrl+A", "F9"]);

        // An action the user put on `Ctrl+E` keeps it, and the picker keeps
        // `Ctrl+A` rather than end up unbound.
        let loaded = load_revision_9(&[("new_terminal", &["Ctrl+E"])]);
        assert_eq!(loaded.keyboard_shortcuts.new_terminal, ["Ctrl+E"]);
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["Ctrl+A"]);

        // A hand-written table that leaves the picker out held it on `Ctrl+A`
        // too, and reads as the new default without listing it.
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        document.insert("shortcut_defaults_revision".into(), 9.into());
        document.insert("keyboard_shortcuts".into(), toml::Table::new().into());
        fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.keyboard_shortcuts.chat_account, ["Ctrl+E"]);
    }

    /// A table written before panes could be fitted to the window gains
    /// `Alt+Shift+W` for it, unless an action the user bound already holds it.
    #[cfg(target_os = "linux")] // Linux's default chord
    #[test]
    fn a_table_without_the_fit_panes_shortcut_gains_it_where_free() {
        let load_without = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("fit_panes");
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        let loaded = load_without(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(loaded.keyboard_shortcuts.fit_panes, ["Alt+Shift+W"]);

        let loaded = load_without(&[("cycle_pane_width", &["Alt+Shift+W"])]);
        assert_eq!(loaded.keyboard_shortcuts.cycle_pane_width, ["Alt+Shift+W"]);
        assert!(loaded.keyboard_shortcuts.fit_panes.is_empty());
    }

    /// A table written before commands could be run from a shortcut gains
    /// `Ctrl+P` for them, unless an action the user bound already holds it.
    #[cfg(target_os = "linux")] // Linux's default chord
    #[test]
    fn a_table_without_the_run_command_shortcut_gains_it_where_free() {
        let load_without = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("run_command");
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        let loaded = load_without(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(loaded.keyboard_shortcuts.run_command, ["Ctrl+P"]);

        let loaded = load_without(&[("new_terminal", &["Ctrl+P"])]);
        assert_eq!(loaded.keyboard_shortcuts.new_terminal, ["Ctrl+P"]);
        assert!(loaded.keyboard_shortcuts.run_command.is_empty());
    }

    /// A table written before every inspector could be shown or hidden at
    /// once gains `Alt+Shift+I` for it, unless an action the user bound
    /// already holds it.
    #[cfg(target_os = "linux")] // Linux's default chord
    #[test]
    fn a_table_without_the_all_inspectors_shortcut_gains_it_where_free() {
        let load_without = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("toggle_all_inspectors");
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        let loaded = load_without(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(
            loaded.keyboard_shortcuts.toggle_all_inspectors,
            ["Alt+Shift+I"]
        );

        let loaded = load_without(&[("new_terminal", &["Alt+Shift+I"])]);
        assert_eq!(loaded.keyboard_shortcuts.new_terminal, ["Alt+Shift+I"]);
        assert!(loaded.keyboard_shortcuts.toggle_all_inspectors.is_empty());
    }

    /// A table written before the workspace could be entered by a shortcut
    /// gains `Alt+Shift+S` for it, unless an action the user bound already
    /// holds it.
    #[test]
    fn a_table_without_the_workspace_shortcut_gains_it_where_free() {
        let chord = KeyboardShortcuts::default().toggle_workspace[0].clone();
        let load_without = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("toggle_workspace");
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        let loaded = load_without(&[]);
        assert_eq!(loaded.keyboard_shortcuts, KeyboardShortcuts::default());
        assert_eq!(loaded.keyboard_shortcuts.toggle_workspace, [chord.as_str()]);

        let loaded = load_without(&[("new_terminal", &[chord.as_str()])]);
        assert_eq!(loaded.keyboard_shortcuts.new_terminal, [chord.as_str()]);
        assert!(loaded.keyboard_shortcuts.toggle_workspace.is_empty());
    }

    /// The workspace's shortcut is hidden while its experiment is off, so it
    /// gives its chord to whatever the person binds it to; with the
    /// experiment on it is an ordinary action, and a clash is refused.
    #[test]
    fn an_experiments_shortcut_yields_its_chord_only_while_the_experiment_is_off() {
        assert_eq!(
            Experiment::of_shortcut_action(
                SHORTCUT_ACTIONS
                    .iter()
                    .position(|name| *name == "toggle_workspace")
                    .unwrap()
            ),
            Some(Experiment::WorkspaceView)
        );
        assert_eq!(Experiment::of_shortcut_action(0), None);
        let chord = KeyboardShortcuts::default().toggle_workspace[0].clone();
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.new_terminal = vec![chord.clone()];

        let off = settings.clone().validate().unwrap();
        assert_eq!(off.keyboard_shortcuts.new_terminal, [chord.as_str()]);
        assert!(off.keyboard_shortcuts.toggle_workspace.is_empty());

        settings.set_experiment(Experiment::WorkspaceView, true);
        assert!(matches!(
            settings.clone().validate(),
            Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
        ));

        // A chord nothing else holds stays bound, on or off.
        settings.keyboard_shortcuts.new_terminal = KeyboardShortcuts::default().new_terminal;
        settings.set_experiment(Experiment::WorkspaceView, false);
        assert_eq!(
            settings
                .validate()
                .unwrap()
                .keyboard_shortcuts
                .toggle_workspace,
            [chord.as_str()]
        );
    }

    /// Put in slot N belongs to the workspace like its toggle: bound to its
    /// own digit on each platform, held back while the experiment is off and
    /// given back when it is turned on.
    #[test]
    fn put_in_slot_n_is_the_workspaces_and_binds_its_own_digit() {
        let index = |name: &str| SHORTCUT_ACTIONS.iter().position(|action| *action == name);
        for slot in 1..=9 {
            let name = format!("assign_slot_{slot}");
            let action = index(&name).unwrap_or_else(|| panic!("{name} is a shortcut action"));
            assert!(INTRODUCED_SHORTCUT_ACTIONS.contains(&name.as_str()));
            assert_eq!(
                Experiment::of_shortcut_action(action),
                Some(Experiment::WorkspaceView)
            );
            let linux = KeyboardShortcuts::for_platform(ShortcutPlatform::Linux);
            let mac = KeyboardShortcuts::for_platform(ShortcutPlatform::MacOs);
            assert_eq!(*linux.actions()[action], [format!("Alt+Shift+{slot}")]);
            assert_eq!(*mac.actions()[action], [format!("Cmd+Option+{slot}")]);
        }
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.new_terminal = KeyboardShortcuts::default().assign_slot_3;
        let mut settings = settings.validate().unwrap();
        assert!(settings.keyboard_shortcuts.assign_slot_3.is_empty());
        settings.keyboard_shortcuts.new_terminal = KeyboardShortcuts::default().new_terminal;
        settings.set_experiment(Experiment::WorkspaceView, true);
        assert_eq!(
            settings.keyboard_shortcuts.assign_slot_3,
            KeyboardShortcuts::default().assign_slot_3
        );
    }

    /// Another window turning an experiment on restores its shortcuts here
    /// as turning it on here does.
    #[test]
    fn adopting_an_experiment_another_window_turned_on_restores_its_shortcut() {
        let mut here = AppSettings::default();
        here.keyboard_shortcuts.toggle_workspace.clear();
        let mut there = here.clone();
        there.set_experiment(Experiment::WorkspaceView, true);
        here.adopt_experiments(&there);
        assert!(here.experiment(Experiment::WorkspaceView));
        assert_eq!(
            here.keyboard_shortcuts.toggle_workspace,
            KeyboardShortcuts::default().toggle_workspace
        );
        // Taking the same choice again changes nothing.
        here.keyboard_shortcuts.toggle_workspace.clear();
        here.adopt_experiments(&there);
        assert!(here.keyboard_shortcuts.toggle_workspace.is_empty());
    }

    /// A shortcut that gave its chord away while its experiment was off gets
    /// its default back when the experiment is turned on, if nothing holds it.
    #[test]
    fn turning_an_experiment_on_restores_its_unbound_shortcuts_default_where_free() {
        let chord = KeyboardShortcuts::default().toggle_workspace[0].clone();
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.new_terminal = vec![chord.clone()];
        let mut settings = settings.validate().unwrap();
        assert!(settings.keyboard_shortcuts.toggle_workspace.is_empty());

        // Still held, it stays unbound rather than clash.
        settings.set_experiment(Experiment::WorkspaceView, true);
        assert!(settings.keyboard_shortcuts.toggle_workspace.is_empty());
        let mut settings = settings.validate().unwrap();

        settings.set_experiment(Experiment::WorkspaceView, false);
        settings.keyboard_shortcuts.new_terminal = KeyboardShortcuts::default().new_terminal;
        settings.set_experiment(Experiment::WorkspaceView, true);
        assert_eq!(
            settings.keyboard_shortcuts.toggle_workspace,
            [chord.as_str()]
        );
        let mut settings = settings.validate().unwrap();

        // A chord chosen while on is kept, and turning on again changes nothing.
        settings.keyboard_shortcuts.toggle_workspace = vec!["Ctrl+Alt+J".into()];
        settings.set_experiment(Experiment::WorkspaceView, true);
        assert_eq!(settings.keyboard_shortcuts.toggle_workspace, ["Ctrl+Alt+J"]);
    }

    /// macOS's account picker moved off `Cmd+Shift+A` at revision 9 and off
    /// `Cmd+A`, Select All, at revision 10, and neither chord it left is held
    /// in the table that replaced it.
    #[test]
    fn macos_retires_the_account_pickers_earlier_chords() {
        let retired = |revision| {
            MACOS_RETIRED_SHORTCUT_DEFAULTS
                .iter()
                .find(|retired| retired.action == "chat_account" && retired.retired_in == revision)
                .unwrap_or_else(|| panic!("the macOS account picker's chord before {revision}"))
                .chords
        };
        assert_eq!(retired(9), ["Cmd+Shift+A"]);
        assert_eq!(retired(10), ["Cmd+A"]);
        let mac = KeyboardShortcuts::for_platform(ShortcutPlatform::MacOs);
        assert_eq!(mac.chat_account, ["Cmd+E"]);
        for old in ["Cmd+Shift+A", "Cmd+A"] {
            assert!(
                mac.actions()
                    .iter()
                    .all(|chords| !chords.iter().any(|chord| chord == old)),
                "no macOS default holds the retired {old}"
            );
        }
        assert_eq!(
            mac.fault_on(ShortcutPlatform::MacOs).map(|f| f.action),
            None
        );
    }

    /// Key caps come from the parsed chord: aliases and case read alike, and
    /// each platform names and orders the keys as its keyboards and menus do.
    #[test]
    fn a_chord_shows_as_the_keys_its_platform_prints() {
        let keys = |raw: &str, platform| ShownChord::parse(raw).unwrap().keys(platform);
        let label = |raw: &str, platform| ShownChord::parse(raw).unwrap().label(platform);
        let linux = ShortcutPlatform::Linux;
        let mac = ShortcutPlatform::MacOs;
        assert_eq!(keys("Ctrl+M", linux), ["Ctrl", "M"]);
        assert_eq!(
            keys("shift+control+space", linux),
            ["Ctrl", "Shift", "Space"]
        );
        assert_eq!(keys("Super+Alt+t", linux), ["Alt", "Super", "T"]);
        assert_eq!(keys("Ctrl+Comma", linux), ["Ctrl", ","]);
        assert_eq!(keys("Ctrl+Plus", linux), ["Ctrl", "+"]);
        assert_eq!(keys("Alt+PageUp", linux), ["Alt", "Page Up"]);
        assert_eq!(keys("Alt+Shift+Down", linux), ["Alt", "Shift", "↓"]);
        assert_eq!(keys("Shift+F8", linux), ["Shift", "F8"]);
        assert_eq!(keys("Escape", linux), ["Esc"]);
        assert_eq!(keys("Shift+Enter", linux), ["Shift", "Enter"]);
        assert_eq!(label("Ctrl+Shift+T", linux), "Ctrl+Shift+T");
        assert_eq!(label("Option+Shift+Tab", linux), "Alt+Shift+Tab");

        assert_eq!(keys("Cmd+Shift+P", mac), ["⇧", "⌘", "P"]);
        assert_eq!(
            keys("ctrl+option+cmd+shift+k", mac),
            ["⌃", "⌥", "⇧", "⌘", "K"]
        );
        assert_eq!(keys("Cmd+Enter", mac), ["⌘", "↩"]);
        assert_eq!(keys("Option+Tab", mac), ["⌥", "⇥"]);
        assert_eq!(label("Cmd+Shift+T", mac), "⇧⌘T");
        assert_eq!(label("Cmd+Comma", mac), "⌘,");

        assert_eq!(ShownChord::parse("Hyper+X"), None);
        assert_eq!(ShownChord::parse("Ctrl+Shift"), None);
        // A key a binding can't take still parses as a chord, but no
        // shortcut may hold it.
        assert!(ShownChord::parse("Ctrl+Enter").is_some());
        assert!(parse_shortcut("Ctrl+Enter").is_err());
        assert_eq!(
            ShownChord::from(parse_shortcut("alt+q").unwrap()),
            ShownChord::parse("Alt+Q").unwrap()
        );
    }

    /// A hand-written revision-7 table that lists only some actions leaves the
    /// rest on their revision-7 defaults, so revision 8 moves those as it
    /// moves listed ones: onto the new chord when it is free, and otherwise
    /// keeping the old one rather than losing the shortcut.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn revision_8_moves_the_shortcuts_a_sparse_revision_7_table_leaves_out() {
        let load_sparse = |listed: &[(&str, &[&str])]| {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            let mut shortcuts = toml::Table::new();
            for (action, chords) in listed {
                shortcuts.insert((*action).into(), chords.to_vec().into());
            }
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 7.into());
            document.insert("keyboard_shortcuts".into(), shortcuts.into());
            fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
            loaded
        };

        // Nothing holds the new chords: every omitted action moves.
        let loaded = load_sparse(&[("chat_model", &["Alt+M"])]);
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.chat_model, ["Alt+M"]);
        assert_eq!(shortcuts.chat_account, ["Ctrl+E"]);
        assert_eq!(shortcuts.toggle_inspector, ["Alt+I"]);
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+W"]);
        assert_eq!(
            loaded.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION
        );

        // A listed action holds the new chords: the omitted actions keep the
        // chords they had at revision 7 rather than ending up unbound.
        let loaded = load_sparse(&[
            ("new_terminal", &["Ctrl+E"]),
            ("open_settings", &["Alt+I"]),
            ("next_workspace", &["Alt+W"]),
        ]);
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Ctrl+E"]);
        assert_eq!(shortcuts.open_settings, ["Alt+I"]);
        assert_eq!(shortcuts.next_workspace, ["Alt+W"]);
        assert_eq!(shortcuts.chat_account, ["Ctrl+Shift+A"]);
        assert_eq!(shortcuts.toggle_inspector, ["Ctrl+Shift+I"]);
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+Shift+R"]);

        // A listed action holds the old chord too: the user's choice stands,
        // and the omitted action takes no chord rather than share it.
        let loaded = load_sparse(&[
            ("new_terminal", &["Alt+I"]),
            ("open_settings", &["Ctrl+Shift+I"]),
        ]);
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Alt+I"]);
        assert_eq!(shortcuts.open_settings, ["Ctrl+Shift+I"]);
        assert!(shortcuts.toggle_inspector.is_empty());
    }

    #[test]
    fn pane_find_can_be_explicitly_unbound_and_stays_unbound_on_reload() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut settings = AppSettings::default();
        settings.keyboard_shortcuts.find_in_pane.clear();
        save(&path, &settings).unwrap();
        assert_eq!(load(&path).unwrap(), settings);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn introducing_pane_cycling_preserves_an_existing_binding_of_its_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        for (version, binding) in [(2, "\"Alt+W\""), (3, "[\"Alt+W\"]")] {
            let inspector = if version == 3 {
                "inspector_width = 380.0\n"
            } else {
                ""
            };
            fs::write(&path, format!("schema_version = {version}\nmax_hot_cards = 6\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = 280.0\ndefault_column_fraction = 0.72\n{inspector}[keyboard_shortcuts]\nnew_terminal = {binding}\n")).unwrap();
            let migrated = load(&path).unwrap();
            assert_eq!(migrated.keyboard_shortcuts.new_terminal, ["Alt+W"]);
            assert!(migrated.keyboard_shortcuts.cycle_pane_width.is_empty());
            save(&path, &migrated).unwrap();
            assert_eq!(load(&path).unwrap(), migrated);
        }
    }

    /// A current-schema document as a build before shortcut defaults
    /// revision 2 wrote it: every action on its default of the time, and no
    /// recorded revision.
    #[cfg(target_os = "linux")] // Linux's defaults history
    fn revision_one_document(path: &Path, extend: impl FnOnce(&mut toml::Table)) {
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        document.remove("shortcut_defaults_revision");
        let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
        shortcuts.remove("find_in_pane");
        for action in SHORTCUT_ACTIONS {
            if let Some(chords) = retired_default(action, FIRST_SHORTCUT_DEFAULTS_REVISION) {
                shortcuts.insert(action.into(), chords.to_vec().into());
            }
        }
        extend(shortcuts);
        fs::write(path, toml::to_string_pretty(&document).unwrap()).unwrap();
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn shortcuts_on_retired_defaults_move_to_the_current_ones() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_document(&path, |_| {});
        let loaded = load(&path).unwrap();
        assert_eq!(loaded, AppSettings::default());

        // Saving anything records the upgrade in the file.
        let desired = AppSettings {
            max_hot_cards: loaded.max_hot_cards + 1,
            ..loaded.clone()
        };
        save_merged(&path, &loaded, &desired).unwrap();
        let file = saved(&path);
        assert_eq!(
            file["shortcut_defaults_revision"],
            i64::from(SHORTCUT_DEFAULTS_REVISION).into()
        );
        assert_eq!(
            file["keyboard_shortcuts"]["close_focused_column"],
            vec!["Ctrl+W"].into()
        );
        assert_eq!(load(&path).unwrap(), desired);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn new_tab_default_upgrades_revision_two_without_overriding_user_bindings() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for (previous, terminal, expected) in [
            (
                vec!["Ctrl+Shift+N"],
                "Ctrl+Shift+T",
                vec!["Ctrl+T", "Ctrl+Shift+N"],
            ),
            (vec!["Ctrl+Alt+N"], "Ctrl+Shift+T", vec!["Ctrl+Alt+N"]),
            (vec![], "Ctrl+Shift+T", vec![]),
            (vec!["Ctrl+Shift+N"], "Ctrl+T", vec!["Ctrl+Shift+N"]),
        ] {
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), 2.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("new_native_thread".into(), previous.into());
            shortcuts.insert("new_terminal".into(), vec![terminal].into());
            fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            assert_eq!(loaded.keyboard_shortcuts.new_native_thread, expected);
            assert_eq!(loaded.keyboard_shortcuts.new_terminal, [terminal]);
            assert_eq!(
                loaded.shortcut_defaults_revision,
                SHORTCUT_DEFAULTS_REVISION
            );
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
        }
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn pane_shortcuts_restore_revision_two_and_three_defaults_without_losing_choices() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for revision in [1, 2, 3, 4] {
            for (close, width) in [
                (vec!["Ctrl+Shift+W"], vec!["Ctrl+Shift+R"]),
                (vec!["Ctrl+Alt+W"], vec!["Alt+Shift+R"]),
                (
                    vec!["Ctrl+W", "Ctrl+Shift+W"],
                    vec!["Alt+R", "Ctrl+Shift+R"],
                ),
                (vec!["Ctrl+Shift+W"], vec![]),
            ] {
                let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
                document.insert("shortcut_defaults_revision".into(), revision.into());
                let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
                // Pane navigation as these revisions wrote it, which leaves
                // Alt+R to width cycling.
                shortcuts.insert("previous_column".into(), vec!["Ctrl+PageUp"].into());
                shortcuts.insert("next_column".into(), vec!["Ctrl+PageDown"].into());
                shortcuts.insert("close_focused_column".into(), close.clone().into());
                shortcuts.insert("cycle_pane_width".into(), width.clone().into());
                fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
                let loaded = load(&path).unwrap();
                let expected_close = if matches!(revision, 2 | 3) && close == ["Ctrl+Shift+W"] {
                    vec!["Ctrl+W"]
                } else {
                    close
                };
                let expected_width = if matches!(revision, 2 | 3) && width == ["Ctrl+Shift+R"] {
                    vec!["Alt+W"]
                } else {
                    width
                };
                assert_eq!(
                    loaded.keyboard_shortcuts.close_focused_column, expected_close,
                    "revision {revision}"
                );
                assert_eq!(
                    loaded.keyboard_shortcuts.cycle_pane_width, expected_width,
                    "revision {revision}"
                );
                assert_eq!(
                    loaded.shortcut_defaults_revision,
                    SHORTCUT_DEFAULTS_REVISION
                );
                save(&path, &loaded).unwrap();
                assert_eq!(load(&path).unwrap(), loaded);
            }
        }
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn introduced_chat_shortcuts_preserve_existing_bindings_and_explicit_unbinding() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
        shortcuts.remove("chat_account");
        shortcuts.remove("chat_model");
        shortcuts.insert("chat_permissions".into(), Vec::<String>::new().into());
        shortcuts.insert("new_terminal".into(), vec!["Ctrl+E"].into());
        fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.keyboard_shortcuts.new_terminal, ["Ctrl+E"]);
        assert!(loaded.keyboard_shortcuts.chat_account.is_empty());
        assert_eq!(loaded.keyboard_shortcuts.chat_model, ["Ctrl+M"]);
        assert!(loaded.keyboard_shortcuts.chat_permissions.is_empty());
        save(&path, &loaded).unwrap();
        assert_eq!(load(&path).unwrap(), loaded);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn restoring_pane_defaults_does_not_steal_another_actions_chords() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for revision in [2, 3] {
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), revision.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("close_focused_column".into(), vec!["Ctrl+Shift+W"].into());
            shortcuts.insert("cycle_pane_width".into(), vec!["Ctrl+Shift+R"].into());
            shortcuts.insert("new_channel".into(), vec!["Ctrl+W"].into());
            shortcuts.insert("clone_pane".into(), vec!["Alt+W"].into());
            fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.set_aside().count(), 0, "revision {revision}");
            let shortcuts = &loaded.settings.keyboard_shortcuts;
            assert_eq!(shortcuts.close_focused_column, ["Ctrl+Shift+W"]);
            assert_eq!(shortcuts.cycle_pane_width, ["Ctrl+Shift+R"]);
            assert_eq!(shortcuts.new_channel, ["Ctrl+W"]);
            assert_eq!(shortcuts.clone_pane, ["Alt+W"]);
            save(&path, &loaded.settings).unwrap();
            assert_eq!(load(&path).unwrap(), loaded.settings);
        }
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn pane_navigation_moves_onto_alt_q_and_alt_r_from_revisions_four_to_six() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for revision in [4, 5, 6] {
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            document.insert("shortcut_defaults_revision".into(), revision.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("previous_column".into(), vec!["Ctrl+PageUp"].into());
            shortcuts.insert("next_column".into(), vec!["Ctrl+PageDown"].into());
            shortcuts.insert("cycle_pane_width".into(), vec!["Alt+R"].into());
            fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            assert_eq!(
                loaded.keyboard_shortcuts,
                KeyboardShortcuts::default(),
                "revision {revision}"
            );
            assert_eq!(
                loaded.shortcut_defaults_revision,
                SHORTCUT_DEFAULTS_REVISION
            );
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
        }

        // A chord the user gave another action stays theirs; navigation
        // keeps what remains of its new default.
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        document.insert("shortcut_defaults_revision".into(), 6.into());
        let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
        shortcuts.insert("previous_column".into(), vec!["Ctrl+PageUp"].into());
        shortcuts.insert("next_column".into(), vec!["Ctrl+PageDown"].into());
        shortcuts.insert("cycle_pane_width".into(), vec!["Alt+R"].into());
        shortcuts.insert("clone_pane".into(), vec!["Alt+Q"].into());
        shortcuts.insert("open_settings".into(), vec!["Alt+W"].into());
        fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
        let shortcuts = load(&path).unwrap().keyboard_shortcuts;
        assert_eq!(shortcuts.clone_pane, ["Alt+Q"]);
        assert_eq!(shortcuts.open_settings, ["Alt+W"]);
        assert_eq!(shortcuts.previous_column, ["Ctrl+PageUp"]);
        // Its new default taken, width cycling keeps Alt+R, so next pane
        // cannot have it.
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+R"]);
        assert_eq!(shortcuts.next_column, ["Ctrl+PageDown"]);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_shortcut_the_user_chose_survives_the_move_to_new_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_document(&path, |shortcuts| {
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+Alt+T"].into());
            // A subset of the old default is a choice, not the default.
            shortcuts.insert("next_column".into(), vec!["Alt+W"].into());
            shortcuts.insert("cycle_pane_width".into(), Vec::<String>::new().into());
            // The old default in another order or spelling is still it.
            shortcuts.insert("previous_column".into(), vec!["alt+left", "Alt+q"].into());
        });
        let loaded = load(&path).unwrap();
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Ctrl+Alt+T"]);
        assert_eq!(shortcuts.next_column, ["Alt+W"]);
        assert!(shortcuts.cycle_pane_width.is_empty());
        assert_eq!(shortcuts.previous_column, ["Alt+Q", "Ctrl+PageUp"]);
        assert_eq!(shortcuts.close_focused_column, ["Ctrl+W"]);

        // Once upgraded, an old default chosen again is a choice too.
        let mut desired = loaded.clone();
        desired.keyboard_shortcuts.close_focused_column = vec!["Ctrl+Shift+W".into()];
        save_merged(&path, &loaded, &desired).unwrap();
        assert_eq!(load(&path).unwrap(), desired);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_new_default_another_action_already_binds_is_not_taken() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_document(&path, |shortcuts| {
            shortcuts.insert("review_toggle_viewed".into(), vec!["Ctrl+PageDown"].into());
        });
        let loaded = load(&path).unwrap();
        let shortcuts = &loaded.keyboard_shortcuts;
        assert_eq!(shortcuts.clone_pane, ["Ctrl+Shift+D"]);
        assert_eq!(shortcuts.close_focused_column, ["Ctrl+W"]);
        assert_eq!(shortcuts.review_toggle_viewed, ["Ctrl+PageDown"]);
        // Only the chord still free of the new default moves in.
        assert_eq!(shortcuts.next_column, ["Alt+R"]);
        // The rest move.
        assert_eq!(shortcuts.new_terminal, ["Ctrl+Shift+T"]);
        assert_eq!(shortcuts.previous_column, ["Alt+Q", "Ctrl+PageUp"]);
        save(&path, &loaded).unwrap();
        assert_eq!(load(&path).unwrap(), loaded);
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_version_two_file_on_old_defaults_moves_to_the_current_ones() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        fs::write(
            &path,
            r#"schema_version = 2
max_hot_cards = 6
hibernation_delay_ms = 30000
terminal_font_size = 14.0
sidebar_width = 280.0
default_column_fraction = 0.5
[keyboard_shortcuts]
new_terminal = "Ctrl+T"
close_focused_column = "Ctrl+W"
search_projects = "Ctrl+F"
previous_column = "Alt+Q"
next_column = ["Alt+W"]
new_thread = "Alt+Shift+G"
"#,
        )
        .unwrap();
        let shortcuts = load(&path).unwrap().keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, ["Ctrl+Shift+T"]);
        assert_eq!(shortcuts.close_focused_column, ["Ctrl+W"]);
        assert_eq!(shortcuts.search_projects, ["Ctrl+Shift+F"]);
        // A single string predates chord lists, when Alt+Q alone was the
        // default; a list holding it alone was a choice, since lists shipped
        // with the arrow chord beside it.
        assert_eq!(shortcuts.previous_column, ["Alt+Q", "Ctrl+PageUp"]);
        assert_eq!(shortcuts.next_column, ["Alt+W"]);
        assert_eq!(shortcuts.new_channel, ["Alt+Shift+G"]);
        assert_eq!(shortcuts.clone_pane, ["Ctrl+Shift+D"]);
    }

    /// A table that leaves an action out had it on its old default, and a
    /// chord chosen around that default must not collide with the new one.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn an_action_an_old_table_leaves_out_takes_part_in_the_move() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for (version, chord) in [(2, "\"Ctrl+Shift+W\""), (3, "[\"Ctrl+Shift+W\"]")] {
            let inspector = if version == 3 {
                "inspector_width = 380.0\n"
            } else {
                ""
            };
            fs::write(&path, format!("schema_version = {version}\nmax_hot_cards = 6\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = 280.0\ndefault_column_fraction = 0.5\n{inspector}[keyboard_shortcuts]\nnew_channel = {chord}\n")).unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.set_aside().count(), 0, "version {version}");
            let shortcuts = &loaded.settings.keyboard_shortcuts;
            assert_eq!(shortcuts.new_channel, ["Ctrl+Shift+W"]);
            assert_eq!(shortcuts.close_focused_column, ["Ctrl+W"]);
            assert_eq!(shortcuts.new_terminal, ["Ctrl+Shift+T"]);
            save(&path, &loaded.settings).unwrap();
            assert_eq!(load(&path).unwrap(), loaded.settings);
        }

        // An action that moves cleanly stays out of a sparse table.
        fs::write(
            &path,
            "schema_version = 3\nmax_hot_cards = 6\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = 280.0\ninspector_width = 380.0\ndefault_column_fraction = 0.5\n[keyboard_shortcuts]\nsearch_projects = [\"Alt+S\"]\n",
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.keyboard_shortcuts,
            KeyboardShortcuts {
                search_projects: vec!["Alt+S".into()],
                ..KeyboardShortcuts::default()
            }
        );
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_newer_shortcut_defaults_revision_is_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_document(&path, |_| {});
        let mut document = saved(&path);
        document.insert(
            "shortcut_defaults_revision".into(),
            i64::from(SHORTCUT_DEFAULTS_REVISION + 1).into(),
        );
        fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.shortcut_defaults_revision,
            SHORTCUT_DEFAULTS_REVISION + 1
        );
        assert_eq!(loaded.keyboard_shortcuts.close_focused_column, ["Ctrl+W"]);
        save(&path, &loaded).unwrap();
        assert_eq!(
            saved(&path)["shortcut_defaults_revision"],
            i64::from(SHORTCUT_DEFAULTS_REVISION + 1).into()
        );
    }

    /// A file written before revision 2 of the preference defaults, as every
    /// save wrote it: each preference out, `focus_follows_mouse` among them.
    fn revision_one_preferences(path: &Path, focus_follows_mouse: bool) {
        let mut document = written(&AppSettings::default()).unwrap();
        let table = document.as_table_mut().unwrap();
        table.remove("preference_defaults_revision");
        table.insert("focus_follows_mouse".into(), focus_follows_mouse.into());
        fs::write(path, toml::to_string_pretty(&document).unwrap()).unwrap();
    }

    #[test]
    fn hover_activation_reaches_files_that_wrote_the_old_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_preferences(&path, false);
        let loaded = load(&path).unwrap();
        assert!(loaded.focus_follows_mouse);
        assert_eq!(
            loaded.preference_defaults_revision,
            PREFERENCE_DEFAULTS_REVISION
        );
        save(&path, &loaded).unwrap();
        let file = saved(&path);
        assert_eq!(
            file["preference_defaults_revision"],
            i64::from(PREFERENCE_DEFAULTS_REVISION).into()
        );
        // The default this build filled in stays out of the file.
        assert!(!file.contains_key("focus_follows_mouse"));

        // Choosing click activation afterwards is a choice, and is kept.
        let chosen = AppSettings {
            focus_follows_mouse: false,
            ..loaded
        };
        save(&path, &chosen).unwrap();
        assert_eq!(saved(&path)["focus_follows_mouse"], false.into());
        assert!(!load(&path).unwrap().focus_follows_mouse);
    }

    #[test]
    fn an_old_file_that_turned_hover_activation_on_keeps_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_preferences(&path, true);
        assert!(load(&path).unwrap().focus_follows_mouse);
    }

    /// A file written at `revision`, as every save wrote it then, holding
    /// `mode` as the sidebar's checkouts mode and `when_shown` as the mode
    /// they last showed in.
    fn old_sidebar_worktrees(
        path: &Path,
        revision: Option<i64>,
        mode: SidebarWorktrees,
        when_shown: SidebarWorktrees,
    ) {
        let mut document = written(&AppSettings::default()).unwrap();
        let table = document.as_table_mut().unwrap();
        match revision {
            Some(revision) => table.insert("preference_defaults_revision".into(), revision.into()),
            None => table.remove("preference_defaults_revision"),
        };
        table.insert("sidebar_worktrees".into(), mode.key().into());
        table.insert(
            "sidebar_worktrees_when_shown".into(),
            when_shown.key().into(),
        );
        fs::write(path, toml::to_string_pretty(&document).unwrap()).unwrap();
    }

    fn revision_two_sidebar_worktrees(path: &Path, mode: SidebarWorktrees) {
        old_sidebar_worktrees(path, Some(2), mode, SidebarWorktrees::Grouped);
    }

    #[test]
    fn checkouts_start_hidden_and_show_in_the_grouped_mode() {
        let settings = AppSettings::default();
        assert_eq!(settings.sidebar_worktrees, SidebarWorktrees::Hidden);
        assert_eq!(
            settings.toggled_sidebar_worktrees(),
            SidebarWorktrees::Grouped
        );
    }

    #[test]
    fn hidden_checkouts_reach_files_that_wrote_the_old_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_two_sidebar_worktrees(&path, SidebarWorktrees::Grouped);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.sidebar_worktrees, SidebarWorktrees::Hidden);
        assert_eq!(
            loaded.preference_defaults_revision,
            PREFERENCE_DEFAULTS_REVISION
        );
        save(&path, &loaded).unwrap();
        assert!(!saved(&path).contains_key("sidebar_worktrees"));

        // Showing them again afterwards is a choice, and is kept.
        let mut chosen = loaded;
        chosen.set_sidebar_worktrees(chosen.toggled_sidebar_worktrees());
        save(&path, &chosen).unwrap();
        assert_eq!(
            load(&path).unwrap().sidebar_worktrees,
            SidebarWorktrees::Grouped
        );
    }

    #[test]
    fn hidden_checkouts_reach_files_from_before_the_revision_was_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        old_sidebar_worktrees(
            &path,
            None,
            SidebarWorktrees::Grouped,
            SidebarWorktrees::Grouped,
        );
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.sidebar_worktrees, SidebarWorktrees::Hidden);
        assert_eq!(
            loaded.preference_defaults_revision,
            PREFERENCE_DEFAULTS_REVISION
        );
    }

    #[test]
    fn showing_migrated_checkouts_returns_to_the_grouped_mode_they_were_in() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        // Once expanded, then hidden, then grouped: grouped is what showed.
        old_sidebar_worktrees(
            &path,
            Some(2),
            SidebarWorktrees::Grouped,
            SidebarWorktrees::Expanded,
        );
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.sidebar_worktrees, SidebarWorktrees::Hidden);
        assert_eq!(
            loaded.toggled_sidebar_worktrees(),
            SidebarWorktrees::Grouped
        );
    }

    #[test]
    fn an_old_file_that_chose_a_checkouts_mode_other_than_the_old_default_keeps_it() {
        for mode in [SidebarWorktrees::Expanded, SidebarWorktrees::Hidden] {
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            revision_two_sidebar_worktrees(&path, mode);
            assert_eq!(load(&path).unwrap().sidebar_worktrees, mode);
        }
    }

    /// A file written at revision 3, as every save wrote it then, holding
    /// `display` as the context usage display.
    fn revision_three_context_usage(path: &Path, display: AccountUsageDisplay) {
        let mut document = written(&AppSettings::default()).unwrap();
        let table = document.as_table_mut().unwrap();
        table.insert("preference_defaults_revision".into(), 3.into());
        table.insert("context_usage_display".into(), display.key().into());
        fs::write(path, toml::to_string_pretty(&document).unwrap()).unwrap();
    }

    #[test]
    fn context_usage_defaults_to_used_while_account_usage_stays_left() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.context_usage_display, AccountUsageDisplay::Used);
        assert_eq!(defaults.account_usage_display, AccountUsageDisplay::Left);
        let mut absent = toml::Value::try_from(&defaults).unwrap();
        absent
            .as_table_mut()
            .unwrap()
            .remove("context_usage_display");
        let absent: AppSettings = absent.try_into().unwrap();
        assert_eq!(absent.context_usage_display, AccountUsageDisplay::Used);
    }

    #[test]
    fn used_context_reaches_files_that_wrote_the_old_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_three_context_usage(&path, AccountUsageDisplay::Left);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.context_usage_display, AccountUsageDisplay::Used);
        assert_eq!(
            loaded.preference_defaults_revision,
            PREFERENCE_DEFAULTS_REVISION
        );
        save(&path, &loaded).unwrap();
        assert!(!saved(&path).contains_key("context_usage_display"));

        // Choosing Left afterwards is a choice, and is kept.
        let chosen = AppSettings {
            context_usage_display: AccountUsageDisplay::Left,
            ..loaded
        };
        save(&path, &chosen).unwrap();
        assert_eq!(saved(&path)["context_usage_display"], "left".into());
        assert_eq!(
            load(&path).unwrap().context_usage_display,
            AccountUsageDisplay::Left
        );
    }

    #[test]
    fn an_old_file_that_showed_used_context_keeps_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_three_context_usage(&path, AccountUsageDisplay::Used);
        assert_eq!(
            load(&path).unwrap().context_usage_display,
            AccountUsageDisplay::Used
        );
    }

    #[test]
    fn a_newer_preference_defaults_revision_is_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        revision_one_preferences(&path, false);
        let mut document = saved(&path);
        document.insert(
            "preference_defaults_revision".into(),
            i64::from(PREFERENCE_DEFAULTS_REVISION + 1).into(),
        );
        fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        assert!(!loaded.focus_follows_mouse);
        assert_eq!(
            loaded.preference_defaults_revision,
            PREFERENCE_DEFAULTS_REVISION + 1
        );
    }

    #[test]
    fn every_retired_default_names_an_action_and_parses() {
        for retired in RETIRED_SHORTCUT_DEFAULTS {
            assert!(
                SHORTCUT_ACTIONS.contains(&retired.action),
                "{}",
                retired.action
            );
            assert!(retired.retired_in <= SHORTCUT_DEFAULTS_REVISION);
            let successor = retired_default(retired.action, retired.retired_in)
                .map(|chords| chords.iter().map(|chord| (*chord).to_owned()).collect())
                .unwrap_or_else(|| default_chords(retired.action));
            assert_ne!(
                successor, retired.chords,
                "{} did not change at revision {}",
                retired.action, retired.retired_in
            );
            for chord in retired.chords {
                parse_shortcut(chord).unwrap();
            }
        }
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn new_channel_migration_preserves_a_custom_chord_but_rejects_explicit_conflicts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut table = toml::Value::try_from(AppSettings::default()).unwrap();
        let shortcuts = table["keyboard_shortcuts"].as_table_mut().unwrap();
        shortcuts.remove("new_channel");
        shortcuts.insert(
            "new_terminal".into(),
            toml::Value::Array(vec![toml::Value::String("Ctrl+Shift+g".into())]),
        );
        fs::write(&path, toml::to_string(&table).unwrap()).unwrap();
        let migrated = load(&path).unwrap();
        assert_eq!(migrated.keyboard_shortcuts.new_terminal, ["Ctrl+Shift+g"]);
        assert!(migrated.keyboard_shortcuts.new_channel.is_empty());
        save(&path, &migrated).unwrap();
        assert_eq!(load(&path).unwrap(), migrated);

        let mut conflicting = migrated;
        conflicting.keyboard_shortcuts.new_channel = vec!["Ctrl+Shift+G".into()];
        assert!(matches!(
            conflicting.validate(),
            Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
        ));
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn clone_pane_migration_preserves_owned_chords_and_existing_channel_bindings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        for (version, terminal, channel) in [
            (2, "\"Ctrl+Shift+d\"", "\"Ctrl+Shift+T\""),
            (3, "[\"Ctrl+Shift+d\"]", "[\"Ctrl+Shift+T\"]"),
        ] {
            let inspector = if version == 3 {
                "inspector_width = 380.0\n"
            } else {
                ""
            };
            // The fixture spells the action `new_thread` on purpose: that is
            // how every settings file written before the rename names it, at
            // the current schema version as well as at version 2.
            fs::write(&path, format!("schema_version = {version}\nmax_hot_cards = 6\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = 280.0\ndefault_column_fraction = 0.72\n{inspector}[keyboard_shortcuts]\nnew_terminal = {terminal}\nnew_thread = {channel}\n")).unwrap();
            let migrated = load(&path).unwrap();
            assert_eq!(migrated.keyboard_shortcuts.new_terminal, ["Ctrl+Shift+d"]);
            assert_eq!(migrated.keyboard_shortcuts.new_channel, ["Ctrl+Shift+T"]);
            assert!(migrated.keyboard_shortcuts.clone_pane.is_empty());
            save(&path, &migrated).unwrap();
            assert_eq!(load(&path).unwrap(), migrated);

            let mut conflicting = migrated;
            conflicting.keyboard_shortcuts.clone_pane = vec!["Ctrl+Shift+D".into()];
            assert!(matches!(
                conflicting.validate(),
                Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
            ));
        }
    }

    #[test]
    fn explicit_creation_shortcuts_survive_loading_even_when_defaults_are_free() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        for (clone_pane, new_channel) in [
            (vec!["Alt+Shift+E".into()], vec!["Ctrl+Shift+N".into()]),
            (Vec::new(), Vec::new()),
        ] {
            let mut settings = AppSettings::default();
            settings.keyboard_shortcuts.clone_pane = clone_pane;
            settings.keyboard_shortcuts.new_channel = new_channel;
            settings.keyboard_shortcuts.new_native_thread.clear();
            save(&path, &settings).unwrap();
            assert_eq!(load(&path).unwrap(), settings);
        }
    }

    #[test]
    fn rejects_a_font_family_that_names_nothing() {
        let whitespace_only = AppSettings {
            terminal_font_family: "   ".to_owned(),
            ..AppSettings::default()
        };
        assert!(matches!(
            whitespace_only.validate(),
            Err(SettingsError::Invalid(_))
        ));

        let too_long = AppSettings {
            terminal_font_family: "F".repeat(129),
            ..AppSettings::default()
        };
        assert!(matches!(
            too_long.validate(),
            Err(SettingsError::Invalid(_))
        ));

        let named = AppSettings {
            terminal_font_family: "Fira Code".to_owned(),
            ..AppSettings::default()
        };
        assert!(named.validate().is_ok());
    }

    #[test]
    fn keyboard_shortcuts_are_validated_as_unique_modified_chords() {
        for (chord, key) in [
            ("Ctrl+F1", ShortcutKey::Function(1)),
            ("Alt+F12", ShortcutKey::Function(12)),
            ("Ctrl+Comma", ShortcutKey::Character(',')),
            ("Ctrl+=", ShortcutKey::Character('=')),
            ("Ctrl+-", ShortcutKey::Character('-')),
            ("Ctrl+Plus", ShortcutKey::Character('+')),
        ] {
            assert_eq!(parse_shortcut(chord).unwrap().key, key);
        }
        assert!(parse_shortcut("Ctrl+F13").is_err());
        assert_eq!(
            parse_shortcut("Ctrl+Shift+N").unwrap(),
            ShortcutBinding {
                control: true,
                alt: false,
                shift: true,
                logo: false,
                key: ShortcutKey::Character('n'),
            }
        );
        assert!(parse_shortcut("T").is_err());
        assert_eq!(
            parse_shortcut("Alt+Shift+Tab").unwrap(),
            ShortcutBinding {
                control: false,
                alt: true,
                shift: true,
                logo: false,
                key: ShortcutKey::Tab,
            }
        );
        // Tab alone still belongs to focus traversal inside a card.
        assert!(parse_shortcut("Tab").is_err());
        assert!(parse_shortcut("Ctrl+Alt+Left").is_ok());
        assert!(parse_shortcut("Ctrl+NotAKey").is_err());
        assert_eq!(
            parse_shortcut("ctrl+pageup").unwrap(),
            ShortcutBinding {
                control: true,
                alt: false,
                shift: false,
                logo: false,
                key: ShortcutKey::PageUp,
            }
        );
        assert_eq!(
            parse_shortcut("Ctrl+Shift+PageDown").unwrap().key,
            ShortcutKey::PageDown
        );
        assert_eq!(
            parse_shortcut("ctrl+shift+space").unwrap().key,
            ShortcutKey::Space
        );
        assert_eq!(
            shortcut_search_keywords("Control+Shift+space"),
            "Ctrl+Shift+Space"
        );
        // Shift+PageUp scrolls a terminal's own scrollback.
        assert!(parse_shortcut("Shift+PageUp").is_err());

        // Conflicts are detected across actions and across every chord in an
        // action, not just the first.
        let mut conflicting = AppSettings::default();
        conflicting.keyboard_shortcuts.next_column =
            conflicting.keyboard_shortcuts.previous_column.clone();
        assert!(matches!(
            conflicting.validate(),
            Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
        ));

        let mut alternate_conflict = AppSettings::default();
        alternate_conflict
            .keyboard_shortcuts
            .new_terminal
            .push(alternate_conflict.keyboard_shortcuts.previous_column[0].clone());
        assert!(matches!(
            alternate_conflict.validate(),
            Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
        ));

        // An action bound to nothing would be silently unreachable.
        let mut unbound = AppSettings::default();
        unbound.keyboard_shortcuts.search_projects.clear();
        assert!(matches!(
            unbound.validate(),
            Err(SettingsError::InvalidShortcut(_))
        ));

        assert!(AppSettings::default().validate().is_ok());
    }

    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn new_review_navigation_migration_preserves_existing_bindings() {
        let mut value = toml::Value::try_from(AppSettings::default()).unwrap();
        let shortcuts = value
            .get_mut("keyboard_shortcuts")
            .unwrap()
            .as_table_mut()
            .unwrap();
        for key in [
            "review_next_unviewed",
            "review_next_change",
            "review_previous_change",
        ] {
            shortcuts.remove(key);
        }
        shortcuts.insert("new_terminal".into(), vec!["Alt+J"].into());
        shortcuts.insert("search_projects".into(), vec!["Alt+Shift+Down"].into());
        let migrated: AppSettings = value.try_into().unwrap();
        assert!(migrated.keyboard_shortcuts.review_next_change.is_empty());
        assert!(migrated.keyboard_shortcuts.review_next_unviewed.is_empty());
        assert_eq!(
            migrated.keyboard_shortcuts.review_previous_change,
            ["Alt+K"]
        );
        migrated.validate().unwrap();
    }

    #[test]
    fn a_chord_a_card_needs_for_safety_cannot_be_bound() {
        // A bound chord is reserved, so the card never sees it: binding one of
        // these would leave a runaway program with no way to be stopped.
        for chord in ["Ctrl+C", "Ctrl+D", "Ctrl+Z", "Ctrl+S", "Ctrl+Q"] {
            let mut settings = AppSettings::default();
            settings.keyboard_shortcuts.new_terminal = vec![chord.to_owned()];
            assert!(
                matches!(
                    settings.validate(),
                    Err(SettingsError::InvalidShortcut(message)) if message.contains("card")
                ),
                "{chord} was accepted"
            );
        }

        // The gesture only reaches the child as a control character when Ctrl
        // is alone: the shifted and Alt forms send something else, or nothing,
        // and stay bindable.
        for chord in ["Ctrl+Shift+X", "Ctrl+Alt+D", "Super+Z"] {
            let mut settings = AppSettings::default();
            settings.keyboard_shortcuts.new_terminal = vec![chord.to_owned()];
            assert!(settings.validate().is_ok(), "{chord} was refused");
        }
    }

    #[test]
    fn native_fixed_chords_refuse_conflicting_actions_by_name() {
        let (primary, copy) = match ShortcutPlatform::CURRENT {
            ShortcutPlatform::Linux => ("Ctrl", "Ctrl+Shift+C"),
            ShortcutPlatform::MacOs => ("Cmd", "Cmd+C"),
        };
        for (chord, label) in [
            ("Ctrl+Tab".to_owned(), "Cycle recent panes"),
            (format!("{primary}+="), "Increase font size"),
            (copy.to_owned(), "Copy terminal selection"),
            (
                format!("{primary}+Shift+S"),
                "Stage / unstage selected lines",
            ),
        ] {
            let mut settings = AppSettings::default();
            settings.keyboard_shortcuts.new_terminal = vec![chord.clone()];
            assert!(
                matches!(settings.validate(), Err(SettingsError::InvalidShortcut(reason)) if reason.contains(label)),
                "{chord}"
            );
        }
    }

    #[test]
    fn a_chord_line_round_trips_through_the_dialog_representation() {
        let chords = vec!["Alt+Q".to_owned(), "Alt+Left".to_owned()];
        assert_eq!(format_chords(&chords), "Alt+Q, Alt+Left");
        assert_eq!(parse_chords(&format_chords(&chords)), chords);

        // Whitespace and the separator left behind mid-edit are not chords.
        assert_eq!(parse_chords(" Ctrl+T ,, "), vec!["Ctrl+T".to_owned()]);
        assert!(parse_chords("  ").is_empty());
    }

    #[test]
    fn legacy_scrollback_lines_migrate_and_save_only_the_explicit_byte_unit() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for (lines, mib) in [(0, 0), (1, 1), (10_000, 10), (1_000_000, 977)] {
            fs::write(&path, format!(
                "schema_version = 3\nterminal_scrollback_lines = {lines}\nfuture_history = 'keep'\n"
            )).unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.settings.terminal_scrollback_mib, mib);
            assert_eq!(loaded.set_aside().count(), 0);
            save(&path, &loaded.settings).unwrap();
            let saved: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert!(!saved.contains_key("terminal_scrollback_lines"));
            assert_eq!(
                saved["terminal_scrollback_mib"].as_integer(),
                Some(mib as i64)
            );
            assert_eq!(saved["future_history"].as_str(), Some("keep"));
            assert_eq!(load(&path).unwrap().terminal_scrollback_mib, mib);
        }
        assert_eq!(AppSettings::default().terminal_scrollback_mib, 16);
        assert_eq!(
            load_current_toml("schema_version = 3")
                .unwrap()
                .settings
                .terminal_scrollback_mib,
            16
        );
    }

    #[test]
    fn explicit_scrollback_mib_wins_and_invalid_legacy_input_is_not_silent() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for legacy in ["10000", "-1", "1000001", "'unreadable'"] {
            fs::write(&path, format!(
                "schema_version = 3\nterminal_scrollback_lines = {legacy}\nterminal_scrollback_mib = 32\n"
            )).unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.settings.terminal_scrollback_mib, 32);
            assert_eq!(loaded.set_aside().count(), 0);
            save(&path, &loaded.settings).unwrap();
            let saved: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert!(!saved.contains_key("terminal_scrollback_lines"));
            assert_eq!(saved["terminal_scrollback_mib"].as_integer(), Some(32));
        }
        for invalid in ["-1", "1000001", "9223372036854775807", "'unreadable'"] {
            fs::write(
                &path,
                format!("schema_version = 3\nterminal_scrollback_lines = {invalid}\n"),
            )
            .unwrap();
            let loaded = load_detailed(&path).unwrap();
            assert_eq!(loaded.settings.terminal_scrollback_mib, 16);
            assert_eq!(loaded.set_aside().count(), 1, "{invalid}");
            save(&path, &loaded.settings).unwrap();
            let saved: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let original: toml::Table = toml::from_str(&format!("value = {invalid}")).unwrap();
            assert_eq!(saved["terminal_scrollback_mib"], original["value"]);
            assert!(!saved.contains_key("terminal_scrollback_lines"));
        }
        let invalid_current = load_current_toml(
            "schema_version = 3\nterminal_scrollback_lines = 10000\nterminal_scrollback_mib = -1\n",
        )
        .unwrap();
        assert_eq!(invalid_current.settings.terminal_scrollback_mib, 16);
        assert_eq!(invalid_current.set_aside().count(), 1);
    }

    #[test]
    fn version_two_scrollback_migration_keeps_legacy_bounds_and_zero() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for (lines, expected) in [
            (0, Some(0)),
            (10_000, Some(10)),
            (1_000_000, Some(977)),
            (1_000_001, None),
        ] {
            fs::write(&path, format!(
                "schema_version = 2\nmax_hot_cards = 8\nhibernation_delay_ms = 30000\nterminal_font_size = 14.0\nsidebar_width = 260.0\ndefault_column_fraction = 0.5\nterminal_scrollback_lines = {lines}\n"
            )).unwrap();
            match expected {
                Some(mib) => assert_eq!(load(&path).unwrap().terminal_scrollback_mib, mib),
                None => assert!(matches!(load(&path), Err(SettingsError::Invalid(_)))),
            }
        }
    }

    #[test]
    fn terminal_scrollback_mib_is_bounded() {
        let at_limit = AppSettings {
            terminal_scrollback_mib: MAX_TERMINAL_SCROLLBACK_MIB,
            ..AppSettings::default()
        };
        assert!(at_limit.validate().is_ok());
        let above_limit = AppSettings {
            terminal_scrollback_mib: MAX_TERMINAL_SCROLLBACK_MIB + 1,
            ..AppSettings::default()
        };
        assert!(matches!(
            above_limit.validate(),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn terminal_scroll_size_defaults_to_two_and_is_bounded() {
        assert_eq!(AppSettings::default().terminal_scroll_size, 2);
        assert!(
            AppSettings {
                terminal_scroll_size: MAX_TERMINAL_SCROLL_SIZE,
                ..AppSettings::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            AppSettings {
                terminal_scroll_size: 0,
                ..AppSettings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AppSettings {
                terminal_scroll_size: MAX_TERMINAL_SCROLL_SIZE + 1,
                ..AppSettings::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn terminal_scroll_speed_defaults_to_one_and_is_bounded() {
        assert_eq!(AppSettings::default().terminal_scroll_speed, 1.0);
        for speed in [0.25, 4.0] {
            assert!(
                AppSettings {
                    terminal_scroll_speed: speed,
                    ..AppSettings::default()
                }
                .validate()
                .is_ok()
            );
        }
        for speed in [0.0, 4.01] {
            assert!(
                AppSettings {
                    terminal_scroll_speed: speed,
                    ..AppSettings::default()
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn old_scroll_speed_setting_migrates_to_scroll_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let document = toml::to_string(&AppSettings::default()).unwrap();
        let old_base = document
            .replace("terminal_scroll_speed = 1.0\n", "")
            .replace("terminal_scroll_size = 2\n", "");
        let old_default = old_base.replace(
            "terminal_padding",
            "terminal_scroll_speed = 1\nterminal_padding",
        );
        fs::write(&path, old_default).unwrap();
        assert_eq!(load(&path).unwrap().terminal_scroll_size, 2);

        let old_custom = old_base.replace(
            "terminal_padding",
            "terminal_scroll_speed = 4\nterminal_padding",
        );
        fs::write(&path, old_custom).unwrap();
        assert_eq!(load(&path).unwrap().terminal_scroll_size, 4);

        let current =
            document.replace("terminal_scroll_speed = 1.0", "terminal_scroll_speed = 2.5");
        fs::write(&path, &current).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.terminal_scroll_size, 2);
        assert_eq!(loaded.terminal_scroll_speed, 2.5);
        fs::write(&path, current.replace("terminal_scroll_size = 2\n", "")).unwrap();
        assert_eq!(load(&path).unwrap().terminal_scroll_speed, 2.5);
    }

    #[test]
    fn inspector_width_round_trips_only_within_rendered_bounds() {
        for width in [
            layout_metrics::INSPECTOR_MIN_WIDTH,
            layout_metrics::INSPECTOR_DEFAULT_WIDTH,
            layout_metrics::INSPECTOR_MAX_WIDTH,
        ] {
            let settings = AppSettings {
                inspector_width: width,
                ..AppSettings::default()
            }
            .validate()
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let path = path_in(&directory);
            save(&path, &settings).unwrap();
            assert_eq!(load(&path).unwrap().inspector_width, width);
        }
        for width in [
            layout_metrics::INSPECTOR_MIN_WIDTH - 1.0,
            layout_metrics::INSPECTOR_MAX_WIDTH + 1.0,
            f32::NAN,
        ] {
            assert!(
                AppSettings {
                    inspector_width: width,
                    ..AppSettings::default()
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn legacy_json_is_migrated_only_when_toml_is_absent() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let legacy_path = directory.path().join("settings.json");
        let settings = AppSettings {
            terminal_font_size: 18.0,
            default_column_fraction: 0.65,
            ..AppSettings::default()
        };
        fs::write(
            &legacy_path,
            br#"{"terminal_font_size":18.0,"default_column_fraction":0.65}"#,
        )
        .unwrap();

        assert_eq!(load(&path).unwrap(), settings);
        assert!(path.is_file());
        assert!(!legacy_path.exists());
        assert_eq!(load(&path).unwrap(), settings);
    }

    #[test]
    fn existing_toml_wins_and_leaves_legacy_json_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let legacy_path = directory.path().join("settings.json");
        let canonical = AppSettings {
            terminal_font_size: 19.0,
            ..AppSettings::default()
        };
        let legacy = AppSettings {
            terminal_font_size: 11.0,
            ..AppSettings::default()
        };
        fs::write(&path, toml::to_string(&canonical).unwrap()).unwrap();
        fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        assert_eq!(load(&path).unwrap(), canonical);
        assert!(legacy_path.exists());
    }

    #[test]
    fn malformed_canonical_toml_never_falls_back_to_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let legacy_path = directory.path().join("settings.json");
        fs::write(&path, b"not = [valid").unwrap();
        fs::write(
            &legacy_path,
            serde_json::to_vec_pretty(&AppSettings::default()).unwrap(),
        )
        .unwrap();

        assert!(matches!(load(&path), Err(SettingsError::Toml(_))));
        assert!(legacy_path.exists());
    }

    /// A settings file as a newer build writes it: this build's defaults
    /// plus whatever `extend` adds.
    fn newer_build_document(path: &Path, extend: impl FnOnce(&mut toml::Table)) {
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        extend(&mut document);
        fs::write(path, toml::to_string_pretty(&document).unwrap()).unwrap();
    }

    fn saved(path: &Path) -> toml::Table {
        toml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn server_mut(document: &mut toml::Table, index: usize) -> &mut toml::Table {
        document["language_servers"].as_array_mut().unwrap()[index]
            .as_table_mut()
            .unwrap()
    }

    #[test]
    fn a_newer_builds_keys_load_and_survive_an_older_builds_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document.insert("future_preference".into(), true.into());
            let mut section = toml::Table::new();
            section.insert("depth".into(), 2.into());
            document.insert("future_section".into(), section.into());
            document["keyboard_shortcuts"]
                .as_table_mut()
                .unwrap()
                .insert("future_action".into(), vec!["Alt+F12"].into());
            server_mut(document, 0).insert("future_option".into(), 3.into());
            server_mut(document, 1)["languages"].as_array_mut().unwrap()[0]
                .as_table_mut()
                .unwrap()
                .insert("future_flag".into(), true.into());
        });

        let loaded = load(&path).unwrap();
        assert_eq!(loaded, AppSettings::default());

        // This build changes one of its own settings; everything it did not
        // understand is written back where it was.
        let desired = AppSettings {
            max_hot_cards: loaded.max_hot_cards + 1,
            ..loaded.clone()
        };
        save_merged(&path, &loaded, &desired).unwrap();
        let file = saved(&path);
        assert_eq!(file["future_preference"], true.into());
        assert_eq!(file["future_section"]["depth"], 2.into());
        assert_eq!(
            file["keyboard_shortcuts"]["future_action"],
            vec!["Alt+F12"].into()
        );
        assert_eq!(file["language_servers"][0]["future_option"], 3.into());
        assert_eq!(
            file["language_servers"][1]["languages"][0]["future_flag"],
            true.into()
        );
        assert_eq!(load(&path).unwrap(), desired);
        let text = fs::read_to_string(&path).unwrap();
        // The file still reads in this build's own order, and each `f32` at
        // its shortest form.
        assert!(text.starts_with("schema_version = "));
        assert!(text.contains(&format!(
            "\nterminal_line_height = {}\n",
            AppSettings::default().terminal_line_height
        )));

        // A list entry's keys follow the entry, not its position.
        let first = desired.language_servers[0].id.clone();
        let mut removed = desired.clone();
        removed.language_servers.remove(1);
        save(&path, &removed).unwrap();
        removed.language_servers.remove(0);
        save(&path, &removed).unwrap();
        let file = saved(&path);
        assert!(
            file["language_servers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|server| server.get("future_option").is_none()
                    && server["id"].as_str() != Some(first.as_str()))
        );
        assert_eq!(file["future_preference"], true.into());
    }

    #[test]
    fn a_list_entrys_unknown_key_survives_an_earlier_entry_being_removed() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            server_mut(document, 1).insert("future_option".into(), 3.into());
        });
        let mut settings = load(&path).unwrap();
        let kept = settings.language_servers[1].id.clone();
        settings.language_servers.remove(0);
        save(&path, &settings).unwrap();
        let file = saved(&path);
        assert_eq!(file["language_servers"][0]["id"], kept.as_str().into());
        assert_eq!(file["language_servers"][0]["future_option"], 3.into());
    }

    #[test]
    fn a_value_this_build_cannot_read_falls_back_and_is_kept_until_changed() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document.insert("terminal_theme".into(), "future_preset".into());
            document.insert("app_theme".into(), "future_scheme".into());
            let mut palette =
                toml::Table::try_from(crate::terminal::TerminalTheme::Dark.palette()).unwrap();
            palette.insert("selection".into(), "#445566".into());
            document.insert("custom_terminal_theme".into(), palette.into());
        });

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.terminal_theme, AppSettings::default().terminal_theme);
        assert_eq!(loaded.app_theme, AppSettings::default().app_theme);

        // Saved untouched, the newer build's values are still there.
        let desired = AppSettings {
            max_hot_cards: loaded.max_hot_cards + 1,
            ..loaded.clone()
        };
        save_merged(&path, &loaded, &desired).unwrap();
        let file = saved(&path);
        assert_eq!(file["terminal_theme"], "future_preset".into());
        assert_eq!(file["app_theme"], "future_scheme".into());
        assert_eq!(file["custom_terminal_theme"]["selection"], "#445566".into());
        assert_eq!(load(&path).unwrap(), desired);

        // A value chosen in this build replaces the one it could not read.
        let chosen = AppSettings {
            terminal_theme: crate::terminal::TerminalTheme::Nord,
            ..desired.clone()
        };
        save_merged(&path, &desired, &chosen).unwrap();
        let file = saved(&path);
        assert_eq!(file["terminal_theme"], "nord".into());
        assert_eq!(file["app_theme"], "future_scheme".into());
    }

    #[test]
    fn a_kept_shortcut_gives_up_a_chord_this_build_has_since_bound() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document["keyboard_shortcuts"]
                .as_table_mut()
                .unwrap()
                .insert("future_action".into(), vec!["Alt+M", "Alt+F12"].into());
        });
        let loaded = load(&path).unwrap();
        let mut desired = loaded.clone();
        desired.keyboard_shortcuts.new_terminal = vec!["alt+m".into()];
        save_merged(&path, &loaded, &desired).unwrap();
        assert_eq!(
            saved(&path)["keyboard_shortcuts"]["future_action"],
            vec!["Alt+F12"].into()
        );
    }

    #[test]
    fn a_newer_schema_is_never_saved_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let newer = AppSettings {
            schema_version: SETTINGS_SCHEMA_VERSION + 1,
            ..AppSettings::default()
        };
        let text = toml::to_string(&newer).unwrap();
        fs::write(&path, &text).unwrap();
        assert!(matches!(
            save(&path, &AppSettings::default()),
            Err(SettingsError::UnsupportedSchema(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    /// A newer build may drop a setting; this one uses its default and
    /// writes it only once it is changed here.
    #[test]
    fn a_setting_missing_from_the_file_takes_its_default() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document.remove("sidebar_width");
        });
        let loaded = load(&path).unwrap();
        assert_eq!(loaded, AppSettings::default());
        // It stays out of the file until it is changed here, so a newer
        // build that dropped it never reads it back.
        let desired = AppSettings {
            max_hot_cards: loaded.max_hot_cards + 1,
            ..loaded.clone()
        };
        save_merged(&path, &loaded, &desired).unwrap();
        assert!(!saved(&path).contains_key("sidebar_width"));
        assert_eq!(load(&path).unwrap(), desired);
        let chosen = AppSettings {
            sidebar_width: desired.sidebar_width + 10.0,
            ..desired.clone()
        };
        save_merged(&path, &desired, &chosen).unwrap();
        assert!(saved(&path).contains_key("sidebar_width"));
        assert_eq!(load(&path).unwrap(), chosen);
    }

    #[test]
    fn shortcut_action_names_are_the_serialized_ones() {
        let table = toml::Table::try_from(KeyboardShortcuts::default()).unwrap();
        assert!(table.keys().eq(SHORTCUT_ACTIONS.iter()));
    }

    /// Each shortcut action this build cannot use falls back alone, however
    /// many fail the same way, and the file keeps what it held.
    #[test]
    fn every_unusable_shortcut_falls_back_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut chords = toml::Table::new();
        chords.insert("chords".into(), vec!["Alt+Y"].into());
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+F13"].into());
            shortcuts.insert("search_projects".into(), vec!["Alt+F13"].into());
            // A shape this build does not know costs only its own action.
            shortcuts.insert("clone_pane".into(), chords.clone().into());
            shortcuts.insert("cycle_pane_width".into(), vec!["Alt+X"].into());
        });
        let original = saved(&path)["keyboard_shortcuts"].clone();
        let loaded = load_detailed(&path).unwrap();
        let defaults = KeyboardShortcuts::default();
        let shortcuts = &loaded.settings.keyboard_shortcuts;
        assert_eq!(shortcuts.new_terminal, defaults.new_terminal);
        assert_eq!(shortcuts.search_projects, defaults.search_projects);
        assert_eq!(shortcuts.clone_pane, defaults.clone_pane);
        assert_eq!(shortcuts.cycle_pane_width, ["Alt+X"], "the rest is read");
        assert_eq!(loaded.set_aside().count(), 3);

        // Another shortcut changed here keeps them all.
        let mut desired = loaded.settings.clone();
        desired.keyboard_shortcuts.previous_workspace = vec!["Alt+Shift+P".into()];
        save_merged(&path, &loaded.settings, &desired).unwrap();
        let file = saved(&path);
        for action in ["new_terminal", "search_projects", "clone_pane"] {
            assert_eq!(
                file["keyboard_shortcuts"][action], original[action],
                "{action}"
            );
        }
        assert_eq!(load(&path).unwrap(), desired);
    }

    /// A fallback that takes a chord the file gave another action blames that
    /// action in this build, and the file keeps both as they were.
    #[test]
    fn a_fallback_conflict_costs_the_file_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+F13"].into());
            shortcuts.insert("search_projects".into(), vec!["Ctrl+Shift+T"].into());
        });
        let original = saved(&path)["keyboard_shortcuts"].clone();
        let loaded = load(&path).unwrap();
        let desired = AppSettings {
            max_hot_cards: loaded.max_hot_cards + 1,
            ..loaded.clone()
        };
        save_merged(&path, &loaded, &desired).unwrap();
        assert_eq!(saved(&path)["keyboard_shortcuts"], original);
        assert_eq!(load(&path).unwrap(), desired);
    }

    /// A newer build that dropped an action may bind its chord elsewhere. This
    /// build binds the action it still has, and the file keeps the newer
    /// build's binding and never gains the dropped action.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_dropped_actions_chord_stays_where_the_newer_build_put_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("search_projects");
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+Shift+F"].into());
        });
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.keyboard_shortcuts.search_projects, ["Ctrl+Shift+F"]);
        for _ in 0..2 {
            let current = load(&path).unwrap();
            let desired = AppSettings {
                max_hot_cards: current.max_hot_cards + 1,
                ..current.clone()
            };
            save_merged(&path, &current, &desired).unwrap();
            let file = saved(&path);
            assert_eq!(
                file["keyboard_shortcuts"]["new_terminal"],
                vec!["Ctrl+Shift+F"].into()
            );
            assert!(file["keyboard_shortcuts"].get("search_projects").is_none());
        }
    }

    /// An action the file lacks whose default chord the file gave another is
    /// left unbound, and stays so once that chord is freed: the migration's
    /// choice is written, not the default it withheld.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn a_missing_action_left_unbound_stays_unbound() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("review_toggle_viewed");
            shortcuts.insert("new_terminal".into(), vec!["Alt+V"].into());
        });
        let loaded = load(&path).unwrap();
        assert!(loaded.keyboard_shortcuts.review_toggle_viewed.is_empty());
        let mut desired = loaded.clone();
        desired.keyboard_shortcuts.new_terminal = vec!["Alt+N".into()];
        save_merged(&path, &loaded, &desired).unwrap();
        assert_eq!(load(&path).unwrap(), desired);
    }

    /// A kept action that gives up its last chord is not kept, so the chords
    /// this build writes for it in turn cost the other kept actions; the file
    /// never binds a chord twice.
    #[cfg(target_os = "linux")] // Linux's defaults history
    #[test]
    fn an_unkept_action_never_leaves_a_chord_bound_twice() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("search_projects");
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+Shift+F"].into());
            shortcuts.insert("future_action".into(), vec!["Ctrl+Shift+T"].into());
        });
        let loaded = load(&path).unwrap();
        let mut desired = loaded.clone();
        desired.keyboard_shortcuts.search_projects = vec!["Ctrl+Shift+F".into(), "Alt+S".into()];
        save_merged(&path, &loaded, &desired).unwrap();
        let file = saved(&path);
        let bindings: Vec<ShortcutBinding> = file["keyboard_shortcuts"]
            .as_table()
            .unwrap()
            .values()
            .flat_map(|chords| chords.as_array().unwrap())
            .map(|chord| parse_shortcut(chord.as_str().unwrap()).unwrap())
            .collect();
        for (index, binding) in bindings.iter().enumerate() {
            assert!(!bindings[..index].contains(binding), "{file:#?}");
        }
        assert_eq!(load(&path).unwrap(), desired);
    }

    /// The channel shortcut's old name is read, and set aside, under the name
    /// this build writes.
    #[test]
    fn a_legacy_shortcut_name_is_set_aside_under_its_current_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("new_channel");
            shortcuts.insert("new_thread".into(), vec!["Alt+F13"].into());
        });
        let loaded = load(&path).unwrap();
        save(&path, &loaded).unwrap();
        let file = saved(&path);
        assert_eq!(
            file["keyboard_shortcuts"]["new_channel"],
            vec!["Alt+F13"].into()
        );
        assert!(file["keyboard_shortcuts"].get("new_thread").is_none());
    }

    /// A value this build cannot read inside a list entry is dropped from the
    /// entry where it may be, and otherwise costs the whole list; either way
    /// the file keeps it while this build leaves the list as it read it.
    #[test]
    fn an_unreadable_value_in_a_list_entry_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut future = toml::Table::new();
        future.insert("future".into(), 1.into());
        newer_build_document(&path, |document| {
            server_mut(document, 0).insert("root_markers".into(), future.clone().into());
        });
        let loaded = load_detailed(&path).unwrap();
        assert!(loaded.settings.language_servers[0].root_markers.is_empty());
        let notes = loaded.set_aside().collect::<Vec<_>>();
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("“language_servers[0].root_markers”"),
            "{notes:?}"
        );
        save(&path, &loaded.settings).unwrap();
        assert_eq!(
            saved(&path)["language_servers"][0]["root_markers"],
            future.clone().into()
        );

        // A required key cannot be dropped, so the list falls back whole.
        newer_build_document(&path, |document| {
            server_mut(document, 1).insert("command".into(), future.clone().into());
        });
        let original = saved(&path)["language_servers"].clone();
        let loaded = load_detailed(&path).unwrap();
        assert_eq!(loaded.settings, AppSettings::default());
        let notes = loaded.set_aside().collect::<Vec<_>>();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("“language_servers”"), "{notes:?}");
        assert!(
            !notes[0].contains("missing field"),
            "the reason is the value, not the fallback: {notes:?}"
        );
        let desired = AppSettings {
            max_hot_cards: loaded.settings.max_hot_cards + 1,
            ..loaded.settings.clone()
        };
        save_merged(&path, &loaded.settings, &desired).unwrap();
        assert_eq!(saved(&path)["language_servers"], original);
        assert_eq!(load(&path).unwrap(), desired);

        // A list that falls back for a fault of another entry reports that
        // fault, not what was set aside before it.
        newer_build_document(&path, |document| {
            server_mut(document, 0).insert("root_markers".into(), future.clone().into());
            server_mut(document, 1).remove("command");
        });
        let notes = load_detailed(&path)
            .unwrap()
            .set_aside()
            .collect::<Vec<_>>();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("missing field"), "{notes:?}");
    }

    /// Each `f32` is compared at the form it is written in, so a fallback for
    /// one is still kept.
    #[test]
    fn an_unreadable_float_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document.insert("terminal_line_height".into(), "tall".into());
        });
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.terminal_line_height,
            AppSettings::default().terminal_line_height
        );
        save(&path, &loaded).unwrap();
        assert_eq!(saved(&path)["terminal_line_height"], "tall".into());
    }

    /// A value that reads but that this build does not accept, such as a
    /// range a newer build widened or a key name it added, costs that one
    /// setting rather than the file, and says so.
    #[test]
    fn a_value_this_build_does_not_accept_falls_back_alone_and_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document.insert("ui_scale".into(), 2.5.into());
            document.insert("terminal_font_size".into(), 18.into());
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.insert("new_terminal".into(), vec!["Ctrl+FutureKey"].into());
            shortcuts.insert("search_projects".into(), vec!["Alt+S"].into());
        });
        let loaded = load_detailed(&path).unwrap();
        let settings = &loaded.settings;
        let defaults = AppSettings::default();
        assert_eq!(settings.ui_scale, defaults.ui_scale);
        assert_eq!(settings.terminal_font_size, 18.0, "the rest is read");
        assert_eq!(
            settings.keyboard_shortcuts.new_terminal,
            defaults.keyboard_shortcuts.new_terminal
        );
        assert_eq!(settings.keyboard_shortcuts.search_projects, ["Alt+S"]);
        let notes = loaded.set_aside().collect::<Vec<_>>();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes.iter().any(
                |note| note.contains("“ui_scale”") && note.contains("ui_scale must be between")
            )
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains("“keyboard_shortcuts.new_terminal”"))
        );

        let desired = AppSettings {
            max_hot_cards: settings.max_hot_cards + 1,
            ..settings.clone()
        };
        save_merged(&path, settings, &desired).unwrap();
        let file = saved(&path);
        assert_eq!(file["ui_scale"], 2.5.into());
        assert_eq!(
            file["keyboard_shortcuts"]["new_terminal"],
            vec!["Ctrl+FutureKey"].into()
        );
        assert_eq!(load(&path).unwrap(), desired);

        // Chosen here, it is this build's value that is saved.
        let chosen = AppSettings {
            ui_scale: 1.25,
            ..desired.clone()
        };
        save_merged(&path, &desired, &chosen).unwrap();
        assert_eq!(saved(&path)["ui_scale"], 1.25.into());
        assert_eq!(load(&path).unwrap(), chosen);
    }

    /// A newer build's action that loses every chord to this build is left
    /// out rather than written unbound.
    #[test]
    fn a_kept_shortcut_left_with_no_chord_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        newer_build_document(&path, |document| {
            document["keyboard_shortcuts"]
                .as_table_mut()
                .unwrap()
                .insert("future_action".into(), vec!["Alt+M"].into());
        });
        let loaded = load(&path).unwrap();
        let mut desired = loaded.clone();
        desired.keyboard_shortcuts.new_terminal = vec!["alt+m".into()];
        save_merged(&path, &loaded, &desired).unwrap();
        assert!(
            saved(&path)["keyboard_shortcuts"]
                .get("future_action")
                .is_none()
        );
    }

    /// A key a newer build added to the custom palette survives both where
    /// the palette is chosen and where it is kept.
    #[test]
    fn a_newer_palette_color_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut palette =
            toml::Table::try_from(crate::terminal::TerminalTheme::Dark.palette()).unwrap();
        palette.insert("future_color".into(), "#112233".into());
        newer_build_document(&path, |document| {
            let mut custom = toml::Table::new();
            custom.insert("custom".into(), palette.clone().into());
            document.insert("terminal_theme".into(), custom.into());
            document.insert("custom_terminal_theme".into(), palette.clone().into());
        });
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.terminal_theme,
            crate::terminal::TerminalTheme::Custom(crate::terminal::TerminalTheme::Dark.palette())
        );
        save(&path, &loaded).unwrap();
        let file = saved(&path);
        assert_eq!(
            file["terminal_theme"]["custom"]["future_color"],
            "#112233".into()
        );
        assert_eq!(
            file["custom_terminal_theme"]["future_color"],
            "#112233".into()
        );
        assert_eq!(load(&path).unwrap(), loaded);
    }

    /// Saving over a file that cannot be read is how a user recovers it.
    #[test]
    fn a_file_that_cannot_be_read_is_saved_over() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        fs::write(&path, "schema_version = 3\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&path).is_ok() {
            // Running with the privilege to read it anyway.
            return;
        }
        save(&path, &AppSettings::default()).unwrap();
        assert_eq!(load(&path).unwrap(), AppSettings::default());
    }

    #[test]
    fn rejects_future_missing_and_unusable_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);

        let future = AppSettings {
            schema_version: SETTINGS_SCHEMA_VERSION + 1,
            ..AppSettings::default()
        };
        fs::write(&path, toml::to_string(&future).unwrap()).unwrap();
        assert!(matches!(
            load(&path),
            Err(SettingsError::UnsupportedSchema(_))
        ));

        fs::write(&path, "schema_version = 1\n").unwrap();
        assert!(matches!(load(&path), Err(SettingsError::Toml(_))));

        // An out-of-range value costs only itself.
        let invalid = AppSettings {
            default_column_fraction: 0.1,
            ..AppSettings::default()
        };
        fs::write(&path, toml::to_string(&invalid).unwrap()).unwrap();
        assert_eq!(load(&path).unwrap(), AppSettings::default());

        let too_large = AppSettings {
            hibernation_delay_ms: MAX_TOML_INTEGER + 1,
            ..AppSettings::default()
        };
        assert!(matches!(
            too_large.validate(),
            Err(SettingsError::Invalid(_))
        ));
    }

    #[test]
    fn save_enforces_private_directory_and_file_modes() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o755)).unwrap();

        save(&path, &AppSettings::default()).unwrap();

        assert_eq!(
            fs::metadata(directory.path()).unwrap().permissions().mode() & 0o777,
            PRIVATE_DIRECTORY_MODE
        );
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            PRIVATE_FILE_MODE
        );
    }

    #[test]
    fn save_rejects_symlink_destination_without_touching_target() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let target = directory.path().join("target");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, &path).unwrap();

        assert!(matches!(
            save(&path, &AppSettings::default()),
            Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(fs::read(target).unwrap(), b"untouched");
    }

    #[test]
    fn save_rejects_symlinked_configuration_directory() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        let linked = root.path().join("linked");
        fs::create_dir(&target).unwrap();
        symlink(&target, &linked).unwrap();

        assert!(matches!(
            save(linked.join("settings.toml"), &AppSettings::default()),
            Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(!target.join("settings.toml").exists());
    }

    #[test]
    fn turned_off_providers_merge_per_key_and_keep_unknown_ones() {
        use crate::agent::Provider;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut base = AppSettings::default();
        assert!(
            Provider::ALL
                .into_iter()
                .all(|provider| base.uses_provider(provider))
        );
        base.providers.insert("future_agent".into(), false);
        save(&path, &base).unwrap();

        // Two windows each turn off a different provider from the same base.
        let mut muse = base.clone();
        muse.set_uses_provider(Provider::Muse, false);
        save_merged(&path, &base, &muse).unwrap();
        let mut antigravity = base.clone();
        antigravity.set_uses_provider(Provider::Antigravity, false);
        save_merged(&path, &base, &antigravity).unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.uses_provider(Provider::Muse));
        assert!(!saved.uses_provider(Provider::Antigravity));
        assert!(saved.uses_provider(Provider::Claude));
        assert_eq!(saved.providers.get("future_agent"), Some(&false));

        // Turning one back on removes only its key.
        let mut again = muse.clone();
        again.set_uses_provider(Provider::Muse, true);
        save_merged(&path, &muse, &again).unwrap();
        let saved = load(&path).unwrap();
        assert!(saved.uses_provider(Provider::Muse));
        assert!(!saved.uses_provider(Provider::Antigravity));
        assert!(!saved.providers.contains_key(Provider::Muse.executable()));
    }

    #[test]
    fn chosen_permission_modes_survive_a_save_and_merge_per_provider() {
        use crate::agent::Provider;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut base = AppSettings::default();
        assert_eq!(base.chat_permission_mode(Provider::Claude), None);
        base.chat_permission_modes
            .insert("future_agent".into(), "careful".into());
        save(&path, &base).unwrap();

        // Two windows each choose for a different provider from the same base.
        let mut claude = base.clone();
        assert!(claude.set_chat_permission_mode(Provider::Claude, "bypassPermissions"));
        assert!(!claude.set_chat_permission_mode(Provider::Claude, "bypassPermissions"));
        save_merged(&path, &base, &claude).unwrap();
        let mut codex = base.clone();
        codex.set_chat_permission_mode(Provider::Codex, "readOnly");
        save_merged(&path, &base, &codex).unwrap();
        let saved = load(&path).unwrap();
        assert_eq!(
            saved.chat_permission_mode(Provider::Claude),
            Some("bypassPermissions")
        );
        assert_eq!(
            saved.chat_permission_mode(Provider::Codex),
            Some("readOnly")
        );
        assert_eq!(saved.chat_permission_mode(Provider::Muse), None);
        assert_eq!(
            saved
                .chat_permission_modes
                .get("future_agent")
                .map(String::as_str),
            Some("careful")
        );

        // A settings file from before the table reads as no choice.
        let mut legacy: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        legacy.remove("chat_permission_modes");
        fs::write(&path, toml::to_string(&legacy).unwrap()).unwrap();
        assert!(load(&path).unwrap().chat_permission_modes.is_empty());
    }

    #[test]
    fn new_agents_choose_a_harness_and_keep_what_a_newer_build_wrote() {
        use crate::agent::Provider;

        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let base = AppSettings::default();
        // What you used last, on no harness in particular, until chosen.
        assert!(base.remembers_chat_choices());
        assert_eq!(base.new_agent_harness(), None);
        save(&path, &base).unwrap();

        // One window chooses a fixed start; another, from the same stale
        // base, the harness. Both survive, and so does the explicit choice
        // over a third window whose base predates it.
        let mut fixed = base.clone();
        fixed.new_agents.start_with = StartWith::Fixed;
        save_merged(&path, &base, &fixed).unwrap();
        let mut claude = base.clone();
        assert!(claude.set_new_agent_harness(Some(Provider::Claude)));
        assert!(!claude.set_new_agent_harness(Some(Provider::Claude)));
        save_merged_with_chat_preferences(&path, &base, &claude, [ChatPreference::Harness])
            .unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.remembers_chat_choices());
        assert_eq!(saved.new_agent_harness(), Some(Provider::Claude));
        let mut cleared = claude.clone();
        cleared.set_new_agent_harness(None);
        save_merged_with_chat_preferences(&path, &base, &cleared, [ChatPreference::Harness])
            .unwrap();
        assert_eq!(load(&path).unwrap().new_agent_harness(), None);

        // A harness or mode only a newer build knows reads as the default
        // here, and stays in the file when this build saves.
        let mut document: toml::Table =
            toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        document.insert(
            "new_agents".into(),
            toml::Value::Table(toml::toml! {
                start_with = "by_project"
                harness = "future_agent"
            }),
        );
        fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
        let newer = load(&path).unwrap();
        assert_eq!(newer.new_agents.start_with, StartWith::LastUsed);
        assert_eq!(newer.new_agent_harness(), None);
        save(&path, &newer).unwrap();
        let kept: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(kept["new_agents"]["harness"].as_str(), Some("future_agent"));
        assert_eq!(
            kept["new_agents"]["start_with"].as_str(),
            Some("by_project")
        );
    }

    #[test]
    fn chat_model_preferences_merge_by_provider_with_each_choice_intact() {
        use crate::agent::Provider;

        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let legacy = toml::Value::try_from(AppSettings::default()).unwrap();
        let mut legacy = legacy.as_table().unwrap().clone();
        legacy.remove("chat_model_preferences");
        fs::write(&path, toml::to_string(&legacy).unwrap()).unwrap();
        let mut base = load(&path).unwrap();
        assert!(base.chat_model_preferences.is_empty());
        base.chat_model_preferences.insert(
            "future_agent".into(),
            ChatModelPreference {
                model: "future-model".into(),
                reasoning: None,
            },
        );
        base.set_chat_model_preference(Provider::Claude, Some("a".into()), Some("low".into()));
        save(&path, &base).unwrap();

        let mut first = base.clone();
        first.set_chat_model_preference(Provider::Claude, Some("a".into()), Some("high".into()));
        first.set_chat_model_preference(Provider::Codex, Some("c".into()), None);
        save_merged(&path, &base, &first).unwrap();
        let mut second = base.clone();
        second.set_chat_model_preference(Provider::Claude, Some("b".into()), Some("low".into()));
        save_merged(&path, &base, &second).unwrap();

        let saved = load(&path).unwrap();
        assert_eq!(
            saved.chat_model_preference(Provider::Claude),
            Some(("b", Some("low")))
        );
        assert_eq!(
            saved.chat_model_preference(Provider::Codex),
            Some(("c", None))
        );
        assert_eq!(
            saved.chat_model_preferences.get("future_agent"),
            base.chat_model_preferences.get("future_agent")
        );

        let mut cleared = saved.clone();
        assert!(cleared.set_chat_model_preference(Provider::Claude, None, None));
        assert!(!cleared.set_chat_model_preference(Provider::Claude, None, None));
        save_merged(&path, &saved, &cleared).unwrap();
        assert_eq!(load(&path).unwrap(), cleared);
    }

    #[test]
    fn skipped_confirmations_merge_per_key_and_keep_unknown_ones() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut base = AppSettings::default();
        assert!(Confirmation::ALL.into_iter().all(|kind| base.asks(kind)));
        // A newer build's question survives this build's saves.
        base.confirmations.insert("future_question".into(), false);
        save(&path, &base).unwrap();

        // Two windows each skip a different question from the same base.
        let mut chat = base.clone();
        chat.set_asks(Confirmation::StopWorkingChat, false);
        save_merged(&path, &base, &chat).unwrap();
        let mut terminal = base.clone();
        terminal.set_asks(Confirmation::CloseActiveTerminal, false);
        save_merged(&path, &base, &terminal).unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.asks(Confirmation::StopWorkingChat));
        assert!(!saved.asks(Confirmation::CloseActiveTerminal));
        // The terminal question stays where older builds read it.
        assert!(!saved.confirm_terminal_close);
        assert!(!saved.confirmations.contains_key("close_active_terminal"));
        assert_eq!(saved.confirmations.get("future_question"), Some(&false));

        // Asking again removes only that question's key.
        let mut again = chat.clone();
        again.set_asks(Confirmation::StopWorkingChat, true);
        save_merged(&path, &chat, &again).unwrap();
        let saved = load(&path).unwrap();
        assert!(saved.asks(Confirmation::StopWorkingChat));
        assert!(!saved.asks(Confirmation::CloseActiveTerminal));
        assert_eq!(saved.confirmations.get("future_question"), Some(&false));
    }

    #[test]
    fn experiments_are_off_until_turned_on_and_off_removes_the_key() {
        let mut settings = AppSettings::default();
        assert!(!Experiment::ALL.is_empty());
        for &experiment in Experiment::ALL {
            assert!(!settings.experiment(experiment));
            settings.set_experiment(experiment, true);
            assert!(settings.experiment(experiment));
            assert_eq!(settings.experiments.get(experiment.key()), Some(&true));
            settings.set_experiment(experiment, false);
            assert!(!settings.experiment(experiment));
            assert!(!settings.experiments.contains_key(experiment.key()));
        }
        // An explicit `false`, as a hand edit might write, reads as off.
        settings
            .experiments
            .insert(Experiment::WorkspaceView.key().into(), false);
        assert!(!settings.experiment(Experiment::WorkspaceView));
    }

    /// The sidebar's checkouts are off by default and turn on from a hand
    /// edit as from Settings. Their saved modes survive either way, and the
    /// checkouts shortcut belongs to the experiment.
    #[test]
    fn sidebar_checkouts_are_an_experiment_that_keeps_their_modes() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut settings = AppSettings::default();
        settings.set_sidebar_worktrees(SidebarWorktrees::Expanded);
        save(&path, &settings).unwrap();
        let loaded = load(&path).unwrap();
        assert!(!loaded.experiment(Experiment::SidebarCheckouts));
        assert_eq!(loaded.sidebar_worktrees, SidebarWorktrees::Expanded);

        let mut document: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        document.insert(
            "experiments".into(),
            toml::toml! { sidebar_checkouts = true }.into(),
        );
        std::fs::write(&path, toml::to_string(&document).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.experiment(Experiment::SidebarCheckouts));
        assert_eq!(loaded.sidebar_worktrees, SidebarWorktrees::Expanded);

        let toggle = SHORTCUT_ACTIONS
            .iter()
            .position(|action| *action == "toggle_checkouts")
            .unwrap();
        assert_eq!(
            Experiment::of_shortcut_action(toggle),
            Some(Experiment::SidebarCheckouts)
        );
    }

    /// Candidates are on by default, in a new file and in one written before
    /// the setting existed, and turning them off or on again survives a save.
    #[test]
    fn candidates_are_on_by_default_and_their_choice_round_trips() {
        assert!(AppSettings::default().candidates_enabled);
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
        // As a build from before the setting wrote it.
        assert!(document.remove("candidates_enabled").is_some());
        fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
        let loaded = load_detailed(&path).unwrap();
        assert_eq!(loaded.set_aside().count(), 0);
        assert!(loaded.settings.candidates_enabled);

        let mut settings = loaded.settings;
        settings.set_candidates_enabled(false);
        save(&path, &settings).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("candidates_enabled = false")
        );
        let loaded = load(&path).unwrap();
        assert!(!loaded.candidates_enabled);
        assert_eq!(loaded, settings.clone().validate().unwrap());

        settings.set_candidates_enabled(true);
        save(&path, &settings).unwrap();
        assert!(load(&path).unwrap().candidates_enabled);
    }

    /// Open candidates has a chord of its own on each platform that no other
    /// default, fixed or system chord holds. While candidates are off the
    /// window does not offer it and it yields that chord to any other action;
    /// turning them on gives it back where it is free.
    #[test]
    fn open_candidates_belongs_to_candidates_and_yields_its_chord_while_off() {
        let index = SHORTCUT_ACTIONS
            .iter()
            .position(|action| *action == "open_candidates")
            .unwrap();
        assert!(INTRODUCED_SHORTCUT_ACTIONS.contains(&"open_candidates"));
        assert_eq!(Experiment::of_shortcut_action(index), None);
        let linux = KeyboardShortcuts::for_platform(ShortcutPlatform::Linux);
        let mac = KeyboardShortcuts::for_platform(ShortcutPlatform::MacOs);
        assert_eq!(linux.open_candidates, ["Ctrl+Shift+K"]);
        assert_eq!(mac.open_candidates, ["Cmd+Shift+K"]);
        assert_eq!(
            linux.fault_on(ShortcutPlatform::Linux).map(|f| f.action),
            None
        );
        assert_eq!(
            mac.fault_on(ShortcutPlatform::MacOs).map(|f| f.action),
            None
        );

        let chord = KeyboardShortcuts::default().open_candidates;
        let mut settings = AppSettings::default();
        assert!(settings.offers_shortcut(index));
        settings.set_candidates_enabled(false);
        assert!(!settings.offers_shortcut(index));
        // Every other action is offered as before.
        assert!(
            (0..SHORTCUT_ACTIONS.len())
                .filter(|other| *other != index)
                .all(|other| settings.offers_shortcut(other)
                    == AppSettings::default().offers_shortcut(other))
        );
        // A chord nothing else holds stays bound while off.
        assert_eq!(
            settings
                .clone()
                .validate()
                .unwrap()
                .keyboard_shortcuts
                .open_candidates,
            chord
        );

        // Bound to another action while off, it goes to that action.
        settings.keyboard_shortcuts.new_terminal = chord.clone();
        let mut settings = settings.validate().unwrap();
        assert_eq!(settings.keyboard_shortcuts.new_terminal, chord);
        assert!(settings.keyboard_shortcuts.open_candidates.is_empty());
        // Turned on while that action holds it, it stays unbound.
        settings.set_candidates_enabled(true);
        assert!(settings.keyboard_shortcuts.open_candidates.is_empty());
        assert!(settings.clone().validate().is_ok());

        // Freed, it comes back the next time candidates are turned on.
        settings.keyboard_shortcuts.new_terminal = KeyboardShortcuts::default().new_terminal;
        settings.set_candidates_enabled(false);
        settings.set_candidates_enabled(true);
        assert_eq!(settings.keyboard_shortcuts.open_candidates, chord);
        // While on, it is an ordinary action, and a clash is refused.
        settings.keyboard_shortcuts.new_terminal = chord;
        assert!(matches!(
            settings.validate(),
            Err(SettingsError::InvalidShortcut(message)) if message.contains("conflict")
        ));
    }

    /// A table from before Open candidates existed keeps a chord it bound to
    /// something else, and takes the new default only where it is free.
    #[test]
    fn an_older_table_keeps_its_own_use_of_the_open_candidates_chord() {
        let chord = KeyboardShortcuts::default().open_candidates;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        for taken in [false, true] {
            let mut document = toml::Table::try_from(AppSettings::default()).unwrap();
            let shortcuts = document["keyboard_shortcuts"].as_table_mut().unwrap();
            shortcuts.remove("open_candidates");
            if taken {
                shortcuts.insert("new_terminal".into(), chord.clone().into());
            }
            fs::write(&path, toml::to_string_pretty(&document).unwrap()).unwrap();
            let loaded = load(&path).unwrap();
            if taken {
                assert_eq!(loaded.keyboard_shortcuts.new_terminal, chord);
                assert!(loaded.keyboard_shortcuts.open_candidates.is_empty());
            } else {
                assert_eq!(loaded.keyboard_shortcuts.open_candidates, chord);
            }
            save(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), loaded);
        }
    }

    #[test]
    fn experiment_keys_are_unique_and_name_their_experiment() {
        let keys: std::collections::BTreeSet<_> = Experiment::ALL
            .iter()
            .map(|experiment| experiment.key())
            .collect();
        assert_eq!(keys.len(), Experiment::ALL.len());
        for &experiment in Experiment::ALL {
            assert_eq!(Experiment::from_key(experiment.key()), Some(experiment));
            assert!(!experiment.title().is_empty());
            assert!(experiment.description().ends_with('.'));
        }
        assert_eq!(Experiment::from_key("retired_experiment"), None);
    }

    #[test]
    fn a_file_without_experiments_loads_with_every_experiment_off() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut document = toml::Value::try_from(AppSettings::default()).unwrap();
        // As a build from before experiments wrote it.
        assert!(
            document
                .as_table_mut()
                .unwrap()
                .remove("experiments")
                .is_some()
        );
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .unwrap()
            .write_all(toml::to_string(&document).unwrap().as_bytes())
            .unwrap();
        let loaded = load_detailed(&path).unwrap();
        assert_eq!(loaded.set_aside().count(), 0);
        assert!(loaded.settings.experiments.is_empty());
        assert!(
            Experiment::ALL
                .iter()
                .all(|&experiment| !loaded.settings.experiment(experiment))
        );
    }

    #[test]
    fn experiments_merge_per_key_and_keep_ones_this_build_does_not_know() {
        let directory = tempfile::tempdir().unwrap();
        let path = path_in(&directory);
        let mut base = AppSettings::default();
        // A newer build's experiment, or one this build retired.
        base.experiments.insert("future_experiment".into(), true);
        save(&path, &base).unwrap();
        let loaded = load_detailed(&path).unwrap();
        assert_eq!(loaded.set_aside().count(), 0);
        assert_eq!(loaded.settings, base);

        // Two windows each turn on a different experiment from the same base.
        let mut devices = base.clone();
        devices.set_experiment(Experiment::MultiDeviceWindow, true);
        save_merged(&path, &base, &devices).unwrap();
        let mut slots = base.clone();
        slots.set_experiment(Experiment::WorkspaceView, true);
        save_merged(&path, &base, &slots).unwrap();
        let saved = load(&path).unwrap();
        assert!(saved.experiment(Experiment::MultiDeviceWindow));
        assert!(saved.experiment(Experiment::WorkspaceView));
        assert_eq!(saved.experiments.get("future_experiment"), Some(&true));

        // Turning one off removes only its key.
        let mut off = saved.clone();
        off.set_experiment(Experiment::MultiDeviceWindow, false);
        save_merged(&path, &saved, &off).unwrap();
        let saved = load(&path).unwrap();
        assert!(!saved.experiment(Experiment::MultiDeviceWindow));
        assert!(saved.experiment(Experiment::WorkspaceView));
        assert_eq!(saved.experiments.get("future_experiment"), Some(&true));
    }

    #[test]
    fn each_platform_table_binds_every_action_without_conflict_or_refusal() {
        for platform in [ShortcutPlatform::Linux, ShortcutPlatform::MacOs] {
            let table = KeyboardShortcuts::for_platform(platform);
            assert!(
                table.fault_on(platform).is_none(),
                "{platform:?}: {:?}",
                table.fault_on(platform)
            );
            for fixed in platform.fixed_shortcuts() {
                for chord in fixed.chords {
                    parse_shortcut(chord).unwrap();
                }
            }
        }
        assert_eq!(
            KeyboardShortcuts::default(),
            KeyboardShortcuts::for_platform(ShortcutPlatform::CURRENT)
        );
    }

    /// Option alone composes characters and moves by word, and Control alone
    /// reaches a terminal, so macOS binds Command except where neither costs
    /// anything: Option+Tab and a bare function key.
    #[test]
    fn the_macos_table_binds_command_where_option_or_control_would_take_typing() {
        let table = KeyboardShortcuts::for_platform(ShortcutPlatform::MacOs);
        for chord in table.actions().into_iter().flatten() {
            let binding = parse_shortcut(chord).unwrap();
            assert!(
                binding.logo || matches!(binding.key, ShortcutKey::Tab | ShortcutKey::Function(_)),
                "{chord}"
            );
        }
        let fixed = |label| {
            ShortcutPlatform::MacOs
                .fixed_shortcuts()
                .iter()
                .find(|fixed| fixed.label == label)
                .unwrap()
                .chords
        };
        assert_eq!(fixed("Copy terminal selection"), ["Cmd+C"]);
        assert_eq!(fixed("Paste into terminal"), ["Cmd+V"]);
        assert_eq!(fixed("Cycle recent panes"), ["Ctrl+Tab", "Ctrl+Shift+Tab"]);
    }

    /// A binding the system or the menu bar takes first would never run.
    #[test]
    fn macos_refuses_the_chords_its_system_and_menus_take() {
        for (chord, reason) in ShortcutPlatform::MacOs.system_chords() {
            let binding = parse_shortcut(chord).unwrap();
            assert_eq!(
                shortcut_chord_refusal_on(binding, ShortcutPlatform::MacOs),
                Some(*reason)
            );
            assert_ne!(
                shortcut_chord_refusal_on(binding, ShortcutPlatform::Linux),
                Some(*reason)
            );
        }
        let quit = parse_shortcut("Command+Q").unwrap();
        assert_eq!(
            shortcut_chord_refusal_on(quit, ShortcutPlatform::MacOs),
            Some("Cmd+Q quits cagents")
        );
        let unrelated = parse_shortcut("Cmd+Shift+K").unwrap();
        assert_eq!(
            shortcut_chord_refusal_on(unrelated, ShortcutPlatform::MacOs),
            None
        );
    }

    #[test]
    fn modifier_names_write_chords_that_parse_back_on_either_platform() {
        for names in [ModifierNames::LINUX, ModifierNames::MACOS] {
            let chord = names
                .held(true, true, true, true)
                .collect::<Vec<_>>()
                .join("+")
                + "+K";
            let binding = parse_shortcut(&chord).unwrap();
            assert!(
                binding.control && binding.alt && binding.logo && binding.shift,
                "{chord}"
            );
        }
        assert_eq!(
            ModifierNames::MACOS
                .held(true, true, true, true)
                .collect::<Vec<_>>(),
            ["Cmd", "Ctrl", "Option", "Shift"]
        );
        assert_eq!(
            ModifierNames::LINUX
                .held(true, true, true, true)
                .collect::<Vec<_>>(),
            ["Ctrl", "Alt", "Super", "Shift"]
        );
        assert_eq!(
            parse_shortcut("Command+Opt+Comma").unwrap(),
            parse_shortcut("Super+Alt+Comma").unwrap()
        );
    }
}
