use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub use cagents_repository::DEFAULT_MANAGED_WORKTREE_DIRECTORY;
mod file;
mod shortcuts;
pub use file::{
    FileProblem, FileRead, UnusedValues, adopt_file, change_file, read_file, save_if_missing,
};
#[cfg(feature = "ui")]
pub use file::{apply_changes, keep_copy, reset};
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use shortcuts::*;
pub use shortcuts::{
    CHORD_SEPARATOR, FIXED_SHORTCUTS, FixedShortcut, KeyboardShortcuts, ModifierNames,
    ShortcutBinding, ShortcutFault, ShortcutKey, ShortcutPlatform, ShownChord, ShownKey,
    format_chords, normalize_shortcut_character, offers_shortcut_action, parse_chords,
    parse_shortcut, primary_alone, shortcut_chord_refusal, shortcut_required,
    shortcut_search_keywords,
};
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
/// The longest font family name, in bytes.
pub const MAX_FONT_FAMILY_BYTES: usize = 128;
/// The longest terminal font family name, in bytes.
pub const MAX_TERMINAL_FONT_FAMILY_BYTES: usize = MAX_FONT_FAMILY_BYTES;
/// Default interface body font size, in logical pixels.
pub const DEFAULT_INTERFACE_FONT_SIZE: f32 = 13.0;
/// Valid range for the interface body font size, in logical pixels: up to what
/// the shell's rows hold. The interface scale enlarges the rows too.
pub const INTERFACE_FONT_SIZE_RANGE: std::ops::RangeInclusive<f32> = 10.0..=16.0;
/// Default chat and Markdown prose font size, in logical pixels.
pub const DEFAULT_CHAT_FONT_SIZE: f32 = 14.0;
/// Valid range for the chat and Markdown prose font size, in logical pixels.
pub const CHAT_FONT_SIZE_RANGE: std::ops::RangeInclusive<f32> = 8.0..=40.0;

fn default_interface_font_size() -> f32 {
    DEFAULT_INTERFACE_FONT_SIZE
}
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
}

/// The accent on a dark surface where nobody chose one: a soft periwinkle
/// blue, `oklch(0.80 0.10 272)`. COSMIC's own default is a cyan. This keeps
/// that cyan's lightness, so it reads as well everywhere the cyan did: 9.1:1
/// on the window, 7.9:1 on a pane and 5.8:1 on a selected row there, past
/// the 4.5:1 its text needs and the 3:1 of a focus ring or a gauge.
pub const DEFAULT_ACCENT_ON_DARK: (u8, u8, u8) = (0xA7, 0xBA, 0xFF);
/// The same hue on a light surface, `oklch(0.44 0.13 272)`: a little lighter
/// than COSMIC's light accent, and fuller, so it reads as the same blue and
/// not a slate. 5.6:1 on the window, 6.7:1 on a pane and 5.4:1 on a selected row
/// there, and 8:1 for white text on a button it fills.
pub const DEFAULT_ACCENT_ON_LIGHT: (u8, u8, u8) = (0x3B, 0x4A, 0x99);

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

