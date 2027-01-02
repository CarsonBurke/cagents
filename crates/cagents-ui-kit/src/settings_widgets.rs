//! Shared settings rows and search metadata for the workbench and editor.
use crate::{
    design::{self, space},
    settings::EditorSyntaxTheme,
    ui_controls::{RowFill, hover_reveal::Region},
};
use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};
use std::{any::Any, borrow::Cow};

mod switch_row;

/// The narrowest a setting's name may become beside its control before the
/// control moves beneath it.
const LABEL_MIN_WIDTH: f32 = 140.0;

/// The height of a setting's line, whichever control ends it.
const ROW_LINE_HEIGHT: f32 = design::PRIMARY_CONTROL_SIZE;

pub struct Setting<'a, Message> {
    label: Cow<'a, str>,
    detail: Cow<'a, str>,
    control: Element<'a, Message>,
    beside: Vec<Element<'a, Message>>,
    error: Option<&'a str>,
    warning: Option<&'a str>,
    label_in_control: bool,
    stacked: bool,
    switch: bool,
    keywords: String,
    choices: &'a [String],
    line: Line,
    /// What the keyboard goes on from: see [`Setting::hands_keyboard_to`].
    keeps_keyboard: Option<widget::Id>,
    subject: Option<Box<dyn Any>>,
}

/// How a setting's row lies in its card.
#[derive(Clone, Default)]
enum Line {
    #[default]
    Ordinary,
    /// Only as tall as its control, and lit under the pointer where it has
    /// controls to reveal.
    Dense(Option<Region>),
}

