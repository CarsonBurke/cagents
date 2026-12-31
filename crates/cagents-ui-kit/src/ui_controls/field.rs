//! Single-line text entry in the shell's own shape.
//!
//! COSMIC's inputs are tall, heavily bordered and, for search, fully rounded.
//! A field here is one dense row high with the same corner as the buttons
//! beside it and a hairline edge, so a form reads as one column of controls.

#[cfg(any(test, feature = "test-support"))]
pub use super::editable::padding_fade_geometry;
pub use super::editable::{InlineChip, TextEditor, TextInput};
use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Length},
    widget,
};

use super::{CheckState, Checkbox, Icon};
use crate::design::{self, space};

/// The line box of a field's text, which with [`INSET_Y`] makes the field one
/// dense row high.
const LINE_HEIGHT: f32 = 18.0;
pub const INSET_Y: f32 = (design::DENSE_ROW_HEIGHT - LINE_HEIGHT) / 2.0;

fn inset_y(line_height: f32) -> f32 {
    ((design::DENSE_ROW_HEIGHT - line_height) / 2.0).max(2.0)
}

/// A single-line text field.
///
/// Wraps COSMIC's input with editable accessibility semantics while retaining
/// its normal input behavior and the shell's field builder methods.
pub fn text<'a, Message: Clone + 'static>(
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
) -> TextInput<'a, Message> {
    let line = design::line_body();
    TextInput::new(placeholder, value)
        .size(design::text_body())
        .line_height(iced::widget::text::LineHeight::Absolute(line.into()))
        .padding([inset_y(line), space::S])
        .style(style())
}

/// A field that filters or finds: a [`text`] field led by the search glyph.
///
/// The glyph sits in the list grid's icon column and the text starts on its
/// label column, so a search field above a list lines up with the rows it
/// filters; see [`design::list`].
pub fn search<'a, Message: Clone + 'static>(
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
) -> TextInput<'a, Message> {
    let line = design::line_body();
    text(placeholder, value)
        .padding([inset_y(line), design::list::INSET])
        .leading_icon(super::icon_slot(
            widget::icon(Icon::Search.handle()).size(design::ROW_ICON_SIZE),
        ))
}

/// As tall as a [`compact_search`] field.
pub const COMPACT_HEIGHT: f32 = 24.0;

/// A [`search`] field drawn smaller, for a list that is mostly read rather than
/// searched, on the same columns.
pub fn compact_search<'a, Message: Clone + 'static>(
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
) -> TextInput<'a, Message> {
    // As tall as the control that empties it, so neither makes it grow.
    let line = design::line_description().max(LINE_HEIGHT);
    search(placeholder, value)
        .size(design::text_description())
        .line_height(iced::widget::text::LineHeight::Absolute(line.into()))
        .padding([
            ((COMPACT_HEIGHT - line) / 2.0).max(2.0),
            design::list::INSET,
        ])
}

/// The trailing control that empties a field, for `.trailing_icon(..)`.
///
/// COSMIC's own `on_clear` button is taller than a dense row and a field
/// grows to fit its trailing icon, so attaching it made a search field jump
/// in height on the first keystroke. This one fits inside the line box.
pub fn clear<'a, Message: Clone + 'a>(on_clear: Message) -> Element<'a, Message> {
    let control = widget::button::custom(
        widget::container(widget::icon(Icon::Clear.handle()).size(design::COMPACT_ICON_SIZE))
            .class(design::transparent())
            .center(Length::Fill),
    )
    .name("Clear")
    .class(super::control_style(false, None))
    .width(LINE_HEIGHT)
    .height(LINE_HEIGHT)
    .padding(0)
    .on_press(on_clear);
    crate::interaction::tooltip(control, "Clear")
}

/// `field`, holding `query`, with the [`clear`] control while it holds text,
/// and Escape in it doing what that control does.
///
/// The control sits inside the field, so Tab passes over it with the field:
/// Escape is its keyboard path, as in every filter that folds into a button.
/// With nothing to clear, or `on_clear` absent while the field stands down,
/// Escape is left to the field and the view around it.
pub fn clearable<'a, Message: Clone + 'static>(
    field: TextInput<'a, Message>,
    query: &str,
    on_clear: Option<Message>,
) -> Element<'a, Message> {
    clearable_with_keys(field, query, on_clear, |_| None)
}

