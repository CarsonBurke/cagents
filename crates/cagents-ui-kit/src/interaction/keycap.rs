//! Shortcuts drawn as key caps: one outlined cap per key, named as the
//! platform's keyboards print it.
//!
//! Every surface that shows a shortcut, from a tooltip to the Keyboard
//! settings page and the command palette, draws it here, so a chord reads the
//! same wherever it appears. A chord is read into its keys by the grammar
//! shortcuts are written in ([`ShownChord`]), not split as text, so `Control`
//! and `ctrl` read alike and macOS shows `⇧` `⌘` `P` where Linux shows
//! `Ctrl` `Shift` `P`.
//!
//! To a screen reader a chord is one phrase, `Control Shift P`, not a row of
//! caps to put together, and a hint is its keys and what they do.
//!
//! The caps take their colors from the ink they are given rather than naming
//! one, so a cap fades in with the tooltip that holds it and follows the
//! theme of whatever surface it sits on.

use std::borrow::Cow;

use cagents::settings::{
    ShortcutBinding, ShortcutKey, ShortcutPlatform, ShownChord, ShownKey,
    normalize_shortcut_character,
};
use cosmic::iced::advanced::Renderer as _;
use cosmic::iced::advanced::{
    Layout, Widget, layout, renderer,
    widget::{Operation, Tree},
};
use cosmic::iced::keyboard::{Key, key::Named};
use cosmic::iced::{Alignment, Color, Length, Point, Rectangle, Size, mouse};
use cosmic::widget::menu::{KeyBind, key_bind::Modifier};
use cosmic::{Element, Renderer, Theme, widget};

use crate::design::{self, space};
use crate::ui_controls::spoken;

/// A chord to show: the keys it was read into, or its text as written when
/// it is not one the shortcut grammar reads, such as a setting mistyped by
/// hand, which still has to be shown to be fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyChord<'a> {
    Parsed(ShownChord),
    Written(Cow<'a, str>),
}

impl<'a> KeyChord<'a> {
    pub fn new(raw: impl Into<Cow<'a, str>>) -> Self {
        let raw = raw.into();
        match ShownChord::parse(&raw) {
            Some(chord) => Self::Parsed(chord),
            None => Self::Written(raw),
        }
    }

    /// Each key cap's text, as this build's platform prints it.
    pub fn keys(&self) -> Vec<&str> {
        match self {
            Self::Parsed(chord) => chord.keys(ShortcutPlatform::CURRENT),
            Self::Written(raw) => vec![raw.as_ref()],
        }
    }

    /// The chord as one line of text, as a menu prints it.
    pub fn label(&self) -> Cow<'_, str> {
        match self {
            Self::Parsed(chord) => Cow::Owned(chord.label(ShortcutPlatform::CURRENT)),
            Self::Written(raw) => Cow::Borrowed(raw),
        }
    }

    /// The chord in words, as a screen reader says it: `Control Shift P`.
    pub fn spoken(&self) -> Cow<'_, str> {
        match self {
            Self::Parsed(chord) => Cow::Owned(chord.spoken(ShortcutPlatform::CURRENT)),
            Self::Written(raw) => Cow::Borrowed(raw),
        }
    }

    pub fn into_owned(self) -> KeyChord<'static> {
        match self {
            Self::Parsed(chord) => KeyChord::Parsed(chord),
            Self::Written(raw) => KeyChord::Written(Cow::Owned(raw.into_owned())),
        }
    }
}

impl<'a> From<&'a str> for KeyChord<'a> {
    fn from(raw: &'a str) -> Self {
        Self::new(raw)
    }
}

impl<'a> From<&'a String> for KeyChord<'a> {
    fn from(raw: &'a String) -> Self {
        Self::new(raw.as_str())
    }
}

impl From<String> for KeyChord<'_> {
    fn from(raw: String) -> Self {
        Self::new(raw)
    }
}

impl<'a> From<Cow<'a, str>> for KeyChord<'a> {
    fn from(raw: Cow<'a, str>) -> Self {
        Self::new(raw)
    }
}

impl From<ShownChord> for KeyChord<'_> {
    fn from(chord: ShownChord) -> Self {
        Self::Parsed(chord)
    }
}

impl From<ShortcutBinding> for KeyChord<'_> {
    fn from(binding: ShortcutBinding) -> Self {
        Self::Parsed(binding.into())
    }
}

