//! The shell's labelled buttons.
//!
//! A command with a name is a compact, squared control at the shell's own
//! type size, in one of four weights. Stock COSMIC buttons are tall pills at
//! the desktop's body size; beside the workbench's 13px rows they read as a
//! second application, and every dialog that mixed the two had no single
//! control height to align to.

use std::borrow::Cow;

use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use crate::{
    design::{self, space},
    interaction::DisabledReason,
};

/// How much of the surface's attention a button asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Weight {
    /// The one action a surface exists to offer.
    Primary,
    /// An ordinary command.
    Secondary,
    /// The action that discards or deletes.
    Destructive,
    /// A command that should stay out of the way until it is wanted.
    Quiet,
    /// A command on a raised surface, such as the composer's, lifted off it
    /// by [`design::soft_lift`] without an edge.
    Soft,
    /// Part of a surface that shows the pointer over all of it.
    Bare,
}

/// Which half of a split button a button is: the command itself, or the
/// chevron joined to it that shows other ways to do it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Half {
    Command,
    /// Whether what it shows is open, which it stays pressed for.
    Others {
        open: bool,
    },
}

pub struct Button<'a, Message> {
    /// Every label the button can show, the one it was made with first. It
    /// keeps the room of the widest, whichever it shows.
    labels: Vec<Cow<'a, str>>,
    /// The index in `labels` of the one it shows.
    shown: usize,
    weight: Weight,
    compact: bool,
    outdent: bool,
    name: Option<Cow<'a, str>>,
    description: Option<Cow<'a, str>>,
    /// What the tooltip says, and the description announces, while the
    /// button can't be pressed.
    disabled_reason: Option<Cow<'a, str>>,
    icon: Option<widget::icon::Handle>,
    count: Option<String>,
    on_press: Option<Message>,
    focus_stop: bool,
    width: Length,
    id: Option<widget::Id>,
    /// The most characters of its label it shows, fading out the last of
    /// them where there are more.
    limit: Option<usize>,
    /// The most lines its label takes; see [`Button::lines`].
    lines: usize,
    half: Option<Half>,
}

/// The two halves of a split button, from [`Button::with_others`], as one
/// control. They part from what is around them together.
pub fn split<'a, Message: 'a>(
    command: impl Into<Element<'a, Message>>,
    others: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    widget::row::with_children(vec![command.into(), others.into()])
        .spacing(design::BORDER_WIDTH)
        .align_y(Alignment::Center)
        .into()
}

/// The one action a surface exists to offer. At most one per surface.
pub fn primary<'a, Message>(label: impl Into<Cow<'a, str>>) -> Button<'a, Message> {
    Button::new(label, Weight::Primary)
}

/// An ordinary command.
pub fn secondary<'a, Message>(label: impl Into<Cow<'a, str>>) -> Button<'a, Message> {
    Button::new(label, Weight::Secondary)
}

/// The action that discards or deletes something.
pub fn destructive<'a, Message>(label: impl Into<Cow<'a, str>>) -> Button<'a, Message> {
    Button::new(label, Weight::Destructive)
}

/// A command without a surface of its own until it is hovered.
pub fn quiet<'a, Message>(label: impl Into<Cow<'a, str>>) -> Button<'a, Message> {
    Button::new(label, Weight::Quiet)
}

/// A command on a [`design::raised`] surface, such as the composer's: a
/// borderless [`design::soft_lift`], shared with the controls and chips
/// beside it.
pub fn soft<'a, Message>(label: impl Into<Cow<'a, str>>) -> Button<'a, Message> {
    Button::new(label, Weight::Soft)
}

/// A link as [`widget::button::link`] draws one, at its size and with its
/// room around the words, whose `label` fades where it runs out of room or
/// past a [`FadeText::limit`](super::FadeText::limit) instead of being cut:
/// for one that names something of any length, such as an agent. Name it
/// whole, as a label held to a budget does not say all of itself.
pub fn link<'a, Message: Clone + 'a>(label: super::FadeText<'a>) -> widget::Button<'a, Message> {
    widget::button::custom(
        widget::container(
            label
                .size(14.0)
                .line_height(iced::widget::text::LineHeight::Absolute(20.0.into())),
        )
        .padding(4),
    )
    .padding(0)
    .class(cosmic::theme::Button::Link)
}

/// A quiet control that shows or hides the section below it: led by a
/// chevron that points into the section while it is open, and named for
/// what pressing it does, so the state is read aloud as well as drawn. It
/// keeps the room of both labels, so it never moves as it toggles.
pub fn disclosure<'a, Message>(
    show: impl Into<Cow<'a, str>>,
    hide: impl Into<Cow<'a, str>>,
    open: bool,
) -> Button<'a, Message> {
    quiet(show).instead(hide, open).icon(if open {
        super::Icon::ChevronDown
    } else {
        super::Icon::ChevronRight
    })
}

impl<'a, Message> Button<'a, Message> {
    fn new(label: impl Into<Cow<'a, str>>, weight: Weight) -> Self {
        Self {
            labels: vec![label.into()],
            shown: 0,
            weight,
            compact: false,
            outdent: false,
            name: None,
            description: None,
            disabled_reason: None,
            icon: None,
            count: None,
            on_press: None,
            focus_stop: false,
            width: Length::Shrink,
            id: None,
            limit: None,
            lines: 1,
            half: None,
        }
    }