/// A [`clearable`] field that also answers other keys with `on_key`, such as
/// a list it drives, before the field takes them.
pub fn clearable_with_keys<'a, Message: Clone + 'static>(
    field: TextInput<'a, Message>,
    query: &str,
    on_clear: Option<Message>,
    on_key: impl Fn(&iced::keyboard::Event) -> Option<Message> + 'a,
) -> Element<'a, Message> {
    let on_clear = on_clear.filter(|_| !query.is_empty());
    let field = match &on_clear {
        Some(message) => field.trailing_icon(clear(message.clone())),
        None => field,
    };
    // Always wrapped, so the first keystroke keeps the field's state and
    // focus rather than rebuilding it inside a new parent.
    crate::interaction::focused_key(field, move |event| match &on_clear {
        Some(message) if is_clear_escape(event) => Some(message.clone()),
        _ => on_key(event),
    })
}

fn is_clear_escape(event: &iced::keyboard::Event) -> bool {
    matches!(
        event,
        iced::keyboard::Event::KeyPressed {
            key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
            modifiers,
            repeat: false,
            ..
        } if modifiers.difference(iced::keyboard::Modifiers::CAPS_LOCK).is_empty()
    )
}

/// A choice among a few named options, in the shell's own shape.
pub fn select<'a, S, Message>(
    options: impl Into<Cow<'a, [S]>>,
    selected: Option<usize>,
    on_select: impl Fn(usize) -> Message + 'static,
) -> super::select::Select<'a, S, Message>
where
    S: AsRef<str> + Clone + 'static,
    [S]: ToOwned,
    Message: Clone + 'static,
{
    super::select::select(options, selected, on_select)
}

/// A yes/no choice. Add the label with `.label(..)`, or a `.name(..)` where
/// what it belongs to is plain to see and only assistive technology needs it.
pub fn checkbox<'a, Message>(state: impl Into<CheckState>) -> Checkbox<'a, Message> {
    Checkbox::new(state)
}

/// A setting that is on or off and takes effect at once: the one switch, at
/// one size, wherever it stands. Add the label with `.label(..)`.
pub fn toggle<'a, Message>(on: bool) -> widget::Toggler<'a, Message> {
    widget::toggler(on)
        .text_size(design::text_body())
        .spacing(space::M)
}

/// What a field is doing, which sets its edge and fill.
#[derive(Clone, Copy)]
enum Status {
    Active,
    Hovered,
    Focused,
    Error,
    Disabled,
}

/// How strongly a field is tinted with its surface's ink.
const WELL: f32 = 0.04;

/// The fill of a field that can be typed in.
pub(crate) fn well(theme: &cosmic::Theme) -> iced::Color {
    design::ink_tint(theme, WELL)
}

/// A field's look in `status`: a well in the surface with a hairline edge.
fn appearance(status: Status, theme: &cosmic::Theme) -> cosmic::widget::text_input::Appearance {
    let container = theme.current_container();
    let on: iced::Color = container.on.into();
    let cosmic = theme.cosmic();
    cosmic::widget::text_input::Appearance {
        // A field is a well in the surface rather than a raised control:
        // it holds the user's text, it is not pressed. Translucent, so it
        // shows on a card and in a dialog as on the pane.
        background: iced::Background::Color(match status {
            Status::Disabled => iced::Color::TRANSPARENT,
            _ => well(theme),
        }),
        border_radius: design::RADIUS_S.into(),
        border_offset: None,
        border_width: design::BORDER_WIDTH,
        border_color: match status {
            Status::Focused => design::field_edge_focused(theme),
            Status::Error => design::destructive_color(theme),
            Status::Hovered => design::field_edge_hovered(theme),
            Status::Active => design::field_edge(theme),
            Status::Disabled => design::field_edge_disabled(theme),
        },
        label_color: on,
        placeholder_color: design::field_placeholder_color(theme),
        icon_color: Some(design::muted_icon_color(theme)),
        text_color: Some(match status {
            Status::Disabled => design::disabled_color(theme),
            _ => design::field_text_color(theme),
        }),
        selected_text_color: cosmic.on_accent_color().into(),
        selected_fill: cosmic.accent_color().into(),
    }
}

