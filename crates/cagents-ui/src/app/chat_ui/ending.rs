//! How a turn ended badly, said once to someone who can't see the card that
//! says it.
//!
//! The card is a row of the transcript, which goes and comes back as it
//! scrolls, so nothing in it can be said as it appears. What is said here is
//! only what became of the chat in front of the reader: a chat opened on an
//! old failure says nothing of it by itself.
use super::*;

/// What a chat came to a stop on. The same one is never said twice.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cause {
    /// It needs a sign-in.
    SignIn,
    /// Nobody said whether the turn's work finished.
    Unknown,
    /// And whether signing in is what brought the chat to it.
    Unanswered(unanswered::Unanswered, bool),
    /// The failure with this key.
    Failure(String),
    Unexplained,
    CutOff,
}

/// How the chat is as it is drawn.
#[derive(Debug, Clone, Copy, Default)]
struct Now {
    connected: bool,
    busy: bool,
    /// Whether a message is on its way, which may yet come back.
    sending: bool,
    draft: bool,
    /// How many turns it had.
    turn: u64,
    /// When the last one ended, in milliseconds.
    ended: Option<u64>,
}

/// What was said of it since the pane came in view.
#[derive(Debug, Default)]
pub(super) struct Ending {
    /// What the chat stands stopped on, said or not.
    stands: Option<Cause>,
    /// Whether something the reader was there for can still end badly: a
    /// turn, a message on its way, the connection, a sign-in.
    watched: bool,
    /// How it was when last drawn.
    last: Now,
    /// When the pane came in view, in milliseconds, until a turn is seen to
    /// begin in it.
    since: Option<u64>,
    words: Option<String>,
}

impl Ending {
    /// Starts over for a pane that comes in view now.
    pub(super) fn seen_from_now() -> Self {
        Self {
            since: chat::now_ms(),
            ..Self::default()
        }
    }

    /// Has what the chat comes to next said, though no turn runs.
    pub(super) fn watch(&mut self) {
        self.watched = true;
    }

    /// What to say of a chat that is as `now` and stands stopped on
    /// `heading`, whose words are left out where something else says them.
    /// `called` is the chat's name, where the reader can't tell which it is.
    fn say(
        &mut self,
        now: Now,
        heading: Option<(Cause, Option<String>)>,
        called: Option<&str>,
    ) -> Option<String> {
        let last = std::mem::replace(&mut self.last, now);
        let running = now.connected && now.busy;
        // One can come and go between two frames, and a draft that starts has
        // its first one ahead.
        let began = running
            || (last.connected && now.connected && now.turn > last.turn)
            || (last.draft && !now.draft);
        if began {
            self.stands = None;
            self.words = None;
        }
        self.watched |= began
            || now.sending
            || (last.connected && !now.connected)
            // A draft comes to nothing by itself.
            || (now.draft && heading.is_none());
        // The turn drawn first can be from before the pane was put away, and
        // have ended since. Only for that one is the clock of the computer it
        // ran on asked, which can be another than this one's.
        if running {
            if last.connected && !last.busy {
                self.since = None;
            }
        } else if (began || last.busy)
            && now
                .ended
                .zip(self.since)
                .is_some_and(|(ended, since)| ended < since)
        {
            self.watched = false;
        }
        let Some((cause, words)) = heading.filter(|_| !running && !now.sending) else {
            self.words = None;
            return None;
        };
        if self.stands.as_ref() != Some(&cause) {
            // What takes the place of something said is news too.
            let news = self.watched || self.words.is_some();
            self.words = words.filter(|_| news).map(|words| match called {
                Some(called) => format!("{called}: {words}"),
                None => words,
            });
            self.watched = false;
            self.stands = Some(cause);
        }
        self.words.clone()
    }
}

impl Runtime {
    /// What is said of how the chat stopped, from the pane's own region.
    /// `sign_in` is the heading of the sign-in the pane asks for. A pane out
    /// of view is drawn as it was left, which is no news.
    pub(super) fn said_ending(&self, sign_in: Option<String>) -> Option<String> {
        if !self.is_visible() {
            return None;
        }
        let heading = sign_in
            .map(|heading| (Cause::SignIn, Some(heading)))
            .or_else(|| self.ending_heading());
        let now = Now {
            connected: self.connected(),
            busy: self.snapshot.busy,
            sending: self.sending(),
            draft: self.is_draft(),
            turn: self.snapshot.turn_generation,
            ended: self.snapshot.finished_at,
        };
        self.ending
            .borrow_mut()
            .say(now, heading, self.called.borrow().as_deref())
    }

