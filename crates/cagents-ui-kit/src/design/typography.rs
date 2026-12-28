//! The type scale and the text roles built on it.
//!
//! A surface picks text by role, never by size. The roles, from the top of a
//! page down, and the fixed air between them:
//!
//! | Role              | Builder         | Size / line box | Weight  |
//! |-------------------|-----------------|-----------------|---------|
//! | Page title        | [`display`]     | 20 / 26         | Bold    |
//! | Section title     | [`title`]       | 16 / 22         | Bold    |
//! | Label             | [`heading`]     | 13 / 18         | Medium  |
//! | Value, row, prose | [`body`]        | 13 / 18         | Regular |
//! | Description       | [`description`] | 12 / 16         | Regular, muted |
//! | Caption, metadata | [`caption`]     | 11              | Regular, muted |
//!
//! A conversation's transcript is read rather than operated, so it has a
//! size of its own, [`TEXT_TRANSCRIPT`]: answers, the names in its rows, its
//! timeline rows and their states are all set at it, through [`transcript`]
//! and [`transcript_name`]. A row is told from an answer by weight and colour,
//! never by size. Captions keep their role inside it, as everywhere.
//!
//! A label names one thing the reader can change or inspect. Its description
//! explains it in sentences, so it is set one step above captions: an 11px
//! paragraph under every setting was hard to read at length. Captions stay
//! for short metadata beside or under a row: counts, times, states.
//!
//! The vertical rhythm between the roles is in [`rhythm`]. Every step is on
//! the spacing scale, and each one is fixed by the pair of roles it separates
//! rather than chosen by the surface, so two settings, two sections or a
//! label and its description sit the same distance apart wherever they
//! appear.

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{
        LazyLock, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use cosmic::{
    Renderer, Theme,
    iced::{
        font::{Family, Font, Weight},
        widget::text::LineHeight,
    },
    widget::text::Text,
};

use super::{GRID_UNIT, RADIUS_XS, accent_color, code_chip, muted_text, space};

/// The size of nearly everything in the shell: rows, controls, labels.
pub const TEXT_BODY: f32 = 13.0;
/// Prose that is read at length - an agent's answers and the draft being
/// written to it - one step above the shell's controls and captions.
pub const TEXT_PROSE: f32 = 14.0;
/// The one size a conversation's transcript reads at: an answer, a message,
/// and every row of its timeline - steps, thoughts, notices, the agents it
/// started and the states beside them. The shell around it, its sidebar, tabs
/// and composer controls, stay at [`TEXT_BODY`].
///
/// Set at prose size so reading text keeps its size and the timeline steps up
/// to match; [`TEXT_BODY`] here would set the whole transcript at the shell's.
pub const TEXT_TRANSCRIPT: f32 = TEXT_PROSE;
/// The line box a transcript row's text sits in. Six pixels of leading is
/// about the composer's 1.4 at prose size, on a whole pixel, so a column of
/// one-line rows keeps whole-pixel pitch.
pub const LINE_TRANSCRIPT: f32 = TEXT_TRANSCRIPT + 6.0;
/// Secondary detail beside or beneath a body-sized label.
pub const TEXT_CAPTION: f32 = 11.0;
/// The line box a caption sits in: libcosmic's caption preset's.
pub const LINE_CAPTION: f32 = 17.0;
/// A heading is set at body size and told apart by weight, so a pane's
/// header does not outshout the rows under it.
pub const TEXT_HEADING: f32 = TEXT_BODY;
/// The name of a dialog, a form or a section of a page.
pub const TEXT_TITLE: f32 = 16.0;
/// The name of a whole page or an otherwise empty pane. Nothing in the shell
/// is set larger: a workbench's hierarchy comes from weight and position, and
/// a 24px or 29px headline beside 13px rows reads as a different product.
pub const TEXT_DISPLAY: f32 = 20.0;

/// The line box body-sized text sits in.
pub const LINE_BODY: f32 = 18.0;

/// The widest a column of prose is allowed to grow.
///
/// Reading a paragraph that spans a maximised window costs the eye its place
/// on every wrap. Typography practice puts the comfortable measure at roughly
/// 60 to 80 characters, which at our body size is this many logical pixels.
/// The transcript's own chrome still spans the full width; only the text is
/// held back.
pub const READABLE_MEASURE: f32 = 720.0;

type ShellText<'a> = Text<'a, Theme, Renderer>;

/// Active user typography overrides for interface chrome and chat/Markdown
/// prose, applied live whenever settings change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypographyConfig {
    /// Custom interface font family, or `None` to follow the desktop toolkit.
    pub interface_font: Option<Font>,
    /// Interface body font size in logical pixels (default [`TEXT_BODY`]).
    pub interface_size: f32,
    /// Custom chat/Markdown prose font family, or `None` to follow
    /// `interface_font`.
    pub chat_font: Option<Font>,
    /// Chat/Markdown prose font size in logical pixels (default
    /// [`TEXT_TRANSCRIPT`]).
    pub chat_size: f32,
}

