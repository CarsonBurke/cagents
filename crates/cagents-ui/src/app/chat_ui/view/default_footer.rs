//! The line below a chat's model or permission choices that says what new
//! chats start with, and makes this chat's choice the default or removes it.

use super::super::make_default::{DefaultFooter, Press};
use super::*;

/// The footer's button: one control in two states, so the keyboard stays on
/// it.
fn button_id(card: CardId) -> widget::Id {
    card_control_id(card, "chat-make-default")
}

impl DefaultFooter {
    /// The button the keyboard can go to and press, where there is one.
    pub(in crate::app::chat_ui) fn control(&self, card: CardId) -> Option<widget::Id> {
        match self.press {
            Some(Press::Make | Press::Remove) => Some(button_id(card)),
            Some(Press::Elsewhere(_)) | None => None,
        }
    }

    pub(in crate::app::chat_ui) fn view<'a>(self, target: Target) -> Element<'a, Message> {
        let id = button_id(target.card);
        let button: Option<Element<'a, Message>> = self.press.map(|press| match press {
            Press::Make => crate::ui_controls::button::secondary("Make default")
                .id(id)
                .on_press(action(Action::MakeDefault(target, self.part)))
                .into(),
            Press::Remove => crate::ui_controls::button::quiet("Remove default")
                .id(id)
                .on_press(action(Action::RemoveDefault(target, self.part)))
                .into(),
            Press::Elsewhere(why) => crate::ui_controls::button::secondary("Make default")
                .id(id)
                .disabled_reason(why)
                .into(),
        });
        let text = design::caption(self.text)
            .live(Live::Polite)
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
        // As far from the menu's edge as from the rule above it.
        .padding(iced::Padding {
            top: space::XXS,
            right: design::POPOVER_ROW_INSET_X,
            bottom: space::S,
            left: design::POPOVER_ROW_INSET_X,
        })
        .into()
    }
}