    /// The heading of what the settled transcript ends on.
    fn ending_heading(&self) -> Option<(Cause, Option<String>)> {
        // One that can't be started has a card above the composer.
        if self.is_draft()
            || self.selected_subagent.is_some()
            || self.start_blocked.is_some()
            || !self.settled()
        {
            return None;
        }
        if self.finished_outcome() == view::TurnOutcome::Unknown
            && let Some((_, _, again)) = self.closing()
        {
            let when = &self.finished_stamp.as_ref()?.when;
            let words = self.unknown_outcome_text_with_again(when, again.as_deref());
            return Some((Cause::Unknown, Some(words)));
        }
        if let Some(unanswered) = self.unanswered() {
            return Some((
                Cause::Unanswered(unanswered, self.signed_in()),
                Some(self.unanswered_heading(unanswered)),
            ));
        }
        if self.failure_closes() {
            let incident = self
                .failure_ui
                .incidents
                .iter()
                .rev()
                .find(|incident| self.ends_with(incident))?;
            let words = if !incident.limits() {
                Some(incident.headline())
            } else if self.limit_line_in_view() {
                // The line above the composer says a limit as it comes.
                None
            } else if self.awaits_limit_answer() {
                // It may be about to.
                return None;
            } else {
                let now = crate::ui_controls::Calendar::now();
                Some(self.limit_words(incident, &now).0)
            };
            return Some((Cause::Failure(incident.key.clone()), words));
        }
        if self.unexplained_failure().is_some() {
            return Some((Cause::Unexplained, Some(self.unexplained_heading())));
        }
        let cut_off = self.cut_off()?;
        Some((Cause::CutOff, Some(self.cut_off_heading(&cut_off))))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::announced;
    use super::super::tests::{
        answer_start, chat_runtime, draft_chat, fixture_handle, history_app_for, item,
        presentation_text, publish, republish, starting_chat_in, text, visible_text,
    };
    use super::*;

    const OVERLOADED: &str = "API Error: 529 overloaded_error";
    const EXPIRED: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run `claude auth login` to sign in again";

    fn refused(body: &str) -> Arc<chat::Item> {
        let mut said = (*item("error", chat::Role::Assistant, text(body))).clone();
        assert!(chat::failure::mark_provider_error(
            Provider::Claude,
            &mut said
        ));
        Arc::new(said)
    }

    /// The card is seen either way. It is said only to someone who was there
    /// when it came, and once.
    #[test]
    fn a_turn_that_fails_in_view_is_said_once_and_an_old_failure_never() {
        let work = || presentation_text("work", "I renamed the file.");
        for (last, detail, heading) in [
            (
                refused(OVERLOADED),
                chat::TURN_FAILED,
                "temporarily at capacity",
            ),
            (
                refused(EXPIRED),
                chat::TURN_FAILED,
                "Your last message wasn't answered.",
            ),
            (
                work(),
                chat::TURN_FAILED,
                "Claude Code stopped without saying why",
            ),
            (
                work(),
                chat::TURN_OUTCOME_UNKNOWN,
                "without reporting whether its work finished",
            ),
        ] {
            for watched in [false, true] {
                let (mut app, card, target, handle) = history_app_for(Provider::Claude);
                let ask = item("ask:0", chat::Role::User, text("Tidy the notes"));
                let said = |app: &Cagents| {
                    announced(app, card)
                        .iter()
                        .filter(|said| said.contains(heading))
                        .count()
                };
                if watched {
                    publish(&mut app, target, &handle, |snapshot| {
                        snapshot.has_earlier = false;
                        snapshot.turn_generation = 1;
                        snapshot.items = vec![ask.clone()];
                        snapshot.busy = true;
                    });
                    assert_eq!(said(&app), 0, "{heading}");
                }
                publish(&mut app, target, &handle, |snapshot| {
                    snapshot.has_earlier = false;
                    snapshot.turn_generation = 1;
                    snapshot.items = vec![ask, last.clone()];
                    snapshot.busy = false;
                    snapshot.detail = detail.into();
                    snapshot.finished_at = chat::now_ms();
                });
                let shown = visible_text(&app, card).join("\n");
                assert!(shown.contains(heading), "{shown}");
                assert_eq!(said(&app), usize::from(watched), "{heading}");
                // Drawn again, it is the same words in the same place.
                assert_eq!(said(&app), usize::from(watched), "{heading}");
            }
        }
    }

    /// Fails the turn of `target`, which ended at `ended`.
    fn fail(app: &mut Cagents, target: Target, handle: &ClientHandle, ended: Option<u64>) {
        publish(app, target, handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.items = vec![
                item("ask:0", chat::Role::User, text("Tidy the notes")),
                refused(OVERLOADED),
            ];
            snapshot.busy = false;
            snapshot.detail = chat::TURN_FAILED.into();
            snapshot.finished_at = ended;
        });
    }

