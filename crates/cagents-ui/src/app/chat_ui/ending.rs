//! How a turn ended, said once to someone who can't see what draws it.
//!
//! The card for a bad ending is a row of the transcript, which goes and comes
//! back as it scrolls, so nothing in it can be said as it appears. What is said
//! here is only what became of the chat in front of the reader: a chat opened
//! on an old failure says nothing of it by itself.
use super::*;
use crate::notifications::{Kind, Preferences};
use auth_recovery::SignIn;
use view::TurnOutcome;

/// What a chat came to a stop on. The same one is said once for each turn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cause {
    /// It needs a sign-in.
    SignIn,
    /// The sign-in it needed worked, and the chat has yet to say so.
    SignedIn,
    /// Nobody said whether the turn's work finished.
    Unknown,
    /// And whether signing in is what brought the chat to it.
    Unanswered(unanswered::Unanswered, bool),
    /// The failure with this key.
    Failure(String),
    Unexplained,
    CutOff,
    /// The turn ended this way, and nothing else says so.
    Ended(TurnOutcome),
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
}

impl Now {
    fn running(self) -> bool {
        self.connected && self.busy
    }

    /// Whether another turn began since `last`, which can have ended too.
    fn turned(self, last: Self) -> bool {
        last.connected && self.connected && self.turn > last.turn
    }

    /// Whether the turn that ran in `last` made way for one that runs.
    fn followed(self, last: Self) -> bool {
        last.running() && self.running() && self.turned(last)
    }
}

/// Which ordinary ends of a turn the pane has to say itself. Someone who has
/// the chat in front of them gets no alert, and everyone else does.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Unalerted {
    finished: bool,
    stopped: bool,
    failed: bool,
}

impl Unalerted {
    /// For the chat in front of someone whose alerts are set as `alerts`.
    pub(super) fn in_front(alerts: Preferences) -> Self {
        Self {
            finished: !alerts.allows(Kind::Succeeded, true),
            stopped: !alerts.allows(Kind::Cancelled, true),
            failed: !alerts.allows(Kind::Failed, true),
        }
    }

    fn says(self, outcome: TurnOutcome) -> bool {
        match outcome {
            TurnOutcome::Finished | TurnOutcome::FinishedWithError => self.finished,
            TurnOutcome::Stopped => self.stopped,
            TurnOutcome::Failed => self.failed,
            TurnOutcome::Unknown => false,
        }
    }
}

/// What was said of it since the pane came in view.
#[derive(Debug, Default)]
pub(super) struct Ending {
    /// Whether the pane has shown the chat as it is. One put away and shown
    /// again is first drawn as it was left.
    current: bool,
    /// What the chat stands stopped on, said or not.
    stands: Option<Cause>,
    /// Whether something the reader was there for can still end badly: a
    /// turn, a message on its way, the connection, a sign-in.
    watched: bool,
    /// The last turn the reader was there for.
    seen: Option<u64>,
    /// How it was when last drawn.
    last: Now,
    /// How many endings were said. Two can have the same words.
    said: u64,
    words: Option<String>,
}

impl Ending {
    /// The pane shows the chat as it is now.
    pub(super) fn catch_up(&mut self) {
        self.current = true;
    }

    /// Has what the chat comes to next said, though no turn runs.
    pub(super) fn watch(&mut self) {
        self.watched = true;
    }

    /// Whether `cause` is what the chat stands on, and its words were said.
    fn has_said(&self, cause: &Cause) -> bool {
        self.stands.as_ref() == Some(cause) && self.words.is_some()
    }

