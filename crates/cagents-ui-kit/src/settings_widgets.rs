//! Shared settings rows and search metadata for the workbench and editor.
use crate::{
    design::{self, space},
    settings::EditorSyntaxTheme,
};
use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};
use std::borrow::Cow;

mod switch_row;

/// The narrowest a setting's name may become beside its control before the
/// control moves beneath it.
const LABEL_MIN_WIDTH: f32 = 140.0;

/// The height of a setting's line, whichever control ends it.
const ROW_LINE_HEIGHT: f32 = design::PRIMARY_CONTROL_SIZE;

pub struct Setting<'a, Message> {
    label: &'static str,
    detail: Cow<'a, str>,
    control: Element<'a, Message>,
    error: Option<&'a str>,
    label_in_control: bool,
    stacked: bool,
    switch: bool,
    keywords: String,
}

impl<'a, Message: Clone + 'a> Setting<'a, Message> {
    /// Keep the label searchable when the native control already displays it.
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

    /// Reports why the value last entered was not saved, directly under the
    /// control that holds it.
    pub fn error(mut self, error: Option<&'a str>) -> Self {
        self.error = error;
        self
    }

    /// Shows `line` in place of the control, for a setting that is changed
    /// somewhere else. Everything that finds the setting still does.
    pub fn set_elsewhere(mut self, line: String) -> Self {
        self.control = design::body(line)
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into();
        self.error = None;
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

    fn matches(&self, context: &str, query: &str) -> bool {
        matches(
            &format!("{context} {} {} {}", self.label, self.detail, self.keywords),
            query,
        )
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
            if !self.detail.is_empty() {
                children.push(gap(rhythm::LABEL_TO_DESCRIPTION));
                children.push(design::description(self.detail).into());
            }
        } else {
            let name: Element<'a, Message> = if query.trim().is_empty() {
                design::heading(self.label).into()
            } else {
                highlighted(
                    self.label.to_owned(),
                    query,
                    design::heading_font(),
                    design::TEXT_HEADING,
                    design::LINE_BODY,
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
            } else {
                children.push(
                    crate::ui_controls::labeled_controls(named, [self.control])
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
        }
        crate::interaction::focus_group(widget::column::with_children(children).width(Length::Fill))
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

pub fn field<'a, Message: Clone + 'a>(
    label: &'static str,
    detail: impl Into<Cow<'a, str>>,
    control: Element<'a, Message>,
) -> Setting<'a, Message> {
    Setting {
        label,
        detail: detail.into(),
        control,
        error: None,
        label_in_control: false,
        stacked: false,
        switch: false,
        keywords: label.to_lowercase().replace([' ', '-'], "_"),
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
    compact: bool,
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
        compact: false,
        untitled: false,
    }
}

impl<'a, Message: Clone + 'a> Group<'a, Message> {
    /// Sets the rows close together with no card around them, as a table.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Words that find every setting in the group, such as the name of a
    /// page or a group they used to be under.
    pub fn keywords(mut self, keywords: &'static str) -> Self {
        self.keywords = keywords;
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
        use design::rhythm;
        let breadcrumb = self.breadcrumb(category);
        let context = format!(
            "{category} {} {} {}",
            self.title, self.detail, self.keywords
        );
        let settings: Vec<_> = self
            .settings
            .into_iter()
            .filter(|setting| setting.matches(&context, query))
            .map(|setting| {
                // A lone line is as tall whether a switch or a button ends
                // it, so the rows of a card keep one rhythm.
                let line = !self.compact
                    && setting.label_in_control
                    && setting.detail.is_empty()
                    && setting.error.is_none();
                let row = setting.view(query);
                if line {
                    widget::container(row)
                        .center_y(Length::Fixed(ROW_LINE_HEIGHT))
                        .width(Length::Fill)
                        .into()
                } else {
                    row
                }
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
                design::TEXT_TITLE,
                design::LINE_TITLE,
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
        if self.compact {
            children.extend(settings);
        } else {
            children.push(card(settings));
        }
        Some(
            widget::column::with_children(children)
                .spacing(if self.compact { space::XS } else { space::S })
                .width(Length::Fill)
                .into(),
        )
    }
}

/// The settings of a group on one raised surface, parted by rules.
fn card<'a, Message: 'a>(settings: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let mut rows = Vec::with_capacity(settings.len() * 2);
    for setting in settings {
        if !rows.is_empty() {
            rows.push(design::horizontal_rule());
        }
        rows.push(
            widget::container(setting)
                .padding([space::S, space::M])
                .width(Length::Fill)
                .into(),
        );
    }
    widget::container(widget::column::with_children(rows).width(Length::Fill))
        .padding(design::BORDER_WIDTH)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(design::raised(theme).into()),
                border: iced::Border {
                    color: design::hairline(theme),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_M.into(),
                },
                ..Default::default()
            }
        }))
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
            design::LINE_BODY.into(),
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
    vec![
        toggle(
            "Save files automatically",
            "If a file also changed on disk, you choose which version to keep.",
            auto_save,
            on_save,
        )
        .keywords("Auto-save auto_save"),
        toggle(
            "Close brackets and quotes",
            "Typing an opening one adds the closing one after it.",
            auto_close,
            on_close,
        )
        .keywords("Auto-close auto_close pairs"),
        toggle(
            "Wrap long lines",
            "In editors and diffs.",
            wrap.lines,
            on_wrap,
        )
        .keywords("Word wrap word_wrap"),
        toggle(
            "Wrap Markdown and text",
            "Even when long lines aren’t wrapped in other files.",
            wrap.prose,
            on_wrap_prose,
        )
        .keywords("Word wrap word_wrap prose markdown"),
        choice(
            "Code colors",
            "In editors, diffs and chats. Match app follows the app’s theme.",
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
    ]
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
    fn a_switch_keeps_the_keyboard_while_the_window_is_away() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout, mouse,
            widget::{Id, Operation, Tree, operation::Focusable},
        };
        use iced::{Event, Rectangle, Size, keyboard, window};

        struct Focus;
        impl Operation for Focus {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
                state.focus();
            }
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = Size::new(400.0, 200.0);
        let mut setting = toggle("Show the status bar", "", false, |on| on).view("");
        let mut tree = Tree::new(&setting);
        let node = setting.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let layout = Layout::new(&node);
        setting
            .as_widget_mut()
            .operate(&mut tree, layout, &renderer, &mut Focus);
        let space = keyboard::Key::Character(" ".into());
        let mut messages = Vec::new();
        for event in [
            Event::Window(window::Event::Unfocused),
            Event::Window(window::Event::Focused),
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: space.clone(),
                modified_key: space,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some(" ".into()),
                repeat: false,
            }),
        ] {
            setting.as_widget_mut().update(
                &mut tree,
                &event,
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &Rectangle::with_size(size),
            );
        }
        assert_eq!(messages, [true]);
    }

    /// A finger's place is the window's however far the page is scrolled.
    #[test]
    fn a_tap_in_a_scrolled_page_reaches_the_control_under_it() {
        use iced::advanced::{
            Layout, Shell, clipboard, layout, mouse,
            widget::{Tree, operation::scrollable},
        };
        use iced::{Event, Point, Rectangle, Size, Vector, touch};
        use iced_accessibility::accesskit::Role;

        const SWITCHES: [&str; 8] = [
            "First", "Second", "Third", "Fourth", "Fifth", "Sixth", "Seventh", "Eighth",
        ];
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let window = Rectangle::with_size(Size::new(400.0, 200.0));
        // Every other one has a description, which is another widget.
        let described = |label: &str| {
            SWITCHES
                .iter()
                .skip(1)
                .step_by(2)
                .any(|name| *name == label)
        };
        let mut settings: Vec<_> = SWITCHES
            .into_iter()
            .map(|label| {
                let detail = if described(label) { "What it does" } else { "" };
                toggle(label, detail, false, move |_| label)
            })
            .collect();
        settings.push(choice(
            "Code colors",
            "",
            vec!["Match app", "Nord"],
            Some(0),
            |_| "chosen",
        ));
        let mut page: Element<'_, &'static str> = widget::scrollable(
            group("Editor", "", settings)
                .view("Editor", "")
                .expect("nothing is searched for"),
        )
        .id(content_id())
        .height(Length::Fill)
        .into();
        let mut tree = Tree::new(&page);
        let node = page.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, window.size()),
        );
        let layout = Layout::new(&node);
        page.as_widget_mut().operate(
            &mut tree,
            layout,
            &renderer,
            &mut scrollable::scroll_to(
                content_id(),
                scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(10_000.0),
                },
            ),
        );
        // Where each control is shown.
        let shown = page
            .as_widget()
            .a11y_nodes(layout, &tree, mouse::Cursor::Unavailable);
        let controls: Vec<_> = shown
            .root()
            .iter()
            .chain(shown.children())
            .map(|node| node.node())
            .filter(|node| matches!(node.role(), Role::Switch | Role::ComboBox))
            .filter_map(|node| {
                let bounds = node.bounds()?;
                let at = Point::new(
                    ((bounds.x0 + bounds.x1) / 2.0) as f32,
                    ((bounds.y0 + bounds.y1) / 2.0) as f32,
                );
                window
                    .contains(at)
                    .then(|| (node.role(), node.label().map(str::to_owned), at))
            })
            .collect();
        for with_description in [false, true] {
            assert!(
                controls.iter().any(|(role, label, _)| {
                    *role == Role::Switch
                        && label
                            .as_deref()
                            .is_some_and(|label| described(label) == with_description)
                }),
                "{controls:?}"
            );
        }
        assert!(controls.iter().any(|(role, ..)| *role == Role::ComboBox));
        for (role, label, position) in controls {
            let mut messages = Vec::new();
            let id = touch::Finger(1);
            for event in [
                touch::Event::FingerPressed { id, position },
                touch::Event::FingerLifted { id, position },
            ] {
                page.as_widget_mut().update(
                    &mut tree,
                    &Event::Touch(event),
                    layout,
                    mouse::Cursor::Available(position),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &window,
                );
            }
            let opened = page
                .as_widget_mut()
                .overlay(&mut tree, layout, &renderer, &window, Vector::ZERO)
                .is_some();
            assert_eq!(opened, role == Role::ComboBox, "{label:?}");
            let switched: Vec<_> = (role == Role::Switch)
                .then_some(label.as_deref())
                .flatten()
                .into_iter()
                .collect();
            assert_eq!(messages, switched);
        }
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
}