fn style() -> cosmic::theme::TextInput {
    cosmic::theme::TextInput::Custom {
        active: Box::new(|theme| appearance(Status::Active, theme)),
        error: Box::new(|theme| appearance(Status::Error, theme)),
        hovered: Box::new(|theme| appearance(Status::Hovered, theme)),
        focused: Box::new(|theme| appearance(Status::Focused, theme)),
        disabled: Box::new(|theme| appearance(Status::Disabled, theme)),
    }
}

/// The look of a field that is the head of a surface of its own, such as the
/// search a popover opens on: the surface frames it, and its caret says that
/// it has the keyboard.
pub(super) fn frameless() -> cosmic::theme::TextInput {
    let look = |theme: &cosmic::Theme| cosmic::widget::text_input::Appearance {
        background: iced::Background::Color(iced::Color::TRANSPARENT),
        border_width: 0.0,
        border_color: iced::Color::TRANSPARENT,
        ..appearance(Status::Active, theme)
    };
    cosmic::theme::TextInput::Custom {
        active: Box::new(look),
        error: Box::new(look),
        hovered: Box::new(look),
        focused: Box::new(look),
        disabled: Box::new(look),
    }
}

/// A multiline field in the same shape as a single-line [`text`] field.
fn editor_style(
    theme: &cosmic::Theme,
    status: iced::widget::text_editor::Status,
) -> iced::widget::text_editor::Style {
    use iced::widget::text_editor::Status as Editor;
    let field = appearance(
        match status {
            Editor::Active => Status::Active,
            Editor::Hovered => Status::Hovered,
            Editor::Focused { .. } => Status::Focused,
            Editor::Disabled => Status::Disabled,
        },
        theme,
    );
    iced::widget::text_editor::Style {
        background: field.background,
        border: iced::Border {
            radius: field.border_radius,
            width: field.border_width,
            color: field.border_color,
        },
        placeholder: field.placeholder_color,
        value: field.text_color.unwrap_or(field.label_color),
        // As COSMIC's own editor selects.
        selection: theme.cosmic().accent.base.into(),
    }
}

/// A named multiline form field with the native editor's ordinary behavior,
/// in the shape of a single-line [`text`] field: a well with a hairline edge
/// and the same insets, rather than COSMIC's heavy border.
///
/// Text scrolled past either end of a fixed height runs on through the
/// vertical inset to the edge rather than being cut off at the inset, and
/// fades into the field across the inset and up to a line into the text, so
/// the edge line shows there is more at every scroll position (#3044). The
/// fade is into the editor's background as it looks on the pane; an editor on
/// a card or in a dialog says so with [`TextEditor::on_surface`].
pub fn editor<'a, Message: Clone + 'static>(
    name: impl Into<Cow<'a, str>>,
    content: &'a cosmic::iced::widget::text_editor::Content<cosmic::Renderer>,
) -> TextEditor<'a, Message> {
    TextEditor::new(name, content)
        .padding([INSET_Y, space::S])
        .style(editor_style)
        .fade_into_padding()
}