    /// What to say of a chat that is as `now` and stands stopped on
    /// `heading`, whose words are left out where something else says them.
    /// While a turn runs, that is how the one before it ended.
    /// `called` is the chat's name, where the reader can't tell which it is.
    fn say(
        &mut self,
        now: Now,
        heading: Option<(Cause, Option<String>)>,
        called: Option<&str>,
    ) -> Option<String> {
        let last = std::mem::replace(&mut self.last, now);
        let running = now.running();
        // One can come and go between two frames, and a draft that starts has
        // its first one ahead.
        let began = now.turned(last) || (running && !last.running()) || (last.draft && !now.draft);
        if began {
            self.stands = None;
            self.words = None;
        }
        if running || now.turned(last) {
            self.seen = Some(now.turn);
        }
        self.watched |= began
            || running
            // It may have come back since.
            || last.sending
            || (last.connected && !now.connected)
            // A draft comes to nothing by itself.
            || (now.draft && heading.is_none());
        let Some((cause, words)) = heading else {
            // How the turn before ended stands until this one does.
            if !running {
                self.words = None;
            }
            return self.words.clone();
        };
        let news = match &self.stands {
            Some(stands) if *stands == cause => return self.words.clone(),
            Some(Cause::Ended(_)) | None if matches!(cause, Cause::Ended(_)) => {
                self.seen == Some(now.turn)
            }
            // What was wrong is gone, and the turn ended long before.
            Some(_) if matches!(cause, Cause::Ended(_)) => {
                self.words = None;
                return None;
            }
            // What takes the place of something said is news too.
            _ => self.watched || self.words.is_some(),
        };
        self.words = words.filter(|_| news).map(|words| match called {
            Some(called) => format!("{called}: {words}"),
            None => words,
        });
        self.said += u64::from(self.words.is_some());
        // A provider can say what went wrong after its turn has ended, and
        // the turn that runs now has its own end ahead.
        if !running {
            self.watched &= matches!(cause, Cause::Ended(_));
            self.stands = Some(cause);
        }
        self.words.clone()
    }
}

impl Runtime {
    /// What is said of how the chat stopped, from the pane's own region, and
    /// how many endings were said before. `sign_in` is the sign-in the pane
    /// asks for, with its heading. A pane out of view, or not yet caught up,
    /// is drawn as it was left, which is no news.
    pub(super) fn said_ending(&self, sign_in: Option<(SignIn, String)>) -> (u64, Option<String>) {
        let now = Now {
            connected: self.connected(),
            busy: self.snapshot.busy,
            sending: self.sending(),
            draft: self.is_draft(),
            turn: self.snapshot.turn_generation,
        };
        let mut ending = self.ending.borrow_mut();
        // A chat out of reach is as it was when last heard of.
        ending.current &= now.connected;
        if !self.is_visible() || (now.connected && !ending.current) {
            return (ending.said, None);
        }
        let heading = if now.running() {
            now.followed(ending.last)
                .then(|| self.failure_before())
                .flatten()
        } else if let Some((sign_in, words)) = sign_in {
            let cause = match sign_in {
                SignIn::Worked { .. } => Cause::SignedIn,
                // It was said to work, which stands until the agent disagrees.
                SignIn::Unconfirmed if ending.stands == Some(Cause::SignedIn) => Cause::SignedIn,
                SignIn::Needed | SignIn::UnderWay | SignIn::Unconfirmed => Cause::SignIn,
            };
            let just_worked = sign_in == SignIn::Worked { just: true };
            if sign_in == SignIn::UnderWay
                || (just_worked && ending.stands.as_ref() != Some(&cause))
            {
                ending.watch();
            }
            Some((cause, Some(words)))
        } else if let Some(stands) = ending.stands.clone().filter(|stands| {
            // Told already, and what is seen of the message that follows is
            // no other way for that turn to have ended.
            !matches!(stands, Cause::Ended(_)) && !self.settled()
        }) {
            Some((stands, None))
        } else {
            self.ending_heading(ending.has_said(&Cause::SignedIn))
        };
        let words = ending.say(now, heading, self.called.borrow().as_deref());
        (ending.said, words)
    }

    /// Whether the usage limit `incident` tells of was said as it came.
    pub(super) fn limit_was_said(&self, incident: &failure::Incident) -> bool {
        self.ending
            .borrow()
            .has_said(&Cause::Failure(incident.key.clone()))
    }

