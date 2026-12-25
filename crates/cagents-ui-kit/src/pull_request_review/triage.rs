//! Going through a list of pull requests with the keyboard: the comment box
//! has it as each one opens, Enter sends what is in it to the agent that made
//! the pull request, and the next one opens.
use super::{
    discussion_ui::{Action as Discussion, SEND_KEYS, popup_actions},
    *,
};
use crate::{
    candidates::{CommentOutcome, SentComment},
    interaction::{RichTip, latin_key, tooltip},
    steward_ui,
};
use cosmic::iced::{
    keyboard::{Key, Modifiers, key::Named},
    widget::text_editor::{Binding, KeyPress, Status},
};
use uuid::Uuid;

const STEWARD_KEYS: &str = "Alt+S";

/// How the comment box answers a pull request, as the shell knows it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Answering<'a> {
    /// Whether Enter alone sends, while the pull request is one of a list
    /// being gone through; `None` for one opened by itself.
    pub list: Option<bool>,
    /// The last comment sent from here that didn't surely arrive.
    pub kept: Option<&'a SentComment>,
}

/// What the shell does as the person goes through a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Triage {
    /// Send this to the agent that made the pull request, and go on.
    Send(AgentAsk),
    /// Open the next one, or the one before.
    GoOn { forward: bool },
    /// Give the keyboard back to the list.
    Back,
    /// Forget this comment, which the person took back or let go of.
    DropComment(Uuid),
}

impl State {
    /// Whether leaving this pull request only waits for its draft to be
    /// saved, which is about to be.
    pub fn is_saving_draft(&self) -> bool {
        self.waits_for_draft() && self.unsaved_draft_reason().is_none() && !self.write_holds()
    }

    /// The address of the pull request open, and what its comment box holds
    /// once it takes text.
    pub fn answer(&self) -> Option<(&Url, String)> {
        let url = &self.target.as_ref()?.pull_request.url;
        self.can_write_comment()
            .then(|| (url, self.written_comment()))
    }

    /// What the steward key does with the pull request now, if anything.
    fn steward_toggle(&self) -> Option<steward_ui::Command> {
        let open = self
            .target
            .as_ref()
            .is_some_and(|target| target.pull_request.state.0 == "OPEN");
        let item = self.queue_item().filter(|_| open)?;
        steward_ui::toggle(self.steward.as_deref()?, &[item])
    }

    /// Carries out what the box or its keys ask for, other than edits.
    pub(super) fn triage(&mut self, action: Discussion) {
        let effect = match action {
            Discussion::Send => {
                if self.answer_is_blank() {
                    Triage::GoOn { forward: true }
                } else if let Some(target) = self
                    .target
                    .clone()
                    .filter(|_| self.can_write_comment() && !self.is_handing_over())
                {
                    Triage::Send(AgentAsk {
                        target,
                        text: self.take_comment(),
                    })
                } else {
                    return;
                }
            }
            Discussion::GoOn { forward } => Triage::GoOn { forward },
            Discussion::BackToList => Triage::Back,
            Discussion::DropComment(comment) => Triage::DropComment(comment),
            Discussion::PutBack { comment, text } => {
                if !self.put_back_comment(&text) {
                    return;
                }
                match comment {
                    Some(comment) => Triage::DropComment(comment),
                    None => return,
                }
            }
            Discussion::ToggleSteward => {
                self.effects
                    .extend(self.steward_toggle().map(Effect::Steward));
                return;
            }
            _ => return,
        };
        self.effects.push(Effect::Triage(effect));
    }