impl<'a, Message: Clone + 'a> Setting<'a, Message> {
    /// Says which setting the row sets, for [`Group::retain`] to ask of.
    pub fn about(mut self, subject: impl Any) -> Self {
        self.subject = Some(Box::new(subject));
        self
    }

    /// What [`Self::about`] said the row sets.
    pub fn subject<T: Any>(&self) -> Option<&T> {
        self.subject.as_ref()?.downcast_ref()
    }

    /// Makes the row only as tall as its control, for a table of many.
    pub fn dense(mut self) -> Self {
        self.line = Line::Dense(None);
        self
    }

    /// [`Self::dense`], and lit across under the pointer, which shows the
    /// controls that `region` reveals.
    pub fn reveals(mut self, region: Region) -> Self {
        self.line = Line::Dense(Some(region));
        self
    }

    /// Keep the label searchable when the native control already displays it.
    /// The row is one line tall, unless it is also [`Self::stacked`].
    pub fn label_in_control(mut self) -> Self {
        self.label_in_control = true;
        self
    }

    /// Gives the control the whole width beneath the name, for a list or a
    /// long value that no line could hold beside it.
    pub fn stacked(mut self) -> Self {
        self.stacked = true;
        self
    }

    /// Puts `control` after the one it has, for two choices that say one thing.
    /// Those that don't fit on the line go on to the next.
    pub fn beside(mut self, control: Element<'a, Message>) -> Self {
        self.beside.push(control);
        self
    }

    /// Reports why the value last entered was not saved, directly under the
    /// control that holds it.
    pub fn error(mut self, error: Option<&'a str>) -> Self {
        self.error = error;
        self
    }

    /// Shows an advisory note beneath the control without preventing saving
    /// (hidden while an [`Self::error`] is shown).
    pub fn warning(mut self, warning: Option<&'a str>) -> Self {
        self.warning = warning;
        self
    }

    /// Gives the keyboard to `control`, which the setting holds, when the
    /// setting's control that has it goes, even as the change that takes it
    /// moves the rest beside the name or beneath it.
    pub fn hands_keyboard_to(mut self, control: widget::Id) -> Self {
        self.keeps_keyboard = Some(control);
        self
    }

    /// Shows `line` in place of the control, for a setting that is changed
    /// somewhere else. Everything that finds the setting still does.
    pub fn set_elsewhere(self, line: String) -> Self {
        self.replaced_by(
            design::body(line)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        )
    }

    /// Adds a sentence to what is said of the setting.
    pub fn also(mut self, sentence: String) -> Self {
        self.detail = if self.detail.is_empty() {
            sentence.into()
        } else {
            format!("{} {sentence}", self.detail).into()
        };
        self
    }

    /// Shows `control`, under the setting's name, in place of the one it has.
    /// Everything that finds the setting still does.
    pub fn replaced_by(mut self, control: Element<'a, Message>) -> Self {
        self.control = control;
        self.beside.clear();
        self.error = None;
        self.warning = None;
        self.label_in_control = false;
        self.switch = false;
        self.stacked()
    }

    /// Searchable TOML keys, choice labels, captions, earlier names and
    /// current values.
    pub fn keywords(mut self, keywords: impl AsRef<str>) -> Self {
        self.keywords.push(' ');
        self.keywords.push_str(keywords.as_ref());
        self
    }

    /// A long list of values the setting offers, each of which finds it.
    pub fn choices(mut self, choices: &'a [String]) -> Self {
        self.choices = choices;
        self
    }

    fn matches(&self, context: &str, query: &str) -> bool {
        let text = format!("{context} {} {} {}", self.label, self.detail, self.keywords);
        matches(&text, query)
            || !self.choices.is_empty()
                && query.split_whitespace().all(|word| {
                    matches(&text, word) || self.choices.iter().any(|choice| matches(choice, word))
                })
    }

    /// Its row, for a card that isn't a [`group`]'s.
    pub fn shown(self) -> Element<'a, Message> {
        self.view("")
    }

    /// One row: the name, with what the choice depends on beneath it, and
    /// the control at the end of the line, centred on the two. The control
    /// moves beneath the name where the line can't hold both. The parts are
    /// shown together when the keyboard focuses the control.
    fn view(self, query: &str) -> Element<'a, Message> {
        use design::rhythm;
        let gap = |height: f32| -> Element<'a, Message> {
            iced::widget::Space::new().height(height).into()
        };
        let mut children = Vec::new();
        if self.switch && !self.detail.is_empty() {
            children.push(switch_row::switch_row(
                self.control,
                design::description(self.detail).into(),
            ));
        } else if self.label_in_control {
            children.push(self.control);
            children.extend(self.beside);
            if !self.detail.is_empty() {
                children.push(gap(rhythm::LABEL_TO_DESCRIPTION));
                children.push(design::description(self.detail).into());
            }
        } else {
            let name: Element<'a, Message> = if query.trim().is_empty() {
                design::heading(self.label).into()
            } else {
                highlighted(
                    self.label.into_owned(),
                    query,
                    design::heading_font(),
                    design::text_heading(),
                    design::line_body(),
                )
            };
            let named = if self.detail.is_empty() {
                name
            } else {
                widget::column::with_children([
                    name,
                    gap(rhythm::LABEL_TO_DESCRIPTION),
                    design::description(self.detail).into(),
                ])
                .width(Length::Fill)
                .into()
            };
            if self.stacked {
                children.push(named);
                children.push(gap(rhythm::LABEL_TO_CONTROL));
                children.push(self.control);
                children.extend(self.beside);
            } else {
                let controls = std::iter::once(self.control).chain(self.beside);
                children.push(
                    crate::ui_controls::labeled_controls(named, controls)
                        .spacing(space::S)
                        .min_label(LABEL_MIN_WIDTH)
                        .label_gap(space::S)
                        .into(),
                );
            }
        }
        if let Some(error) = self.error {
            children.push(gap(rhythm::LABEL_TO_CONTROL));
            children.push(
                design::announced(
                    design::description(error)
                        .class(cosmic::theme::Text::Custom(design::destructive_text)),
                )
                .into(),
            );
        } else if let Some(warning) = self.warning {
            children.push(gap(rhythm::LABEL_TO_CONTROL));
            children.push(design::description(warning).into());
        }
        let row = crate::interaction::focus_group(
            widget::column::with_children(children).width(Length::Fill),
        );
        match self.keeps_keyboard {
            Some(control) => crate::interaction::region_focus_fallback(
                row,
                crate::interaction::Watch::Leaving,
                control,
            ),
            None => row,
        }
    }
}

