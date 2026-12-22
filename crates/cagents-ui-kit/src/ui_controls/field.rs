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

/// A single-line text field.
///
/// Wraps COSMIC's input with editable accessibility semantics while retaining
/// its normal input behavior and the shell's field builder methods.
pub fn text<'a, Message: Clone + 'static>(
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
) -> TextInput<'a, Message> {
    TextInput::new(placeholder, value)
        .size(design::TEXT_BODY)
        .line_height(iced::widget::text::LineHeight::Absolute(LINE_HEIGHT.into()))
        .padding([INSET_Y, space::S])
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
    text(placeholder, value)
        .padding([INSET_Y, design::list::INSET])
        .leading_icon(super::icon_slot(
            widget::icon(Icon::Search.handle()).size(design::ROW_ICON_SIZE),
        ))
}

/// A [`search`] field within something `chip` names, such as one
/// conversation's work: the chip stands before the text and is no taller than
/// its line.
pub fn search_within<'a, Message: Clone + 'static>(
    placeholder: impl Into<Cow<'a, str>>,
    value: impl Into<Cow<'a, str>>,
    chip: impl Into<Element<'a, Message>>,
) -> TextInput<'a, Message> {
    search(placeholder, value).leading_controls(
        widget::row::with_children(vec![
            super::icon_slot(widget::icon(Icon::Search.handle()).size(design::ROW_ICON_SIZE)),
            widget::container(chip).height(LINE_HEIGHT).into(),
        ])
        .spacing(design::list::GAP)
        .align_y(cosmic::iced::Alignment::Center)
        .into(),
    )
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

/// A setting that is on or off and takes effect at once. Add the label with
/// `.label(..)`.
pub fn toggle<'a, Message>(on: bool) -> widget::Toggler<'a, Message> {
    widget::toggler(on)
        .size(design::STATUS_ICON_SIZE)
        .text_size(design::TEXT_BODY)
        .spacing(space::M)
}

/// A compact toggle for dense popover footers and inline rows (such as
/// `Fast mode`), sized proportionally to 12–13px labels instead of a heavy
/// settings-page switch.
pub fn compact_toggle<'a, Message>(on: bool) -> widget::Toggler<'a, Message> {
    widget::toggler(on)
        .size(design::ROW_ICON_SIZE)
        .text_size(design::TEXT_DESCRIPTION)
        .spacing(space::S)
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

/// A field's look in `status`: a well in the surface with a hairline edge.
fn appearance(status: Status, theme: &cosmic::Theme) -> cosmic::widget::text_input::Appearance {
    let container = theme.current_container();
    let surface: iced::Color = container.base.into();
    let on: iced::Color = container.on.into();
    let cosmic = theme.cosmic();
    cosmic::widget::text_input::Appearance {
        // A field is a well in the surface rather than a raised control:
        // it holds the user's text, it is not pressed.
        background: iced::Background::Color(match status {
            Status::Disabled => surface,
            _ => design::mix(surface, on, 0.04),
        }),
        border_radius: design::RADIUS_S.into(),
        border_offset: None,
        border_width: design::BORDER_WIDTH,
        border_color: match status {
            Status::Focused => design::accent_color(theme),
            Status::Error => design::destructive_color(theme),
            Status::Hovered => design::mix(surface, on, 0.24),
            Status::Active | Status::Disabled => design::hairline(theme),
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
/// the edge line shows there is more at every scroll position (#3044). A
/// caller that restyles the editor keeps the fade into its own background,
/// which must be opaque; a transparent editor on another surface names that
/// surface with [`TextEditor::fade_into_surface`].
pub fn editor<'a, Message: Clone + 'static>(
    name: impl Into<Cow<'a, str>>,
    content: &'a cosmic::iced::widget::text_editor::Content<cosmic::Renderer>,
) -> TextEditor<'a, Message> {
    TextEditor::new(name, content)
        .padding([INSET_Y, space::S])
        .style(editor_style)
        .fade_into_padding()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Controls before a field's text act like any others: a press reaches
    /// them and not the field, Tab stops on them first, and assistive
    /// technology finds them outside the field.
    #[test]
    fn controls_before_the_text_are_pressed_hovered_reached_and_announced() {
        use crate::ui_controls::accessibility_probe::{
            control_bounds, focusable_bounds, headless_renderer,
        };
        use iced::advanced::{Shell, clipboard, layout, widget::Tree};
        use iced::{Event, Point, Rectangle, Size, mouse};

        #[derive(Debug, Clone, PartialEq)]
        enum Said {
            Everything,
            Typed(String),
        }
        let field = || -> Element<'static, Said> {
            search_within(
                "Filter",
                "",
                widget::button::custom(widget::Space::new().width(20).height(10))
                    .name("Show everything")
                    .id(widget::Id::new("show-everything"))
                    .padding(0)
                    .on_press(Said::Everything),
            )
            .id(widget::Id::new("filter"))
            .on_input(Said::Typed)
            .into()
        };
        let controls = control_bounds(field(), 300.0);
        let [(first, cross), (second, whole)] = &controls[..] else {
            panic!("{controls:?}");
        };
        assert_eq!([first, second], ["Show everything", "Filter"]);
        assert!(whole.contains(cross.center()), "{controls:?}");
        let stops = focusable_bounds(field(), 300.0, &["show-everything", "filter"]);
        assert_eq!(stops["show-everything"], *cross);

        let mut element = field();
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let size = Size::new(300.0, 100.0);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let mut press = |at: Point| {
            let mut said = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    layout::Layout::new(&node),
                    mouse::Cursor::Available(at),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut said),
                    &Rectangle::with_size(size),
                );
            }
            said
        };
        assert_eq!(press(cross.center()), [Said::Everything]);
        assert!(press(Point::new(250.0, whole.center_y())).is_empty());

        let hover = |at: Point| {
            element.as_widget().mouse_interaction(
                &tree,
                layout::Layout::new(&node),
                mouse::Cursor::Available(at),
                &Rectangle::with_size(size),
                &renderer,
            )
        };
        assert_eq!(hover(cross.center()), mouse::Interaction::Pointer);
        // The magnifier before it, and the text after it.
        let magnifier = Point::new((whole.x + cross.x) / 2.0, whole.center_y());
        assert_ne!(hover(magnifier), mouse::Interaction::Pointer);
        assert_eq!(
            hover(Point::new(250.0, whole.center_y())),
            mouse::Interaction::Text
        );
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
    /// fill in every status, and an opaque fill, which is what its scrolled
    /// text fades into, inside a band left between its inset and its edge
    /// (#3044).
    #[test]
    fn a_multiline_field_takes_the_single_line_shape_and_an_opaque_fill_to_fade_into() {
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
                    matches!(style.background, iced::Background::Color(fill) if fill.a == 1.0),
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
}