const fn default_editor_auto_close() -> bool {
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

const fn default_terminal_scroll_on_input() -> bool {
    true
}

const fn default_terminal_clipboard_write() -> bool {
    true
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

/// The space between panes that share the workspace, in logical pixels,
/// until the person sets their own.
pub const DEFAULT_PANE_GAP: u16 = 8;
pub const PANE_GAP: std::ops::RangeInclusive<u16> = 0..=32;

const fn default_pane_gap() -> u16 {
    DEFAULT_PANE_GAP
}

/// How round the corners of panes that share the workspace are, in logical
/// pixels.
pub const DEFAULT_PANE_CORNER_RADIUS: u16 = 10;
pub const PANE_CORNER_RADIUS: std::ops::RangeInclusive<u16> = 0..=24;

const fn default_pane_corner_radius() -> u16 {
    DEFAULT_PANE_CORNER_RADIUS
}

/// How thick the outline of panes that share the workspace is, in logical
/// pixels.
pub const DEFAULT_PANE_OUTLINE_WIDTH: u16 = 1;
pub const PANE_OUTLINE_WIDTH: std::ops::RangeInclusive<u16> = 0..=4;

const fn default_pane_outline_width() -> u16 {
    DEFAULT_PANE_OUTLINE_WIDTH
}

const fn default_pane_highlight_active() -> bool {
    true
}

const fn default_chat_enter_sends() -> bool {
    true
}

const fn default_usage_history_days() -> u32 {
    3
}

const fn default_show_status_bar() -> bool {
    true
}

const fn default_show_reset_countdown() -> bool {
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

const fn default_send_problems_back() -> bool {
    true
}

const fn default_trust_projects_in_chats() -> bool {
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

/// The `send_problems_back` preference from the settings file at `path`, which
/// is on unless the file says otherwise.
pub fn send_problems_back(path: &Path) -> Result<bool, String> {
    boolean_preference(path, "send_problems_back", default_send_problems_back())
}

/// Default hours a finished worktree must stay untouched before automatic
/// deletion removes it.
pub const DEFAULT_DELETE_FINISHED_WORKTREES_AFTER_HOURS: u16 = 24;
/// Minimum hours a finished worktree must stay untouched. Matches the 3-hour
/// recent-activity window (`ACTIVE_WINDOW_MS`) so the setting never silently
/// disagrees with recent-use checks.
pub const MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS: u16 = 3;
/// Maximum hours a finished worktree may wait (30 days).
pub const MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS: u16 = 720;

const fn default_delete_finished_worktrees_after_hours() -> u16 {
    DEFAULT_DELETE_FINISHED_WORKTREES_AFTER_HOURS
}

/// What the daemon needs when automatic deletion of finished worktrees is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishedWorktreesPolicy {
    pub managed_directory: String,
    pub after_hours: u16,
}

/// Where worktrees go and how long they must stay untouched, if the settings
/// file at `path` says that finished ones may be deleted. They may not unless
/// the file says so, and never while it or any of these keys can't be read.
pub fn finished_worktrees_policy(path: &Path) -> Result<Option<FinishedWorktreesPolicy>, String> {
    let failed = |error: &dyn std::fmt::Display| format!("cannot read {}: {error}", path.display());
    let document = match std::fs::read_to_string(path) {
        Ok(document) => document,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(&error)),
    };
    let table = toml::from_str::<toml::Table>(&document).map_err(|error| failed(&error))?;
    match table.get("delete_finished_worktrees") {
        None | Some(toml::Value::Boolean(false)) => return Ok(None),
        Some(toml::Value::Boolean(true)) => {}
        Some(_) => {
            return Err(failed(&"`delete_finished_worktrees` is not true or false"));
        }
    }
    let managed_directory = match table.get("managed_worktree_directory") {
        None => default_managed_worktree_directory(),
        Some(toml::Value::String(directory)) if !directory.trim().is_empty() => directory.clone(),
        Some(_) => return Err(failed(&"`managed_worktree_directory` is not a path")),
    };
    let after_hours = match table.get("delete_finished_worktrees_after_hours") {
        None => DEFAULT_DELETE_FINISHED_WORKTREES_AFTER_HOURS,
        Some(toml::Value::Integer(hours)) => {
            let valid = i64::from(MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS)
                ..=i64::from(MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS);
            if !valid.contains(hours) {
                return Err(failed(&format_args!(
                    "`delete_finished_worktrees_after_hours` must be between \
                     {MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS} and \
                     {MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS}"
                )));
            }
            u16::try_from(*hours).map_err(|error| failed(&error))?
        }
        Some(_) => {
            return Err(failed(
                &"`delete_finished_worktrees_after_hours` is not a number of hours",
            ));
        }
    };
    Ok(Some(FinishedWorktreesPolicy {
        managed_directory,
        after_hours,
    }))
}

/// Where worktrees go, `managed_worktree_directory`, if the settings file at
/// `path` says that finished ones may be deleted. They may not unless the file
/// says so, and never while it can't be read.
pub fn finished_worktrees_deleted_in(path: &Path) -> Result<Option<String>, String> {
    finished_worktrees_policy(path).map(|policy| policy.map(|policy| policy.managed_directory))
}

/// Whether `managed_worktree_directory` may be `directory`.
pub fn valid_managed_worktree_directory(directory: &str) -> bool {
    !directory.trim().is_empty() && !directory.chars().any(char::is_control)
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
    save_chosen(path, &settings, &|path: &[Segment]| {
        path == [Segment::Key("resume_sessions_after_reboot".into())]
    })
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

const fn default_terminal_keeps_shell_keys() -> bool {
    true
}

const fn default_candidates_pull_request_filter() -> PullRequestFilter {
    PullRequestFilter::With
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
            Self::Schedule => "Next scheduled run",
        }
    }

    /// What a person choosing this item should know; empty when its name
    /// says it all.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Permissions => "Blocked actions always show.",
            Self::Schedule => "A missed run that needs you always shows.",
            Self::Branch | Self::Account | Self::Model | Self::Context | Self::Cost => "",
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
/// work still to triage. Each view keeps its own choice, which outlives the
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
/// action is common, and it touches no files. Questions about losing work or
/// files are not listed, so they always ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Confirmation {
    /// Ending a chat that may still be working; its conversation stays in
    /// history.
    StopWorkingChat,
    /// Closing a terminal whose processes are still running.
    CloseActiveTerminal,
    /// Removing a project from cagents; its files stay.
    RemoveProject,
}

impl Confirmation {
    pub const ALL: [Self; 3] = [
        Self::StopWorkingChat,
        Self::CloseActiveTerminal,
        Self::RemoveProject,
    ];

    /// The question's stable name: its key under `[confirmations]`, and in
    /// widget ids. The terminal question is stored in the older top-level
    /// `confirm_terminal_close` instead, which builds before this table
    /// still read, so `close_active_terminal` never appears in the file.
    pub const fn key(self) -> &'static str {
        match self {
            Self::StopWorkingChat => "stop_working_chat",
            Self::CloseActiveTerminal => "close_active_terminal",
            Self::RemoveProject => "remove_project",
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
    ///
    /// `MultiDeviceWindow` is left out until its sidebar shows what the title
    /// promises. A settings file that turns it on keeps it on.
    pub const ALL: &'static [Self] = &[Self::WorkspaceView, Self::SidebarCheckouts];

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
            Self::SidebarCheckouts => "Worktrees in the sidebar",
        }
    }

    /// One sentence on what turning it on changes, in the person's terms.
    pub const fn description(self) -> &'static str {
        match self {
            Self::MultiDeviceWindow => "Lists every computer’s channels in one sidebar.",
            Self::WorkspaceView => "Keeps panes from any channel side by side.",
            Self::SidebarCheckouts => "Lists them under each project.",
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
            Self::NativeChat => "Chat",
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
    /// Whether typing in a terminal scrolled into its history returns it to
    /// the prompt.
    #[serde(default = "default_terminal_scroll_on_input")]
    pub terminal_scroll_on_input: bool,
    /// Whether a program in the focused terminal may put text on the
    /// clipboard. None may read it, whatever this says.
    #[serde(default = "default_terminal_clipboard_write")]
    pub terminal_clipboard_write: bool,
    #[serde(default = "default_terminal_padding")]
    pub terminal_padding: f32,
    /// Rows a notch of a mouse wheel scrolls before `terminal_scroll_speed`.
    /// Settings changes the speed only; a value already here keeps applying.
    #[serde(default = "default_terminal_scroll_size")]
    pub terminal_scroll_size: usize,
    #[serde(default)]
    pub terminal_cursor_style: TerminalCursorStyle,
    #[serde(default)]
    pub terminal_theme: crate::terminal::TerminalTheme,
    #[serde(default)]
    pub terminal_minimum_contrast: crate::terminal::TerminalMinimumContrast,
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
    /// Whether a window notices a worktree whose pull request merged and
    /// says what deleting it would discard. It never deletes anything; it
    /// was once saved as `auto_delete_merged_worktrees`.
    #[serde(default)]
    pub notify_merged_worktrees: bool,
    /// Whether the daemon deletes worktrees whose work was merged and that
    /// nobody has used since. It reads this through
    /// [`finished_worktrees_policy`].
    #[serde(default)]
    pub delete_finished_worktrees: bool,
    /// Hours a finished worktree must stay untouched before automatic deletion
    /// removes it. Read with [`Self::delete_finished_worktrees`] through
    /// [`finished_worktrees_policy`].
    #[serde(default = "default_delete_finished_worktrees_after_hours")]
    pub delete_finished_worktrees_after_hours: u16,
    #[serde(default)]
    pub worktree_sort: WorktreeSort,
    #[serde(default = "default_sidebar_worktrees")]
    pub sidebar_worktrees: SidebarWorktrees,
    #[serde(default)]
    pub sidebar_worktree_overrides: BTreeMap<crate::model::ProjectId, SidebarWorktrees>,
    /// What the names of a project's new branches start with (for example
    /// `agent/` or `feat/`), by the path that names the project in every
    /// window: its common Git directory. Empty entries are omitted. Read
    /// through [`AppSettings::worktree_branch_prefix`].
    #[serde(default)]
    pub project_branch_prefixes: BTreeMap<String, String>,
    /// Where those were once saved: by an ID that each window makes up for a
    /// project, so no other window found them. Kept until the window that has
    /// the ID saves the project's prefix again.
    #[serde(default)]
    pub worktree_branch_prefixes: BTreeMap<crate::model::ProjectId, String>,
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
    /// Whether typing an opening bracket or quote also puts in its closer.
    #[serde(default = "default_editor_auto_close")]
    pub editor_auto_close: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_font_size: Option<f32>,
    /// Interface font family for shell labels, sidebars, tabs and controls.
    /// Empty uses the system default interface font.
    #[serde(default)]
    pub interface_font_family: String,
    /// Interface body font size in logical pixels (`10..=16`).
    #[serde(default = "default_interface_font_size")]
    pub interface_font_size: f32,
    /// Chat and Markdown prose font family. `None` or empty follows
    /// `interface_font_family`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_font_family: Option<String>,
    /// Chat and Markdown prose font size in logical pixels (`8..=40`). `None`
    /// follows `interface_font_size + 1.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_font_size: Option<f32>,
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
    /// Whether diffs leave out changes in whitespace alone. A diff's own
    /// button sets it for every open one.
    #[serde(default)]
    pub diff_ignore_whitespace: bool,
    /// Whether the sections of a pull request's description start open. Off,
    /// so a long description is read by its headings; the page's own control
    /// opens or folds them all and leaves that choice here.
    #[serde(default)]
    pub expand_description_sections: bool,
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
    /// The space between panes that share the workspace, and between them and
    /// the window's bare edges. A pane alone fills the workspace, without a gap, corners or an outline.
    #[serde(default = "default_pane_gap")]
    pub pane_gap: u16,
    #[serde(default = "default_pane_corner_radius")]
    pub pane_corner_radius: u16,
    #[serde(default = "default_pane_outline_width")]
    pub pane_outline_width: u16,
    /// Whether the active pane's outline stands out from the others'.
    #[serde(default = "default_pane_highlight_active")]
    pub pane_highlight_active: bool,
    /// Whether the window keeps a status bar along its bottom edge, which
    /// reports each signed-in provider account's usage limits.
    /// Hiding it also stops the account probes that feed it while
    /// no Accounts pane is open.
    #[serde(default = "default_show_status_bar")]
    pub show_status_bar: bool,
    /// What account allowance labels and gauges show throughout the app.
    #[serde(default)]
    pub account_usage_display: AccountUsageDisplay,
    /// Whether a chat's account picker says how long each account's leading
    /// limit, its week, has until it resets.
    #[serde(default = "default_show_reset_countdown")]
    pub show_reset_countdown: bool,
    /// How many days back and ahead the Accounts pane's usage charts reach,
    /// as last picked there. One this build doesn't offer reads as its own
    /// default.
    #[serde(default = "default_usage_history_days")]
    pub usage_history_days: u32,
    /// What a conversation's context figure and gauge show: the context
    /// used, or the room left before auto-compaction (or a full window).
    #[serde(default = "default_context_usage_display")]
    pub context_usage_display: AccountUsageDisplay,
    /// Which items appear in the status bar beneath a chat composer.
    #[serde(default)]
    pub composer_status_bar: ComposerStatusBar,
    /// Preview rows by provider: `window:<provider key>` or `credits`.
    /// The bar keeps to these for the account in front; without any, it
    /// shows that account only while it is running low.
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
    /// Whether an agent the person handed work to is told when its pull
    /// request conflicts, fails a check or is refused. On by default. The
    /// daemon, which tells it, reads this from the file; see
    /// [`send_problems_back`].
    #[serde(default = "default_send_problems_back")]
    pub send_problems_back: bool,
    /// Whether a native chat trusts the project it starts in, so its provider
    /// loads what the project brings. On by default. The daemon reads it from
    /// this file at each start; see `cagents_project_trust`.
    #[serde(default = "default_trust_projects_in_chats")]
    pub trust_projects_in_chats: bool,
    /// Whether to trust a project, by the path cagents records it under,
    /// where the person answered. An answer outlasts a change to
    /// `trust_projects_in_chats`. Read through
    /// [`AppSettings::trusts_project`]. A table, like `providers`, so windows
    /// that each answer for a different project merge by key.
    #[serde(default)]
    pub project_trust: BTreeMap<String, bool>,
    /// Whether windows look for a new release on their own, at startup and
    /// every few hours. A check the user asks for runs either way.
    #[serde(default = "default_check_for_updates")]
    pub check_for_updates: bool,
    /// Whether this computer also takes nightlies: new versions that are not
    /// offered to everybody yet.
    #[serde(default)]
    pub early_updates: bool,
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
    /// Which work the Candidates pane lists by its pull request. It starts
    /// with what has one, drafts too: most branches without one are leftovers
    /// that say nothing about themselves.
    #[serde(default = "default_candidates_pull_request_filter")]
    pub candidates_pull_request_filter: PullRequestFilter,
    /// Whether a terminal with the keyboard gets the keys shells and terminal
    /// programs use, such as `Ctrl+W`, rather than the shortcuts cagents puts
    /// on them by default. A shortcut someone changed acts either way.
    #[serde(default = "default_terminal_keeps_shell_keys")]
    pub terminal_keeps_shell_keys: bool,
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
    /// Whether the Accounts pane shows each provider's usage history, by
    /// [`Provider::executable`] key, where the person chose; an absent
    /// provider shows it once there is some. Read through
    /// [`AppSettings::usage_history_shown`]. A table, like `providers`, so
    /// windows that each choose for a different provider merge by key, and a
    /// newer build's providers survive an older one.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default)]
    pub usage_history: BTreeMap<String, bool>,
    /// Experiments turned on, by [`Experiment::key`]; an absent experiment
    /// is off. Read through [`AppSettings::experiment`]. A table, like
    /// `confirmations`, so windows that each turn on a different experiment
    /// merge by key, and an experiment a newer build offers, or an older one
    /// retired, survives this build's saves untouched.
    #[serde(default)]
    pub experiments: BTreeMap<String, bool>,
    /// The permission mode each provider's new agents start in, by
    /// [`Provider::executable`] key: the one last chosen in a conversation of
    /// it, unless [`NewAgents`] has a default. Read through
    /// [`AppSettings::chat_permission_mode`]. A table, like `providers`, so
    /// windows that each choose for a different provider merge by key, and a
    /// newer build's providers survive an older one.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default)]
    pub chat_permission_modes: BTreeMap<String, String>,
    /// The model and effort each provider's new agents start with, by
    /// executable name: the ones last chosen, or the default while
    /// [`MadeDefault::models`] names the provider. Windows merge this table by
    /// provider, with each model and its effort saved together.
    #[serde(default)]
    pub chat_model_preferences: BTreeMap<String, ChatModelPreference>,
    /// Which harness new agents start on, and which choices are defaults
    /// that a choice made in a conversation doesn't change.
    #[serde(default)]
    pub new_agents: NewAgents,
    /// The widths chosen for inspectors where [`Self::inspector_width`] is
    /// not what decides.
    #[serde(default)]
    pub inspector_fit: InspectorFit,
}

/// How wide the person dragged an inspector in panes with less room than
/// [`AppSettings::inspector_width`] is for, by about how wide the pane is.
/// Absent, an inspector takes a part of its pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InspectorFit {
    /// In the narrowest panes that dock one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub narrow_width: Option<f32>,
    /// In a pane about 1000 pixels wide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium_width: Option<f32>,
    /// In a pane about 1270 pixels wide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wide_width: Option<f32>,
    /// In a pane about 1600 pixels wide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wider_width: Option<f32>,
    /// Floating over a pane too narrow to dock it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub floating_width: Option<f32>,
}

