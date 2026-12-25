//! Find's bar above the transcript: the text, which match the reader is at in
//! a message and which message that is, of how many, and, where a search
//! leaves something out, a line saying so.
//! The matches are listed under it, newest first, so that down is always to
//! an older one.
use super::*;
use find_navigation::{
    Place, Spoken,
    whole::{Held, Missing},
};

/// Below this width of the pane the bar gives the count in figures only.
const ROOMY: f32 = 560.0;

impl Runtime {
    pub(super) fn find_bar(&self, width: f32) -> Option<Element<'_, Message>> {
        let query = self.find_input_text()?;
        let target = self.target;
        // Enter and Escape are answered by the field that holds the keyboard,
        // however it got there: a click, Ctrl+F or the Previous and Next
        // buttons handing it back.
        let mut field = crate::ui_controls::field::search("Find in chat", query)
            .id(card_control_id(target.card, "chat-find"))
            .on_input(move |query| action(Action::FindInput(target, query)))
            .width(Length::Fill);
        if !query.is_empty() {
            field = field.trailing_icon(crate::ui_controls::field::clear(action(
                Action::FindInput(target, String::new()),
            )));
        }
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
        let roomy = width >= ROOMY;
        let count = self.find_counted(roomy);
        let whole = &self.find_navigation.whole;
        let has_matches = self.find_error().is_none()
            && (whole.len() > 0
                || whole.count().is_some_and(|(_, len)| len > 0)
                || whole.more().is_some());
        let mut bar_cells = vec![field];
        if !count.is_empty() {
            bar_cells.push(crate::interaction::tooltip(
                design::caption(count)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .align_x(Alignment::End),
                self.find_count_tip(),
            ));
        }
        bar_cells.extend([
            crate::ui_controls::icon_button(Icon::ChevronUp, crate::interaction::find_tips::up())
                .dense()
                .on_press_maybe(has_matches.then(|| action(Action::FindNext(target, true))))
                .into(),
            crate::ui_controls::icon_button(
                Icon::ChevronDown,
                crate::interaction::find_tips::down(),
            )
            .dense()
            .on_press_maybe(has_matches.then(|| action(Action::FindNext(target, false))))
            .into(),
            crate::ui_controls::icon_button(
                Icon::Close,
                crate::interaction::find_tips::close_here(),
            )
            .dense()
            .on_press(action(Action::CloseFind(target)))
            .into(),
        ]);
        let bar = widget::row::with_children(bar_cells)
            .align_y(Alignment::Center)
            .spacing(step::GAP_XS);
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

    /// Which match the reader is at in a message or step that holds several, and
    /// which of those that hold the text it is, of how many in the whole
    /// conversation.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn find_count(&self) -> String {
        self.find_counted(true)
    }
    /// The same, in figures only where the pane isn't `roomy`.
    pub(in crate::app::chat_ui) fn find_counted(&self, roomy: bool) -> String {
        if self.find_navigation.draft.is_some() {
            return "Searching…".to_owned();
        }
        let whole = &self.find_navigation.whole;
        if self.find.as_ref().is_none_or(|query| query.is_empty()) || self.find_error().is_some() {
            return String::new();
        }
        // Commands and steps are no messages.
        let row = if whole.apart().1 > 0 && whole.more().is_none() {
            "result"
        } else {
            "message"
        };
        let (rank, len) = match whole.count() {
            None => return "Searching…".to_owned(),
            Some((_, 0)) if whole.more().is_some() => return "0 in messages".to_owned(),
            Some((_, 0)) => return "No matches".to_owned(),
            Some((None, 1)) => return format!("1 {row}"),
            Some((None, len)) => return format!("{len} {row}s"),
            Some((Some(rank), len)) => (rank, len),
        };
        match (self.find_here(), roomy) {
            (Some((at, of)), true) => format!("{at} of {of} in {row} {rank} of {len}"),
            (Some((at, of)), false) => format!("{at}/{of} · {rank}/{len}"),
            (None, true) => format!("{row} {rank} of {len}"),
            (None, false) => format!("{rank}/{len}"),
        }
    }
    /// The count in full, as its tooltip says it.
    pub(in crate::app::chat_ui) fn find_count_tip(&self) -> String {
        if self.find_navigation.draft.is_some() {
            return "Messages that contain this text".to_owned();
        }
        let whole = &self.find_navigation.whole;
        let (said, steps) = whole.apart();
        if whole.count().is_none() || said + steps == 0 {
            return "Messages that contain this text".to_owned();
        }
        let counted = |count: usize, one: &str| match count {
            1 => format!("1 {one}"),
            _ => format!("{count} {one}s"),
        };
        let held = match (said, steps) {
            (said, 0) => counted(said, "message"),
            (0, steps) => counted(steps, "step"),
            _ => format!(
                "{} and {}",
                counted(said, "message"),
                counted(steps, "step")
            ),
        };
        let held = if said + steps == 1 {
            format!("{held} contains this text.")
        } else {
            format!("{held} contain this text, newest first.")
        };
        let Some((at, of)) = self.find_here() else {
            return held;
        };
        let of = (of.strip_suffix('+')).map_or_else(|| of.clone(), |of| format!("{of} or more"));
        let row = if whole.current().is_none_or(|hit| hit.said()) {
            "message"
        } else {
            "step"
        };
        format!("Match {at} of {of} in this {row}. {held}")
    }

    /// What is said of the search once it has come to something: the count,
    /// and what it leaves out or why it failed. Nothing of a search that goes
    /// on, which each letter typed starts anew.
    pub(in crate::app::chat_ui) fn find_said(&self) -> Option<String> {
        let mut spoken = self.find_navigation.spoken.borrow_mut();
        if self.find_navigation.draft.is_some() {
            return None;
        }
        let Some(query) = self.find.as_deref().filter(|query| !query.is_empty()) else {
            *spoken = None;
            return None;
        };
        spoken.take_if(|spoken| spoken.query != query);
        let whole = &self.find_navigation.whole;
        if self.find_error().is_some() || (whole.settled() && !whole.awaits_first()) {
            let at = Place {
                item: whole.current().map(|hit| hit.item.clone()),
                here: self.find_here().map(|(at, _)| at),
                found: whole.len() > 0,
                note: self.find_note().map(|(says, _)| says),
            };
            if let Some(spoken) = spoken.as_mut().filter(|spoken| !spoken.at.left_for(&at)) {
                spoken.at.here = at.here.or(spoken.at.here);
            } else {
                let count = Some(self.find_counted(true)).filter(|count| !count.is_empty());
                let words = match (count, &at.note) {
                    (Some(count), Some(note)) => format!("{count}. {note}"),
                    (Some(count), None) => count,
                    (None, Some(note)) => note.clone(),
                    (None, None) => return None,
                };
                *spoken = Some(Spoken {
                    query: query.to_owned(),
                    at,
                    words,
                });
            }
        }
        spoken.as_ref().map(|spoken| spoken.words.clone())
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
