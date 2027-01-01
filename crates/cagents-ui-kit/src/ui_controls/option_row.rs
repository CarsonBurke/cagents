//! Canonical selectable option row for popovers, pickers, and choice lists.
//!
//! Every choice list (model picker, permission modes, sort/filter menus) shares
//! one selection grammar: a subtle accent-tinted resting fill for the active
//! choice, a crisp right-aligned accent check mark, concentric [`design::RADIUS_S`]
//! corners, and clear typographic hierarchy between medium-weight titles and
//! quieter secondary descriptions.

use std::{borrow::Cow, ops::Range};

use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use crate::design::{self, Pointer, space};

use super::{Icon, fade_text, trailing_apart};

/// The room a row's name keeps from the [`OptionRow::note`] after it.
const NAME_KEEPS: f32 = 120.0;

/// A selectable choice row inside a popover or picker.
pub struct OptionRow<'a, Message> {
    title: Cow<'a, str>,
    description: Option<Cow<'a, str>>,
    tag: Option<Cow<'a, str>>,
    trailing: Option<Element<'a, Message>>,
    of_many: Option<OfMany<'a>>,
    selected: bool,
    /// Whether the row is the one the field's keys are on, where they are.
    steered: Option<bool>,
    name: Option<Cow<'a, str>>,
    accessible_description: Option<Cow<'a, str>>,
    id: Option<widget::Id>,
    on_press: Option<Message>,
}

/// What a row of a list that several can be chosen from shows besides.
struct OfMany<'a> {
    tick: Tick,
    icon: Option<Icon>,
    note: Option<Cow<'a, str>>,
    matching: Option<Range<usize>>,
    waits: bool,
}

/// Whether one of several options is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Off,
    On,
    /// Chosen, and not the reader's to take out.
    Fixed,
}

/// Builds a selectable option row titled `title`.
pub fn option_row<'a, Message>(title: impl Into<Cow<'a, str>>) -> OptionRow<'a, Message> {
    OptionRow {
        title: title.into(),
        description: None,
        tag: None,
        trailing: None,
        of_many: None,
        selected: false,
        steered: None,
        name: None,
        accessible_description: None,
        id: None,
        on_press: None,
    }
}