impl InspectorFit {
    /// These widths, none of them over `widest`.
    #[must_use]
    pub fn at_most(self, widest: f32) -> Self {
        let within = |width: Option<f32>| width.map(|width| width.min(widest));
        Self {
            narrow_width: within(self.narrow_width),
            medium_width: within(self.medium_width),
            wide_width: within(self.wide_width),
            wider_width: within(self.wider_width),
            floating_width: within(self.floating_width),
        }
    }

    /// Whether every width is one an inspector can have.
    pub fn is_valid(&self) -> bool {
        [
            self.narrow_width,
            self.medium_width,
            self.wide_width,
            self.wider_width,
            self.floating_width,
        ]
        .into_iter()
        .flatten()
        .all(|width| {
            (layout_metrics::INSPECTOR_MIN_WIDTH..=layout_metrics::INSPECTOR_MAX_WIDTH)
                .contains(&width)
        })
    }
}

/// What new agents start with, beyond each provider's own model, effort and
/// permission mode ([`AppSettings::chat_model_preferences`] and
/// [`AppSettings::chat_permission_modes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAgents {
    /// [`StartWith::Fixed`] while there is any default.
    #[serde(default)]
    pub start_with: StartWith,
    /// The harness new agents start on, by [`Provider::executable`] key: the
    /// one last chosen, or the default. A key this build doesn't know reads
    /// as none and is kept on save.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The default permission modes that hold wherever an agent starts, by
    /// [`Provider::executable`] key. They have a table of their own because a
    /// window from before defaults writes every mode picked in a chat to
    /// [`AppSettings::chat_permission_modes`]. A default that skips approvals
    /// is only there, and so holds only for this computer's windows, unless
    /// it was chosen in the settings of a build that had it reach further.
    ///
    /// [`Provider::executable`]: crate::agent::Provider::executable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_modes: Option<BTreeMap<String, String>>,
    /// Which choices are defaults. `None` under [`StartWith::Fixed`] is every
    /// one, as in a file from before they were made one by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made: Option<MadeDefault>,
}