impl TypographyConfig {
    pub const DEFAULT: Self = Self {
        interface_font: None,
        interface_size: TEXT_BODY,
        chat_font: None,
        chat_size: TEXT_TRANSCRIPT,
    };

    /// Builds a [`TypographyConfig`] from persisted [`crate::settings::AppSettings`].
    pub fn from_settings(settings: &crate::settings::AppSettings) -> Self {
        let interface_font = optional_named_font(settings.interface_font_family(), Font::default());
        let chat_font = optional_named_font(settings.chat_font_family(), Font::default());
        Self {
            interface_font,
            interface_size: settings.interface_font_size,
            chat_font,
            chat_size: settings.chat_font_size(),
        }
    }

    pub fn resolved_interface_font(self) -> Font {
        self.interface_font.unwrap_or_else(cosmic::font::default)
    }

    pub fn resolved_chat_font(self) -> Font {
        self.chat_font
            .unwrap_or_else(|| self.resolved_interface_font())
    }

    pub fn text_body(self) -> f32 {
        self.interface_size
    }

    pub fn line_body(self) -> f32 {
        (self.text_body() * 1.385).round()
    }

    pub fn text_description(self) -> f32 {
        (self.text_body() - 1.0).max(9.0)
    }

    pub fn line_description(self) -> f32 {
        (self.text_description() * 1.333).round()
    }

    pub fn text_caption(self) -> f32 {
        (self.text_body() - 2.0).max(8.0)
    }

    pub fn line_caption(self) -> f32 {
        (self.text_caption() * 1.545).round()
    }

    pub fn text_option_description(self) -> f32 {
        (self.text_body() - 1.5).max(8.5)
    }

    pub fn line_option_description(self) -> f32 {
        (self.text_option_description() * 1.304).round()
    }

    pub fn text_title(self) -> f32 {
        self.text_body() + 3.0
    }

    pub fn line_title(self) -> f32 {
        (self.text_title() * 1.375).round()
    }

    pub fn text_display(self) -> f32 {
        self.text_body() + 7.0
    }

    pub fn line_display(self) -> f32 {
        (self.text_display() * 1.3).round()
    }

    pub fn text_transcript(self) -> f32 {
        self.chat_size
    }

    pub fn line_transcript(self) -> f32 {
        self.text_transcript() + 6.0
    }
}

impl Default for TypographyConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

static TYPOGRAPHY_EPOCH: AtomicU64 = AtomicU64::new(0);
static ACTIVE_TYPOGRAPHY: RwLock<TypographyConfig> = RwLock::new(TypographyConfig::DEFAULT);

/// Sets the fonts and sizes the text roles are built with. The interface font
/// is the toolkit's too, so its own buttons, menus and fields follow it.
pub fn set_typography(config: TypographyConfig) {
    let mut guard = ACTIVE_TYPOGRAPHY
        .write()
        .unwrap_or_else(|error| error.into_inner());
    if *guard == config {
        return;
    }
    cosmic::config::set_interface_font_family(config.interface_font.and_then(family_name));
    *guard = config;
    TYPOGRAPHY_EPOCH.fetch_add(1, Ordering::Release);
}