    /// The keys of the box while a list is gone through. Up and Down move the
    /// caret once something is written.
    pub(super) fn triage_keys<'a>(
        &self,
        editor: crate::ui_controls::field::TextEditor<'a, Discussion>,
        enter_sends: bool,
    ) -> crate::ui_controls::field::TextEditor<'a, Discussion> {
        let blank = self.answer_is_empty();
        editor.key_binding(move |press| match pressed(&press, enter_sends, blank) {
            Some(action) => Some(Binding::Custom(action)),
            None => Binding::from_key_press(press),
        })
    }

    /// The controls beneath the box while a list is gone through. `post` puts
    /// the comment on GitHub instead.
    pub(super) fn triage_actions<'a>(
        &self,
        post: Element<'a, Discussion>,
        enter_sends: bool,
    ) -> Element<'a, Discussion> {
        let send = tooltip(
            crate::ui_controls::button::primary("Send").on_press_maybe(
                (!self.answer_is_blank() && self.can_write_comment()).then_some(Discussion::Send),
            ),
            RichTip::new("Sends this to the agent that made it, and goes to the next one")
                .shortcut(if enter_sends { "Enter" } else { SEND_KEYS }),
        );
        let steward = self.steward_toggle().map(|command| {
            let again = self.is_stewarded();
            let (label, tip) = steward_ui::toggle_words(&command, again);
            tooltip(
                crate::ui_controls::button::quiet(label).on_press(Discussion::ToggleSteward),
                RichTip::new(tip).shortcut(STEWARD_KEYS),
            )
        });
        widget::row::with_capacity(2)
            .push_maybe(steward)
            .push(popup_actions(post, send))
            .align_y(Alignment::Center)
            .into()
    }

    /// What became of the last comment sent from here, over the box: one that
    /// surely failed is in it again, and one that may have arrived only goes
    /// back there if the person says so.
    pub(super) fn kept_comment(&self, kept: &SentComment) -> Option<Element<'_, Discussion>> {
        let said = |text: String| {
            design::caption(text)
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
        };
        let button = crate::ui_controls::button::quiet::<Discussion>;
        match &kept.outcome {
            CommentOutcome::Sending => None,
            CommentOutcome::NotSent(why) => Some(
                widget::row::with_capacity(2)
                    .push(said(format!("This wasn’t sent: {why}")))
                    .push(tooltip(
                        button("Put in a chat").on_press_maybe(
                            (!self.is_handing_over()).then_some(Discussion::AskAgent),
                        ),
                        "Puts this in a chat with an agent, where you send it",
                    ))
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            ),
            CommentOutcome::Unsure(why) => Some(
                widget::column::with_capacity(2)
                    .push(
                        widget::row::with_capacity(3)
                            .push(said(format!("This may not have arrived: {why}")))
                            .push(button("Put it back").on_press_maybe(
                                self.can_write_comment().then(|| Discussion::PutBack {
                                    comment: Some(kept.id),
                                    text: kept.text.clone(),
                                }),
                            ))
                            .push(button("Discard").on_press(Discussion::DropComment(kept.id)))
                            .spacing(space::S)
                            .align_y(Alignment::Center),
                    )
                    .push(
                        design::body(kept.text.clone())
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .ellipsize(iced::advanced::text::Ellipsize::End(
                                iced::advanced::text::EllipsizeHeightLimit::Lines(3),
                            ))
                            .width(Length::Fill),
                    )
                    .spacing(space::XS)
                    .into(),
            ),
        }
    }
}