/// Build spans at original UTF-8 boundaries, including non-ASCII text.
fn highlighted<'a, Message: 'a>(
    text: String,
    query: &str,
    font: iced::Font,
    size: f32,
    line_height: f32,
) -> Element<'a, Message> {
    iced::widget::rich_text(highlighted_spans(&text, query, font))
        .size(size)
        .line_height(iced::widget::text::LineHeight::Absolute(line_height.into()))
        .width(Length::Fill)
        .into()
}

/// The native rich-text builder consumes these exact render properties.
fn highlighted_spans(
    text: &str,
    query: &str,
    font: iced::Font,
) -> Vec<iced::widget::text::Span<'static, ()>> {
    let words: Vec<_> = query.split_whitespace().map(folded).collect();
    let mut spans = Vec::new();
    let boundaries: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let mut highlighted = vec![false; text.len()];
    for (offset, &start) in boundaries.iter().enumerate() {
        for &end in &boundaries[offset + 1..] {
            if words.iter().any(|word| folded(&text[start..end]) == *word) {
                highlighted[start..end].fill(true);
            }
        }
    }
    for range in boundaries.windows(2) {
        let span: iced::widget::text::Span<'_, ()> =
            iced::widget::text::Span::new(text[range[0]..range[1]].to_owned());
        spans.push(if highlighted[range[0]] {
            // Title roles already use Bold. Underline distinguishes a match
            // without changing the role's font size or line box.
            span.font(iced::Font {
                weight: iced::font::Weight::Bold,
                ..font
            })
            .underline(true)
        } else {
            span.font(font)
        });
    }
    spans
}

/// Whether `text` holds every word of `query`, in any case and with either
/// kind of apostrophe.
pub fn matches(text: &str, query: &str) -> bool {
    let text = folded(text);
    query
        .split_whitespace()
        .all(|word| text.contains(&folded(word)))
}

/// `text` as a search compares it.
fn folded(text: &str) -> String {
    text.to_lowercase().replace('’', "'")
}

/// The width of a field for a path, an address or another long value.
pub const TEXT_INPUT_WIDTH: f32 = 240.0;
/// The width of a field for a number.
pub const AMOUNT_INPUT_WIDTH: f32 = 72.0;

/// A number typed beside its unit.
pub fn amount<'a, Message: Clone + 'static>(
    input: crate::ui_controls::field::TextInput<'a, Message>,
    unit: &'static str,
) -> Element<'a, Message> {
    widget::row::with_children([
        input.width(Length::Fixed(AMOUNT_INPUT_WIDTH)).into(),
        design::body(unit).into(),
    ])
    .spacing(space::S)
    .align_y(iced::Alignment::Center)
    .into()
}

pub fn field<'a, Message: Clone + 'a>(
    label: impl Into<Cow<'a, str>>,
    detail: impl Into<Cow<'a, str>>,
    control: Element<'a, Message>,
) -> Setting<'a, Message> {
    let label = label.into();
    Setting {
        keywords: label.to_lowercase().replace([' ', '-'], "_"),
        label,
        detail: detail.into(),
        control,
        beside: Vec::new(),
        error: None,
        warning: None,
        label_in_control: false,
        stacked: false,
        switch: false,
        choices: &[],
        line: Line::Ordinary,
        keeps_keyboard: None,
        subject: None,
    }
}

/// A setting that takes one of a few values, chosen from a menu.
pub fn choice<'a, S, Message>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    options: Vec<S>,
    selected: Option<usize>,
    on_select: impl Fn(usize) -> Message + 'static,
) -> Setting<'a, Message>
where
    S: AsRef<str> + Clone + 'static,
    Message: Clone + 'static,
{
    let keywords = options
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(" ");
    field(
        label,
        detail,
        crate::ui_controls::field::select(options, selected, on_select)
            .name(label)
            .into(),
    )
    .keywords(keywords)
}

pub struct Group<'a, Message> {
    title: &'static str,
    detail: &'static str,
    keywords: &'static str,
    settings: Vec<Setting<'a, Message>>,
    untitled: bool,
}

/// A titled run of settings. A group with an empty title continues the page
/// under the one before it.
pub fn group<'a, Message>(
    title: &'static str,
    detail: &'static str,
    settings: Vec<Setting<'a, Message>>,
) -> Group<'a, Message> {
    Group {
        title,
        detail,
        keywords: "",
        settings,
        untitled: false,
    }
}