/// How many times the typography has changed. What keeps text it built or
/// measured compares this to know when to do so again.
pub fn typography_epoch() -> u64 {
    TYPOGRAPHY_EPOCH.load(Ordering::Acquire)
}

fn family_name(font: Font) -> Option<&'static str> {
    match font.family {
        Family::Name(name) => Some(name),
        _ => None,
    }
}

/// Returns the current active typography configuration.
pub fn typography() -> TypographyConfig {
    *ACTIVE_TYPOGRAPHY
        .read()
        .unwrap_or_else(|error| error.into_inner())
}

/// Resolves a user-configured font family name into a [`Font`], interning each
/// distinct name once for the process lifetime so repeated frames do not leak.
/// Returns `fallback` when `family` is empty or the intern table is full.
pub fn named_font(family: &str, fallback: Font) -> Font {
    optional_named_font(family, fallback).unwrap_or(fallback)
}

fn optional_named_font(family: &str, base: Font) -> Option<Font> {
    const MAX_INTERNED_FAMILIES: usize = 256;
    let trimmed = family.trim();
    if trimmed.is_empty() {
        return None;
    }
    static FAMILIES: LazyLock<Mutex<HashMap<String, &'static str>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut guard = FAMILIES.lock().unwrap_or_else(|error| error.into_inner());
    let interned = if let Some(&existing) = guard.get(trimmed) {
        existing
    } else if guard.len() >= MAX_INTERNED_FAMILIES {
        return None;
    } else {
        let leaked: &'static str = Box::leak(trimmed.to_owned().into_boxed_str());
        guard.insert(trimmed.to_owned(), leaked);
        leaked
    };
    Some(Font {
        family: Family::Name(interned),
        ..base
    })
}

/// The interface's font: the one chosen in Settings, or the desktop's.
pub fn interface_font() -> Font {
    cosmic::font::default()
}

/// The active chat and Markdown prose font family (custom override, interface
/// override, or COSMIC default).
pub fn chat_font() -> Font {
    typography().resolved_chat_font()
}

/// Active interface body font size in logical pixels.
pub fn text_body() -> f32 {
    typography().text_body()
}

/// Active interface body line height in logical pixels.
pub fn line_body() -> f32 {
    typography().line_body()
}

/// Active interface heading font size in logical pixels.
pub fn text_heading() -> f32 {
    text_body()
}

/// Active interface description font size in logical pixels.
pub fn text_description() -> f32 {
    typography().text_description()
}

/// Active interface description line height in logical pixels.
pub fn line_description() -> f32 {
    typography().line_description()
}

/// Active interface caption font size in logical pixels.
pub fn text_caption() -> f32 {
    typography().text_caption()
}

/// Active interface caption line height in logical pixels.
pub fn line_caption() -> f32 {
    typography().line_caption()
}

/// Active option description font size in logical pixels.
pub fn text_option_description() -> f32 {
    typography().text_option_description()
}

/// Active option description line height in logical pixels.
pub fn line_option_description() -> f32 {
    typography().line_option_description()
}

/// Active section title font size in logical pixels.
pub fn text_title() -> f32 {
    typography().text_title()
}

/// Active section title line height in logical pixels.
pub fn line_title() -> f32 {
    typography().line_title()
}

/// Active page display title font size in logical pixels.
pub fn text_display() -> f32 {
    typography().text_display()
}

/// Active page display title line height in logical pixels.
pub fn line_display() -> f32 {
    typography().line_display()
}

/// Active chat transcript font size in logical pixels.
pub fn text_transcript() -> f32 {
    typography().text_transcript()
}

/// Active chat transcript line height in logical pixels.
pub fn line_transcript() -> f32 {
    typography().line_transcript()
}

fn weighted(weight: Weight) -> Font {
    Font {
        weight,
        ..interface_font()
    }
}