/// The one of these texts this build's platform shows, for a test of text
/// with a chord in it: `linux` spells the chord as Linux prints it, and
/// `macos` as macOS does.
#[cfg(any(test, feature = "test-support"))]
pub fn printed_here(linux: &'static str, macos: &'static str) -> &'static str {
    match ShortcutPlatform::CURRENT {
        ShortcutPlatform::Linux => linux,
        ShortcutPlatform::MacOs => macos,
    }
}

/// The chord a native menu prints beside an item, the inverse of
/// [`menu_keybind`](crate::workspace_widget::menu_keybind) and of the menus'
/// own fixed chords. One no shortcut can hold stays as the menu prints it.
impl From<&KeyBind> for KeyChord<'static> {
    fn from(bind: &KeyBind) -> Self {
        let key = match &bind.key {
            Key::Character(text) if text.as_str() == " " => {
                Some(ShownKey::Bound(ShortcutKey::Space))
            }
            Key::Character(text) => {
                let mut characters = text.chars();
                match (characters.next(), characters.next()) {
                    (Some(character), None) => normalize_shortcut_character(character)
                        .map(|character| ShownKey::Bound(ShortcutKey::Character(character))),
                    _ => None,
                }
            }
            Key::Named(named) => named_key(*named),
            Key::Unidentified => None,
        };
        let held = |modifier| bind.modifiers.contains(&modifier);
        match key {
            Some(key) => Self::Parsed(ShownChord {
                control: held(Modifier::Ctrl),
                alt: held(Modifier::Alt),
                shift: held(Modifier::Shift),
                logo: held(Modifier::Super),
                key,
            }),
            None => Self::Written(Cow::Owned(bind.to_string())),
        }
    }
}

fn named_key(named: Named) -> Option<ShownKey> {
    let bound = match named {
        Named::Enter => return Some(ShownKey::Enter),
        Named::Escape => return Some(ShownKey::Escape),
        Named::Backspace => return Some(ShownKey::Backspace),
        Named::Delete => return Some(ShownKey::Delete),
        Named::ArrowLeft => ShortcutKey::ArrowLeft,
        Named::ArrowRight => ShortcutKey::ArrowRight,
        Named::ArrowUp => ShortcutKey::ArrowUp,
        Named::ArrowDown => ShortcutKey::ArrowDown,
        Named::Tab => ShortcutKey::Tab,
        Named::PageUp => ShortcutKey::PageUp,
        Named::PageDown => ShortcutKey::PageDown,
        Named::F1 => ShortcutKey::Function(1),
        Named::F2 => ShortcutKey::Function(2),
        Named::F3 => ShortcutKey::Function(3),
        Named::F4 => ShortcutKey::Function(4),
        Named::F5 => ShortcutKey::Function(5),
        Named::F6 => ShortcutKey::Function(6),
        Named::F7 => ShortcutKey::Function(7),
        Named::F8 => ShortcutKey::Function(8),
        Named::F9 => ShortcutKey::Function(9),
        Named::F10 => ShortcutKey::Function(10),
        Named::F11 => ShortcutKey::Function(11),
        Named::F12 => ShortcutKey::Function(12),
        _ => return None,
    };
    Some(ShownKey::Bound(bound))
}
impl std::fmt::Display for KeyChord<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.label())
    }
}

/// The share of the given ink a cap's key is drawn in: close to the app's
/// faint text, so the caps recede behind the label they sit beside.
const KEY_INK: f32 = 0.64;
/// The share of the given ink a cap's outline is drawn in.
const OUTLINE_INK: f32 = 0.28;
/// The share of the given ink a cap is filled with.
const FILL_INK: f32 = 0.06;
/// The share of the given ink the `/` between alternative chords is drawn in:
/// quieter than a key's label so it divides chords without competing with them.
const SEPARATOR_INK: f32 = 0.42;
/// A cap's inset either side of its key.
const CAP_PADDING: f32 = space::XS + 1.0;
/// The narrowest a cap is: a little wider than it is tall, so a cap holding
/// one letter is not a sliver beside `Ctrl` and a row of them reads as keys.
pub fn min_cap_width() -> f32 {
    design::line_caption() + space::XS
}
/// Between the caps of one chord.
pub const CAP_GAP: f32 = space::XXS;
/// Between chords shown side by side, such as the several bound to one
/// action: wider than the gap inside a chord, so they read as alternatives.
pub const CHORD_GAP: f32 = space::S;
/// Between a chord and the `/` that divides it from an alternative.
const SEPARATOR_GAP: f32 = space::XS + 2.0;

