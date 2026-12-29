//! The frame a bot's page and the form that edits it share: a centred column
//! under the bot's name, whose sections are Settings' own groups.

use super::*;

/// The widest the column grows, so a control stays near its name.
const WIDTH: f32 = 720.0;

/// The bot's mark beside its name.
const CHIP: f32 = 24.0;

/// The narrowest a name may become beside its buttons before they move
/// beneath it.
pub(super) const NAME_MIN_WIDTH: f32 = 160.0;

/// Centres `content` in the pane, no wider than a page grows, inside the
/// gutters `width` leaves room for, and clear of what is above and beneath it.
pub(super) fn column<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    width: f32,
    top: f32,
    bottom: f32,
) -> widget::Container<'a, Message, cosmic::Theme> {
    let gutter = if width < COMPACT_HEADER_WIDTH {
        space::M
    } else {
        space::XL
    };
    widget::container(
        widget::container(content)
            .width(Length::Fill)
            .max_width(WIDTH),
    )
    .center_x(Length::Fill)
    .padding(cosmic::iced::Padding {
        top,
        right: gutter,
        bottom,
        left: gutter,
    })
}

/// The bot's mark and name, with what can be done to it at the end of the
/// line, or beneath the name where the line can't hold both.
pub(super) fn title_row<'a>(
    name: impl Into<String>,
    controls: Vec<Element<'a, Action>>,
) -> Element<'a, Action> {
    let name = name.into();
    let chip = crate::sidebar::bot_chip(&name, CHIP, false);
    headed(
        widget::row::with_children(vec![
            chip,
            crate::design::display(name).width(Length::Fill).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
        controls,
    )
}

/// The line that heads a page about no bot in particular, in the same place.
pub(super) fn heading<'a>(
    name: &'static str,
    controls: Vec<Element<'a, Action>>,
) -> Element<'a, Action> {
    headed(crate::design::display(name).width(Length::Fill), controls)
}

fn headed<'a>(
    name: impl Into<Element<'a, Action>>,
    controls: Vec<Element<'a, Action>>,
) -> Element<'a, Action> {
    crate::ui_controls::labeled_controls(name, controls)
        .min_label(NAME_MIN_WIDTH)
        .label_gap(space::M)
        .spacing(space::S)
        .into()
}