pub fn body<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .font(interface_font())
        .size(text_body())
        .line_height(LineHeight::Absolute(line_body().into()))
}

pub fn caption<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::caption(text)
        .font(interface_font())
        .size(text_caption())
        .line_height(LineHeight::Absolute(line_caption().into()))
        .class(cosmic::theme::Text::Custom(muted_text))
}

/// About the most room one line of [`caption`] takes, for a layout that must
/// clear it before it is drawn. An estimate from the usual interface fonts,
/// whose lower case averages 0.5 to 0.6 em.
pub fn caption_width_bound(text: &str) -> f32 {
    (text.chars().count() as f32 * text_caption() * 0.65).ceil()
}

/// A line of a conversation's transcript: a row's words or its state.
pub fn transcript<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .font(chat_font())
        .size(text_transcript())
        .line_height(LineHeight::Absolute(line_transcript().into()))
}

/// A name in a transcript row, such as the agent it started: emphasised by
/// weight, at the size of the words around it.
pub fn transcript_name<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    transcript(text).font(transcript_name_font())
}

/// The face of [`transcript_name`], for a widget that cannot be built from it.
pub fn transcript_name_font() -> Font {
    Font {
        weight: Weight::Semibold,
        ..chat_font()
    }
}

/// Body text at medium weight: a pane's heading, a row's name, a button's label.
pub fn heading<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    body(text).size(text_heading()).font(heading_font())
}

/// The face of [`heading`], for a widget that cannot be built from it.
pub fn heading_font() -> Font {
    weighted(Weight::Medium)
}

/// A list section's header: description-sized, semibold and muted, so it
/// names the rows beneath it without outweighing them.
pub fn section_heading<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .size(text_description())
        .line_height(LineHeight::Absolute(line_description().into()))
        .font(section_heading_font())
        .class(cosmic::theme::Text::Custom(muted_text))
}

/// The face of [`section_heading`], for a widget that cannot be built from it.
pub fn section_heading_font() -> Font {
    weighted(Weight::Semibold)
}

/// The compact line box of an option row's secondary description.
pub const LINE_OPTION_DESCRIPTION: f32 = 15.0;

/// A concise secondary line under a selectable option's title (permission
/// mode explanation, model identifier). Uses [`secondary_text`](super::secondary_text)
/// so titles and descriptions have clear typographic hierarchy while keeping
/// WCAG AA contrast.
pub fn option_description<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .font(interface_font())
        .size(text_option_description())
        .line_height(LineHeight::Absolute(line_option_description().into()))
        .class(cosmic::theme::Text::Custom(super::secondary_text))
}

/// A compact section label inside a popover or dropdown (`Permission mode`,
/// `Reasoning effort`): medium weight in [`secondary_text`](super::secondary_text)
/// so it groups controls cleanly without competing with option titles.
pub fn popover_section_label<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .size(text_option_description())
        .line_height(LineHeight::Absolute(line_option_description().into()))
        .font(heading_font())
        .class(cosmic::theme::Text::Custom(super::secondary_text))
}

/// The name of a dialog, a form or a section of a page.
pub fn title<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .size(text_title())
        .line_height(LineHeight::Absolute(line_title().into()))
        .font(title_font())
}

/// The line box title-sized text sits in.
pub const LINE_TITLE: f32 = 22.0;

/// The face of [`title`], for a widget that cannot be built from it.
pub fn title_font() -> Font {
    weighted(Weight::Bold)
}

/// The line box display-sized text sits in.
pub const LINE_DISPLAY: f32 = 26.0;

/// The size of a description: sentences explaining a label above them.
pub const TEXT_DESCRIPTION: f32 = 12.0;
/// The line box a description's lines sit in. Generous for its size, because
/// a description is read as a paragraph rather than glanced at.
pub const LINE_DESCRIPTION: f32 = 16.0;