    /// The button as the first half of a split one, and the chevron that ends
    /// it, called `name`: it shows and hides other ways to do what the button
    /// does. Set them side by side in a [`split`]. The two are separate
    /// controls, each with its own press, ID and tooltip.
    pub fn with_others(
        mut self,
        name: impl Into<Cow<'a, str>>,
        open: bool,
    ) -> (Self, Button<'a, Message>) {
        let mut others = Button::new("", self.weight)
            .name(name)
            .icon(if open {
                super::Icon::ChevronUp
            } else {
                super::Icon::ChevronDown
            })
            .compact();
        others.half = Some(Half::Others { open });
        self.half = Some(Half::Command);
        (self, others)
    }

    /// Shows at most `chars` characters of the label, fading out the last
    /// of them where it goes on, for a label that names something of any
    /// length, such as a branch; it is still named whole.
    pub fn limit(mut self, chars: usize) -> Self {
        self.limit = Some(chars);
        self
    }

    /// Lets the label wrap over at most `lines` lines where the button has no
    /// room for it on one, and the button grow with it, for a label that has
    /// to be read whole before it is pressed. A label that fits on one line
    /// looks as it does on any other button.
    pub fn lines(mut self, lines: usize) -> Self {
        self.lines = lines.max(1);
        self
    }

    /// A button without a press message is drawn and announced as disabled.
    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }

    /// The accessible name, where the visible label alone would not say what
    /// the button acts on. Defaults to the label it shows.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The accessible description: what the name alone leaves out, such as
    /// why a disabled button can't be pressed.
    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Why the button can't be pressed while it has no press message, such
    /// as an empty field it would submit: a tooltip says this on hover, and
    /// it is the button's accessible description. Ignored while
    /// the button can be pressed, as is the same code on an
    /// [`IconButton`](super::IconButton).
    pub fn disabled_reason(mut self, reason: impl Into<Cow<'a, str>>) -> Self {
        self.disabled_reason = Some(reason.into());
        self
    }

    /// Keeps the button a Tab stop while it can't be pressed, for one that
    /// only waits for an answer, so the keyboard can rest on it until then.
    pub fn focus_stop(mut self, focus_stop: bool) -> Self {
        self.focus_stop = focus_stop;
        self
    }

    /// A glyph ahead of the label.
    pub fn icon(mut self, icon: impl Into<widget::icon::Handle>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// How many things a [`primary`] button acts on, as a badge after its
    /// label. Say it in [`Self::name`] too.
    pub fn count(mut self, count: impl ToString) -> Self {
        self.count = Some(count.to_string());
        self
    }

    /// Shows `label` in place of the one the button was made with while
    /// `shown`: a busy state such as "Saving…", an outcome such as "Retry",
    /// or the other side of a toggle. Give it on every render, shown or not:
    /// the button always keeps the room of the widest label it was given, so
    /// neither it nor the controls beside it move when its label changes.
    /// Where several are shown, the first wins, as in an `if`/`else if`.
    ///
    /// Labels it keeps room for are measured with the visible label's font,
    /// but never drawn or announced.
    pub fn instead(mut self, label: impl Into<Cow<'a, str>>, shown: bool) -> Self {
        if shown && self.shown == 0 {
            self.shown = self.labels.len();
        }
        self.labels.push(label.into());
        self
    }

    /// Keeps room for labels shown in this button's place when the choice is
    /// made elsewhere: a different button swapped into its slot, or a label
    /// chosen by a model the view only reads. Where the view picks the
    /// label, [`Self::instead`] says so in one place.
    pub fn keep_room_for(
        mut self,
        labels: impl IntoIterator<Item = impl Into<Cow<'a, str>>>,
    ) -> Self {
        self.labels.extend(labels.into_iter().map(Into::into));
        self
    }

    /// Use less horizontal space in a tightly spaced row of commands.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Puts the label, not the padding ahead of it, at the left edge of what
    /// the button is in. A [`quiet`] button shows no edge of its own until it
    /// is hovered, so beneath text or another button its label otherwise
    /// reads as indented. Whatever it is in must leave its padding free.
    pub fn outdent(mut self) -> Self {
        self.outdent = true;
        self
    }

    /// A button wider than its label centers the label.
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }
}