impl<'a, Message: Clone + 'a> Group<'a, Message> {
    /// Words that find every setting in the group, such as the name of a
    /// page or a group they used to be under.
    pub fn keywords(mut self, keywords: &'static str) -> Self {
        self.keywords = keywords;
        self
    }

    /// Drops the rows `keep` refuses, from the page and from what a search
    /// finds. A group left with none isn't shown.
    pub fn retain(mut self, keep: impl FnMut(&Setting<'a, Message>) -> bool) -> Self {
        self.settings.retain(keep);
        self
    }

    /// Where a search result sits: the category, then the group unless it
    /// has no title or is named after the category, which would read
    /// "Editor > Editor".
    pub fn breadcrumb(&self, category: &str) -> String {
        if self.title.is_empty() || self.title == category {
            category.to_owned()
        } else {
            format!("{category} > {}", self.title)
        }
    }

    /// Leaves the title and description to the page, for a page whose own
    /// title already names this, its only group. Returns the description,
    /// which the page sets under its title.
    pub fn untitled(&mut self) -> &'static str {
        self.untitled = true;
        self.detail
    }

    pub fn title(&self) -> &'static str {
        self.title
    }

    pub fn view(self, category: &str, query: &str) -> Option<Element<'a, Message>> {
        self.view_matching(category, query, false)
    }

    /// Like [`Self::view`], but when `include_all` is true keeps every setting
    /// in the group (for example when `query` matched the category name) while
    /// still rendering search breadcrumbs and match highlights for `query`.
    pub fn view_matching(
        self,
        category: &str,
        query: &str,
        include_all: bool,
    ) -> Option<Element<'a, Message>> {
        use design::rhythm;
        let breadcrumb = self.breadcrumb(category);
        let context = format!(
            "{category} {} {} {}",
            self.title, self.detail, self.keywords
        );
        let settings: Vec<_> = self
            .settings
            .into_iter()
            .filter(|setting| include_all || setting.matches(&context, query))
            .map(|setting| {
                // A lone line is as tall whether a switch or a button ends
                // it, so the rows of a card keep one rhythm.
                let line = setting.label_in_control
                    && matches!(setting.line, Line::Ordinary)
                    && !setting.stacked
                    && setting.detail.is_empty()
                    && setting.error.is_none()
                    && setting.warning.is_none();
                let place = setting.line.clone();
                let row = setting.view(query);
                let row = if line {
                    widget::container(row)
                        .center_y(Length::Fixed(ROW_LINE_HEIGHT))
                        .width(Length::Fill)
                        .into()
                } else {
                    row
                };
                (row, place)
            })
            .collect();
        if settings.is_empty() {
            return None;
        }
        let searching = !query.trim().is_empty();
        let mut heading: Vec<Element<'a, Message>> = Vec::new();
        if searching {
            heading.push(highlighted(
                breadcrumb,
                query,
                design::title_font(),
                design::text_title(),
                design::line_title(),
            ));
        } else if !self.untitled && !self.title.is_empty() {
            heading.push(design::title(self.title).width(Length::Fill).into());
        }
        if !self.detail.is_empty() && (searching || !self.untitled) {
            if !heading.is_empty() {
                heading.push(
                    iced::widget::Space::new()
                        .height(rhythm::TITLE_TO_DESCRIPTION)
                        .into(),
                );
            }
            heading.push(design::description(self.detail).into());
        }
        let mut children = Vec::with_capacity(settings.len() + 1);
        if !heading.is_empty() {
            children.push(
                widget::column::with_children(heading)
                    .width(Length::Fill)
                    .into(),
            );
        }
        children.push(rows_card(settings));
        Some(
            widget::column::with_children(children)
                .spacing(space::S)
                .width(Length::Fill)
                .into(),
        )
    }
}

/// The settings of a group on one raised surface, parted by rules.
pub fn card<'a, Message: 'a>(settings: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    rows_card(
        settings
            .into_iter()
            .map(|setting| (setting, Line::Ordinary))
            .collect(),
    )
}