    fn starts(app: &mut Cagents, target: Target, handle: &ClientHandle) {
        publish(app, target, handle, |snapshot| {
            snapshot.turn_generation += 1;
            snapshot.busy = true;
        });
    }

    /// A hidden pane is still built, from the chat as it was left.
    #[test]
    fn what_failed_while_the_reader_was_away_is_not_said_on_coming_back() {
        for shown_as_it_was_left in [false, true] {
            let (mut app, card, target, handle) = history_app_for(Provider::Claude);
            let said = |app: &Cagents| {
                announced(app, card)
                    .iter()
                    .any(|said| said.contains("temporarily at capacity"))
            };
            starts(&mut app, target, &handle);
            assert!(!said(&app));
            app.chat_runtime_mut(target).unwrap().show(false);
            assert!(!said(&app));
            let before = chat::now_ms().map(|now| now - 1_000);
            if shown_as_it_was_left {
                app.chat_runtime_mut(target).unwrap().show(true);
                assert!(!said(&app));
                fail(&mut app, target, &handle, before);
            } else {
                republish(&handle, |snapshot| {
                    snapshot.has_earlier = false;
                    snapshot.items = vec![
                        item("ask:0", chat::Role::User, text("Tidy the notes")),
                        refused(OVERLOADED),
                    ];
                    snapshot.busy = false;
                    snapshot.detail = chat::TURN_FAILED.into();
                    snapshot.finished_at = before;
                });
                app.chat_runtime_mut(target).unwrap().show(true);
            }
            assert!(!said(&app));
            assert!(chat_runtime(&app, card).failure_closes());

            starts(&mut app, target, &handle);
            assert!(!said(&app));
            fail(&mut app, target, &handle, chat::now_ms());
            assert!(said(&app), "the next one is news");
        }
    }

    /// Beside others, a chat says which it is. The one with the keyboard
    /// needn't.
    #[test]
    fn a_chat_beside_the_one_in_use_says_its_name() {
        let (mut app, card, target, handle) = history_app_for(Provider::Claude);
        drop(app.workspace.resize_viewport(1600.0));
        for beside in [false, true] {
            if beside {
                draft_chat(&mut app);
                app.chat_runtime_mut(target).unwrap().show(true);
            }
            assert_eq!(app.card_holds_keyboard(card), !beside);
            starts(&mut app, target, &handle);
            drop(announced(&app, card));
            fail(&mut app, target, &handle, chat::now_ms());
            let words = "Claude is temporarily at capacity";
            let expected = if beside {
                let title = app.card_display_title(app.card_state(card).unwrap());
                format!("{title}: {words}")
            } else {
                words.to_owned()
            };
            let said = announced(&app, card);
            assert!(said.contains(&expected), "{said:?}");
        }
    }