impl<'a, Message> OptionRow<'a, Message> {
    /// Optional concise secondary description under the title.
    pub fn description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        let description = description.into();
        if !description.is_empty() {
            self.description = Some(description);
        }
        self
    }

    /// Optional concise secondary description when present.
    pub fn description_maybe(mut self, description: Option<Cow<'a, str>>) -> Self {
        self.description = description.filter(|text| !text.is_empty());
        self
    }

    /// A compact inline badge beside the title (for example, `Default`).
    pub fn tag(mut self, tag: impl Into<Cow<'a, str>>) -> Self {
        self.tag = Some(tag.into());
        self
    }

    /// Optional inline badge beside the title.
    pub fn tag_maybe(mut self, tag: Option<Cow<'a, str>>) -> Self {
        self.tag = tag;
        self
    }

    /// Extra trailing element placed before the selection check mark (such as
    /// an `Enter` keycap on the top search match).
    pub fn trailing(mut self, trailing: impl Into<Element<'a, Message>>) -> Self {
        self.trailing = Some(trailing.into());
        self
    }

    /// Optional trailing element before the check mark.
    pub fn trailing_maybe(mut self, trailing: Option<Element<'a, Message>>) -> Self {
        self.trailing = trailing;
        self
    }

    /// Makes this one of a list that several can be chosen from. Only its
    /// tick says that it is chosen: with a filled, heavier row for each, a
    /// list of them would read as one block. It is led by `icon`.
    pub fn of_many(mut self, tick: Tick, icon: Option<Icon>) -> Self {
        self.of_many = Some(OfMany {
            tick,
            icon,
            note: None,
            matching: None,
            waits: false,
        });
        self
    }

    /// A few muted words at the end of a row [`Self::of_many`], such as why
    /// choosing it does nothing yet. They give way to its name.
    pub fn note(mut self, note: Option<impl Into<Cow<'a, str>>>) -> Self {
        if let Some(row) = &mut self.of_many {
            row.note = note.map(Into::into);
        }
        self
    }

    /// The part of the title that a search found, a byte range, drawn bold in
    /// a row [`Self::of_many`].
    pub fn matching(mut self, range: Option<Range<usize>>) -> Self {
        if let Some(row) = &mut self.of_many {
            row.matching = range;
        }
        self
    }

    /// Mutes the name of a row [`Self::of_many`] that can't be picked until the
    /// last change has its answer.
    pub fn waits(mut self, waits: bool) -> Self {
        if let Some(row) = &mut self.of_many {
            row.waits = waits;
        }
        self
    }

    /// Marks this option as the currently selected choice.
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Makes this a row of a list steered from the field that opened it (for
    /// example, an editable combobox), which keeps the keyboard, and says
    /// whether the row is the one Enter takes. The list moves that row to the
    /// pointer as well, so the pointer's row draws nothing of its own.
    pub fn highlighted(mut self, highlighted: bool) -> Self {
        self.steered = Some(highlighted);
        self
    }

    /// Explicit accessible name when different from the visible title.
    pub fn name(mut self, name: impl Into<Cow<'a, str>>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Explicit accessible description (defaults to `"Selected"` when selected).
    pub fn accessible_description(mut self, description: impl Into<Cow<'a, str>>) -> Self {
        self.accessible_description = Some(description.into());
        self
    }

    pub fn id(mut self, id: widget::Id) -> Self {
        self.id = Some(id);
        self
    }

    pub fn on_press(mut self, message: Message) -> Self {
        self.on_press = Some(message);
        self
    }

    pub fn on_press_maybe(mut self, message: Option<Message>) -> Self {
        self.on_press = message;
        self
    }
}

/// A compact inline accent-tinted pill tag beside an option's title (e.g. `Default`).
pub fn inline_tag<'a, Message: 'a>(label: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::container(
        widget::text(label)
            .size(10.5)
            .line_height(iced::widget::text::LineHeight::Absolute(16.0.into()))
            .font(design::heading_font())
            .wrapping(iced::widget::text::Wrapping::None),
    )
    .padding([0.0, space::XS + space::XXS])
    .center_y(Length::Fixed(16.0))
    .class(cosmic::theme::Container::custom(|theme| {
        widget::container::Style {
            background: Some(iced::Background::Color(design::selected_badge_fill(theme))),
            text_color: Some(design::selected_badge_text(theme)),
            border: iced::Border {
                radius: design::RADIUS_XS.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }))
    .into()
}

/// The trailing selection indicator for [`OptionRow`]: a crisp 14px bundled
/// check mark in the accent tone when chosen, or matching reserved width so
/// every option's content aligns cleanly.
pub fn option_check<'a, Message: 'a>(selected: bool) -> Element<'a, Message> {
    tick(if selected { Tick::On } else { Tick::Off })
}

fn tick<'a, Message: 'a>(tick: Tick) -> Element<'a, Message> {
    let color: fn(&cosmic::Theme) -> iced::Color = match tick {
        Tick::Off => {
            return iced::widget::Space::new()
                .width(f32::from(design::LEADING_ICON_SIZE))
                .into();
        }
        Tick::On => design::accent_color,
        Tick::Fixed => design::muted_icon_color,
    };
    widget::icon(Icon::Check.handle())
        .size(design::LEADING_ICON_SIZE)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(color(theme)),
            }
        })))
        .into()
}

/// The button style of an option's row, as a menu's: the current choice is
/// said by its check mark, which each row leaves room for, and the only fill
/// is the row Enter takes or the pointer is over (see [`design::highlight`]).
///
/// `steered` is for a list whose keys come from the field that opened it:
/// whether this is the row they are on. The pointer moves that row, so it
/// draws nothing of its own there.
pub fn option_row_style(steered: Option<bool>) -> cosmic::theme::Button {
    let appearance =
        move |focused: bool, pointer: Pointer, disabled: bool, theme: &cosmic::Theme| {
            let on: iced::Color = theme.current_container().on.into();
            let text_color = if disabled {
                design::disabled_color(theme)
            } else {
                on
            };
            let current = !disabled && (focused || steered == Some(true));
            let pointer = match pointer {
                Pointer::Over if focused || steered.is_some() => Pointer::Away,
                pointer => pointer,
            };
            let background = design::highlight(theme, current, pointer);
            super::focus_ring(
                widget::button::Style {
                    background: background.map(iced::Background::Color),
                    border_radius: design::RADIUS_S.into(),
                    text_color: Some(text_color),
                    icon_color: Some(if background.is_some() {
                        text_color
                    } else {
                        design::muted_icon_color(theme)
                    }),
                    ..design::button_style()
                },
                current && theme.cosmic().is_high_contrast,
                theme,
            )
        };
    cosmic::theme::Button::Custom {
        active: Box::new(move |focused, theme| appearance(focused, Pointer::Away, false, theme)),
        disabled: Box::new(move |theme| appearance(false, Pointer::Away, true, theme)),
        hovered: Box::new(move |focused, theme| appearance(focused, Pointer::Over, false, theme)),
        pressed: Box::new(move |focused, theme| appearance(focused, Pointer::Down, false, theme)),
    }
}