/// An [`editor`] that is a page's whole section rather than a field in one:
/// it stands on the page as a card of settings does, with the card's surface,
/// corners and insets, and shows its edge as any field does under the pointer
/// and the keyboard.
pub fn editor_card<'a, Message: Clone + 'static>(
    name: impl Into<Cow<'a, str>>,
    content: &'a cosmic::iced::widget::text_editor::Content<cosmic::Renderer>,
) -> TextEditor<'a, Message> {
    TextEditor::new(name, content)
        .padding([
            space::S + design::BORDER_WIDTH,
            space::M + design::BORDER_WIDTH,
        ])
        .style(|theme, status| {
            let mut style = editor_style(theme, status);
            style.background = iced::Background::Color(design::raised(theme));
            style.border.radius = design::RADIUS_M.into();
            if matches!(status, iced::widget::text_editor::Status::Active) {
                style.border.color = design::hairline(theme);
            }
            style
        })
        .fade_into_padding()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The handle tells on from off, so it stands out from its track whatever
    /// accent the desktop has, pale, dark or grey, and the lit track stands
    /// out from the pane.
    #[test]
    fn the_switch_shows_on_every_theme_and_accent() {
        use iced::widget::toggler::{Catalog, Status};

        let accents = [
            "a8b8ff", "f7e062", "ffffff", "808080", "000000", "10104a", "ff0000",
        ]
        .map(|hex| {
            hex.parse::<cosmic::cosmic_theme::palette::Srgb<u8>>()
                .unwrap()
        });
        let mut themes = design::every_theme();
        for (name, theme) in design::every_theme() {
            for accent in accents {
                let mut cosmic = theme.cosmic().clone();
                cosmic.accent.base = accent.into_format().into();
                themes.push((
                    format!("{name} with {accent:x}"),
                    cosmic::Theme::custom(std::sync::Arc::new(cosmic)),
                ));
            }
        }
        for (name, theme) in themes {
            let color = |background| match background {
                iced::Background::Color(color) => color,
                iced::Background::Gradient(_) => panic!("{name}: a plain track"),
            };
            for is_toggled in [false, true] {
                for status in [
                    Status::Active { is_toggled },
                    Status::Hovered { is_toggled },
                ] {
                    let style = theme.style(&(), status);
                    let shows = design::contrast(color(style.background), color(style.foreground));
                    assert!(shows >= 2.99, "{name}, {status:?}: {shows}");
                }
            }
            let lit = theme.style(&(), Status::Active { is_toggled: true });
            let lit = design::contrast(color(lit.background), design::base(&theme));
            assert!(lit >= 2.99, "{name}: the lit track is {lit} on its pane");
        }
    }

    /// Drawn small, it is still pressed from the top to the bottom of the 24
    /// px it has in its row, which is no taller for it.
    #[test]
    fn a_switch_is_small_and_keeps_its_rows_height() {
        use iced::advanced::{
            Layout, Shell, Widget, clipboard, layout::Limits, mouse::Cursor, widget::Tree,
        };
        use iced::{Point, Size, mouse};

        let mut switch: widget::Toggler<'_, bool> = toggle(false).on_toggle(|on| on);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&switch as &dyn Widget<bool, cosmic::Theme, cosmic::Renderer>);
        let node = switch.layout(
            &mut tree,
            &renderer,
            &Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
        );
        assert_eq!(node.size(), Size::new(30.0, 24.0));

        for y in [1.0, 23.0] {
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                switch.update(
                    &mut tree,
                    &iced::Event::Mouse(event),
                    Layout::new(&node),
                    Cursor::Available(Point::new(15.0, y)),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &iced::Rectangle::with_size(node.size()),
                );
            }
            assert_eq!(messages, [true], "pressed at {y}");
        }
    }

    /// What empties a search doesn't make its field grow as it appears.
    #[test]
    fn a_compact_search_keeps_its_height_once_something_is_typed() {
        use iced::advanced::{layout::Limits, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let height = |field: Element<'static, ()>| {
            let mut field = field;
            let mut tree = Tree::new(field.as_widget());
            let limits = Limits::new(iced::Size::ZERO, iced::Size::new(240.0, 100.0));
            let node = field.as_widget_mut().layout(&mut tree, &renderer, &limits);
            node.size().height
        };
        let empty = height(compact_search("Filter", "").on_input(|_| ()).into());
        let typed = compact_search("Filter", "paused")
            .on_input(|_| ())
            .trailing_icon(clear(()));
        assert_eq!(height(typed.into()), empty);
        assert_eq!(empty, COMPACT_HEIGHT);
        assert!(empty < height(search("Filter", "").on_input(|_| ()).into()));
    }

    /// A multiline form field is drawn in the field's shape and insets, and
    /// fades scrolled text into its own background unless a caller says
    /// otherwise (#3044).
    #[test]
    fn a_multiline_field_fades_into_its_own_padding_by_default() {
        let content = cosmic::iced::widget::text_editor::Content::with_text("notes");
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let (padding, fade, style) =
                editor::<()>("Notes", &content).padding_fade_for_test(&theme);
            assert_eq!(padding, iced::Padding::from([INSET_Y, space::S]));
            assert_eq!(fade, Some((f32::INFINITY, f32::INFINITY, true)));
            assert_eq!(
                style,
                editor_style(&theme, iced::widget::text_editor::Status::Active)
            );
            // A caller's own style and padding keep the fade into its own
            // background; a surface replaces it.
            let restyled = editor::<()>("Notes", &content)
                .padding(4)
                .style(|theme, status| {
                    let mut style = editor_style(theme, status);
                    style.border.width = 2.0;
                    style
                });
            let (padding, fade, style) = restyled.padding_fade_for_test(&theme);
            assert_eq!(padding, iced::Padding::new(4.0));
            assert_eq!(fade, Some((f32::INFINITY, f32::INFINITY, true)));
            assert_eq!(style.border.width, 2.0);
            let (_, fade, _) = editor::<()>("Notes", &content)
                .fade_into_surface(3.0, 2.0, |_| iced::Color::BLACK)
                .padding_fade_for_test(&theme);
            assert_eq!(fade, Some((3.0, 2.0, false)));
        }
    }

    /// A multiline field has a single-line field's hairline edge, corner and
    /// fill in every status. The fill is a plain color, which over its surface
    /// is what its scrolled text fades into, inside a band left between its
    /// inset and its edge (#3044).
    #[test]
    fn a_multiline_field_takes_the_single_line_shape_and_a_plain_fill_to_fade_into() {
        use iced::widget::text_editor::Status as Editor;
        const { assert!(INSET_Y - design::BORDER_WIDTH >= 3.0, "a band to fade in") };
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            for (editor, field) in [
                (Editor::Active, Status::Active),
                (Editor::Hovered, Status::Hovered),
                (Editor::Focused { is_hovered: false }, Status::Focused),
                (Editor::Focused { is_hovered: true }, Status::Focused),
                (Editor::Disabled, Status::Disabled),
            ] {
                let style = editor_style(&theme, editor);
                let single = appearance(field, &theme);
                assert_eq!(style.background, single.background);
                assert_eq!(style.border.color, single.border_color);
                assert_eq!(style.border.width, design::BORDER_WIDTH);
                assert_eq!(style.border.radius, design::RADIUS_S.into());
                assert!(
                    matches!(style.background, iced::Background::Color(_)),
                    "{:?}",
                    style.background
                );
            }
        }
    }

    #[test]
    fn a_search_field_stays_one_dense_row_high_with_its_clear_control() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        for query in ["", "query"] {
            let mut field = search::<()>("Search", query);
            if !query.is_empty() {
                field = field.trailing_icon(clear(()));
            }
            let mut element: Element<'_, ()> = field.into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(240.0, 200.0)),
            );
            assert_eq!(node.size().height, design::DENSE_ROW_HEIGHT, "{query:?}");
        }
    }

    /// A search field above a list puts its glyph's centre on the rows' icon
    /// column and its text on their label column. COSMIC's input sets its
    /// own 8px between the glyph and the text, which `list::GAP` matches; if
    /// a libcosmic update changes it, the placeholders above every list
    /// drift off their rows' labels, and this fails.
    #[test]
    fn a_search_field_starts_its_text_on_the_list_grid_label_column() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element: Element<'_, ()> = search::<()>("Search", "").into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(240.0, 200.0)),
        );
        // The input's children are the text, then the leading glyph's slot,
        // both measured from the field's edge.
        fn input(node: &layout::Node) -> Option<&layout::Node> {
            if node.children().len() >= 2 && node.children()[1].bounds().width == design::list::ICON
            {
                return Some(node);
            }
            node.children().iter().find_map(input)
        }
        let input = input(&node).expect("a text node and a glyph slot");
        let (text, glyph) = (input.children()[0].bounds(), input.children()[1].bounds());
        assert_eq!(
            glyph.center_x(),
            design::list::INSET + design::list::ICON / 2.0
        );
        assert_eq!(text.x, design::list::label_offset());
    }

    #[test]
    fn clearable_escape_clears_only_when_focused_and_non_empty_and_keeps_focus() {
        use cosmic::iced::advanced::{
            clipboard,
            widget::{Id, Operation, operation},
        };
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Rectangle, Size, keyboard, mouse};

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum Msg {
            Input,
            Clear,
            Step,
            Outer,
        }

        #[derive(Default)]
        struct Focused(Option<Id>);
        impl Operation for Focused {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0 = id.cloned();
                }
            }
        }

        let key_with =
            |named: keyboard::key::Named, modifiers: keyboard::Modifiers, repeat: bool| {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(named),
                    modified_key: keyboard::Key::Named(named),
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers,
                    text: None,
                    repeat,
                })
            };
        let escape = key_with(
            keyboard::key::Named::Escape,
            keyboard::Modifiers::empty(),
            false,
        );
        let down = key_with(
            keyboard::key::Named::ArrowDown,
            keyboard::Modifiers::empty(),
            false,
        );
        let id = Id::from("clearable.search");
        let build = |query: &'static str, enabled: bool| -> Element<'static, Msg> {
            let field = search("Search", query)
                .id(id.clone())
                .on_input(|_| Msg::Input)
                .width(Length::Fill);
            let element = clearable_with_keys(field, query, enabled.then_some(Msg::Clear), |ev| {
                matches!(
                    ev,
                    keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
                        ..
                    }
                )
                .then_some(Msg::Step)
            });
            crate::interaction::focused_unclaimed_key(element, |ev| {
                crate::ui_controls::is_escape(ev).then_some(Msg::Outer)
            })
        };
        let focused_id = |ui: &mut UserInterface<'_, Msg, cosmic::Theme, cosmic::Renderer>,
                          renderer: &cosmic::Renderer| {
            let mut probe = Focused::default();
            ui.operate(renderer, &mut probe);
            probe.0
        };

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = Size::new(280.0, 80.0);

        // Unfocused non-empty field does not steal Escape.
        {
            let mut ui =
                UserInterface::build(build("needle", true), size, Cache::new(), &mut renderer);
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty(), "{messages:?}");
            assert_eq!(statuses, [iced::event::Status::Ignored]);
        }

        // Focus persists across empty -> non-empty transition, ArrowDown still
        // reaches `on_key`, Escape clears and keeps focus, and a second Escape
        // on the now-empty field propagates to the surrounding wrapper.
        let mut cache = Cache::new();
        {
            let mut ui = UserInterface::build(build("", true), size, cache, &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            assert_eq!(focused_id(&mut ui, &renderer), Some(id.clone()));
            cache = ui.into_cache();
        }
        {
            let mut ui = UserInterface::build(build("needle", true), size, cache, &mut renderer);
            assert_eq!(
                focused_id(&mut ui, &renderer),
                Some(id.clone()),
                "typing keeps the field's state and focus"
            );
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&down),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, [Msg::Step]);
            assert_eq!(statuses, [iced::event::Status::Captured]);

            messages.clear();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, [Msg::Clear]);
            assert_eq!(statuses, [iced::event::Status::Captured]);
            assert_eq!(
                focused_id(&mut ui, &renderer),
                Some(id.clone()),
                "clearing by Escape keeps focus in the field"
            );
            cache = ui.into_cache();
        }
        {
            let mut ui = UserInterface::build(build("", true), size, cache, &mut renderer);
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                [Msg::Outer],
                "Escape in an empty field propagates to the surrounding view"
            );
            assert_eq!(statuses, [iced::event::Status::Captured]);
        }

        // Standing down (`on_clear: None`, e.g. under a modal) leaves Escape alone.
        {
            let mut ui =
                UserInterface::build(build("needle", false), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, [Msg::Outer]);
        }

        // Modified Escape does not clear, while Caps Lock alone does not block
        // plain Escape.
        for modifiers in [keyboard::Modifiers::SHIFT, keyboard::Modifiers::CTRL] {
            let event = key_with(keyboard::key::Named::Escape, modifiers, false);
            let mut ui =
                UserInterface::build(build("needle", true), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&event),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(
                messages,
                [Msg::Outer],
                "modifiers={modifiers:?} must not clear"
            );
        }

        // The press that clears never reaches the field, which takes the
        // repeats of a key it didn't see go down without answering them. So an
        // Escape held down clears once, and doesn't go on to the view around.
        for query in ["needle", ""] {
            let held = key_with(
                keyboard::key::Named::Escape,
                keyboard::Modifiers::empty(),
                true,
            );
            let mut ui =
                UserInterface::build(build(query, true), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            let mut messages = Vec::new();
            let (_, statuses) = ui.update(
                std::slice::from_ref(&held),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty(), "query={query:?}: {messages:?}");
            assert_eq!(statuses, [iced::event::Status::Captured]);
            assert_eq!(focused_id(&mut ui, &renderer), Some(id.clone()));
        }
        {
            let caps_escape = key_with(
                keyboard::key::Named::Escape,
                keyboard::Modifiers::CAPS_LOCK,
                false,
            );
            let mut ui =
                UserInterface::build(build("needle", true), size, Cache::new(), &mut renderer);
            ui.operate(
                &renderer,
                &mut operation::focusable::focus::<()>(id.clone()),
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                std::slice::from_ref(&caps_escape),
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert_eq!(messages, [Msg::Clear]);
            assert_eq!(focused_id(&mut ui, &renderer), Some(id));
        }
    }
}