    /// The message is back in the composer then, and only the card says why.
    #[test]
    fn a_start_refused_for_its_sign_in_is_said_and_not_again_on_coming_back() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) =
            starting_chat_in(&mut app, Provider::Antigravity, Path::new("/project"));
        let handle = fixture_handle(&app, card, None);
        // The adapter has not yet said it takes commands.
        handle.replace_snapshot_for_test(Snapshot::default());
        answer_start(&mut app, target, Ok(handle.clone()));
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().show(true);
        let said = |app: &Cagents| {
            announced(app, card)
                .iter()
                .any(|said| said.contains("Antigravity sign-in required"))
        };
        assert!(!said(&app));
        handle.replace_snapshot_for_test(Snapshot {
            error: Some(format!(
                "{}: sign in to Antigravity, then try again. (Authentication required)",
                chat::ACP_SIGN_IN_PREFIX
            )),
            exited: true,
            ..Snapshot::default()
        });
        drop(app.update(Message::ChatUi(Action::Wake(target, Wake::Changed))));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.is_draft() && runtime.auth_error().is_some());
        let target = runtime.target;
        assert!(said(&app));

        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.show(false);
        runtime.show(true);
        assert!(!said(&app));
    }

    #[test]
    fn a_draft_that_starts_and_is_refused_again_says_so_again() {
        let refused = || Some((Cause::SignIn, Some("Sign-in required".to_owned())));
        let draft = Now {
            connected: false,
            draft: true,
            ..IDLE
        };
        let started = Now {
            sending: true,
            ..IDLE
        };
        let mut ending = Ending::default();
        assert_eq!(ending.say(draft, None, None), None);
        assert!(ending.say(draft, refused(), None).is_some());
        assert_eq!(ending.say(started, None, None), None);
        assert!(ending.say(draft, refused(), None).is_some());
    }

    const IDLE: Now = Now {
        connected: true,
        busy: false,
        sending: false,
        draft: false,
        turn: 1,
        ended: None,
    };
    const BUSY: Now = Now { busy: true, ..IDLE };

    fn failed(key: &str) -> Option<(Cause, Option<String>)> {
        Some((Cause::Failure(key.into()), Some(format!("{key} failed"))))
    }

    #[test]
    fn only_what_is_new_to_the_reader_is_said() {
        let mut ending = Ending::default();
        assert_eq!(ending.say(IDLE, failed("old"), None), None);
        // Gone for a moment, as while a subagent's transcript is shown.
        assert_eq!(ending.say(IDLE, None, None), None);
        assert_eq!(ending.say(IDLE, failed("old"), None), None);

        assert_eq!(ending.say(BUSY, None, None), None);
        let said = Some("new failed".to_owned());
        assert_eq!(ending.say(IDLE, failed("new"), None), said);
        assert_eq!(ending.say(IDLE, failed("new"), None), said, "it stands");
        assert_eq!(ending.say(IDLE, None, None), None);
        assert_eq!(ending.say(IDLE, failed("new"), None), None, "not again");

        // The same failure of a later turn is news, also of one that came
        // and went between two frames.
        assert_eq!(ending.say(BUSY, None, None), None);
        assert_eq!(ending.say(IDLE, failed("new"), None), said);
        let next = Now { turn: 2, ..IDLE };
        assert_eq!(ending.say(next, None, None), None);
        assert_eq!(ending.say(next, failed("new"), None), said);
    }

    #[test]
    fn a_message_that_comes_back_does_not_have_the_old_failure_said_again() {
        let sending = Now {
            sending: true,
            ..IDLE
        };
        for said_before in [false, true] {
            let mut ending = Ending::default();
            if said_before {
                ending.watch();
            }
            let first = ending.say(IDLE, failed("old"), None);
            assert_eq!(first.is_some(), said_before);
            assert_eq!(ending.say(sending, None, None), None);
            assert_eq!(ending.say(IDLE, failed("old"), None), None);
            // What refused it is another matter.
            assert_eq!(ending.say(sending, None, None), None);
            assert!(ending.say(IDLE, failed("new"), None).is_some());
        }
    }

    /// The line above the composer says a limit, and goes again.
    #[test]
    fn what_something_else_said_is_not_said_after_it() {
        let mut ending = Ending::default();
        assert_eq!(ending.say(BUSY, None, None), None);
        let elsewhere = failed("limit").map(|(cause, _)| (cause, None));
        assert_eq!(ending.say(IDLE, elsewhere, None), None);
        assert_eq!(ending.say(IDLE, failed("limit"), None), None);
    }

    #[test]
    fn a_connection_lost_in_view_has_what_came_of_it_said() {
        let cut_off = || Some((Cause::CutOff, Some("Codex was cut off".to_owned())));
        let lost = Now {
            connected: false,
            ..IDLE
        };
        let mut ending = Ending::default();
        assert_eq!(ending.say(lost, None, None), None, "still opening");
        assert_eq!(ending.say(IDLE, None, None), None);
        assert_eq!(ending.say(lost, None, None), None);
        assert_eq!(
            ending.say(IDLE, cut_off(), None).as_deref(),
            Some("Codex was cut off")
        );
    }
}
