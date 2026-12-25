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
    /// And whether signing in is what brought the chat to it.
    Unanswered(unanswered::Unanswered, bool),
    /// The failure with this key.
    Failure(String),
    Unexplained,
    CutOff,
}

/// What was said of it since the pane came in view.
#[derive(Debug, Default)]
pub(super) struct Ending {
    /// What the chat stands stopped on, said or not.
    stands: Option<Cause>,
    /// Whether something the reader was there for can still end badly: a
    /// turn, the connection, a sign-in.
    watched: bool,
    /// Whether the chat was connected when last drawn.
    connected: bool,
    words: Option<String>,
}

impl Ending {
    /// Has what the chat comes to next said, though no turn runs.
    pub(super) fn watch(&mut self) {
        self.watched = true;
    }

    /// What to say of a chat `connected` or not and `at_work` or not, which
    /// stands stopped on `heading`.
    fn say(
        &mut self,
        connected: bool,
        at_work: bool,
        heading: Option<(Cause, String)>,
    ) -> Option<String> {
        let lost = std::mem::replace(&mut self.connected, connected) && !connected;
        self.watched |= lost;
        if connected && at_work {
            self.watched = true;
            self.stands = None;
            self.words = None;
            return None;
        }
        let Some((cause, heading)) = heading else {
            self.words = None;
            return None;
        };
        if self.stands.as_ref() != Some(&cause) {
            // What takes the place of something said is news too.
            let news = self.watched || self.words.is_some();
            self.words = news.then_some(heading);
            self.watched = false;
            self.stands = Some(cause);
        }
        self.words.clone()
    }
}

impl Runtime {
    /// What is said of how the chat stopped, from the pane's own region.
    pub(super) fn said_ending(&self) -> Option<String> {
        let at_work = self.snapshot.busy || self.sending();
        let heading = if at_work { None } else { self.ending_heading() };
        self.ending
            .borrow_mut()
            .say(self.connected(), at_work, heading)
    }

    /// The heading of the card the settled transcript ends on.
    fn ending_heading(&self) -> Option<(Cause, String)> {
        // One that can't be started has a card above the composer.
        if self.is_draft()
            || self.selected_subagent.is_some()
            || self.start_blocked.is_some()
            || !self.settled()
        {
            return None;
        }
        if let Some(unanswered) = self.unanswered() {
            return Some((
                Cause::Unanswered(unanswered, self.signed_in()),
                self.unanswered_heading(unanswered),
            ));
        }
        if self.failure_closes() {
            let incident = self
                .failure_ui
                .incidents
                .iter()
                .rev()
                .find(|incident| self.ends_with(incident))?;
            let heading = if !incident.limits() {
                incident.headline()
            } else if self.limit_line_in_view() {
                // The line above the composer says a limit as it comes.
                return None;
            } else {
                self.limit_words(incident, &crate::ui_controls::Calendar::now())
                    .0
            };
            return Some((Cause::Failure(incident.key.clone()), heading));
        }
        if self.unexplained_failure().is_some() {
            return Some((Cause::Unexplained, self.unexplained_heading()));
        }
        let cut_off = self.cut_off()?;
        Some((Cause::CutOff, self.cut_off_heading(&cut_off)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::announced;
    use super::super::tests::{
        history_app_for, item, presentation_text, publish, text, visible_text,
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
        for (last, heading) in [
            (refused(OVERLOADED), "temporarily at capacity"),
            (refused(EXPIRED), "Your last message wasn't answered."),
            (work(), "Claude Code stopped without saying why"),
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
                    snapshot.detail = chat::TURN_FAILED.into();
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

    #[test]
    fn only_what_is_new_to_the_reader_is_said() {
        let failed = |key: &str| Some((Cause::Failure(key.into()), format!("{key} failed")));
        let mut ending = Ending::default();
        assert_eq!(ending.say(true, false, failed("old")), None);
        // Gone for a moment, as while a subagent's transcript is shown.
        assert_eq!(ending.say(true, false, None), None);
        assert_eq!(ending.say(true, false, failed("old")), None);

        assert_eq!(ending.say(true, true, None), None);
        let said = Some("new failed".to_owned());
        assert_eq!(ending.say(true, false, failed("new")), said);
        assert_eq!(ending.say(true, false, failed("new")), said, "it stands");
        assert_eq!(ending.say(true, false, None), None);
        assert_eq!(ending.say(true, false, failed("new")), None, "not again");

        // The same failure of a later turn is news.
        assert_eq!(ending.say(true, true, None), None);
        assert_eq!(ending.say(true, false, failed("new")), said);
    }

    #[test]
    fn a_connection_lost_in_view_has_what_came_of_it_said() {
        let cut_off = || Some((Cause::CutOff, "Codex was cut off".to_owned()));
        let mut ending = Ending::default();
        assert_eq!(ending.say(false, false, None), None, "still opening");
        assert_eq!(ending.say(true, false, None), None);
        assert_eq!(ending.say(false, false, None), None);
        assert_eq!(
            ending.say(true, false, cut_off()).as_deref(),
            Some("Codex was cut off")
        );
    }
}
