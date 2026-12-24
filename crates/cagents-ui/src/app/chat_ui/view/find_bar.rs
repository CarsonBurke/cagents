//! Find's bar above the transcript: the text, which match the reader is at
//! of how many, and, where a search leaves something out, a line saying so.
//! The matches are listed under it, newest first, so that down is always to
//! an older one.
use super::*;
use find_navigation::whole::{Held, Missing};

impl Runtime {
    pub(super) fn find_bar(&self) -> Option<Element<'_, Message>> {
        let query = self.find.as_ref()?;
        let target = self.target;
        // Enter and Escape are answered by the field that holds the keyboard,
        // however it got there: a click, Ctrl+F or the Previous and Next
        // buttons handing it back.
        let mut field = crate::ui_controls::field::search("Find in chat", query)
            .id(card_control_id(target.card, "chat-find"))
            .on_input(move |query| action(Action::Find(target, query)))
            .width(Length::Fill);
        if self.find_list().is_some() {
            field = field.combobox(find_list::list_id(target.card), self.find_active_row());
        }
        let field = crate::interaction::focused_key(field, move |event| {
            let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } = event
            else {
                return None;
            };
            let chord = modifiers.control() || modifiers.alt() || modifiers.logo();
            Some(action(match key {
                keyboard::key::Named::Escape => Action::LeaveFind(target),
                _ if chord => return None,
                keyboard::key::Named::Enter if modifiers.shift() => Action::FindNext(target, true),
                keyboard::key::Named::Enter => Action::FindEnter(target),
                _ if modifiers.shift() => return None,
                keyboard::key::Named::ArrowUp => Action::FindArrow(target, true),
                keyboard::key::Named::ArrowDown => Action::FindArrow(target, false),
                _ => return None,
            }))
        });
        let count = self.find_count();
        // Wide enough for most counts, so the buttons stay put as it changes.
        let width = design::caption_width_bound("000 of 000").max(if count.is_empty() {
            0.0
        } else {
            design::caption_width_bound(&count)
        });
        let count = crate::interaction::tooltip(
            design::caption(count)
                .width(Length::Fixed(width))
                .align_x(Alignment::End),
            match self.find_navigation.whole.apart() {
                (_, 0) => "Messages that contain this text".to_owned(),
                (said, steps) => {
                    format!("{said} in messages, {steps} in commands and their output")
                }
            },
        );
        let bar = widget::row::with_children(vec![
            field,
            count,
            small_icon(
                Icon::ChevronUp,
                crate::interaction::find_tips::newer(),
                Action::FindNext(target, true),
            ),
            small_icon(
                Icon::ChevronDown,
                crate::interaction::find_tips::older(),
                Action::FindNext(target, false),
            ),
            small_icon(
                Icon::Close,
                crate::interaction::find_tips::close_here(),
                Action::CloseFind(target),
            ),
        ])
        .align_y(Alignment::Center)
        .spacing(step::GAP_S);
        let Some((says, offers)) = self.find_note() else {
            return Some(bar.into());
        };
        let mut note = vec![design::caption(says).width(Length::Fill).into()];
        note.extend(offers.map(|(label, press)| {
            crate::ui_controls::button::quiet(label)
                .on_press(action(press))
                .into()
        }));
        let note = widget::row::with_children(note)
            .align_y(Alignment::Center)
            .spacing(step::GAP_S);
        Some(
            widget::column::with_children(vec![bar.into(), note.into()])
                .spacing(step::GAP_S)
                .into(),
        )
    }

    /// Which match the reader is at, of how many in the whole conversation.
    pub(in crate::app::chat_ui) fn find_count(&self) -> String {
        let whole = &self.find_navigation.whole;
        if self.find.as_ref().is_none_or(|query| query.is_empty()) || self.find_error().is_some() {
            return String::new();
        }
        match whole.count() {
            None => "Searching…".to_owned(),
            Some((_, 0)) if whole.more().is_some() => "No messages".to_owned(),
            Some((_, 0)) => "No matches".to_owned(),
            Some((Some(rank), len)) => format!("{rank} of {len}"),
            Some((None, 1)) => "1 match".to_owned(),
            Some((None, len)) => format!("{len} matches"),
        }
    }

    /// What the search leaves out, or where a match that is not drawn is, and
    /// what can be done about it.
    pub(in crate::app::chat_ui) fn find_note(
        &self,
    ) -> Option<(String, Option<(&'static str, Action)>)> {
        if self.find.as_ref().is_none_or(|query| query.is_empty()) {
            return None;
        }
        let target = self.target;
        if let Some(error) = self.find_error() {
            return Some((
                error.to_owned(),
                Some(("Try again", Action::FindRetry(target))),
            ));
        }
        let whole = &self.find_navigation.whole;
        let again = Some(("Try again", Action::FindTryAgain(target)));
        if whole.unreached() {
            return Some((
                "This match couldn't be brought into view.".to_owned(),
                again,
            ));
        }
        if let Some(held) = whole.held() {
            let says = match held {
                Held::Next => {
                    "This is the newest match. Reading earlier messages to find the oldest…"
                }
                Held::Previous => "Reading earlier messages to find an older match…",
            };
            return Some((says.to_owned(), None));
        }
        if let Some(hit) = whole.current()
            && let Some(words) = &hit.hidden
        {
            return Some((
                format!("In the part of this output that isn't shown: \"{words}\""),
                self.find_output_copy(&hit.item)
                    .map(|copy| ("Copy output", copy)),
            ));
        }
        let missing = whole.missing(Instant::now()).map(|missing| match missing {
            Missing::Reading => ("Reading earlier messages…".to_owned(), None),
            Missing::Unread(since) => (
                match since.and_then(crate::ui_controls::recorded_ms) {
                    Some(since) => format!(
                        "Messages before {} couldn't be read, so they aren't searched.",
                        crate::ui_controls::Calendar::now().date(since)
                    ),
                    None => {
                        "Earlier messages couldn't be read, so they aren't searched.".to_owned()
                    }
                },
                again.clone(),
            ),
            Missing::NeedsResume => (
                "Older messages load when the chat is resumed. They aren't searched.".to_owned(),
                None,
            ),
            Missing::Older => (
                "Only the loaded part is searched. This chat runs on an older version of cagents."
                    .to_owned(),
                None,
            ),
            Missing::Unconnected => (
                "Only the loaded part is searched until this chat connects.".to_owned(),
                None,
            ),
            Missing::Failed => (
                "Only the loaded part is searched.".to_owned(),
                again.clone(),
            ),
        });
        missing.or_else(|| {
            (whole.settled()
                && whole.apart() == (0, 0)
                && self.selected_subagent.is_none()
                && !self.snapshot.subagents.is_empty())
            .then(|| {
                (
                    "Agents' own chats aren't searched. Open one to search it.".to_owned(),
                    None,
                )
            })
        })
    }

    /// Copies the whole output of `item`, as its row's own Copy does.
    fn find_output_copy(&self, item: &str) -> Option<Action> {
        let item = self.find_item(item)?;
        let row = self.row_target(item);
        Some(match self.excerpted_output_source(item) {
            Some(source) => Action::CopyStep(self.target, row, CopyPart::Output, source),
            None => Action::Copy(self.target, row, CopyPart::Output),
        })
    }
}