impl<'a, Message: Clone + 'a> From<Button<'a, Message>> for Element<'a, Message> {
    fn from(button: Button<'a, Message>) -> Self {
        let Button {
            mut labels,
            shown,
            weight,
            compact,
            outdent,
            name,
            description,
            disabled_reason,
            icon,
            count,
            on_press,
            focus_stop,
            width,
            id,
            limit,
            lines,
            half,
        } = button;
        // A button given a reason keeps the reason's tooltip wrapper while
        // it can be pressed too, so turning disabled doesn't rebuild it and
        // drop the keyboard from it.
        let explains = disabled_reason.is_some();
        let disabled_reason = DisabledReason::new(disabled_reason, on_press.is_some());
        // The glyph and label move as one, so they never part. A quiet
        // button led by a glyph reads as a line of text, such as a
        // disclosure, so the room kept for a longer label trails it; any
        // other keeps its content centered.
        let align = if matches!(weight, Weight::Quiet) && icon.is_some() {
            iced::alignment::Horizontal::Left
        } else {
            iced::alignment::Horizontal::Center
        };
        let (padding, icon_size, icon_gap) = if compact {
            (space::XS, design::COMPACT_ICON_SIZE, space::XS)
        } else {
            (space::M, design::ROW_ICON_SIZE, space::XS + space::XXS)
        };
        let content = |label: Cow<'a, str>| -> Element<'a, Message> {
            let mut content = widget::row::with_capacity(3)
                .spacing(icon_gap)
                .align_y(Alignment::Center);
            if let Some(icon) = &icon {
                content = content.push(widget::icon(icon.clone()).size(icon_size));
            }
            if label.is_empty() {
                return content.into();
            }
            content
                // A label longer than the button is wide fades at its end.
                .push({
                    let label = super::FadeText::heading(label).lines(lines);
                    match limit {
                        Some(limit) => label.limit(limit),
                        None => label,
                    }
                })
                .push_maybe(
                    count
                        .clone()
                        .map(|count| super::count_badge(count, super::CountTone::OnAccent)),
                )
                .into()
        };
        let label = labels.swap_remove(shown);
        let content = if labels.is_empty() {
            content(label.clone())
        } else {
            super::reserved(
                content(label.clone()),
                labels.into_iter().map(content),
                align,
            )
        };
        let content = widget::container(content)
            // COSMIC's transparent container resets the inherited ink.
            // This wrapper only aligns, so it must pass the button's
            // status colors through to the label and glyph.
            .class(design::transparent())
            .center_x(width);
        // One that wraps is as tall as its lines, and with one line as tall
        // as any other.
        let (content, height, above) = if lines > 1 {
            let above = (design::DENSE_ROW_HEIGHT - design::line_body()) / 2.0;
            (content, Length::Shrink, above.max(0.0))
        } else {
            (
                content.center_y(Length::Fill),
                design::DENSE_ROW_HEIGHT.into(),
                0.0,
            )
        };
        let mut button = widget::button::custom(content)
            .class(joined(weight, half))
            .padding([above, padding])
            .width(width)
            .height(height)
            .on_press_maybe(on_press)
            .focus_stop(focus_stop);
        if let Some(id) = id {
            button = button.id(id);
        }
        let name = name.unwrap_or(label);
        if let Some(description) = disabled_reason.description(&name).or(description) {
            button = button.description(description);
        }
        // A text button's label names it, so only a reason has a tooltip.
        let button = disabled_reason.wrap(button.name(name).into(), |button| {
            if explains {
                crate::interaction::tipless_tooltip(button)
            } else {
                button
            }
        });
        if !outdent {
            return button;
        }
        widget::container(button)
            .class(design::transparent())
            .padding(iced::Padding {
                left: -padding,
                ..iced::Padding::ZERO
            })
            .into()
    }
}

/// The fill, edge and ink of one button weight in one interaction state.
struct Paint {
    fill: Option<iced::Color>,
    edge: Option<iced::Color>,
    ink: iced::Color,
}

#[derive(Clone, Copy)]
enum Status {
    Active,
    Hovered,
    Pressed,
    Disabled,
}

fn paint(weight: Weight, status: Status, theme: &cosmic::Theme) -> Paint {
    let cosmic = theme.cosmic();
    let container = theme.current_container();
    let surface: iced::Color = container.base.into();
    let on: iced::Color = container.on.into();
    // How far a neutral fill lifts off the surface in each state.
    let lift = |amount| design::mix(surface, on, amount);
    if matches!(status, Status::Disabled) {
        return Paint {
            fill: match weight {
                Weight::Quiet | Weight::Bare => None,
                // Its surface stays, as the controls beside it keep theirs.
                Weight::Soft => Some(design::soft_lift(theme)),
                _ => Some(disabled_fill(theme)),
            },
            edge: None,
            ink: design::disabled_color(theme),
        };
    }
    let filled = |component: &cosmic::cosmic_theme::Component| Paint {
        fill: Some(
            match status {
                Status::Hovered => component.hover,
                Status::Pressed => component.pressed,
                Status::Active | Status::Disabled => component.base,
            }
            .into(),
        ),
        edge: None,
        ink: component.on.into(),
    };
    match weight {
        Weight::Primary => filled(&cosmic.accent_button),
        Weight::Destructive => filled(&cosmic.destructive_button),
        Weight::Secondary => Paint {
            fill: Some(secondary_fill(
                theme,
                matches!(status, Status::Hovered),
                matches!(status, Status::Pressed),
            )),
            edge: None,
            ink: on,
        },
        Weight::Soft => Paint {
            fill: Some(match status {
                Status::Hovered => design::soft_lift_hovered(theme),
                Status::Pressed => design::soft_lift_pressed(theme),
                Status::Active | Status::Disabled => design::soft_lift(theme),
            }),
            edge: None,
            ink: on,
        },
        Weight::Bare => Paint {
            fill: None,
            edge: None,
            ink: on,
        },
        Weight::Quiet => Paint {
            fill: match status {
                Status::Hovered => Some(lift(0.08)),
                Status::Pressed => Some(lift(0.12)),
                Status::Active | Status::Disabled => None,
            },
            edge: None,
            ink: on,
        },
    }
}

/// The surface of an ordinary command, and of the select beside it, in each
/// state: a soft fill without an edge, so a select and a button in one
/// toolbar read as one family of controls. Keyboard focus is the shared ring
/// outside the control, never a border of its own.
pub(crate) fn secondary_fill(theme: &cosmic::Theme, hovered: bool, pressed: bool) -> iced::Color {
    let container = theme.current_container();
    design::mix(
        container.base.into(),
        container.on.into(),
        if pressed {
            0.15
        } else if hovered {
            0.11
        } else {
            0.07
        },
    )
}

/// The surface of a disabled control: still there, as the controls beside it
/// keep theirs, but flatter.
pub(crate) fn disabled_fill(theme: &cosmic::Theme) -> iced::Color {
    let container = theme.current_container();
    design::mix(container.base.into(), container.on.into(), 0.05)
}

