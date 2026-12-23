//! The line below a chat's model or permission choices that says what new
//! chats start with, and makes this chat's choice the default.

use super::super::make_default::{DefaultFooter, Press};
use super::*;

impl DefaultFooter {
    pub(in crate::app::chat_ui) fn view<'a>(self, target: Target) -> Element<'a, Message> {
        // One control in two states, so the keyboard stays on it.
        let id = card_control_id(target.card, "chat-make-default");
        let made = self.press == Some(Press::Undo);
        let button: Option<Element<'a, Message>> = self.press.map(|press| match press {
            Press::Make => crate::ui_controls::button::secondary("Make default")
                .id(id)
                .on_press(action(Action::MakeDefault(target, self.part)))
                .into(),
            Press::Undo => crate::ui_controls::button::quiet("Undo")
                .id(id)
                .on_press(action(Action::UndoDefault(target)))
                .into(),
            Press::Elsewhere(why) => crate::ui_controls::button::secondary("Make default")
                .id(id)
                .disabled_reason(why)
                .into(),
        });
        let text = design::caption(self.text)
            .live(if made { Live::Polite } else { Live::Off })
            .class(cosmic::theme::Text::Custom(if self.warns {
                design::warning_text
            } else {
                design::muted_text
            }))
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill);
        widget::container(
            widget::row::with_children(std::iter::once(text.into()).chain(button))
                .spacing(step::GAP_M)
                .align_y(Alignment::Center),
        )
        .padding([space::XXS, design::POPOVER_ROW_INSET_X])
        .into()
    }
}