/// [`card`], whose rows lie as each says.
fn rows_card<'a, Message: 'a>(settings: Vec<(Element<'a, Message>, Line)>) -> Element<'a, Message> {
    let mut rows = Vec::with_capacity(settings.len() * 2);
    let last = settings.len().saturating_sub(1);
    for (index, (setting, line)) in settings.into_iter().enumerate() {
        if index > 0 {
            rows.push(design::horizontal_rule());
        }
        let row = widget::container(setting).width(Length::Fill);
        let dense = iced::Padding {
            left: space::M,
            ..iced::Padding::new(space::XS)
        };
        let region = match line {
            Line::Ordinary => {
                rows.push(row.padding([space::S, space::M]).into());
                continue;
            }
            Line::Dense(None) => {
                rows.push(row.padding(dense).into());
                continue;
            }
            Line::Dense(Some(region)) => region,
        };
        // The row's fill follows the card's corners at either end.
        let corner = |at: bool| {
            if at {
                design::RADIUS_M - design::BORDER_WIDTH
            } else {
                0.0
            }
        };
        rows.push(crate::ui_controls::hover_reveal::filled_region(
            row.padding(dense),
            &region,
            RowFill {
                ground: design::raised,
                selected: false,
            },
            iced::border::top(corner(index == 0)).bottom(corner(index == last)),
        ));
    }
    surface(widget::column::with_children(rows).width(Length::Fill))
}

/// Rows that are pressed whole, such as runs, on a surface like a group's. Each
/// brings its own padding, and its text starts where a setting's does.
pub fn list_card<'a, Message: 'a>(rows: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    surface(widget::container(rows).padding(LIST_INSET))
}

/// What is left around the rows of a [`list_card`].
const LIST_INSET: f32 = space::M - design::list::INSET;

/// `content` under `title`, set apart as a [`group`]'s card is from its own.
pub fn titled<'a, Message: 'a>(
    title: impl Into<Cow<'a, str>> + 'a,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::column::with_children([
        design::title(title).width(Length::Fill).into(),
        content.into(),
    ])
    .spacing(space::S)
    .width(Length::Fill)
    .into()
}

/// [`titled`] within something that has a title of its own, such as a dialog.
pub fn headed<'a, Message: 'a>(
    heading: impl Into<Cow<'a, str>> + 'a,
    content: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::column::with_children([
        design::heading(heading).width(Length::Fill).into(),
        content.into(),
    ])
    .spacing(space::S)
    .width(Length::Fill)
    .into()
}

/// The raised, bordered surface a card is.
fn surface<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::container(content)
        .padding(design::BORDER_WIDTH)
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            true,
        ))
        .width(Length::Fill)
        .into()
}

/// A setting whose label and supporting detail sit beside its switch.
pub fn toggle<'a, Message: Clone + 'static>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    value: bool,
    on_toggle: impl Fn(bool) -> Message + 'a,
) -> Setting<'a, Message> {
    toggle_enabled(label, detail, value, true, on_toggle)
}

pub fn toggle_enabled<'a, Message: Clone + 'static>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    value: bool,
    enabled: bool,
    on_toggle: impl Fn(bool) -> Message + 'a,
) -> Setting<'a, Message> {
    // The switch's label is a setting label like any other, so it takes the
    // label role rather than the toggler's regular-weight default.
    let control = crate::ui_controls::field::toggle(value)
        .label(label.to_owned())
        .font(design::heading_font())
        .text_line_height(iced::widget::text::LineHeight::Absolute(
            design::line_body().into(),
        ))
        .spacing(space::M)
        .width(Length::Fill)
        .on_toggle_maybe(enabled.then_some(on_toggle))
        .into();
    let mut setting = field(label, detail, control).label_in_control();
    setting.switch = true;
    setting
}