/// COSMIC's stock text button, showing `label`, that keeps the room of each
/// of `alternatives` too: for a surface that uses COSMIC's buttons rather
/// than the shell's, such as a notice's own actions or the standalone editor,
/// whose label changes in place, as "Save" to "Saving…". Like
/// [`Button::instead`], neither the button nor its neighbors move when the
/// label changes, and the alternatives are measured but never drawn or
/// announced.
///
/// It is named for `label` and draws in COSMIC's standard class; set a
/// class, an id or a press message on the result.
pub fn stock<'a, Message: Clone + 'a>(
    label: &'a str,
    alternatives: impl IntoIterator<Item = &'a str>,
) -> widget::Button<'a, Message> {
    // The metrics of `widget::button::standard`, which takes only one label.
    let theme = cosmic::theme::active();
    let spacing = theme.cosmic();
    let height = Length::Fixed(spacing.space_l().into());
    let text = |label: &'a str| -> Element<'a, Message> {
        widget::text(label)
            .size(14)
            .line_height(iced::widget::text::LineHeight::Absolute(20.0.into()))
            .wrapping(iced::widget::text::Wrapping::None)
            .into()
    };
    widget::button::custom(
        widget::container(super::reserved(
            text(label),
            alternatives.into_iter().map(text),
            iced::alignment::Horizontal::Center,
        ))
        .padding([0, spacing.space_s()])
        .center_y(height),
    )
    .padding(0)
    .name(label)
}

/// [`stock`] showing `instead` in place of `label` while `shown`, as
/// [`Button::instead`] does: a busy state such as "Saving…", or the second
/// press a confirmation asks for. It keeps the room of both either way.
pub fn stock_instead<'a, Message: Clone + 'a>(
    label: &'a str,
    instead: &'a str,
    shown: bool,
) -> widget::Button<'a, Message> {
    if shown {
        stock(instead, [label])
    } else {
        stock(label, [instead])
    }
}

/// The quiet weight's look for a control with content of its own, such as
/// a choice's row: no surface until hovered, ordinary ink and the shared
/// focus ring.
pub fn quiet_class() -> cosmic::theme::Button {
    style(Weight::Quiet)
}

/// The secondary weight's look for a control with content of its own, such
/// as one that leads with a status mark and ends with a count.
pub fn secondary_class() -> cosmic::theme::Button {
    style(Weight::Secondary)
}

/// The soft weight's look for a control with content of its own, such as
/// a way back that carries a status mark and a key cap beside its label:
/// [`design::soft_lift`] without an edge, deepening under the pointer.
pub fn soft_class() -> cosmic::theme::Button {
    style(Weight::Soft)
}

/// The look of a control that shares a surface with others, such as a
/// shortcut's keys beside what removes them: only its ink and its focus, as
/// the surface answers the pointer for all of them.
pub fn bare_class() -> cosmic::theme::Button {
    style(Weight::Bare)
}

fn style(weight: Weight) -> cosmic::theme::Button {
    joined(weight, None)
}