/// `chord` as a row of key caps, which a screen reader reads as one phrase.
pub fn key_caps<'a, Message: 'a>(chord: &KeyChord<'_>) -> Element<'a, Message> {
    let caps = widget::row::with_children(
        chord
            .keys()
            .into_iter()
            .map(|key| cap::<Message>(key.to_owned()))
            .collect::<Vec<_>>(),
    )
    .spacing(CAP_GAP)
    .align_y(Alignment::Center);
    spoken(caps, chord.spoken().into_owned())
}

/// `chords` in words, as alternatives: `Up Arrow or Down Arrow`.
pub fn spoken_chords<'c>(chords: impl IntoIterator<Item = KeyChord<'c>>) -> String {
    chords
        .into_iter()
        .map(|chord| chord.spoken().into_owned())
        .collect::<Vec<_>>()
        .join(" or ")
}

/// Several chords, such as every one bound to an action, as rows of key caps
/// divided by a quiet `/`, wrapping a whole chord together with its leading
/// divider where they run out of room.
pub fn chords_caps<'a, 'c, Message: 'a>(
    chords: impl IntoIterator<Item = KeyChord<'c>>,
) -> Element<'a, Message> {
    let items = chords
        .into_iter()
        .enumerate()
        .map(|(index, chord)| {
            let caps = key_caps(&chord);
            if index == 0 {
                caps
            } else {
                // Attach the divider to the following chord so wrapping never
                // leaves an orphaned `/` at the end of a line.
                widget::row::with_children(vec![chord_separator::<Message>(), caps])
                    .spacing(SEPARATOR_GAP)
                    .align_y(Alignment::Center)
                    .into()
            }
        })
        .collect::<Vec<_>>();
    cosmic::iced::widget::Row::with_children(items)
        .spacing(SEPARATOR_GAP)
        .align_y(Alignment::Center)
        .wrap()
        .vertical_spacing(space::XS)
        .into()
}

/// A line of keyboard hints, such as a list's footer: each the keys that act
/// and, after them, what they do, as `↑` `↓` choose, `Enter` run. A screen
/// reader reads each as one phrase, `Enter: run`.
pub fn key_hints<'a, 'c, Message: 'a>(
    hints: impl IntoIterator<Item = (&'c [&'c str], &'a str)>,
) -> Element<'a, Message> {
    cosmic::iced::widget::Row::with_children(
        hints
            .into_iter()
            .map(|(chords, action)| {
                let mut hint: Vec<Element<'a, Message>> = chords
                    .iter()
                    .map(|chord| key_caps(&KeyChord::new(*chord)))
                    .collect();
                hint.push(design::caption(action).into());
                let keys = spoken_chords(chords.iter().map(|chord| KeyChord::new(*chord)));
                spoken(
                    widget::row::with_children(hint)
                        .spacing(space::XS)
                        .align_y(Alignment::Center),
                    format!("{keys}: {action}"),
                )
            })
            .collect::<Vec<_>>(),
    )
    .spacing(space::M)
    .align_y(Alignment::Center)
    .wrap()
    .vertical_spacing(space::XS)
    .into()
}

/// About the most room the caps of `chord` take in [`key_hints`], with the gap
/// after them.
fn caps_width(chord: &str) -> f32 {
    KeyChord::new(chord)
        .keys()
        .into_iter()
        .map(|key| {
            (design::caption_width_bound(key) + 2.0 * CAP_PADDING).max(min_cap_width()) + CAP_GAP
        })
        .sum::<f32>()
        + space::XS
}

/// About the most width [`key_hints`] takes on one line, for a layout that
/// leaves them out where they wouldn't fit.
pub fn key_hints_width(hints: &[(&str, &str)]) -> f32 {
    let gaps = hints.len().saturating_sub(1) as f32 * space::M;
    hints
        .iter()
        .map(|(chord, action)| caps_width(chord) + design::caption_width_bound(action))
        .sum::<f32>()
        + gaps
}

/// About the most room [`key_hints`] takes in `width` for `hints`, each one
/// chord and what it does, for a layout that must keep it before it is drawn:
/// hints that don't fit beside each other are set beneath each other, and one
/// that doesn't fit at all wraps.
pub fn key_hints_height(hints: &[(&str, &str)], width: f32) -> f32 {
    let mut height = 0.0;
    let mut room = 0.0;
    for (chord, action) in hints {
        let caps = caps_width(chord);
        let action = design::caption_width_bound(action);
        if height > 0.0 && space::M + caps + action <= room {
            room -= space::M + caps + action;
            continue;
        }
        if height > 0.0 {
            height += space::XS;
        }
        let lines = (action / (width - caps).max(min_cap_width()))
            .ceil()
            .max(1.0);
        height += lines * design::line_caption();
        // Words that wrap leave no room beside them.
        room = if lines > 1.0 {
            0.0
        } else {
            width - caps - action
        };
    }
    height
}