    /// The heading of what the ended turn came to, also while the next message
    /// is about to follow it. `signed_in` says that the sign-in was just said
    /// to work.
    fn ending_heading(&self, signed_in: bool) -> Option<(Cause, Option<String>)> {
        // One that can't be started has a card above the composer.
        if self.is_draft() || self.start_blocked.is_some() {
            return None;
        }
        // Its card takes the place of all others.
        if self.cut_off_waits()
            && let Some(cut_off) = self.cut_off()
        {
            let heading = self.cut_off_heading(&cut_off);
            return Some((
                Cause::CutOff,
                Some(format!("{heading}. {}", cut_off.goes_on())),
            ));
        }
        if !self.rested() {
            return None;
        }
        let outcome = self.finished_outcome();
        // The error can come after the turn's end, and changes nothing of it.
        let ended = Cause::Ended(match outcome {
            TurnOutcome::FinishedWithError => TurnOutcome::Finished,
            outcome => outcome,
        });
        if self.selected_subagent.is_some() {
            return Some((ended, None));
        }
        let unanswered = self.unanswered_at_rest();
        if outcome == TurnOutcome::Unknown && self.auth_error().is_none() && unanswered.is_none() {
            let when = &self.finished_stamp.as_ref()?.when;
            let words = self.unknown_outcome_text_with_again(when, self.runs_again().as_deref());
            return Some((Cause::Unknown, Some(words)));
        }
        if let Some(unanswered) = unanswered {
            let words = if signed_in {
                unanswered.heading().to_owned()
            } else {
                self.unanswered_heading(unanswered)
            };
            return Some((Cause::Unanswered(unanswered, self.signed_in()), Some(words)));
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
        if self.unexplained_failure_at_rest().is_some() {
            return Some((Cause::Unexplained, Some(self.unexplained_heading())));
        }
        if let Some(cut_off) = self.cut_off() {
            return Some((Cause::CutOff, Some(self.cut_off_heading(&cut_off))));
        }
        // It rests like a turn that finished, but is about to be said to have
        // failed.
        if self.snapshot.detail == chat::CODEX_SYSTEM_ERROR {
            return None;
        }
        // What the daemon says of a message that may have arrived decides
        // whether one of the cards above tells how it ended.
        if self
            .commands
            .unconfirmed()
            .iter()
            .any(|message| self.standing(message) == commands::Standing::Checking)
        {
            return None;
        }
        // A message that follows by itself goes on with the work, and the line
        // above the composer says why a usage limit stopped it.
        let words = (self.finished_stamp.is_some()
            && self.closing().is_some()
            && !self.limit_line_in_view()
            && self.unalerted.get().says(outcome))
        .then(|| outcome.label().to_owned());
        Some((ended, words))
    }

    /// The failure that ended the turn before the newest message, which its
    /// provider had waiting and went on with at once.
    fn failure_before(&self) -> Option<(Cause, Option<String>)> {
        if self.selected_subagent.is_some() {
            return None;
        }
        let items = &self.snapshot.items;
        let asks = |index: usize| {
            let item = &items[index];
            item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. })
                && !self.steered(index)
        };
        let asked = (0..items.len()).rev().find(|index| asks(*index))?;
        // Something already followed that message, so the turn that ended can
        // be its own, and the one that runs began by itself.
        if items[asked + 1..]
            .iter()
            .any(|item| turn::renders(&item.content))
        {
            return None;
        }
        let last = (0..asked)
            .rev()
            .find(|index| !asks(*index) && turn::renders(&items[*index].content))?;
        let last = &items[last];
        chat::failure::provider_error_text(self.session.launch.provider, last)?;
        let incident =
            self.failure_ui.incidents.iter().find(|incident| {
                incident.child_scope.is_none() && incident.reported_in(&last.id)
            })?;
        // What the conversation does about a limit is said once it is known.
        (!incident.limits()).then(|| {
            (
                Cause::Failure(incident.key.clone()),
                Some(incident.headline()),
            )
        })
    }
}