/// The providers with a default, by [`Provider::executable`] key.
///
/// [`Provider::executable`]: crate::agent::Provider::executable
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeDefault {
    /// Those whose model and effort are. With any, so is
    /// [`NewAgents::harness`].
    #[serde(default)]
    pub models: BTreeSet<String>,
    #[serde(default)]
    pub permission_modes: BTreeSet<String>,
}

/// Whether new agents start only with what was last chosen in a
/// conversation, or some choice is a default that stays put.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartWith {
    #[default]
    LastUsed,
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
            usage_history: BTreeMap::new(),
            experiments: BTreeMap::new(),
            chat_permission_modes: BTreeMap::new(),
            chat_model_preferences: BTreeMap::new(),
            new_agents: NewAgents::default(),
            inspector_fit: InspectorFit::default(),
            schema_version: SETTINGS_SCHEMA_VERSION,
            palette_recents: Vec::new(),
            max_hot_cards: 6,
            hibernation_delay_ms: 30_000,
            focus_follows_mouse: default_focus_follows_mouse(),
            app_theme: AppTheme::default(),
            terminal_scroll_speed: default_terminal_scroll_speed(),
            terminal_scroll_on_input: default_terminal_scroll_on_input(),
            terminal_clipboard_write: default_terminal_clipboard_write(),
            ui_scale: default_ui_scale(),
            terminal_line_height: default_terminal_line_height(),
            terminal_padding: default_terminal_padding(),
            terminal_scroll_size: default_terminal_scroll_size(),
            terminal_cursor_style: TerminalCursorStyle::default(),
            terminal_theme: crate::terminal::TerminalTheme::default(),
            terminal_minimum_contrast: crate::terminal::TerminalMinimumContrast::default(),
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
            notify_merged_worktrees: false,
            delete_finished_worktrees: false,
            delete_finished_worktrees_after_hours: default_delete_finished_worktrees_after_hours(),
            worktree_sort: WorktreeSort::default(),
            sidebar_worktrees: default_sidebar_worktrees(),
            sidebar_worktree_overrides: BTreeMap::new(),
            project_branch_prefixes: BTreeMap::new(),
            worktree_branch_prefixes: BTreeMap::new(),
            sidebar_worktrees_when_shown: SidebarWorktrees::default(),
            default_worktree_pane: DefaultPane::default(),
            default_channel_pane: DefaultPane::default(),
            editor_auto_save: default_editor_auto_save(),
            editor_auto_close: default_editor_auto_close(),
            editor_font_family: None,
            editor_font_size: None,
            interface_font_family: String::new(),
            interface_font_size: default_interface_font_size(),
            chat_font_family: None,
            chat_font_size: None,
            confirm_multiline_paste: true,
            browser_search_url: default_browser_search_url(),
            editor_wrap_lines: false,
            editor_wrap_prose: default_editor_wrap_prose(),
            diff_hide_unchanged: default_diff_hide_unchanged(),
            diff_ignore_whitespace: false,
            expand_description_sections: false,
            editor_syntax_theme: EditorSyntaxTheme::default(),
            confirm_terminal_close: default_confirm_terminal_close(),
            chat_enter_sends: default_chat_enter_sends(),
            dictation_model: None,
            dictation_sends: false,
            chat_expand_tool_groups: false,
            chat_content_fraction: default_native_fraction(),
            panes_side_by_side: default_panes_side_by_side(),
            pane_gap: default_pane_gap(),
            pane_corner_radius: default_pane_corner_radius(),
            pane_outline_width: default_pane_outline_width(),
            pane_highlight_active: default_pane_highlight_active(),
            show_status_bar: default_show_status_bar(),
            account_usage_display: AccountUsageDisplay::default(),
            show_reset_countdown: default_show_reset_countdown(),
            usage_history_days: default_usage_history_days(),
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
            send_problems_back: default_send_problems_back(),
            trust_projects_in_chats: default_trust_projects_in_chats(),
            project_trust: BTreeMap::new(),
            check_for_updates: default_check_for_updates(),
            early_updates: false,
            update_providers_automatically: default_check_for_updates(),
            provider_cli_storage_limit_mib: default_provider_cli_storage_limit_mib(),
            work_stale_after_days: default_work_stale_after_days(),
            candidates_pull_request_filter: default_candidates_pull_request_filter(),
            terminal_keeps_shell_keys: default_terminal_keeps_shell_keys(),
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
pub const SHORTCUT_DEFAULTS_REVISION: u32 = 12;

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
/// checkouts by default; revision 4 showed context usage as the share used;
/// revision 5 gave Candidates a pull request filter of its own, apart from the
/// one it shared with Worktrees.
pub const PREFERENCE_DEFAULTS_REVISION: u32 = 5;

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