fn cap<'a, Message: 'a>(key: String) -> Element<'a, Message> {
    Element::new(Cap {
        key: widget::text::caption(key)
            .size(design::text_caption())
            .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
                design::line_caption().into(),
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    })
}

/// One key cap: its key centered in an outline at least [`min_cap_width`]
/// wide.
struct Cap<'a, Message> {
    key: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for Cap<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.key)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.key));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let key = self.key.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(Size::ZERO, limits.max()),
        );
        let inner = key.size();
        let size = limits.resolve(
            Length::Shrink,
            Length::Shrink,
            Size::new(
                (inner.width + 2.0 * CAP_PADDING).max(min_cap_width()),
                inner.height,
            ),
        );
        let key = key.move_to(Point::new(((size.width - inner.width) / 2.0).max(0.0), 0.0));
        layout::Node::with_children(size, vec![key])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let Some(key) = layout.children().next() else {
            return;
        };
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.key.as_widget_mut().operate(
                &mut tree.children[0],
                key.with_virtual_offset(layout.virtual_offset()),
                renderer,
                operation,
            );
        });
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let given = style.text_color;
        renderer.fill_quad(
            renderer::Quad {
                bounds: layout.bounds(),
                border: cosmic::iced::Border {
                    color: scaled(given, OUTLINE_INK),
                    width: design::BORDER_WIDTH,
                    radius: design::RADIUS_XS.into(),
                },
                ..Default::default()
            },
            scaled(given, FILL_INK),
        );
        let Some(key) = layout.children().next() else {
            return;
        };
        let mut style = *style;
        style.text_color = scaled(given, KEY_INK);
        self.key.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            &style,
            key.with_virtual_offset(layout.virtual_offset()),
            cursor,
            viewport,
        );
    }
}

fn chord_separator<'a, Message: 'a>() -> Element<'a, Message> {
    Element::new(ChordSeparator {
        slash: widget::text::caption("/")
            .size(design::text_caption())
            .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
                design::line_caption().into(),
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    })
}

/// Quiet `/` dividing alternative chords: matches cap height and inherits the
/// surface's ink at [`SEPARATOR_INK`], leaving default empty `a11y_nodes` so
/// screen readers hear only the chords themselves.
struct ChordSeparator<'a, Message> {
    slash: Element<'a, Message>,
}

impl<Message> Widget<Message, Theme, Renderer> for ChordSeparator<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.slash)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_mut(&mut self.slash));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let slash = self.slash.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(Size::ZERO, limits.max()),
        );
        let inner = slash.size();
        let size = limits.resolve(
            Length::Shrink,
            Length::Shrink,
            Size::new(inner.width, inner.height.max(design::line_caption())),
        );
        let slash = slash.move_to(Point::new(
            0.0,
            ((size.height - inner.height) / 2.0).max(0.0),
        ));
        layout::Node::with_children(size, vec![slash])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let Some(slash) = layout.children().next() else {
            return;
        };
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            self.slash.as_widget_mut().operate(
                &mut tree.children[0],
                slash.with_virtual_offset(layout.virtual_offset()),
                renderer,
                operation,
            );
        });
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(slash) = layout.children().next() else {
            return;
        };
        let mut style = *style;
        style.text_color = scaled(style.text_color, SEPARATOR_INK);
        self.slash.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            &style,
            slash.with_virtual_offset(layout.virtual_offset()),
            cursor,
            viewport,
        );
    }
}