/// Sentences that explain the label or control above them. Wraps at word
/// boundaries and fills the width it is given.
pub fn description<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .font(interface_font())
        .size(text_description())
        .line_height(LineHeight::Absolute(line_description().into()))
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(cosmic::iced::Length::Fill)
        .class(cosmic::theme::Text::Custom(muted_text))
}

/// `text` that a screen reader says as it appears or changes, for what answers
/// something the person did while the keyboard stays where it was.
pub fn announced(text: ShellText<'_>) -> ShellText<'_> {
    text.live(iced_accessibility::accesskit::Live::Polite)
}

/// The fixed air between the text roles, from the top of a page down.
pub mod rhythm {
    use super::space;

    /// From a page title to the first section beneath it.
    pub const PAGE_TO_SECTION: f32 = space::XL;
    /// Between two sections of a page.
    pub const SECTION_TO_SECTION: f32 = space::XXL;
    /// From a section title to the description that introduces it.
    pub const TITLE_TO_DESCRIPTION: f32 = space::XXS;
    /// From a section's header to its first item.
    pub const HEADER_TO_ITEM: f32 = space::L;
    /// From a label to the control it names, and from a control to the
    /// description under it.
    pub const LABEL_TO_CONTROL: f32 = space::XS;
    /// From a label to the description directly under it, when the control
    /// sits beside the label rather than below it.
    pub const LABEL_TO_DESCRIPTION: f32 = space::XXS;
}

/// The name of a whole page or an otherwise empty pane.
pub fn display<'a>(text: impl Into<Cow<'a, str>> + 'a) -> ShellText<'a> {
    cosmic::widget::text::body(text)
        .size(text_display())
        .line_height(LineHeight::Absolute(line_display().into()))
        .font(weighted(Weight::Bold))
}

/// The size of inline code relative to the prose it sits in.
///
/// A monospace face's letters are wider and denser than proportional ones:
/// with the default faces the two share an x-height, but the monospace
/// lowercase advances 15% further, so code at the prose's size read larger
/// and heavier than the sentence around it. At nine tenths its letters take
/// the prose's room and weight. The line height stays the prose's, so lines
/// with code keep the same pitch as lines without.
pub const INLINE_CODE_RELATIVE_SIZE: f32 = 0.9;

/// How far the chip behind inline code comes into the line box of prose
/// set at `size`.
///
/// The highlight starts as the whole line box, and a chip that tall touched
/// the chip on the next line. The chip drops the half-leading and a little
/// more from the top, which leaves about a pixel above inline code's
/// capitals and brackets. Its descenders reach the bottom of the box, so
/// the bottom stays where it is.
pub fn inline_code_padding(size: f32) -> cosmic::iced::Padding {
    let half_leading = (LineHeight::default().to_absolute(size.into()).0 - size) / 2.0;
    cosmic::iced::Padding {
        top: -(half_leading + size * 0.08),
        ..cosmic::iced::Padding::ZERO
    }
}

/// The room laid out before and after inline code in prose set at `size`,
/// which the chip covers. Being laid out, it keeps the chip clear of the
/// letters and punctuation beside the code.
pub fn inline_code_inline_padding(size: f32) -> f32 {
    size * 0.2
}

/// Markdown shares the shell's semantic palette and a compact heading scale.
pub fn markdown_settings(theme: &Theme, size: f32) -> cosmic::widget::markdown::Settings {
    markdown_settings_with_font(theme, size, chat_font())
}

/// Markdown settings using an explicit prose [`Font`] family and base `size`.
pub fn markdown_settings_with_font(
    theme: &Theme,
    size: f32,
    font: Font,
) -> cosmic::widget::markdown::Settings {
    use cosmic::{iced, widget::markdown};
    let mut style = markdown::Style::from(if theme.theme_type.is_dark() {
        iced::Theme::Dark
    } else {
        iced::Theme::Light
    });
    style.font = font;
    style.link_color = accent_color(theme);
    // Code reads in the color of the sentence it is part of; the chip is
    // what sets it apart. Full-strength ink made it brighter than the
    // prose around it.
    style.inline_code_color = None;
    style.inline_code_highlight.background = code_chip(theme).into();
    style.inline_code_highlight.border.radius = RADIUS_XS.into();
    style.inline_code_relative_size = INLINE_CODE_RELATIVE_SIZE;
    style.inline_code_padding = inline_code_padding(size);
    style.inline_code_inline_padding = inline_code_inline_padding(size);
    markdown::Settings {
        h1_size: (size + GRID_UNIT).into(),
        h2_size: (size + GRID_UNIT / 2.0).into(),
        h3_size: (size + 1.0).into(),
        h4_size: size.into(),
        h5_size: size.into(),
        h6_size: size.into(),
        code_size: size.into(),
        spacing: space::S.into(),
        ..markdown::Settings::with_text_size(size, style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_font_interns_repeated_family_names_and_falls_back_when_empty() {
        let fallback = Font::MONOSPACE;
        assert_eq!(named_font("", fallback), fallback);
        assert_eq!(named_font("   ", fallback), fallback);

        let first = named_font("Inter", fallback);
        let second = named_font(" Inter ", fallback);
        assert_eq!(first, second);
        let (Family::Name(a), Family::Name(b)) = (first.family, second.family) else {
            panic!("expected Family::Name");
        };
        assert!(std::ptr::eq(a, b));
    }

    #[test]
    fn the_default_sizes_are_the_type_scale() {
        let default = TypographyConfig::DEFAULT;
        assert_eq!(
            [
                (default.text_body(), default.line_body()),
                (default.text_description(), default.line_description()),
                (default.text_caption(), default.line_caption()),
                (
                    default.text_option_description(),
                    default.line_option_description()
                ),
                (default.text_title(), default.line_title()),
                (default.text_display(), default.line_display()),
                (default.text_transcript(), default.line_transcript()),
            ],
            [
                (TEXT_BODY, LINE_BODY),
                (TEXT_DESCRIPTION, LINE_DESCRIPTION),
                (TEXT_CAPTION, LINE_CAPTION),
                (11.5, LINE_OPTION_DESCRIPTION),
                (TEXT_TITLE, LINE_TITLE),
                (TEXT_DISPLAY, LINE_DISPLAY),
                (TEXT_TRANSCRIPT, LINE_TRANSCRIPT),
            ]
        );
    }

    #[test]
    fn the_largest_interface_size_fits_the_shells_rows() {
        let largest = TypographyConfig {
            interface_size: *crate::settings::INTERFACE_FONT_SIZE_RANGE.end(),
            ..TypographyConfig::DEFAULT
        };
        assert!(largest.line_body() <= crate::design::DENSE_ROW_HEIGHT);
        assert!(
            largest.line_body() + largest.line_caption()
                <= crate::design::PULL_REQUEST_BROWSER_ROW_HEIGHT
        );
    }

    #[test]
    fn typography_config_scales_roles_and_markdown_font() {
        let custom_ui = named_font("Inter", Font::default());
        let custom_chat = named_font("Source Serif 4", Font::default());
        let config = TypographyConfig {
            interface_font: Some(custom_ui),
            interface_size: 16.0,
            chat_font: Some(custom_chat),
            chat_size: 18.0,
        };
        assert_eq!(config.resolved_interface_font(), custom_ui);
        assert_eq!(config.text_body(), 16.0);
        assert_eq!(config.text_description(), 15.0);
        assert_eq!(config.text_caption(), 14.0);
        assert_eq!(config.resolved_chat_font(), custom_chat);
        assert_eq!(config.text_transcript(), 18.0);
        assert_eq!(config.line_transcript(), 24.0);

        let settings = markdown_settings_with_font(
            &cosmic::theme::active(),
            config.text_transcript(),
            config.resolved_chat_font(),
        );
        assert_eq!(settings.style.font, custom_chat);
        assert_eq!(settings.text_size, cosmic::iced::Pixels(18.0));
        assert_eq!(settings.h1_size, cosmic::iced::Pixels(22.0));
    }
}