impl<'a, Message: Clone + 'a> From<OptionRow<'a, Message>> for Element<'a, Message> {
    fn from(row: OptionRow<'a, Message>) -> Self {
        let OptionRow {
            title,
            description,
            tag,
            trailing,
            of_many,
            selected,
            steered,
            name,
            accessible_description,
            id,
            on_press,
        } = row;
        let two_line = description.is_some();
        let chosen = of_many
            .as_ref()
            .map_or(if selected { Tick::On } else { Tick::Off }, |row| row.tick);
        let icon = of_many.as_ref().and_then(|row| row.icon);
        let accessible_description =
            accessible_description.or_else(|| of_many.as_ref().and_then(|row| row.note.clone()));
        let title_widget: Element<'a, Message> = if let Some(row) = of_many {
            let matching: Vec<_> = row.matching.into_iter().collect();
            trailing_apart(
                fade_text(title.clone())
                    .class(if row.waits {
                        cosmic::theme::Text::Custom(design::muted_text)
                    } else {
                        cosmic::theme::Text::Default
                    })
                    .highlight(&matching, cosmic::theme::Text::Default),
                row.note
                    .map(|note| {
                        Element::from(
                            fade_text(note)
                                .size(design::text_description())
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                        )
                    })
                    .unwrap_or_else(|| widget::Space::new().into()),
                space::S,
                NAME_KEEPS,
            )
        } else if selected || two_line {
            design::heading(title.clone())
                .wrapping(iced::widget::text::Wrapping::None)
                .into()
        } else {
            design::body(title.clone())
                .wrapping(iced::widget::text::Wrapping::None)
                .into()
        };

        let title_line: Element<'a, Message> = if let Some(tag) = tag {
            widget::row::with_children(vec![title_widget, inline_tag(tag)])
                .spacing(space::XS + space::XXS)
                .align_y(Alignment::Center)
                .into()
        } else {
            title_widget
        };

        let label_column: Element<'a, Message> = if let Some(description) = description {
            widget::column::with_children(vec![
                title_line,
                design::option_description(description)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into()
        } else {
            widget::container(title_line)
                .class(design::transparent())
                .width(Length::Fill)
                .into()
        };

        let body = widget::row::with_capacity(4)
            .push_maybe(icon.map(|icon| {
                super::icon_slot(widget::icon(icon.handle()).size(design::ROW_ICON_SIZE))
            }))
            .push(label_column)
            .push_maybe(trailing)
            .push(tick(chosen))
            .spacing(space::S)
            .align_y(Alignment::Center)
            .width(Length::Fill);

        let content: Element<'a, Message> = if two_line {
            body.into()
        } else {
            widget::container(body)
                .class(design::transparent())
                .center_y(Length::Fill)
                .width(Length::Fill)
                .into()
        };
        let mut button = widget::button::custom(content)
            .name(name.unwrap_or(title))
            .selected(selected)
            .class(option_row_style(steered))
            .width(Length::Fill)
            .on_press_maybe(on_press);

        button = if two_line {
            button.padding([space::XS + space::XXS, design::POPOVER_ROW_INSET_X])
        } else {
            button
                .padding([0.0, design::POPOVER_ROW_INSET_X])
                .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
        };

        if let Some(id) = id {
            button = button.id(id);
        }
        if let Some(desc) = accessible_description {
            button = button.description(desc);
        } else if selected {
            button = button.description("Selected");
        }
        button.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The current choice is said by its check mark alone, so the one fill in
    /// a menu is the row Enter takes. A steered list's pointer moves that row
    /// and draws nothing of its own.
    #[test]
    fn only_the_row_enter_takes_is_filled() {
        for (name, theme) in design::every_theme() {
            let styles = |steered| match option_row_style(steered) {
                cosmic::theme::Button::Custom {
                    active, hovered, ..
                } => (active, hovered),
                _ => panic!("a custom style"),
            };
            let chosen = Some(iced::Background::Color(design::chosen_fill(&theme)));
            let (active, hovered) = styles(None);
            assert_eq!(active(false, &theme).background, None, "{name}");
            assert_eq!(active(true, &theme).background, chosen, "{name}");
            assert_eq!(hovered(true, &theme).background, chosen, "{name}");
            let pointed = hovered(false, &theme).background;
            assert!(pointed.is_some() && pointed != chosen, "{name}");
            let (active, hovered) = styles(Some(true));
            assert_eq!(active(false, &theme).background, chosen, "{name}");
            assert_eq!(hovered(false, &theme).background, chosen, "{name}");
            let (active, hovered) = styles(Some(false));
            assert_eq!(active(false, &theme).background, None, "{name}");
            assert_eq!(hovered(false, &theme).background, None, "{name}");
        }
    }
}