pub(super) fn scaled(color: Color, share: f32) -> Color {
    Color {
        a: color.a * share,
        ..color
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout_of(chord: &str) -> layout::Node {
        let renderer = crate::workspace_widget::forwarding_test::renderer();
        let mut element: Element<'_, ()> = key_caps(&KeyChord::new(chord));
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
        )
    }

    #[test]
    fn a_chord_is_read_into_keys_and_shown_as_written_when_it_cannot_be() {
        let linux = cfg!(not(target_os = "macos"));
        let keys = |raw: &str| KeyChord::new(raw).keys().join(" ");
        if linux {
            assert_eq!(keys("control+shift+t"), "Ctrl Shift T");
            assert_eq!(KeyChord::new("Alt+i").label(), "Alt+I");
            assert_eq!(keys("Escape"), "Esc");
        } else {
            assert_eq!(keys("cmd+shift+t"), "⇧ ⌘ T");
            assert_eq!(KeyChord::new("Cmd+I").label(), "⌘I");
        }
        assert_eq!(keys("Hyper+X"), "Hyper+X");
        assert_eq!(KeyChord::new("Hyper+X").spoken(), "Hyper+X");
    }

    fn heard(mut element: Element<'_, ()>) -> Vec<String> {
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(600.0, 100.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        assert!(nodes.children().is_empty(), "{nodes:?}");
        nodes
            .root()
            .iter()
            .map(|node| node.node().label().unwrap_or_default().to_owned())
            .collect()
    }

    fn measure_chords(chords: &[&str], max_width: f32) -> (layout::Node, Vec<(String, Rectangle)>) {
        #[derive(Default)]
        struct TextRuns(Vec<(String, Rectangle)>);

        impl Operation for TextRuns {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }

            fn text(&mut self, _id: Option<&widget::Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.to_owned(), bounds));
            }
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element: Element<'_, ()> = chords_caps(chords.iter().copied().map(KeyChord::new));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(max_width, 200.0)),
        );
        let mut runs = TextRuns::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut runs);
        (node, runs.0)
    }

    /// A reader is given one phrase for a chord, and one for a hint's keys
    /// with what they do, in the order they are drawn.
    #[test]
    fn a_reader_hears_chords_and_hints_as_phrases() {
        assert_eq!(heard(key_caps(&KeyChord::new("Shift+F8"))), ["Shift F8"]);
        assert_eq!(
            heard(chords_caps(["Shift+Tab", "F6"].map(KeyChord::new))),
            ["Shift Tab", "F6"]
        );
        assert_eq!(
            heard(key_hints([
                (&["Up", "Down"][..], "choose"),
                (&["Escape"][..], "close"),
            ])),
            ["Up Arrow or Down Arrow: choose", "Escape: close"]
        );
    }

    /// A single chord draws no divider; multiple chords draw `n - 1` `/`
    /// dividers, stay wider than a bare `CHORD_GAP` concatenation, and carry
    /// each divider onto the next line with the chord it introduces when
    /// wrapping.
    #[test]
    fn alternative_chords_are_divided_without_orphaning_the_separator() {
        let separator_count =
            |runs: &[(String, Rectangle)]| runs.iter().filter(|(text, _)| text == "/").count();

        let (first_node, first_runs) = measure_chords(&["Ctrl+T"], 600.0);
        assert_eq!(separator_count(&first_runs), 0, "{first_runs:?}");

        let (second_node, second_runs) = measure_chords(&["Ctrl+Shift+N"], 600.0);
        assert_eq!(separator_count(&second_runs), 0, "{second_runs:?}");

        let (pair_node, pair_runs) = measure_chords(&["Ctrl+T", "Ctrl+Shift+N"], 600.0);
        assert_eq!(separator_count(&pair_runs), 1, "{pair_runs:?}");
        let single_gap_width = first_node.size().width + CHORD_GAP + second_node.size().width;
        assert!(
            pair_node.size().width > single_gap_width,
            "divided pair ({}) should be wider than single-gap concatenation ({single_gap_width})",
            pair_node.size().width
        );
        let sep_index = pair_runs
            .iter()
            .position(|(text, _)| text == "/")
            .expect("separator present");
        let prev_key = pair_runs[sep_index - 1].1;
        let sep = pair_runs[sep_index].1;
        let next_key = pair_runs[sep_index + 1].1;
        assert!(prev_key.x + prev_key.width < sep.x, "{pair_runs:?}");
        assert!(sep.x + sep.width < next_key.x, "{pair_runs:?}");

        let (third_node, _) = measure_chords(&["F6"], 600.0);
        let (triple_node, triple_runs) = measure_chords(&["Ctrl+T", "Ctrl+Shift+N", "F6"], 600.0);
        assert_eq!(separator_count(&triple_runs), 2, "{triple_runs:?}");
        let triple_single_gap = first_node.size().width
            + second_node.size().width
            + third_node.size().width
            + 2.0 * CHORD_GAP;
        assert!(
            triple_node.size().width > triple_single_gap,
            "divided triple ({}) should be wider than single-gap concatenation ({triple_single_gap})",
            triple_node.size().width
        );

        // Wrapping forces the second chord onto the next line together with
        // its leading `/`, never leaving `/` orphaned on the first line.
        let (_, wrapped_runs) =
            measure_chords(&["Ctrl+T", "Ctrl+Shift+N"], pair_node.size().width - 1.0);
        let wrapped_sep_index = wrapped_runs
            .iter()
            .position(|(text, _)| text == "/")
            .expect("separator present when wrapped");
        let line1_key = wrapped_runs[0].1;
        let wrapped_sep = wrapped_runs[wrapped_sep_index].1;
        let line2_key = wrapped_runs[wrapped_sep_index + 1].1;
        assert!(wrapped_sep.y > line1_key.y, "{wrapped_runs:?}");
        assert!(
            (wrapped_sep.y - line2_key.y).abs() < 1.0,
            "{wrapped_runs:?}"
        );
        assert!(
            wrapped_sep.x + wrapped_sep.width < line2_key.x,
            "{wrapped_runs:?}"
        );
    }

    /// The `/` between alternative chords adds no accessibility node, so a
    /// screen reader hears only the chords themselves.
    #[test]
    fn alternative_chord_separators_stay_silent_for_screen_readers() {
        let two = heard(chords_caps(["Shift+Tab", "F6"].map(KeyChord::new)));
        assert_eq!(two, ["Shift Tab", "F6"]);
        assert!(two.iter().all(|phrase| !phrase.contains('/')));

        let three = heard(chords_caps(
            ["Ctrl+T", "Ctrl+Shift+N", "F6"].map(KeyChord::new),
        ));
        assert_eq!(three, ["Control T", "Control Shift N", "F6"]);
        assert!(three.iter().all(|phrase| !phrase.contains('/')));
    }

    /// A menu's hint is the shortcut it was made from, and one no shortcut
    /// can hold is as the menu prints it.
    #[test]
    fn a_menu_hint_reads_as_its_shortcut() {
        for raw in [
            "Ctrl+Shift+P",
            "Alt+Down",
            "Ctrl+Comma",
            "Shift+F12",
            "Ctrl+Space",
            "Alt+PageUp",
        ] {
            let bind = crate::workspace_widget::menu_keybind(raw).unwrap();
            assert_eq!(KeyChord::from(&bind), KeyChord::new(raw), "{raw}");
        }
        let bind = |key| KeyBind {
            modifiers: vec![Modifier::Shift],
            key,
        };
        assert_eq!(
            KeyChord::from(&bind(Key::Named(Named::Enter))),
            KeyChord::new("Shift+Enter")
        );
        let home = bind(Key::Named(Named::Home));
        assert_eq!(KeyChord::from(&home).spoken(), home.to_string());
    }

    /// A one-letter cap is as wide as the narrowest cap, not its letter, and
    /// every cap sits on one line.
    #[test]
    fn single_letter_caps_keep_a_minimum_width() {
        let node = layout_of("Alt+I");
        let caps: Vec<Rectangle> = node.children().iter().map(|cap| cap.bounds()).collect();
        assert_eq!(caps.len(), 2);
        assert!(caps[1].width >= min_cap_width(), "{caps:?}");
        assert!(caps[0].width > caps[1].width || caps[0].width >= min_cap_width());
        assert_eq!(caps[0].y, caps[1].y);
        // The letter is centered in its cap.
        let letter = node.children()[1].children()[0].bounds();
        let cap = caps[1];
        let left = letter.x;
        let right = cap.width - (letter.x + letter.width);
        assert!((left - right).abs() < 1.0, "{letter:?} in {cap:?}");
    }

    /// Room kept for hints holds them however narrow it is.
    #[test]
    fn hints_fit_the_room_kept_for_them() {
        let renderer = crate::workspace_widget::forwarding_test::renderer();
        let hints = [("Enter", "Allow once"), ("Escape", "close the note")];
        for width in [120.0, 180.0, 260.0, 600.0] {
            let mut element: Element<'_, ()> =
                key_hints([(&["Enter"][..], hints[0].1), (&["Escape"][..], hints[1].1)]);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, 400.0)),
            );
            let kept = key_hints_height(&hints, width);
            assert!(node.size().height <= kept, "{width}: {node:?} in {kept}");
        }
        assert_eq!(key_hints_height(&hints, 600.0), design::LINE_CAPTION);
    }
}