pub fn editor_options<'a, Message: Clone + 'static>(
    auto_save: bool,
    wrap: crate::settings::EditorWrap,
    syntax: EditorSyntaxTheme,
    on_save: impl Fn(bool) -> Message + 'a,
    auto_close: bool,
    on_close: impl Fn(bool) -> Message + 'a,
    on_wrap: impl Fn(bool) -> Message + 'a,
    on_wrap_prose: impl Fn(bool) -> Message + 'a,
    on_syntax: impl Fn(EditorSyntaxTheme) -> Message + Send + Sync + 'static,
) -> Vec<Setting<'a, Message>> {
    let mut options = vec![
        toggle(
            "Save files automatically",
            "If a file also changed on disk, you choose which to keep.",
            auto_save,
            on_save,
        )
        .keywords("Auto-save auto_save"),
        toggle("Close brackets and quotes", "", auto_close, on_close)
            .keywords("Auto-close auto_close pairs"),
        toggle(
            "Wrap long lines",
            "In editors and diffs.",
            wrap.lines,
            on_wrap,
        )
        .keywords("Word wrap word_wrap"),
    ];
    // Every file wraps while long lines do, these among them.
    if !wrap.lines {
        options.push(
            toggle(
                "Wrap Markdown and text",
                "Even when other files aren’t wrapped.",
                wrap.prose,
                on_wrap_prose,
            )
            .keywords("Word wrap word_wrap prose markdown"),
        );
    }
    options.push(
        choice(
            "Code colors",
            "In editors, diffs and chats.",
            EditorSyntaxTheme::ALL
                .iter()
                .map(|theme| theme.label().to_owned())
                .collect(),
            EditorSyntaxTheme::ALL
                .iter()
                .position(|theme| *theme == syntax),
            move |index| on_syntax(EditorSyntaxTheme::ALL[index]),
        )
        .keywords("Syntax theme highlighting editor_syntax_theme"),
    );
    options
}

/// Content identity shared by the ADE settings pane and standalone editor.
pub fn content_id() -> widget::Id {
    widget::Id::new("settings.content")
}

/// Category and query changes reveal the beginning of their new results.
pub fn reveal_content_start<Message: Send + 'static>() -> iced::Task<Message> {
    iced::widget::operation::scroll_to(
        content_id(),
        iced::widget::operation::AbsoluteOffset { x: 0.0, y: 0.0 },
    )
}