/// What a key in the box does other than write.
fn pressed(press: &KeyPress, enter_sends: bool, blank: bool) -> Option<Discussion> {
    if !matches!(press.status, Status::Focused { .. }) {
        return None;
    }
    let modifiers = press.modifiers;
    let plain = modifiers.is_empty();
    match press.key.as_ref() {
        Key::Named(Named::Enter)
            if (enter_sends && plain)
                || (modifiers.command() && !modifiers.shift() && !modifiers.alt()) =>
        {
            Some(Discussion::Send)
        }
        // Enter begins a line where it doesn't send, but not in an empty box.
        Key::Named(Named::Enter) if plain && blank => Some(Discussion::GoOn { forward: true }),
        Key::Named(Named::ArrowDown) if plain && blank => Some(Discussion::GoOn { forward: true }),
        Key::Named(Named::ArrowUp) if plain && blank => Some(Discussion::GoOn { forward: false }),
        // The box is a few lines tall; what there is to read is above it.
        Key::Named(Named::PageDown) if plain => Some(Discussion::TurnPage { forward: true }),
        Key::Named(Named::PageUp) if plain => Some(Discussion::TurnPage { forward: false }),
        Key::Named(Named::Escape) if plain => Some(Discussion::BackToList),
        _ if modifiers == Modifiers::ALT
            && latin_key(&press.key, press.physical_key) == Some('s') =>
        {
            Some(Discussion::ToggleSteward)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::candidates::steward::Request;
    use cosmic::iced::{keyboard::key, widget::text_editor};

    fn open() -> State {
        let mut state = test_support::state().0.with_descriptions(true);
        drop(state.update(Action::Open(test_support::target(1))));
        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        drop(state.take_effects());
        state
    }

    fn send(state: &mut State, action: Discussion) -> Vec<Effect> {
        drop(state.update(Action::Discussion(action)));
        state.take_effects()
    }

    fn write(state: &mut State, text: &str) {
        let paste = text_editor::Edit::Paste(Arc::new(text.to_owned()));
        send(
            state,
            Discussion::CommentBox(text_editor::Action::Edit(paste)),
        );
    }

    #[test]
    fn what_is_written_is_sent_and_an_empty_box_goes_on() {
        let mut state = open();
        assert_eq!(
            send(&mut state, Discussion::Send),
            [Effect::Triage(Triage::GoOn { forward: true })]
        );
        write(&mut state, "Split this");
        let effects = send(&mut state, Discussion::Send);
        let [Effect::Triage(Triage::Send(ask))] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert_eq!(ask.text, "Split this");
        assert_eq!(state.answer_text(), "");
    }

    #[test]
    fn a_comment_put_back_joins_what_was_written_since() {
        let mut state = open();
        write(&mut state, "And this");
        let comment = Uuid::from_u128(1);
        let effects = send(
            &mut state,
            Discussion::PutBack {
                comment: Some(comment),
                text: "Split this".into(),
            },
        );
        assert_eq!(effects, [Effect::Triage(Triage::DropComment(comment))]);
        assert_eq!(state.answer_text(), "Split this\n\nAnd this");
    }

    #[test]
    fn the_steward_key_marks_the_pull_request_open() {
        let mut state = open();
        assert!(send(&mut state, Discussion::ToggleSteward).is_empty());
        state.set_steward(Some(Arc::default()));
        assert!(matches!(
            &send(&mut state, Discussion::ToggleSteward)[..],
            [Effect::Steward(steward_ui::Command::Ask(
                Request::Mark { .. }
            ))]
        ));
    }

    #[test]
    fn keys_go_on_only_from_an_empty_box_that_has_the_keyboard() {
        let key = |key: Named, modifiers, is_focused: bool| KeyPress {
            key: Key::Named(key),
            modified_key: Key::Named(key),
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            modifiers,
            text: None,
            status: if is_focused {
                Status::Focused { is_hovered: false }
            } else {
                Status::Active
            },
        };
        let none = Modifiers::empty();
        let down = key(Named::ArrowDown, none, true);
        assert!(matches!(
            pressed(&down, true, true),
            Some(Discussion::GoOn { forward: true })
        ));
        assert!(pressed(&down, true, false).is_none());
        assert!(pressed(&key(Named::ArrowDown, none, false), true, true).is_none());
        assert!(matches!(
            pressed(&key(Named::PageDown, none, true), true, false),
            Some(Discussion::TurnPage { forward: true })
        ));
        let enter = key(Named::Enter, none, true);
        assert!(matches!(
            pressed(&enter, true, false),
            Some(Discussion::Send)
        ));
        assert!(pressed(&enter, false, false).is_none());
        assert!(pressed(&key(Named::Enter, Modifiers::SHIFT, true), true, false).is_none());
    }
}