/// [`style`], for a button that may be one `half` of a split one: the corners
/// where the halves meet are square.
fn joined(weight: Weight, half: Option<Half>) -> cosmic::theme::Button {
    let round = design::RADIUS_S;
    let corners = match half {
        None => [round; 4],
        Some(Half::Command) => [round, 0.0, 0.0, round],
        Some(Half::Others { .. }) => [0.0, round, round, 0.0],
    };
    let appearance = move |status: Status, focused: bool, theme: &cosmic::Theme| {
        let status = match status {
            Status::Active | Status::Hovered if half == Some(Half::Others { open: true }) => {
                Status::Pressed
            }
            status => status,
        };
        let Paint { fill, edge, ink } = paint(weight, status, theme);
        let show_focus = focused && !crate::interaction::pointer_pressed_last();
        let hc = theme.cosmic().is_high_contrast;
        let quiet_focus = show_focus
            && matches!(weight, Weight::Quiet | Weight::Bare)
            && matches!(status, Status::Active | Status::Hovered);
        let background = if quiet_focus {
            Some(iced::Background::Color(design::focus_fill(theme)))
        } else {
            fill.map(iced::Background::Color)
        };
        let (outline_width, outline_color) = if !show_focus {
            (0.0, iced::Color::TRANSPARENT)
        } else if quiet_focus {
            if hc {
                (design::BORDER_WIDTH, design::focus_edge(theme))
            } else {
                (0.0, iced::Color::TRANSPARENT)
            }
        } else {
            let width = match weight {
                Weight::Primary | Weight::Destructive => 2.0 * design::BORDER_WIDTH,
                Weight::Secondary | Weight::Quiet | Weight::Soft | Weight::Bare => {
                    if hc {
                        2.0 * design::BORDER_WIDTH
                    } else {
                        design::BORDER_WIDTH
                    }
                }
            };
            (width, design::focus_edge(theme))
        };
        widget::button::Style {
            background,
            border_radius: corners.into(),
            border_width: if edge.is_some() {
                design::BORDER_WIDTH
            } else {
                0.0
            },
            border_color: edge.unwrap_or(iced::Color::TRANSPARENT),
            outline_width,
            outline_color,
            icon_color: Some(ink),
            text_color: Some(ink),
            ..design::button_style()
        }
    };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(Status::Active, focused, theme)),
        disabled: Box::new(move |theme| appearance(Status::Disabled, false, theme)),
        hovered: Box::new(move |focused, theme| appearance(Status::Hovered, focused, theme)),
        pressed: Box::new(move |focused, theme| appearance(Status::Pressed, focused, theme)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The button made with `labels[0]`, offering the rest `instead`, while
    /// it shows `current`.
    fn showing<'a>(labels: &[&'a str], current: &str) -> Button<'a, ()> {
        labels[1..]
            .iter()
            .fold(primary(labels[0]), |button, label| {
                button.instead(*label, *label == current)
            })
    }

    /// The bounds of a row's children, and the names it announces.
    fn laid_out_row(
        row: &mut Element<'_, ()>,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        width: f32,
    ) -> (Vec<cosmic::iced::Rectangle>, Vec<String>) {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        tree.diff(row.as_widget_mut());
        let node = row.as_widget_mut().layout(
            tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 80.0)),
        );
        let bounds = node.children().iter().map(layout::Node::bounds).collect();
        let accessible =
            row.as_widget()
                .a11y_nodes(Layout::new(&node), tree, mouse::Cursor::Unavailable);
        let names = accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect();
        (bounds, names)
    }

    /// Whatever label a button shows, it and the enabled control beside it
    /// keep their bounds, and only the label it shows is announced.
    #[test]
    fn changing_labels_keep_button_and_enabled_neighbor_bounds() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let cases: [&[&str]; 7] = [
            &["Create worktree", "Creating…"],
            &["Reconnect", "Checking…"],
            &["Sign in", "Signing in…"],
            &["Close", "Checking…"],
            &["End 12 processes and close", "Ending…"],
            &[
                "Load more viewed states",
                "Loading viewed states…",
                "Retry viewed states",
            ],
            // Width comes from shaping, not character count.
            &["WWW", "iiii"],
        ];
        for labels in cases {
            let widest = labels
                .iter()
                .map(|label| {
                    let mut plain: Element<'_, ()> = primary(*label).into();
                    let mut tree = Tree::new(plain.as_widget());
                    plain
                        .as_widget_mut()
                        .layout(
                            &mut tree,
                            &renderer,
                            &layout::Limits::new(Size::ZERO, Size::new(900.0, 80.0)),
                        )
                        .size()
                        .width
                })
                .fold(0.0, f32::max);
            for width in [320.0, 900.0] {
                let mut tree = Tree::empty();
                let mut first = None;
                for current in labels {
                    let mut row: Element<'_, ()> = widget::row::with_children(vec![
                        showing(labels, current).on_press(()).into(),
                        secondary("Cancel").on_press(()).into(),
                    ])
                    .spacing(space::S)
                    .into();
                    let (bounds, names) = laid_out_row(&mut row, &mut tree, width);
                    assert_eq!(
                        bounds[0].width, widest,
                        "{labels:?} must keep the widest label's room"
                    );
                    match &first {
                        Some(first) => assert_eq!(&bounds, first, "{labels:?} at {width}px"),
                        None => first = Some(bounds),
                    }
                    assert!(names.iter().any(|name| name == current), "{names:?}");
                    for hidden in labels.iter().filter(|label| **label != *current) {
                        assert!(
                            !names.iter().any(|name| name == hidden),
                            "{hidden} must not be announced while {current} shows: {names:?}"
                        );
                    }
                }
            }
        }
    }

    /// A label that may wrap makes its button taller where it has no room on
    /// one line, never wider than its room, and changes nothing where it has.
    #[test]
    fn a_label_that_may_wrap_grows_its_button_only_where_it_has_to() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let size = |button: Button<'static, ()>, width: f32| {
            let mut element: Element<'_, ()> = button.on_press(()).into();
            let mut tree = Tree::new(element.as_widget());
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
                )
                .size()
        };
        let label = "Always allow registry.npmjs.org.packages.mirror.example.com";
        assert_eq!(
            size(secondary(label).lines(8), 900.0),
            size(secondary(label), 900.0)
        );
        let wrapped = size(secondary(label).lines(8), 200.0);
        assert!(wrapped.width <= 200.0, "{wrapped:?}");
        assert!(
            wrapped.height >= design::DENSE_ROW_HEIGHT + design::line_body() - 0.5,
            "{wrapped:?}"
        );
        assert_eq!(
            size(secondary(label), 200.0).height,
            design::DENSE_ROW_HEIGHT
        );
    }

    /// The first label shown wins, as in an `if`/`else if`; one kept for
    /// another button takes room but is never shown.
    #[test]
    fn the_first_shown_label_wins_and_kept_room_is_never_shown() {
        use cosmic::iced::advanced::widget::Tree;

        let names = |button: Button<'static, ()>| {
            let mut row: Element<'_, ()> = widget::row::with_children(vec![button.into()]).into();
            laid_out_row(&mut row, &mut Tree::empty(), 900.0).1
        };
        let both = primary("Load more")
            .instead("Loading…", true)
            .instead("Retry", true);
        assert!(names(both).iter().any(|name| name == "Loading…"));
        let neither = primary("Load more")
            .instead("Loading…", false)
            .instead("Retry", false);
        assert!(names(neither).iter().any(|name| name == "Load more"));
        let kept = secondary("Check again").keep_room_for(["Restart background service"]);
        let shown = names(kept);
        assert!(shown.iter().any(|name| name == "Check again"), "{shown:?}");
        assert!(
            !shown
                .iter()
                .any(|name| name == "Restart background service"),
            "{shown:?}"
        );

        let mut tree = Tree::empty();
        let mut kept: Element<'_, ()> = widget::row::with_children(vec![
            secondary("Check again")
                .keep_room_for(["Restart background service"])
                .into(),
        ])
        .into();
        let mut wide: Element<'_, ()> =
            widget::row::with_children(vec![destructive("Restart background service").into()])
                .into();
        assert_eq!(
            laid_out_row(&mut kept, &mut tree, 900.0).0[0].width,
            laid_out_row(&mut wide, &mut Tree::empty(), 900.0).0[0].width,
            "the swapped-in button keeps the room of the one it replaces"
        );
    }

    /// A stock COSMIC button that changes its label keeps the room of the
    /// wider, so its neighbor stays put, and announces only the one it
    /// shows. With the wider label showing, it is COSMIC's own button.
    #[test]
    fn a_stock_button_keeps_its_room_and_cosmic_s_look() {
        use cosmic::iced::advanced::widget::Tree;

        let row = |button: Element<'static, ()>| -> Element<'static, ()> {
            widget::row::with_children(vec![
                button,
                widget::button::standard("Cancel").on_press(()).into(),
            ])
            .spacing(space::S)
            .into()
        };
        let mut tree = Tree::empty();
        let mut laid = |shown: bool| {
            let mut row =
                row(
                    stock_instead("Reset all settings", "Confirm reset all settings", shown)
                        .on_press(())
                        .into(),
                );
            laid_out_row(&mut row, &mut tree, 900.0)
        };
        let (idle, idle_names) = laid(false);
        let (confirming, confirming_names) = laid(true);
        assert_eq!(idle, confirming);
        assert!(idle_names.iter().any(|name| name == "Reset all settings"));
        assert!(
            !idle_names
                .iter()
                .any(|name| name == "Confirm reset all settings")
        );
        assert!(
            confirming_names
                .iter()
                .any(|name| name == "Confirm reset all settings")
        );
        assert!(
            !confirming_names
                .iter()
                .any(|name| name == "Reset all settings")
        );

        let mut cosmic = row(widget::button::standard("Confirm reset all settings")
            .on_press(())
            .into());
        assert_eq!(
            laid_out_row(&mut cosmic, &mut Tree::empty(), 900.0).0,
            confirming,
            "the same size and place as COSMIC's stock button"
        );
    }

    /// A glyph and its label stay together whichever label shows. A quiet
    /// button, such as the "Hide options" disclosure, keeps them at its
    /// start with the spare room trailing; one with a surface, such as
    /// Commit sized for "Amend commit", keeps them centered on it.
    #[test]
    fn a_shorter_label_stays_beside_its_glyph() {
        use cosmic::iced::advanced::{layout, widget::Tree};
        use cosmic::iced::{Point, Rectangle, Size, Vector};

        fn leaves(node: &layout::Node, origin: Point, found: &mut Vec<Rectangle>) {
            let bounds = node.bounds() + Vector::new(origin.x, origin.y);
            if node.children().is_empty() {
                found.push(bounds);
            }
            for child in node.children() {
                leaves(child, bounds.position(), found);
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        // The button, its glyph and its label.
        let laid_out = |button: Button<'static, ()>| {
            let mut element: Element<'_, ()> = button
                .icon(crate::ui_controls::Icon::ChevronDown)
                .on_press(())
                .into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(900.0, 80.0)),
            );
            let mut found = Vec::new();
            leaves(&node, Point::ORIGIN, &mut found);
            let [glyph, label] = found[..] else {
                panic!("expected a glyph and a label, found {found:?}");
            };
            (node.bounds(), glyph, label)
        };
        let gap = |glyph: Rectangle, label: Rectangle| label.x - (glyph.x + glyph.width);

        for advanced in [false, true] {
            let (button, glyph, label) =
                laid_out(quiet("Base branch & destination").instead("Hide options", advanced));
            assert_eq!(gap(glyph, label), space::XS + space::XXS);
            assert_eq!(glyph.x - button.x, space::M, "the quiet glyph leads");
        }
        for amend in [false, true] {
            let (button, glyph, label) = laid_out(primary("Commit").instead("Amend commit", amend));
            assert_eq!(gap(glyph, label), space::XS + space::XXS);
            let leading = glyph.x - button.x;
            let trailing = button.x + button.width - (label.x + label.width);
            assert!(
                (leading - trailing).abs() < 1.0,
                "centered while amend is {amend}: {leading} before, {trailing} after"
            );
        }
    }

    /// A disabled button's reason is its description, in place of one it was
    /// given, and only while it can't be pressed; one that repeats the name
    /// isn't said twice.
    #[test]
    fn a_disabled_reason_describes_the_button_only_while_disabled() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let announced = |button: Button<'static, ()>| {
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut element: Element<'static, ()> = button.into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 80.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            let node = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .map(|node| node.node().clone())
                .find(|node| node.label().is_some())
                .expect("a named button");
            (
                node.label().map(str::to_owned),
                node.description().map(str::to_owned),
            )
        };
        let reason = "Type a rule first";
        for constructor in [
            primary as fn(&'static str) -> Button<'static, ()>,
            secondary,
            destructive,
            quiet,
        ] {
            let button = |enabled: bool| {
                constructor("Add rule")
                    .description("Adds it to this conversation")
                    .disabled_reason(reason)
                    .on_press_maybe(enabled.then_some(()))
            };
            assert_eq!(
                announced(button(false)),
                (Some("Add rule".into()), Some(reason.into()))
            );
            assert_eq!(
                announced(button(true)),
                (
                    Some("Add rule".into()),
                    Some("Adds it to this conversation".into())
                )
            );
        }
        assert_eq!(
            announced(quiet("Saving…").disabled_reason("Saving…")),
            (Some("Saving…".into()), None)
        );
    }

    #[test]
    fn buttons_share_the_dense_control_height_and_disable_without_a_message() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 80.0));
        for (constructor, message) in [
            (primary as fn(&'static str) -> Button<'static, ()>, Some(())),
            (secondary, Some(())),
            (destructive, None),
            (quiet, Some(())),
        ] {
            let mut element: Element<'_, ()> = constructor("Apply").on_press_maybe(message).into();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            assert_eq!(node.size().height, design::DENSE_ROW_HEIGHT);
            let cursor = mouse::Cursor::Available(node.bounds().center());
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Left),
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            assert_eq!(messages.len(), usize::from(message.is_some()));
        }
    }

    /// A button that acts on press does so as the mouse goes down on it, and not
    /// again as it is let go. A finger, the keyboard and assistive technology
    /// press it as they do any other.
    #[test]
    fn a_button_that_acts_on_press_acts_once_however_it_is_pressed() {
        use cosmic::iced::advanced::{
            Layout, Shell, clipboard, layout, mouse,
            widget::{Tree, operation::focusable},
        };
        use cosmic::iced::{Event, Point, Rectangle, Size, keyboard, touch};
        use iced_accessibility::accesskit::{Action, ActionRequest, NodeId, TreeId};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(400.0, 80.0));
        let id = widget::Id::new("row");
        let mut element: Element<'_, ()> = widget::button::custom(design::body("Open"))
            .id(id.clone())
            .on_press(())
            .acts_on_press(true)
            .into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let over = node.bounds().center();
        let beside = Point::new(node.bounds().width + 20.0, over.y);
        let finger = touch::Finger(1);
        let enter = keyboard::Key::Named(keyboard::key::Named::Enter);
        for (event, at, presses, what) in [
            (
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                beside,
                0,
                "a press beside it",
            ),
            (
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                over,
                0,
                "a release of a press beside it",
            ),
            (
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                over,
                1,
                "a press",
            ),
            (
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                over,
                0,
                "its release",
            ),
            (
                Event::Touch(touch::Event::FingerPressed {
                    id: finger,
                    position: over,
                }),
                over,
                0,
                "a finger down",
            ),
            (
                Event::Touch(touch::Event::FingerLifted {
                    id: finger,
                    position: over,
                }),
                over,
                1,
                "the finger up",
            ),
            (
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: enter.clone(),
                    modified_key: enter,
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                beside,
                1,
                "Enter",
            ),
            (
                Event::A11y(
                    id.clone(),
                    ActionRequest {
                        action: Action::Click,
                        target_tree: TreeId::ROOT,
                        target_node: NodeId(1),
                        data: None,
                    },
                ),
                beside,
                1,
                "an assistive click",
            ),
        ] {
            if matches!(event, Event::Keyboard(_)) {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut focusable::focus::<()>(id.clone()),
                );
            }
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert_eq!(messages.len(), presses, "{what}");
        }
    }

    /// Tab moves through the buttons that can act and passes a disabled one
    /// over. A button disabled while focused keeps the focus, and Tab moves
    /// on from it. Operations that locate buttons still find a disabled one.
    /// One kept a stop, as Refresh is while its check runs, remains one.
    #[test]
    fn disabled_buttons_are_not_focus_stops() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::widget::{
            Operation, Tree,
            operation::{self, Outcome, focusable},
        };
        use cosmic::iced::advanced::{Layout, layout};
        use std::sync::{Arc, Mutex};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let ids = ["first", "disabled", "last"].map(widget::Id::new);
        let row = |enabled: [bool; 3], stays: bool| -> Element<'static, u8> {
            widget::row::with_children(
                ids.iter()
                    .zip(enabled)
                    .enumerate()
                    .map(|(index, (id, enabled))| {
                        widget::button::custom(design::caption("Action"))
                            .id(id.clone())
                            .width(Length::Fixed(80.0))
                            .on_press_maybe(enabled.then_some(index as u8))
                            .focus_stop(stays && index == 1)
                            .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .into()
        };
        let run = |element: &mut Element<'static, u8>,
                   tree: &mut Tree,
                   mut operation: Box<dyn Operation>| {
            let node = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 100.0)),
            );
            loop {
                element.as_widget_mut().operate(
                    tree,
                    Layout::new(&node),
                    &renderer,
                    operation.as_mut(),
                );
                match operation.finish() {
                    Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        };
        let focused = |element: &mut Element<'static, u8>, tree: &mut Tree| {
            let found: Arc<Mutex<Option<widget::Id>>> = Arc::default();
            let sink = Arc::clone(&found);
            run(
                element,
                tree,
                Box::new(operation::map(focusable::find_focused(), move |id| {
                    *sink.lock().unwrap() = Some(id);
                })),
            );
            found.lock().unwrap().clone()
        };

        let mut element = row([true, false, true], false);
        let mut tree = Tree::new(&element);
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        assert_eq!(focused(&mut element, &mut tree), Some(ids[0].clone()));
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[2].clone()),
            "Tab passes over the disabled button"
        );
        run(
            &mut element,
            &mut tree,
            Box::new(focusable::focus_previous()),
        );
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[0].clone()),
            "Shift+Tab passes over it too"
        );

        struct Locate(Arc<Mutex<Vec<widget::Id>>>);
        impl Operation for Locate {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: cosmic::iced::Rectangle,
                _: &mut dyn focusable::Focusable,
            ) {
                self.0.lock().unwrap().extend(id.cloned());
            }
        }
        let located: Arc<Mutex<Vec<widget::Id>>> = Arc::default();
        run(
            &mut element,
            &mut tree,
            Box::new(Locate(Arc::clone(&located))),
        );
        assert_eq!(
            *located.lock().unwrap(),
            ids.to_vec(),
            "operations still find the disabled button"
        );

        let mut element = row([true, true, true], false);
        tree.diff(element.as_widget_mut());
        run(
            &mut element,
            &mut tree,
            Box::new(focusable::focus(ids[1].clone())),
        );
        let mut element = row([true, false, true], false);
        tree.diff(element.as_widget_mut());
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[1].clone()),
            "a button disabled while focused keeps the focus"
        );
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[2].clone()),
            "Tab moves on from it"
        );
        run(
            &mut element,
            &mut tree,
            Box::new(focusable::focus_previous()),
        );
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[0].clone()),
            "and does not return to it"
        );

        let mut element = row([true, false, true], true);
        let mut tree = Tree::new(&element);
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[1].clone()),
            "Tab stops at a disabled button kept a stop"
        );
        run(
            &mut element,
            &mut tree,
            Box::new(focusable::focus_previous()),
        );
        run(&mut element, &mut tree, Box::new(focusable::focus_next()));
        assert_eq!(
            focused(&mut element, &mut tree),
            Some(ids[1].clone()),
            "and on the way back to it"
        );
    }

    /// #2203: a button that only shows text is announced by it. A name it was
    /// given wins, and a control inside it keeps its own.
    #[test]
    fn a_button_without_a_name_is_named_by_its_text() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        use iced_accessibility::accesskit::Role;

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let announced = |mut element: Element<'static, ()>| -> Vec<Option<String>> {
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 80.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter(|node| node.node().role() == Role::Button)
                .map(|node| node.node().label().map(str::to_owned))
                .collect()
        };
        let text = || widget::button::custom(crate::design::body("America/Vancouver"));
        assert_eq!(
            announced(text().on_press(()).into()),
            [Some("America/Vancouver".to_owned())]
        );
        assert_eq!(
            announced(text().name("Use America/Vancouver").on_press(()).into()),
            [Some("Use America/Vancouver".to_owned())]
        );
        assert_eq!(
            announced(
                widget::button::custom(widget::row::with_children(vec![
                    crate::design::body("Show full").into(),
                    crate::design::caption("message").into(),
                    widget::button::custom(crate::design::caption("Copy"))
                        .on_press(())
                        .into(),
                ]))
                .on_press(())
                .into()
            ),
            [
                Some("Show full message".to_owned()),
                Some("Copy".to_owned())
            ]
        );
        assert_eq!(
            announced(
                widget::button::custom(iced::widget::Space::new())
                    .on_press(())
                    .into()
            ),
            [None],
            "a button that shows no text still needs a name of its own"
        );
    }

    /// An outdented button's label starts where the text above it does, and
    /// its padding takes no room of its own.
    #[test]
    fn an_outdented_button_starts_its_label_at_the_edge() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let lay_out = |button: super::Button<'static, ()>| {
            let mut element: Element<'_, ()> =
                widget::column::with_children(vec![button.on_press(()).into()]).into();
            let mut tree = Tree::new(element.as_widget());
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
            )
        };
        let plain = lay_out(super::quiet("Copy details"));
        let outdented = lay_out(super::quiet("Copy details").outdent());
        let plain = Layout::new(&plain).child(0).bounds();
        let outer = Layout::new(&outdented);
        let button = outer.child(0).child(0);
        assert_eq!(button.bounds().x, -space::M);
        assert_eq!(button.child(0).bounds().x, 0.0);
        assert_eq!(button.bounds().size(), plain.size());
        assert_eq!(outer.child(0).bounds().width, plain.width - space::M);
    }

    /// A button taller than its content draws it on its middle, between its
    /// padding, so a label in a fixed-height row, tab or chip is centred
    /// without each caller stretching its content to the button (#7894). A
    /// button that shrinks to its content, and content clamped to the button's
    /// height, keep it where they were.
    #[test]
    fn a_fixed_height_button_centres_its_content() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        // The button's bounds and its content's, laid out in a tall window.
        let lay_out = |height: Length, padding: [f32; 2], content: f32| {
            let mut button: Element<'_, ()> = widget::button::custom(
                iced::widget::Space::new()
                    .width(Length::Fixed(40.0))
                    .height(Length::Fixed(content)),
            )
            .padding(padding)
            .height(height)
            .on_press(())
            .into();
            let mut tree = Tree::new(button.as_widget());
            let node = button.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
            );
            (node.bounds(), node.children()[0].bounds())
        };

        for (height, padding, content, top) in [
            // A label's line box in a fixed row: the slack splits evenly.
            (Length::Fixed(28.0), [0.0, 8.0], 17.0, 5.5),
            (Length::Fixed(28.0), [4.0, 8.0], 16.0, 6.0),
            // Shrinking to the content leaves nothing to share.
            (Length::Shrink, [4.0, 8.0], 16.0, 4.0),
            // Content clamped to the button's height fills it from its top.
            (Length::Fixed(20.0), [0.0, 8.0], 30.0, 0.0),
        ] {
            let (button, content) = lay_out(height, padding, content);
            assert_eq!(
                content.y, top,
                "{content:?} in {button:?} with {height:?} and padding {padding:?}"
            );
            assert_eq!(content.x, padding[1], "horizontal placement is unchanged");
        }

        // A caption and a row of them are not stretched to the button and
        // drawn from its top, but keep their line and sit on its middle.
        for content in [
            Element::from(crate::design::caption("Load 200 more commits")),
            widget::row::with_children(vec![
                crate::design::caption("Load").into(),
                crate::design::body("more").into(),
            ])
            .align_y(Alignment::Center)
            .into(),
        ] {
            let mut button: Element<'_, ()> = widget::button::custom(content)
                .padding([0.0, 8.0])
                .height(Length::Fixed(32.0))
                .on_press(())
                .into();
            let mut tree = Tree::new(button.as_widget());
            let node = button.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
            );
            let content = node.children()[0].bounds();
            assert!(content.height < 32.0, "{content:?} was stretched");
            assert!(
                (2.0 * content.y + content.height - 32.0).abs() < 0.5,
                "{content:?} is off the middle of a 32px button"
            );
        }
    }
}