pub fn search_id() -> widget::Id {
    widget::Id::new("settings.search")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_settings_have_one_named_control_and_detail_at_both_widths() {
        use iced::advanced::{Layout, layout, mouse, widget::Tree};
        use iced_accessibility::accesskit::{Role, Toggled};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for width in [220.0, 600.0] {
            for query in ["", "status"] {
                let mut setting = toggle(
                    "Show the status bar",
                    "See each signed-in account's remaining usage at the bottom of the window.",
                    true,
                    |_| (),
                )
                .view(query);
                let mut tree = Tree::new(&setting);
                let node = setting.as_widget_mut().layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 600.0)),
                );
                assert_eq!(node.size().width, width);
                let [row] = node.children() else {
                    panic!("one row holds the switch and its detail");
                };
                let [switch, detail] = row.children() else {
                    panic!("a switch and its detail");
                };
                let [label, control] = switch.children() else {
                    panic!("a name and its switch");
                };
                let (label, control, detail) = (label.bounds(), control.bounds(), detail.bounds());
                assert_eq!(
                    detail.y,
                    label.y + label.height + design::rhythm::LABEL_TO_DESCRIPTION
                );
                assert!(label.x + label.width <= control.x);
                assert!(detail.x + detail.width <= control.x);
                assert!(control.x + control.width <= width);
                // The switch is centred on its row, as any other control is.
                assert!((control.center_y() - row.size().height / 2.0).abs() < 0.5);
                // Pressing the detail turns the switch too.
                assert_eq!(switch.size(), row.size());

                let accessible = setting.as_widget().a11y_nodes(
                    Layout::new(&node),
                    &tree,
                    mouse::Cursor::Unavailable,
                );
                let named: Vec<_> = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .filter(|node| node.node().label() == Some("Show the status bar"))
                    .collect();
                assert_eq!(named.len(), 1, "the label is announced once");
                assert_eq!(named[0].node().role(), Role::Switch);
                assert_eq!(named[0].node().toggled(), Some(Toggled::True));
            }
        }
    }

    #[test]
    fn a_stacked_control_that_names_itself_keeps_its_own_height() {
        use iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let height = |stacked: bool| {
            let row = field::<()>(
                "What it says",
                "",
                widget::Space::new().width(1).height(200).into(),
            )
            .label_in_control();
            let row = if stacked { row.stacked() } else { row };
            let mut card = group("", "", vec![row]).view("", "").unwrap();
            let mut tree = Tree::new(&card);
            card.as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
                )
                .size()
                .height
        };
        assert!(height(false) < 200.0, "a switch's row is one line tall");
        assert!(height(true) >= 200.0, "nothing of it is cut off");
    }

    #[test]
    fn combined_editor_switches_keep_familiar_search_terms() {
        let settings = editor_options(
            false,
            crate::settings::EditorWrap::default(),
            EditorSyntaxTheme::default(),
            |_| (),
            true,
            |_| (),
            |_| (),
            |_| (),
            |_| (),
        );
        for (index, queries) in [
            (0, ["auto-save", "auto_save", "Save files automatically"]),
            (1, ["auto-close", "auto_close", "Close brackets and quotes"]),
            (2, ["word wrap", "word_wrap", "Wrap long lines"]),
            (3, ["word wrap", "markdown", "Wrap Markdown and text"]),
        ] {
            for query in queries {
                assert!(settings[index].matches("Editor", query), "{query}");
            }
        }
    }

    /// Markdown and text wrap with every other file, so their own switch
    /// would do nothing then.
    #[test]
    fn prose_has_its_own_wrapping_only_while_other_files_have_none() {
        for lines in [false, true] {
            let offered = editor_options(
                false,
                crate::settings::EditorWrap { lines, prose: true },
                EditorSyntaxTheme::default(),
                |_| (),
                true,
                |_| (),
                |_| (),
                |_| (),
                |_| (),
            )
            .iter()
            .any(|setting| setting.matches("", "Wrap Markdown"));
            assert_eq!(offered, !lines);
        }
    }

    #[test]
    fn settings_search_preserves_label_and_group_title_line_boxes() {
        use iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for query in ["", "Font"] {
            let mut setting =
                field::<()>("Font", "", widget::Space::new().width(1).height(1).into()).view(query);
            let mut tree = Tree::new(&setting);
            let node = setting.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
            );
            assert_eq!(node.children()[0].size().height, design::LINE_BODY);

            let mut group = group(
                "Font",
                "",
                vec![field::<()>(
                    "Font",
                    "",
                    widget::Space::new().width(1).height(1).into(),
                )],
            )
            .view("Editor", query)
            .unwrap();
            let mut tree = Tree::new(&group);
            let node = group.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
            );
            assert_eq!(
                node.children()[0].children()[0].size().height,
                design::LINE_TITLE,
            );
        }
    }

    #[test]
    fn search_matches_remain_visible_when_the_title_is_already_bold() {
        for (label, query, matched) in [
            ("Editor > Font", "editor", "Editor"),
            ("Editor > naïve fonts", "NAÏVE", "naïve"),
        ] {
            let font = design::title_font();
            assert_eq!(font.weight, iced::font::Weight::Bold);
            let spans = highlighted_spans(label, query, font);
            assert_eq!(
                spans
                    .iter()
                    .map(|span| span.text.as_ref())
                    .collect::<String>(),
                label,
            );
            assert_eq!(
                spans
                    .iter()
                    .filter(|span| span.underline)
                    .map(|span| span.text.as_ref())
                    .collect::<String>(),
                matched,
            );
            assert!(
                spans.iter().any(|span| !span.underline),
                "context outside the match keeps its ordinary role",
            );
            assert!(spans.iter().all(|span| span.font == Some(font)));
            assert!(
                highlighted_spans(label, "", font)
                    .iter()
                    .all(|span| !span.underline),
            );
        }
    }

    #[test]
    fn search_indexes_keys_values_captions_and_current_shortcuts() {
        let cases = [
            (
                "Pane focus",
                "focus_follows_mouse hover",
                "focus_follows_mouse",
            ),
            ("Color theme", "dracula nord", "dracula"),
            ("Pane focus", "focus_follows_mouse hover", "hover"),
            (
                "New chat",
                "keyboard_shortcuts.new_native_thread Ctrl+T",
                "ctrl+t",
            ),
        ];
        for (label, keywords, query) in cases {
            let setting = field::<()>(label, "", widget::text("").into()).keywords(keywords);
            assert!(setting.matches("General > Workspace", query), "{query}");
        }
    }

    #[test]
    fn results_carry_category_and_group() {
        let font = group::<()>("Font", "", vec![]);
        assert_eq!(font.breadcrumb("Editor"), "Editor > Font");
        // A group named after its category is not named twice.
        let named_after = group::<()>("Editor", "", vec![]);
        assert_eq!(named_after.breadcrumb("Editor"), "Editor");
        let untitled = group::<()>("", "", vec![]);
        assert_eq!(untitled.breadcrumb("Editor"), "Editor");
    }

    #[test]
    fn a_groups_earlier_name_finds_its_settings() {
        let panes = || {
            let row = field::<()>("Panes kept ready", "", widget::text("").into());
            group("Hidden panes", "", vec![row]).keywords("performance")
        };
        assert!(panes().view("General", "performance").is_some());
        assert!(
            panes()
                .view("General", "general performance ready")
                .is_some()
        );
        assert!(panes().view("General", "accounts").is_none());
    }

    /// The control ends the name's line while the name keeps readable room,
    /// and moves beneath it otherwise.
    #[test]
    fn a_control_sits_beside_its_name_or_beneath_it_by_width() {
        use iced::advanced::{layout, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for (width, beside) in [(560.0, true), (300.0, false)] {
            let control = widget::Space::new().width(200).height(30).into();
            let mut setting = field::<()>(
                "Order worktrees by",
                "In the sidebar and the lists.",
                control,
            )
            .view("");
            let mut tree = Tree::new(&setting);
            let node = setting.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 600.0)),
            );
            let [name, control] = node.children()[0].children() else {
                panic!("a name and its control");
            };
            let (name, control) = (name.bounds(), control.bounds());
            assert_eq!(control.x + control.width, width, "at {width}");
            if beside {
                assert!(name.x + name.width <= control.x, "{name:?} {control:?}");
                assert!(
                    (name.center_y() - control.center_y()).abs() < 0.5,
                    "{name:?} {control:?}"
                );
            } else {
                assert!(name.y + name.height <= control.y, "{name:?} {control:?}");
            }
        }
    }

    #[test]
    fn search_reads_either_apostrophe() {
        assert!(matches("Free a hidden pane’s memory", "pane's"));
        assert!(matches("agents' commits", "agents’"));
    }

    #[test]
    fn search_matches_all_words_without_case_sensitivity() {
        assert!(matches("Terminal font family", "FONT terminal"));
        assert!(!matches("Terminal font family", "font syntax"));
    }
    #[test]
    fn search_combines_category_and_setting_terms() {
        let controls = editor_options(
            false,
            crate::settings::EditorWrap::default(),
            EditorSyntaxTheme::default(),
            |_| (),
            true,
            |_| (),
            |_| (),
            |_| (),
            |_| (),
        );
        assert!(
            group("Editing", "Files", controls)
                .view("Editor", "editor save")
                .is_some()
        );
        let controls = editor_options(
            false,
            crate::settings::EditorWrap::default(),
            EditorSyntaxTheme::default(),
            |_| (),
            true,
            |_| (),
            |_| (),
            |_| (),
            |_| (),
        );
        assert!(
            group("Editing", "Files", controls)
                .view("Editor", "editor terminal")
                .is_none()
        );
    }

    #[test]
    fn view_matching_keeps_breadcrumb_heading_when_category_matches_query() {
        use iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let make = || {
            let row = toggle("Wrap long lines", "", true, |_| ());
            let mut group = group("", "", vec![row]);
            let _ = group.untitled();
            group
        };
        // Without a query an untitled group renders only its card (1 child).
        let mut plain = make().view("Appearance", "").expect("plain group");
        let mut plain_tree = Tree::new(&plain);
        let plain_node = plain.as_widget_mut().layout(
            &mut plain_tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
        );
        assert_eq!(plain_node.children().len(), 1);

        // Under a category-name search, `view_matching(..., true)` preserves
        // the breadcrumb heading above the card (2 children) while keeping all rows.
        let mut matched = make()
            .view_matching("Appearance", "appearance", true)
            .expect("category match keeps group");
        let mut matched_tree = Tree::new(&matched);
        let matched_node = matched.as_widget_mut().layout(
            &mut matched_tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(600.0, 600.0)),
        );
        assert_eq!(matched_node.children().len(), 2);
    }
}