/// The first revision at which Candidates keeps its own pull request filter.
const OWN_CANDIDATES_FILTER_REVISION: u32 = 5;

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
/// Revision 11 adds `Ctrl+Shift+W` to close a pane, for a focused terminal,
/// which now keeps `Ctrl+W`.
/// Revision 12 adds `F7` and `Shift+F7` to step between diff changes.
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
    RetiredShortcutDefault {
        action: "close_focused_column",
        retired_in: 11,
        chords: &["Ctrl+W"],
    },
    RetiredShortcutDefault {
        action: "review_next_change",
        retired_in: 12,
        chords: &["Alt+J"],
    },
    RetiredShortcutDefault {
        action: "review_previous_change",
        retired_in: 12,
        chords: &["Alt+K"],
    },
];

/// macOS's table first shipped with revision 6, so no file holds an earlier
/// macOS default to move off. A revision that changes it records the chords it
/// replaces here, as Linux's history does.
///
/// Revision 9 moves the account picker to `Cmd+A`, and revision 10 to
/// `Cmd+E`, as on Linux. Revision 12 adds `F7` and `Shift+F7` to step between
/// diff changes.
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
    RetiredShortcutDefault {
        action: "review_next_change",
        retired_in: 12,
        chords: &["Cmd+Option+J"],
    },
    RetiredShortcutDefault {
        action: "review_previous_change",
        retired_in: 12,
        chords: &["Cmd+Option+K"],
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
const INTRODUCED_SHORTCUT_ACTIONS: [&str; 64] = [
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
    "new_editor",
    "toggle_tab_focus",
    "next_decision",
    "end_chat",
    "previous_decision",
    "quick_chat",
    "go_back",
    "go_forward",
    "go_to_line",
    "search_files",
    "review_next_pull_request",
    "review_previous_pull_request",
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
    /// Takes what the background service goes by from `other`, apart from
    /// trusted projects and deleting finished worktrees.
    #[cfg(feature = "ui")]
    pub fn keep_daemon_settings(&mut self, other: &Self) {
        self.notify_merged_worktrees = other.notify_merged_worktrees;
        self.managed_worktree_directory
            .clone_from(&other.managed_worktree_directory);
        self.work_stale_after_days = other.work_stale_after_days;
        self.credit_cagents_in_commits = other.credit_cagents_in_commits;
        self.send_problems_back = other.send_problems_back;
        self.resume_sessions_after_reboot = other.resume_sessions_after_reboot;
    }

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
    /// chords that no other action holds. Worktrees then show in the sidebar,
    /// in the visible mode they last had, whatever hid them.
    pub fn set_experiment(&mut self, experiment: Experiment, enabled: bool) {
        if enabled {
            if experiment == Experiment::SidebarCheckouts
                && !self.sidebar_worktrees.shows_checkouts()
            {
                self.sidebar_worktrees = self.toggled_sidebar_worktrees();
            }
            if !self.experiment(experiment) {
                self.restore_unbound_shortcuts_of(experiment);
            }
            self.experiments.insert(experiment.key().to_owned(), true);
        } else {
            self.experiments.remove(experiment.key());
        }
    }

    fn restore_unbound_shortcuts_of(&mut self, experiment: Experiment) {
        for index in 0..SHORTCUT_ACTIONS.len() {
            if Experiment::of_shortcut_action(index) == Some(experiment)
                && self.keyboard_shortcuts.actions()[index].is_empty()
            {
                self.keyboard_shortcuts.restore_default_where_free(index);
            }
        }
    }

    /// Whether the window offers the shortcut action at `index`; see
    /// [`offers_shortcut_action`].
    pub fn offers_shortcut(&self, index: usize) -> bool {
        offers_shortcut_action(index, |experiment| self.experiment(experiment))
    }

    /// Whether `provider` is in use: offered for new work, listed with its
    /// accounts, and checked for usage. Every provider is until turned off.
    pub fn uses_provider(&self, provider: crate::agent::Provider) -> bool {
        self.providers
            .get(provider.executable())
            .copied()
            .unwrap_or(true)
    }

    /// Whether chats trust the project recorded under `project`: as the
    /// person answered for it, or else as trusting is automatic. `None` when
    /// it isn't and they haven't answered.
    pub fn trusts_project(&self, project: &Path) -> Option<bool> {
        self.project_trust
            .get(project.to_string_lossy().as_ref())
            .copied()
            .or(self.trust_projects_in_chats.then_some(true))
    }

    pub fn set_uses_provider(&mut self, provider: crate::agent::Provider, used: bool) {
        if used {
            self.providers.remove(provider.executable());
        } else {
            self.providers
                .insert(provider.executable().to_owned(), false);
        }
    }

    /// Whether the person chose to show or hide `provider`'s usage history
    /// in the Accounts pane; `None` where they never chose.
    pub fn usage_history_shown(&self, provider: crate::agent::Provider) -> Option<bool> {
        self.usage_history.get(provider.executable()).copied()
    }

    /// `None` leaves whether it shows to whether there is any.
    pub fn set_usage_history_shown(
        &mut self,
        provider: crate::agent::Provider,
        shown: Option<bool>,
    ) {
        if let Some(shown) = shown {
            self.usage_history
                .insert(provider.executable().to_owned(), shown);
        } else {
            self.usage_history.remove(provider.executable());
        }
    }

    /// The permission mode a new conversation of `provider` in one of this
    /// computer's windows starts in, where the provider still offers it: the
    /// default, or the one last chosen.
    pub fn chat_permission_mode(&self, provider: crate::agent::Provider) -> Option<&str> {
        self.new_agent_permission_mode(provider.executable())
    }

    pub(crate) fn new_agent_permission_mode(&self, key: &str) -> Option<&str> {
        let new_agents = &self.new_agents;
        self.permission_mode_everywhere(key).or_else(|| {
            let mode = self.chat_permission_modes.get(key)?;
            let holds = match (new_agents.start_with, &new_agents.made) {
                (StartWith::LastUsed, _) => true,
                (StartWith::Fixed, None) => false,
                (StartWith::Fixed, Some(made)) => {
                    !made.permission_modes.contains(key)
                        || crate::chat::permission_mode::skips_approvals(mode)
                }
            };
            holds.then_some(mode)
        })
    }

    /// The default permission mode of the provider named `key` that holds
    /// wherever an agent of it starts.
    pub(crate) fn permission_mode_everywhere(&self, key: &str) -> Option<&str> {
        let new_agents = &self.new_agents;
        if new_agents.start_with != StartWith::Fixed {
            return None;
        }
        let modes = match (&new_agents.permission_modes, &new_agents.made) {
            (Some(modes), _) => modes,
            (None, None) => &self.chat_permission_modes,
            (None, Some(_)) => return None,
        };
        modes.get(key).map(String::as_str)
    }

    /// Records `mode` as last chosen for `provider`; whether that changed
    /// what was recorded.
    pub fn set_chat_permission_mode(
        &mut self,
        provider: crate::agent::Provider,
        mode: &str,
    ) -> bool {
        self.chat_permission_modes
            .insert(provider.executable().to_owned(), mode.to_owned())
            .as_deref()
            != Some(mode)
    }

    /// Starts new agents on `provider` with `model` at `reasoning`, or its
    /// own default, whatever a conversation chooses. There is one such
    /// default, so it takes the place of any other.
    pub fn make_default_model(
        &mut self,
        provider: crate::agent::Provider,
        model: Option<String>,
        reasoning: Option<String>,
    ) {
        self.made().models = [provider.executable().to_owned()].into();
        self.set_new_agent_harness(Some(provider));
        self.set_chat_model_preference(provider, model, reasoning);
    }

    /// Starts new agents of `provider` in `mode`, whatever a conversation
    /// chooses. One that skips approvals holds only for this computer's
    /// windows; see [`NewAgents::permission_modes`].
    pub fn make_default_permission_mode(&mut self, provider: crate::agent::Provider, mode: &str) {
        let key = provider.executable();
        self.made().permission_modes.insert(key.to_owned());
        let everywhere = self.new_agents.permission_modes.get_or_insert_default();
        if crate::chat::permission_mode::skips_approvals(mode) {
            everywhere.remove(key);
        } else {
            everywhere.insert(key.to_owned(), mode.to_owned());
        }
        self.set_chat_permission_mode(provider, mode);
    }

    /// Starts new agents on the harness, model and effort last used again,
    /// from the default ones on.
    pub fn remove_default_model(&mut self) {
        self.made().models.clear();
        self.leave_no_empty_defaults();
    }

    /// Starts new agents of `provider` in the permission mode last used
    /// again, from the default one on.
    pub fn remove_default_permission_mode(&mut self, provider: crate::agent::Provider) {
        let key = provider.executable();
        let mode = self.chat_permission_mode(provider).map(str::to_owned);
        self.made().permission_modes.remove(key);
        if let Some(everywhere) = &mut self.new_agents.permission_modes {
            everywhere.remove(key);
        }
        match mode {
            Some(mode) => {
                self.set_chat_permission_mode(provider, &mode);
            }
            None => {
                self.chat_permission_modes.remove(key);
            }
        }
        self.leave_no_empty_defaults();
    }

    /// Which choices are defaults, to change one by one.
    fn made(&mut self) -> &mut MadeDefault {
        if self.new_agents.start_with == StartWith::LastUsed {
            self.new_agents = NewAgents {
                start_with: StartWith::Fixed,
                harness: self.new_agents.harness.take(),
                // Never absent, which a build that knows no single defaults
                // takes for every mode last used being one.
                permission_modes: Some(BTreeMap::new()),
                made: Some(MadeDefault::default()),
            };
        }
        self.keep_fixed_permission_modes();
        self.new_agents.made.get_or_insert_with(|| {
            let every: BTreeSet<_> = crate::agent::Provider::ALL
                .into_iter()
                .map(|provider| provider.executable().to_owned())
                .collect();
            MadeDefault {
                models: every.clone(),
                permission_modes: every,
            }
        })
    }

    fn leave_no_empty_defaults(&mut self) {
        if self.new_agents.made == Some(MadeDefault::default()) {
            self.new_agents = NewAgents {
                harness: self.new_agents.harness.take(),
                ..NewAgents::default()
            };
        }
    }

    /// Keeps the modes fixed before they had a table of their own where only
    /// a window that knows they are fixed changes them.
    fn keep_fixed_permission_modes(&mut self) {
        if self.new_agents.start_with == StartWith::Fixed
            && self.new_agents.made.is_none()
            && self.new_agents.permission_modes.is_none()
        {
            self.new_agents.permission_modes = Some(self.chat_permission_modes.clone());
        }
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

    pub fn interface_font_family(&self) -> &str {
        &self.interface_font_family
    }

    pub fn chat_font_family(&self) -> &str {
        self.chat_font_family
            .as_deref()
            .filter(|family| !family.is_empty())
            .unwrap_or(&self.interface_font_family)
    }

    pub fn chat_font_size(&self) -> f32 {
        self.chat_font_size.unwrap_or_else(|| {
            (self.interface_font_size + 1.0)
                .clamp(*CHAT_FONT_SIZE_RANGE.start(), *CHAT_FONT_SIZE_RANGE.end())
        })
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
        if !(MIN_DELETE_FINISHED_WORKTREES_AFTER_HOURS..=MAX_DELETE_FINISHED_WORKTREES_AFTER_HOURS)
            .contains(&self.delete_finished_worktrees_after_hours)
        {
            return Err(SettingsError::Invalid(
                "delete_finished_worktrees_after_hours must be between 3 and 720",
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
        if !INTERFACE_FONT_SIZE_RANGE.contains(&self.interface_font_size) {
            return Err(SettingsError::Invalid(
                "interface_font_size must be between 10 and 16",
            ));
        }
        if self
            .chat_font_size
            .is_some_and(|size| !CHAT_FONT_SIZE_RANGE.contains(&size))
        {
            return Err(SettingsError::Invalid(
                "chat_font_size must be between 8 and 40",
            ));
        }
        if self.interface_font_family.len() > MAX_FONT_FAMILY_BYTES {
            return Err(SettingsError::Invalid(
                "interface_font_family must not exceed 128 bytes",
            ));
        }
        if !self.interface_font_family.is_empty() && self.interface_font_family.trim().is_empty() {
            return Err(SettingsError::Invalid(
                "interface_font_family must be a family name or empty",
            ));
        }
        if self
            .chat_font_family
            .as_ref()
            .is_some_and(|family| family.len() > MAX_FONT_FAMILY_BYTES)
        {
            return Err(SettingsError::Invalid(
                "chat_font_family must not exceed 128 bytes",
            ));
        }
        if self
            .chat_font_family
            .as_ref()
            .is_some_and(|family| !family.is_empty() && family.trim().is_empty())
        {
            return Err(SettingsError::Invalid(
                "chat_font_family must be a family name or empty",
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
                "inspector_width must be between 200 and 480",
            ));
        }
        if !self.inspector_fit.is_valid() {
            return Err(SettingsError::Invalid(
                "inspector_fit widths must be between 200 and 480",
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
        if !PANE_GAP.contains(&self.pane_gap) {
            return Err(SettingsError::Invalid("pane_gap must be between 0 and 32"));
        }
        if !PANE_CORNER_RADIUS.contains(&self.pane_corner_radius) {
            return Err(SettingsError::Invalid(
                "pane_corner_radius must be between 0 and 24",
            ));
        }
        if !PANE_OUTLINE_WIDTH.contains(&self.pane_outline_width) {
            return Err(SettingsError::Invalid(
                "pane_outline_width must be between 0 and 4",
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
        if !valid_managed_worktree_directory(&self.managed_worktree_directory) {
            return Err(SettingsError::Invalid(
                "managed_worktree_directory must be a nonempty path without control characters",
            ));
        }
        for prefix in self
            .project_branch_prefixes
            .values_mut()
            .chain(self.worktree_branch_prefixes.values_mut())
        {
            let trimmed = prefix.trim();
            if !is_valid_worktree_branch_prefix(trimmed) {
                return Err(SettingsError::Invalid(
                    "branch prefixes must be valid starts of Git branch names",
                ));
            }
            if trimmed.len() != prefix.len() {
                *prefix = trimmed.to_owned();
            }
        }
        self.project_branch_prefixes
            .retain(|_, prefix| !prefix.is_empty());
        self.worktree_branch_prefixes
            .retain(|_, prefix| !prefix.is_empty());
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

    /// The trimmed branch prefix saved for the project at `repository`, which
    /// the asking window knows as `project_id`, or `None` when none is
    /// configured.
    pub fn worktree_branch_prefix(
        &self,
        project_id: crate::model::ProjectId,
        repository: &Path,
    ) -> Option<&str> {
        self.project_branch_prefixes
            .get(repository.to_string_lossy().as_ref())
            .or_else(|| self.worktree_branch_prefixes.get(&project_id))
            .map(|prefix| prefix.trim())
            .filter(|prefix| !prefix.is_empty())
    }

    /// Sets or clears the branch prefix saved for the project at `repository`,
    /// and says whether that leaves something to save.
    pub fn set_worktree_branch_prefix(
        &mut self,
        project_id: crate::model::ProjectId,
        repository: &Path,
        prefix: &str,
    ) -> bool {
        let prefix = prefix.trim();
        let folder = repository.to_string_lossy();
        let had_id = self.worktree_branch_prefixes.remove(&project_id).is_some();
        let changed = if prefix.is_empty() {
            self.project_branch_prefixes.remove(&*folder).is_some()
        } else {
            self.project_branch_prefixes
                .insert(folder.into_owned(), prefix.to_owned())
                .is_none_or(|before| before != prefix)
        };
        had_id || changed
    }
}

/// Whether `prefix` is empty or a valid Git branch-name prefix.
pub fn is_valid_worktree_branch_prefix(prefix: &str) -> bool {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return true;
    }
    prefix.len() <= 128
        && cagents_repository::git::ValidatedBranchName::parse(format!("{prefix}branch")).is_ok()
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
    /// Which choices are defaults, with the harness and the permission modes
    /// among them.
    NewAgents,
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
    // A file deleted since `base` says nothing about any setting, so nothing
    // the caller still shows goes back to its default.
    let mut current = if file::missing(path) {
        toml::Value::try_from(base)?
    } else {
        toml::Value::try_from(current)?
    };
    let base = toml::Value::try_from(base)?;
    let changed = toml::Value::try_from(desired)?;
    merge_changed_fields(&base, &changed, &mut current, MergePolicy::Settings);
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
            ChatPreference::NewAgents => merged.new_agents.clone_from(&desired.new_agents),
        }
    }
    merged
        .keyboard_shortcuts
        .yield_conflicts_to(&desired.keyboard_shortcuts);
    save_chosen(path, &merged.validate()?, &|path: &[Segment]| {
        get(&base, path) != get(&changed, path)
    })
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
    save_chosen(path, settings, &|_: &[Segment]| false)
}

/// [`save_unlocked`], where `chosen` says which settings the user has just set;
/// see [`keep_foreign_settings`].
fn save_chosen(
    path: &Path,
    settings: &AppSettings,
    chosen: &dyn Fn(&[Segment]) -> bool,
) -> Result<(), SettingsError> {
    save_replacing(path, settings, &[], chosen)
}

/// [`save_chosen`], keeping nothing the file has under the names in
/// `replaced`.
fn save_replacing(
    path: &Path,
    settings: &AppSettings,
    replaced: &[&str],
    chosen: &dyn Fn(&[Segment]) -> bool,
) -> Result<(), SettingsError> {
    let settings = settings.clone().validate()?;
    let parent = settings_parent(path)?;
    prepare_private_directory(parent)?;
    let directory = open_private_directory(parent)?;
    reject_unsafe_destination(path)?;

    let mut document = written(&settings)?;
    // Whatever a newer build wrote, and this one cannot represent, survives.
    if let Some(mut current) = current_document(path)? {
        for name in replaced {
            current.remove(*name);
        }
        keep_foreign_settings(&current, &mut document, chosen);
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
/// The merged-worktree notice's option, saved as
/// `auto_delete_merged_worktrees` though it never deleted anything, takes
/// the name of what it does. The settings of views the window no longer has
/// go, whatever they hold, so they are not kept as ones this build does not
/// know.
fn normalize_current(table: &mut toml::Table) {
    if let Some(legacy) = table.remove("auto_delete_merged_worktrees") {
        // A value saved under the current name wins.
        table.entry("notify_merged_worktrees").or_insert(legacy);
    }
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
    for retired in ["candidates_enabled", "work_pull_request_filter"] {
        table.remove(retired);
    }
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
    // Candidates and the Worktrees view it replaced both listed what
    // `work_pull_request_filter` said, so work without a pull request was
    // chosen for Candidates too. Later the same value is that view's alone.
    if revision < OWN_CANDIDATES_FILTER_REVISION
        && let Some(filter) = table
            .get("work_pull_request_filter")
            .filter(|filter| filter.as_str() == Some("without"))
            .cloned()
    {
        table
            .entry("candidates_pull_request_filter")
            .or_insert(filter);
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
    let mut settings = decoded.settings;
    settings.keep_fixed_permission_modes();
    Ok(Loaded {
        settings,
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

    /// Each value in the file that this build knows but could not use, and
    /// why. A key it does not know is expected of a newer build's file and
    /// only logged; a value set aside changes what the app does.
    fn unusable(&self) -> impl Iterator<Item = (&[Segment], &str)> {
        self.foreign
            .iter()
            .filter_map(|setting| match &setting.reason {
                ForeignReason::UnknownKey => None,
                ForeignReason::UnreadableValue(reason) => {
                    Some((setting.path.as_slice(), reason.as_str()))
                }
            })
    }

    /// Whether the file holds a value this build could not use; see
    /// [`read_file`] for which and why.
    pub fn is_partial(&self) -> bool {
        self.unusable().next().is_some()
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
/// whose default in its place clears the error or turns it into another. The
/// default of a setting `defaults` lacks is to be absent, as
/// `editor_font_size` is. Only a setting that differs from its default can be
/// the cause, and each setting fails validation with a message of its own.
/// The shortcut table says itself which action fails; see `blamed_action`.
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
        .filter(|path| get(read, path) != get(defaults, path))
        .find(|path| {
            let mut trial = read.clone();
            if set_aside_value(&mut trial, defaults, path).is_none() {
                return false;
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
/// here meant it. One who chose the default itself did too, which only `chosen`
/// can tell. A key inside a list entry follows the entry by its `id`, so
/// it survives entries being removed or reordered around it; an entry without
/// one keeps its keys only while it is unchanged at the same position. A
/// setting the file lacks stays out of it while this build still holds the
/// plain default it filled in.
fn keep_foreign_settings(
    current: &toml::Table,
    document: &mut toml::Value,
    chosen: &dyn Fn(&[Segment]) -> bool,
) {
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
        .filter(|setting| {
            // An entry's position in a list may name another one to the caller.
            setting.reason == ForeignReason::UnknownKey
                || setting
                    .path
                    .iter()
                    .any(|segment| matches!(segment, Segment::Index(_)))
                || !chosen(&setting.path)
        })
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
    let Some((settings, legacy_path)) = read_legacy(path)? else {
        return Ok(AppSettings::default());
    };
    save_unlocked(path, &settings)?;
    let _ = fs::remove_file(legacy_path);
    Ok(settings)
}

/// The settings in the file an older version kept beside `path`, and that
/// file. `None` when there is none.
fn read_legacy(path: &Path) -> Result<Option<(AppSettings, PathBuf)>, SettingsError> {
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
            Ok(Some((settings, legacy_path)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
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
mod tests;