impl Cagents {
    /// Which ends of a turn `card` says itself: those of the chat in front of
    /// the reader. An alert tells of any other, and of one left in front while
    /// they work from another computer.
    pub(super) fn unalerted_ends(&self, card: CardId) -> Unalerted {
        if self.pane_is_active(card) && !self.left_in_front() {
            Unalerted::in_front(self.settings.notifications)
        } else {
            Unalerted::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{announced, bring_in_sight, catch_up};
    use super::super::tests::{
        answer_start, chat_runtime, draft_chat, fixture_handle, history_app_for, item,
        presentation_text, publish, starting_chat_in, text, visible_text,
    };
    use super::*;

    /// A Claude conversation in front of the reader.
    fn chat_in_sight() -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target, handle) = history_app_for(Provider::Claude);
        bring_in_sight(&mut app, target);
        (app, card, target, handle)
    }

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
                let (mut app, card, target, handle) = chat_in_sight();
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
        publish(app, target, handle, |snapshot| fails(snapshot, ended));
    }

    fn fails(snapshot: &mut Snapshot, ended: Option<u64>) {
        snapshot.has_earlier = false;
        snapshot.items = vec![
            item("ask:0", chat::Role::User, text("Tidy the notes")),
            refused(OVERLOADED),
        ];
        snapshot.busy = false;
        snapshot.detail = chat::TURN_FAILED.into();
        snapshot.finished_at = ended;
    }

    fn starts(app: &mut Cagents, target: Target, handle: &ClientHandle) {
        publish(app, target, handle, |snapshot| {
            snapshot.turn_generation += 1;
            snapshot.busy = true;
        });
    }

    fn says(app: &Cagents, card: CardId, words: &str) -> bool {
        announced(app, card).iter().any(|said| said.contains(words))
    }

    /// Whether the turn ended before the reader came back is not for its time
    /// to say, which is that of the computer it ran on: an hour behind or
    /// ahead here.
    #[test]
    fn a_failure_is_news_to_whoever_came_back_before_it_whatever_the_clocks_say() {
        const HOUR: u64 = 3_600_000;
        let now = chat::now_ms().unwrap();
        for ended in [now - HOUR, now + HOUR] {
            for back_in_time in [false, true] {
                let (mut app, card, target, handle) = chat_in_sight();
                let said = |app: &Cagents| says(app, card, "temporarily at capacity");
                starts(&mut app, target, &handle);
                assert!(!said(&app));
                let left = (*handle.snapshot()).clone();
                app.chat_runtime_mut(target).unwrap().show(false);
                assert!(!said(&app));
                app.chat_runtime_mut(target).unwrap().show(true);
                // Drawn as it was left, with its turn running.
                assert!(!said(&app));
                if back_in_time {
                    catch_up(&mut app, target, left);
                    assert!(!said(&app));
                    fail(&mut app, target, &handle, Some(ended));
                } else {
                    let mut failed = left;
                    fails(&mut failed, Some(ended));
                    catch_up(&mut app, target, failed);
                }
                assert_eq!(said(&app), back_in_time, "{ended} at {now}");
                assert!(chat_runtime(&app, card).failure_closes());

                starts(&mut app, target, &handle);
                assert!(!said(&app));
                fail(&mut app, target, &handle, Some(ended));
                assert!(said(&app), "the next one is news");
            }
        }
    }

    /// The message goes out by itself, from here or from the provider, which
    /// can have begun the next turn before this one is drawn as ended.
    #[test]
    fn a_failure_is_said_although_a_message_follows() {
        for provider_holds_it in [false, true] {
            let (mut app, card, target, handle) = chat_in_sight();
            let said = |app: &Cagents| says(app, card, "temporarily at capacity");
            starts(&mut app, target, &handle);
            assert!(!said(&app));
            if provider_holds_it {
                publish(&mut app, target, &handle, |snapshot| {
                    fails(snapshot, None);
                    snapshot
                        .items
                        .push(item("next:0", chat::Role::User, text("And the drafts")));
                    snapshot.detail = String::new();
                    snapshot.turn_generation += 1;
                    snapshot.busy = true;
                });
            } else {
                let runtime = app.chat_runtime_mut(target).unwrap();
                runtime.hold_followup("And the drafts".into());
                fail(&mut app, target, &handle, chat::now_ms());
                drop(app.dispatch_queued(target));
                assert!(!chat_runtime(&app, card).settled());
            }
            assert!(said(&app), "held by the provider: {provider_holds_it}");
        }
    }

    /// The second turn is never drawn at rest: a background task's notice
    /// begins the third right after it.
    #[test]
    fn an_older_failure_is_not_said_of_a_turn_that_went_well() {
        let (mut app, card, target, handle) = chat_in_sight();
        let said = |app: &Cagents| says(app, card, "temporarily at capacity");
        starts(&mut app, target, &handle);
        assert!(!said(&app));
        fail(&mut app, target, &handle, chat::now_ms());
        assert!(said(&app));

        publish(&mut app, target, &handle, |snapshot| {
            snapshot
                .items
                .push(item("next:0", chat::Role::User, text("And the drafts")));
            snapshot.detail = String::new();
            snapshot.turn_generation += 1;
            snapshot.busy = true;
        });
        assert!(!said(&app));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot
                .items
                .push(presentation_text("done", "I sorted the drafts."));
            snapshot.turn_generation += 1;
        });
        assert!(!said(&app));
    }

    /// The daemon may say that the message went down with the turn, whose own
    /// card then comes.
    #[test]
    fn a_failure_waits_for_what_became_of_a_message_sent_into_it() {
        let (mut app, card, target, handle) = chat_in_sight();
        app.refresh_ui.focused = true;
        starts(&mut app, target, &handle);
        assert!(!says(&app, card, "Failed"));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.items = vec![
                item("ask:0", chat::Role::User, text("Tidy the notes")),
                presentation_text("work", "I renamed the file."),
            ];
            snapshot.busy = false;
            snapshot.detail = chat::TURN_FAILED.into();
            snapshot.finished_at = chat::now_ms();
        });
        let key = chat::DeliveryKey::new_v4();
        let commands = &mut app.chat_runtime_mut(target).unwrap().commands;
        commands.restore_unconfirmed(vec![crate::model::UnconfirmedMessage {
            text: "And sort them".into(),
            attachments: Vec::new(),
            mode: PromptMode::Steer,
            distinct: true,
            sending: crate::model::MessageSending {
                key,
                service: Some(
                    crate::model::HostSessionProof {
                        host_session_id: "first-host".into(),
                        boot_id: "first".into(),
                        host_incarnation: "first-incarnation".into(),
                    }
                    .into(),
                ),
                lost: false,
            },
            earlier: Vec::new(),
        }]);
        let stopped = "Claude Code stopped without saying why";
        assert!(!says(&app, card, "Failed") && !says(&app, card, stopped));

        let commands = &mut app.chat_runtime_mut(target).unwrap().commands;
        let restarted = crate::model::DaemonRun::from(crate::model::HostSessionProof {
            host_session_id: "second-host".into(),
            boot_id: "second".into(),
            host_incarnation: "second-incarnation".into(),
        });
        let returned = commands.became(key, chat::sent::Became::Unknown, Some(&restarted), true);
        assert!(returned.is_none() && commands.unconfirmed()[0].outgoing.lost);
        assert!(says(&app, card, stopped));
        assert!(!says(&app, card, "Failed"));
    }

    /// Someone with the chat in front of them gets no alert unless they ask
    /// for one, and nobody hears of it from both.
    #[test]
    fn a_turn_that_ends_well_is_said_where_no_alert_tells_of_it() {
        for (detail, words) in [("", "Finished"), (chat::TURN_INTERRUPTED, "Stopped")] {
            for (in_front, alerts_anyway, seen_running) in [
                (true, false, true),
                (false, false, true),
                (true, true, true),
                (true, false, false),
            ] {
                let (mut app, card, target, handle) = chat_in_sight();
                app.refresh_ui.focused = in_front;
                app.settings.notifications.while_focused = alerts_anyway;
                let said = |app: &Cagents| announced(app, card).iter().any(|said| said == words);
                if seen_running {
                    starts(&mut app, target, &handle);
                    assert!(!said(&app));
                }
                publish(&mut app, target, &handle, |snapshot| {
                    snapshot.has_earlier = false;
                    snapshot.items = vec![
                        item("ask:0", chat::Role::User, text("Tidy the notes")),
                        presentation_text("work", "I renamed the file."),
                    ];
                    snapshot.busy = false;
                    snapshot.detail = detail.into();
                    snapshot.finished_at = chat::now_ms();
                });
                let expected = in_front && !alerts_anyway && seen_running;
                let case = format!("{words}: {in_front}, {alerts_anyway}, {seen_running}");
                assert_eq!(said(&app), expected, "{case}");
                // Nor is it when they come to the window later.
                app.refresh_ui.focused = true;
                assert_eq!(said(&app), expected, "{case}");
            }
        }
    }

    /// Codex comes to rest on its error before it says how the turn ended.
    #[test]
    fn a_codex_turn_that_fails_is_not_first_said_to_finish() {
        let (mut app, card, target, handle) = history_app_for(Provider::Codex);
        bring_in_sight(&mut app, target);
        app.refresh_ui.focused = true;
        starts(&mut app, target, &handle);
        assert!(!says(&app, card, "Finished"));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.has_earlier = false;
            snapshot.items = vec![
                item("ask:0", chat::Role::User, text("Tidy the notes")),
                presentation_text("work", "I renamed the file."),
            ];
            snapshot.busy = false;
            snapshot.detail = chat::CODEX_SYSTEM_ERROR.into();
            snapshot.finished_at = chat::now_ms();
        });
        assert!(!says(&app, card, "Finished"));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail = chat::TURN_FAILED.into();
        });
        assert!(says(&app, card, "Failed"));
    }

    /// Beside others, a chat says which it is. The one with the keyboard
    /// needn't.
    #[test]
    fn a_chat_beside_the_one_in_use_says_its_name() {
        let (mut app, card, target, handle) = chat_in_sight();
        drop(app.workspace.resize_viewport(1600.0));
        for beside in [false, true] {
            if beside {
                draft_chat(&mut app);
                bring_in_sight(&mut app, target);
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
        bring_in_sight(&mut app, target);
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

        // Nor need anything be drawn between the two, whose words are the
        // same: they are heard as those of another ending.
        let endings = ending.said;
        let next = Now { turn: 3, ..IDLE };
        assert_eq!(ending.say(next, failed("new"), None), said);
        assert_eq!(ending.said, endings + 1);
        assert_eq!(ending.say(next, failed("new"), None), said);
        assert_eq!(ending.said, endings + 1);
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
