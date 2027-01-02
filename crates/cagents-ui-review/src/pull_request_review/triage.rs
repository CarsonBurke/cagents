//! Going through a list of pull requests with the keyboard: the comment box
//! has it as each one opens, Enter sends what is in it to the agent that made
//! the pull request, and the next one opens.
use super::{
    discussion_ui::{Action as Discussion, SEND_KEYS, popup_actions},
    *,
};
use crate::{
    candidates::{CommentOutcome, SentComment},
    interaction::{RichTip, focused_key, latin_key, tooltip},
    steward_ui,
};
use cosmic::iced::keyboard::{
    self, Key, Modifiers,
    key::{Named, Physical},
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

    /// What a key that no control took does while a list is gone through:
    /// the same as in the box, and on a file's changes, Escape goes back to
    /// the description.
    pub fn triage_key(&self, event: &keyboard::Event, enter_sends: bool) -> Option<Action> {
        if self.is_covered() {
            return None;
        }
        if self.selected.is_some() {
            let number = self.target.as_ref()?.pull_request.number;
            return matches!(
                event,
                keyboard::Event::KeyPressed {
                    key: Key::Named(Named::Escape),
                    modifiers,
                    ..
                } if modifiers.is_empty()
            )
            .then_some(Action::ShowDescription(number));
        }
        key_action(event, enter_sends, self.answer_is_empty()).map(Action::Discussion)
    }

    /// What the steward key does with the pull request now, if anything.
    pub(super) fn steward_toggle(&self) -> Option<steward_ui::Command> {
        let open = self
            .target
            .as_ref()
            .is_some_and(|target| target.pull_request.state.0 == "OPEN");
        let item = self.queue_item().filter(|_| open)?;
        let queue = self.steward.as_deref()?;
        steward_ui::toggle_if(queue, &[item], |_| self.steward_takes(queue))
    }

    /// Carries out what the box or its keys ask for, other than edits.
    pub(super) fn triage(&mut self, action: Discussion) {
        let effect = match action {
            Discussion::Send => {
                if self.answer_is_blank() {
                    Triage::GoOn { forward: true }
                } else if let Some(target) = self.target.clone().filter(|_| self.can_send_answer())
                {
                    Triage::Send(AgentAsk {
                        target,
                        text: self.take_comment(),
                    })
                } else {
                    self.explain_unsendable();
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

    /// `editor`, the box, with its keys while a list is gone through. Up and
    /// Down move the caret once something is written.
    pub(super) fn triage_keys<'a>(
        &self,
        editor: impl Into<Element<'a, Discussion>>,
        enter_sends: bool,
    ) -> Element<'a, Discussion> {
        let blank = self.answer_is_empty();
        focused_key(editor, move |event| key_action(event, enter_sends, blank))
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
                (!self.answer_is_blank() && self.can_send_answer()).then_some(Discussion::Send),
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
                            (self.can_write_comment() && !self.is_handing_over())
                                .then_some(Discussion::AskAgent),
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
                            .push(button("Put back in the box").on_press_maybe(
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

/// What a key does as a list is gone through, other than write in the box.
fn key_action(event: &keyboard::Event, enter_sends: bool, blank: bool) -> Option<Discussion> {
    let keyboard::Event::KeyPressed {
        key,
        physical_key,
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    let action = pressed(key, *physical_key, *modifiers, enter_sends, blank)?;
    // A key held down goes on reading, but not past what nobody has read.
    Some(
        if *repeat && !matches!(action, Discussion::TurnPage { .. }) {
            Discussion::HeldKey
        } else {
            action
        },
    )
}

fn pressed(
    key: &Key,
    physical_key: Physical,
    modifiers: Modifiers,
    enter_sends: bool,
    blank: bool,
) -> Option<Discussion> {
    let plain = modifiers.is_empty();
    match key.as_ref() {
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
        _ if modifiers == Modifiers::ALT && latin_key(key, physical_key) == Some('s') => {
            Some(Discussion::ToggleSteward)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::candidates::steward::Request;
    use cosmic::iced::{keyboard::key::NativeCode, widget::text_editor};

    fn opening() -> State {
        let mut state = test_support::state().0.with_descriptions(true);
        drop(state.update(Action::Open(test_support::target(1))));
        drop(state.take_effects());
        state
    }

    fn open() -> State {
        let mut state = opening();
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

    /// The person begins to write as the pull request opens. None of that is
    /// lost, sent or not, and it keeps them from nothing.
    #[test]
    fn what_is_typed_before_the_pull_request_loads_is_kept_and_can_be_sent() {
        let mut state = opening();
        write(&mut state, "Split this");
        assert!(!state.waits_for_draft());
        let effects = send(&mut state, Discussion::Send);
        let [Effect::Triage(Triage::Send(ask))] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert_eq!(ask.text, "Split this");
        assert_eq!(
            send(&mut state, Discussion::Send),
            [Effect::Triage(Triage::GoOn { forward: true })]
        );

        // Another opened meanwhile leaves it where it was written.
        write(&mut state, "Rename it");
        drop(state.update(Action::Open(test_support::target(2))));
        assert_eq!(state.answer_text(), "");
        assert!(state.restart_blocker().is_some());
        drop(state.update(Action::Open(test_support::target(1))));
        assert_eq!(state.answer_text(), "Rename it");

        // It goes on from what was kept there from last time.
        let mut before = open();
        write(&mut before, "From last time");
        state.restore_drafts(before.local_drafts(), None);
        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        assert_eq!(state.answer_text(), "From last time\n\nRename it");
    }

    /// The box shows what was kept from last time before it can be changed.
    /// Typing goes on from it, and it is never sent in part.
    #[test]
    fn typing_goes_on_from_a_kept_comment_before_the_pull_request_loads() {
        let mut before = open();
        write(&mut before, "Fix the");
        let mut state = opening();
        state.restore_drafts(before.local_drafts(), None);
        assert_eq!(state.answer_text(), "Fix the");
        assert!(send(&mut state, Discussion::Send).is_empty());
        assert!(!state.discussion.has_early_text());
        write(&mut state, " loop");
        assert_eq!(state.answer_text(), "Fix the loop");
        assert!(send(&mut state, Discussion::Send).is_empty());

        test_support::finish_load(&mut state, test_support::loaded(Vec::new(), Vec::new()));
        assert_eq!(state.answer_text(), "Fix the loop");
        drop(state.take_effects());
        let effects = send(&mut state, Discussion::Send);
        let [Effect::Triage(Triage::Send(ask))] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert_eq!(ask.text, "Fix the loop");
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

    fn key(key: Named, modifiers: Modifiers, repeat: bool) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key: Key::Named(key),
            modified_key: Key::Named(key),
            physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }
    }

    #[test]
    fn keys_go_on_only_from_an_empty_box() {
        let none = Modifiers::empty();
        let down = key(Named::ArrowDown, none, false);
        assert!(matches!(
            key_action(&down, true, true),
            Some(Discussion::GoOn { forward: true })
        ));
        assert!(key_action(&down, true, false).is_none());
        let held = key(Named::PageDown, none, true);
        assert!(matches!(
            key_action(&held, true, false),
            Some(Discussion::TurnPage { forward: true })
        ));
        let enter = key(Named::Enter, none, false);
        assert!(matches!(
            key_action(&enter, true, false),
            Some(Discussion::Send)
        ));
        assert!(key_action(&enter, false, false).is_none());
        assert!(key_action(&key(Named::Enter, Modifiers::SHIFT, false), true, false).is_none());
        assert!(matches!(
            key_action(&key(Named::Enter, none, true), true, true),
            Some(Discussion::HeldKey)
        ));
    }

    #[test]
    fn the_keys_work_before_the_pull_request_has_loaded_and_from_a_file() {
        let mut state = opening();
        assert!(state.answer_id().is_none());
        assert!(state.triage_id().is_some());
        let none = Modifiers::empty();
        assert!(matches!(
            state.triage_key(&key(Named::Enter, none, false), true),
            Some(Action::Discussion(Discussion::Send))
        ));
        assert_eq!(
            send(&mut state, Discussion::Send),
            [Effect::Triage(Triage::GoOn { forward: true })]
        );

        state.selected = Some(RepoPath::parse("a.rs").unwrap());
        assert!(
            state
                .triage_key(&key(Named::Enter, none, false), true)
                .is_none()
        );
        assert!(matches!(
            state.triage_key(&key(Named::Escape, none, false), true),
            Some(Action::ShowDescription(1))
        ));
    }
}
