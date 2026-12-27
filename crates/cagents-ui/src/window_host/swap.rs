//! How a window goes from one program to another, step by step.
//!
//! [`Swap`] decides and does nothing: the host tells it what happened and
//! carries out what it answers, in order. The old program works on until
//! [`Word::LetGo`], and whatever fails before that is as if nothing had been.
//! After it, one of the two always ends up with the window.

use std::time::{Duration, Instant};

use crate::window_words::{Ask, Facts, Program, Word};

/// For the new program to be ready.
pub(super) const PREPARE: Duration = Duration::from_secs(15);
/// For a drag, a pressed button or a half-composed word to end by itself.
pub(super) const HOLD: Duration = Duration::from_secs(1);
/// For the old program to let go.
pub(super) const LET_GO: Duration = Duration::from_secs(2);
/// From then to the new program's first picture. An unoptimized build takes
/// most of the released app's limit to start, and sometimes more.
pub(super) const SHOW: Duration = Duration::from_secs(if cfg!(debug_assertions) { 15 } else { 5 });

/// What the host sees.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Event {
    Old(Word),
    OldEnded,
    New(Word),
    NewEnded,
    /// Time has passed; see [`Swap::next_look`].
    Time,
}

/// What the host does.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Act {
    Start(Program),
    TellOld(Word),
    TellNew(Word),
    /// Kill it and see that it has ended, so that it holds nothing any more.
    EndNew,
    /// See to the new program from outside this process, which ends now.
    /// `shown` is whether its first picture has arrived already.
    Watch {
        shown: bool,
    },
    /// End this process, whatever its window hangs on.
    Leave,
    /// This attempt is over.
    Over(Outcome),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The new program has the window.
    Replaced,
    /// The window was closed before the change finished.
    Closed,
    /// The old one never let go. Why, in one sentence.
    Untouched(String),
    /// The old one had let go and takes the window back.
    Back(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Idle,
    /// The new program prepares.
    Preparing,
    /// It is ready, and the person's hand is on something in the old window.
    Held,
    /// The old program finishes what it owes.
    LettingGo,
    /// The new program takes the window.
    Taking,
}

/// One window's change from program to program.
#[derive(Debug, Default)]
pub(super) struct Swap {
    stage: Stage,
    until: Option<Instant>,
    /// The wish this is about, or was.
    ask: Ask,
    /// The window was closed while it belonged to neither.
    closed: bool,
}

impl Swap {
    /// When to come back with [`Event::Time`], if nothing happens before.
    pub(super) fn next_look(&self) -> Option<Instant> {
        self.until
    }

    pub(super) fn idle(&self) -> bool {
        self.stage == Stage::Idle
    }

    /// Whether [`Swap::happened`] wants to know about the person's hands.
    pub(super) fn waits_for_hands(&self) -> bool {
        self.stage == Stage::Held
    }

    /// `held`: whether the person drags, presses or composes something in the
    /// old window that would be lost with it.
    pub(super) fn happened(&mut self, event: Event, held: bool, now: Instant) -> Vec<Act> {
        let late = self.until.is_some_and(|until| now >= until);
        match (self.stage, event) {
            // Another program than the one that prepares is wanted now. Said
            // instead of `gone`, the old one still has everything.
            (
                Stage::Preparing | Stage::Held | Stage::LettingGo,
                Event::Old(Word::Replace(program, ask)),
            ) => {
                self.ask = ask;
                self.go(Stage::Preparing, PREPARE, now);
                vec![Act::EndNew, Act::Start(program)]
            }
            (Stage::Idle, Event::Old(Word::Replace(program, ask))) => {
                self.ask = ask;
                self.closed = false;
                self.go(Stage::Preparing, PREPARE, now);
                vec![Act::Start(program)]
            }
            // As above.
            (
                Stage::Preparing | Stage::Held | Stage::LettingGo,
                Event::Old(Word::Withdraw | Word::Closing),
            ) => self.untouched("the window no longer wanted it"),
            // It would have said that it closes, so it failed. The new one
            // takes the window as soon as it can.
            (Stage::Preparing | Stage::Held | Stage::LettingGo, Event::OldEnded) => {
                self.give_up_old()
            }

            // It heard `let_go` for a program it had given up by then.
            (Stage::Idle | Stage::Preparing | Stage::Held, Event::Old(Word::Gone(_))) => {
                vec![Act::TellOld(Word::Stay(self.ask, None))]
            }

            (Stage::Preparing, Event::New(Word::Ready)) if held => {
                self.go(Stage::Held, HOLD, now);
                Vec::new()
            }
            (Stage::Preparing, Event::New(Word::Ready)) => self.let_go(now),
            (Stage::Held, Event::Time) if !held || late => self.let_go(now),
            (Stage::Preparing | Stage::Held, Event::New(Word::Cant(why))) => {
                self.failed(&why, true)
            }
            (Stage::Preparing | Stage::Held, Event::NewEnded) => {
                self.failed("its window ended before it was ready", true)
            }
            (Stage::Preparing, Event::Time) if late => {
                self.failed("its window was not ready in time", false)
            }

            (Stage::LettingGo, Event::Old(Word::Gone(facts))) => {
                self.go(Stage::Taking, SHOW, now);
                vec![Act::TellNew(Word::Yours(facts))]
            }
            // What it owed it has written as it went along.
            (Stage::LettingGo, Event::Time) if late => {
                let mut acts = self.give_up_old();
                acts.insert(2, Act::Leave);
                acts
            }

            // What it had is the new one's already.
            (Stage::Taking, Event::OldEnded) => {
                let mut acts = vec![Act::Watch { shown: false }];
                acts.extend(self.over(Outcome::Replaced));
                acts
            }
            // The person did something in the old window that it has to see
            // to itself.
            (Stage::Taking, Event::Old(Word::Withdraw)) => {
                self.back("the window no longer wanted it", false)
            }
            (Stage::Taking, Event::Old(Word::Closing) | Event::New(Word::Closing)) => {
                self.closed = true;
                Vec::new()
            }
            (Stage::Taking, Event::New(Word::Show)) => {
                // The old program ends as soon as it is told, and this host
                // with it.
                let mut acts = vec![
                    if self.closed {
                        Act::TellNew(Word::End)
                    } else {
                        Act::Watch { shown: true }
                    },
                    Act::TellOld(Word::End),
                ];
                let outcome = if self.closed {
                    Outcome::Closed
                } else {
                    Outcome::Replaced
                };
                acts.extend(self.over(outcome));
                acts
            }
            (Stage::LettingGo | Stage::Taking, Event::New(Word::Cant(why))) => {
                self.back(&why, true)
            }
            (Stage::LettingGo | Stage::Taking, Event::NewEnded) => {
                self.back("its window ended before its first picture", true)
            }
            (Stage::Taking, Event::Time) if late => {
                self.back("its window showed no picture in time", false)
            }
            _ => Vec::new(),
        }
    }

    fn go(&mut self, stage: Stage, within: Duration, now: Instant) {
        self.stage = stage;
        self.until = Some(now + within);
    }

    fn let_go(&mut self, now: Instant) -> Vec<Act> {
        self.go(Stage::LettingGo, LET_GO, now);
        vec![Act::TellOld(Word::LetGo(self.ask))]
    }

    fn over(&mut self, outcome: Outcome) -> Vec<Act> {
        self.stage = Stage::Idle;
        self.until = None;
        vec![Act::Over(outcome)]
    }

    fn untouched(&mut self, why: &str) -> Vec<Act> {
        let mut acts = vec![Act::EndNew];
        acts.extend(self.over(Outcome::Untouched(why.to_owned())));
        acts
    }

    /// The old program hears that nothing comes of what it asked for, so that
    /// another window can have its turn.
    fn failed(&mut self, why: &str, crashed: bool) -> Vec<Act> {
        let mut acts = self.untouched(why);
        acts.insert(1, self.stay(why, crashed));
        acts
    }

    /// The new program has the window with whatever the old one has written.
    fn give_up_old(&mut self) -> Vec<Act> {
        let mut acts = vec![
            Act::Watch { shown: false },
            Act::TellNew(Word::Yours(Facts::new())),
        ];
        acts.extend(self.over(Outcome::Replaced));
        acts
    }

    /// The new program must have ended before the old one takes back what only
    /// one of them can hold. A window that was closed meanwhile is closed.
    fn back(&mut self, why: &str, crashed: bool) -> Vec<Act> {
        let (old, outcome) = if self.closed {
            (Act::TellOld(Word::End), Outcome::Closed)
        } else {
            (self.stay(why, crashed), Outcome::Back(why.to_owned()))
        };
        let mut acts = vec![Act::EndNew, old];
        acts.extend(self.over(outcome));
        acts
    }

    fn stay(&self, why: &str, crashed: bool) -> Act {
        Act::TellOld(Word::Stay(self.ask, crashed.then(|| why.to_owned())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASK: Ask = Some(1);

    struct Host {
        swap: Swap,
        now: Instant,
        held: bool,
    }

    impl Host {
        fn new() -> Self {
            Self {
                swap: Swap::default(),
                now: Instant::now(),
                held: false,
            }
        }

        fn sees(&mut self, event: Event) -> Vec<Act> {
            self.swap.happened(event, self.held, self.now)
        }

        fn after(&mut self, time: Duration) -> Vec<Act> {
            self.now += time;
            self.sees(Event::Time)
        }

        /// Up to where the new program prepares.
        fn preparing() -> Self {
            let mut host = Self::new();
            assert_eq!(
                host.sees(Event::Old(Word::Replace(program("2"), ASK))),
                [Act::Start(program("2"))]
            );
            host
        }

        /// Up to where the old program finishes.
        fn letting_go() -> Self {
            let mut host = Self::preparing();
            assert_eq!(
                host.sees(Event::New(Word::Ready)),
                [Act::TellOld(Word::LetGo(ASK))]
            );
            host
        }

        /// Up to where the new program takes the window.
        fn taking() -> Self {
            let mut host = Self::letting_go();
            assert_eq!(
                host.sees(Event::Old(Word::Gone(facts()))),
                [Act::TellNew(Word::Yours(facts()))]
            );
            host
        }
    }

    fn program(version: &str) -> Program {
        Program {
            program: format!("/versions/{version}/bin/cagents-ui").into(),
            arguments: vec!["--take-over".into()],
        }
    }

    fn facts() -> Facts {
        Facts::from_iter([("focused".to_owned(), true.into())])
    }

    fn untouched(why: &str) -> Act {
        Act::Over(Outcome::Untouched(why.into()))
    }

    fn back(why: &str) -> Act {
        Act::Over(Outcome::Back(why.into()))
    }

    #[test]
    fn the_new_program_gets_what_the_old_one_said() {
        let mut host = Host::taking();
        assert_eq!(
            host.sees(Event::New(Word::Show)),
            [
                Act::Watch { shown: true },
                Act::TellOld(Word::End),
                Act::Over(Outcome::Replaced)
            ]
        );
        assert!(host.swap.idle());
        assert_eq!(host.swap.next_look(), None);
    }

    #[test]
    fn before_the_old_one_lets_go_a_failure_changes_nothing() {
        for (event, why) in [
            (Event::NewEnded, "its window ended before it was ready"),
            (Event::New(Word::Cant("No disk".into())), "No disk"),
        ] {
            let mut host = Host::preparing();
            assert_eq!(
                host.sees(event),
                [
                    Act::EndNew,
                    Act::TellOld(Word::Stay(ASK, Some(why.into()))),
                    untouched(why)
                ]
            );
            assert!(host.swap.idle());
        }
        let mut host = Host::preparing();
        assert_eq!(host.after(PREPARE / 2), []);
        assert_eq!(
            host.after(PREPARE / 2),
            [
                Act::EndNew,
                Act::TellOld(Word::Stay(ASK, None)),
                untouched("its window was not ready in time")
            ]
        );
    }

    #[test]
    fn the_person_finishes_what_they_hold_first() {
        let mut host = Host::preparing();
        host.held = true;
        assert_eq!(host.sees(Event::New(Word::Ready)), []);
        assert!(host.swap.waits_for_hands());
        assert_eq!(host.after(HOLD / 4), []);
        host.held = false;
        assert_eq!(host.after(HOLD / 4), [Act::TellOld(Word::LetGo(ASK))]);

        // Not for ever.
        let mut host = Host::preparing();
        host.held = true;
        assert_eq!(host.sees(Event::New(Word::Ready)), []);
        assert_eq!(host.after(HOLD), [Act::TellOld(Word::LetGo(ASK))]);
    }

    #[test]
    fn a_window_that_closes_takes_the_new_program_with_it() {
        for event in [Event::Old(Word::Withdraw), Event::Old(Word::Closing)] {
            // Also in place of letting go, as when a save fails.
            for mut host in [Host::preparing(), Host::letting_go()] {
                assert_eq!(
                    host.sees(event.clone()),
                    [Act::EndNew, untouched("the window no longer wanted it")]
                );
                assert_eq!(host.sees(Event::OldEnded), []);
            }
        }
    }

    /// One that ends without a word failed, and its window goes on.
    #[test]
    fn a_window_whose_program_crashes_goes_to_the_new_one() {
        for mut host in [Host::preparing(), Host::letting_go()] {
            assert_eq!(
                host.sees(Event::OldEnded),
                [
                    Act::Watch { shown: false },
                    Act::TellNew(Word::Yours(Facts::new())),
                    Act::Over(Outcome::Replaced)
                ]
            );
            assert!(host.swap.idle());
        }
        assert_eq!(
            Host::taking().sees(Event::OldEnded),
            [Act::Watch { shown: false }, Act::Over(Outcome::Replaced)]
        );
    }

    /// Also when it has let go already: it gets everything back.
    #[test]
    fn a_window_can_call_it_off_until_the_new_one_shows_it() {
        let mut host = Host::taking();
        assert_eq!(
            host.sees(Event::Old(Word::Withdraw)),
            [
                Act::EndNew,
                Act::TellOld(Word::Stay(ASK, None)),
                back("the window no longer wanted it")
            ]
        );
        assert!(host.swap.idle());

        // Each time the person asks for it.
        assert_eq!(host.sees(Event::Old(Word::Withdraw)), []);
    }

    /// The old program leaves as soon as it is told, so the new one must have
    /// been told before.
    #[test]
    fn closing_it_between_the_two_closes_the_new_one() {
        for closing in [Event::Old(Word::Closing), Event::New(Word::Closing)] {
            let mut host = Host::taking();
            assert_eq!(host.sees(closing.clone()), []);
            assert_eq!(
                host.sees(Event::New(Word::Show)),
                [
                    Act::TellNew(Word::End),
                    Act::TellOld(Word::End),
                    Act::Over(Outcome::Closed)
                ]
            );

            let mut host = Host::taking();
            host.sees(closing);
            assert_eq!(
                host.sees(Event::NewEnded),
                [
                    Act::EndNew,
                    Act::TellOld(Word::End),
                    Act::Over(Outcome::Closed)
                ]
            );
        }
    }

    /// `let_go` for one program and the wish for another cross.
    #[test]
    fn an_old_program_that_let_go_for_nobody_stays() {
        let mut host = Host::letting_go();
        host.sees(Event::Old(Word::Withdraw));
        assert_eq!(
            host.sees(Event::Old(Word::Replace(program("3"), ASK))),
            [Act::Start(program("3"))]
        );
        assert_eq!(
            host.sees(Event::Old(Word::Gone(facts()))),
            [Act::TellOld(Word::Stay(ASK, None))]
        );
        assert_eq!(
            host.sees(Event::New(Word::Ready)),
            [Act::TellOld(Word::LetGo(ASK))]
        );
    }

    /// Also when `let_go` for the first one is on its way.
    #[test]
    fn another_program_can_be_asked_for_meanwhile() {
        for mut host in [Host::preparing(), Host::letting_go()] {
            host.now += LET_GO / 2;
            assert_eq!(
                host.sees(Event::Old(Word::Replace(program("3"), Some(2)))),
                [Act::EndNew, Act::Start(program("3"))]
            );
            assert_eq!(host.after(PREPARE / 2), []);
            assert_eq!(
                host.sees(Event::New(Word::Ready)),
                [Act::TellOld(Word::LetGo(Some(2)))]
            );
            let why = "its window ended before its first picture";
            assert_eq!(
                host.sees(Event::NewEnded),
                [
                    Act::EndNew,
                    Act::TellOld(Word::Stay(Some(2), Some(why.into()))),
                    back(why)
                ]
            );
        }
    }

    #[test]
    fn the_old_one_has_the_window_again_when_the_new_one_fails() {
        for (event, why) in [
            (Event::NewEnded, "its window ended before its first picture"),
            (Event::New(Word::Cant("No disk".into())), "No disk"),
        ] {
            for mut host in [Host::letting_go(), Host::taking()] {
                assert_eq!(
                    host.sees(event.clone()),
                    [
                        Act::EndNew,
                        Act::TellOld(Word::Stay(ASK, Some(why.into()))),
                        back(why)
                    ]
                );
                // It may have been about to say so, and hears twice that it
                // stays.
                assert_eq!(
                    host.sees(Event::Old(Word::Gone(facts()))),
                    [Act::TellOld(Word::Stay(ASK, None))]
                );
            }
        }
        let mut host = Host::taking();
        assert_eq!(
            host.after(SHOW),
            [
                Act::EndNew,
                Act::TellOld(Word::Stay(ASK, None)),
                back("its window showed no picture in time")
            ]
        );
    }

    #[test]
    fn an_old_program_that_hangs_makes_room() {
        let mut host = Host::letting_go();
        assert_eq!(
            host.after(LET_GO),
            [
                Act::Watch { shown: false },
                Act::TellNew(Word::Yours(Facts::new())),
                Act::Leave,
                Act::Over(Outcome::Replaced)
            ]
        );
    }

    #[test]
    fn words_out_of_turn_do_nothing() {
        let mut host = Host::new();
        for event in [
            Event::New(Word::Show),
            Event::New(Word::Ready),
            Event::Old(Word::Withdraw),
            Event::NewEnded,
            Event::Time,
        ] {
            assert_eq!(host.sees(event), []);
        }
        let mut host = Host::preparing();
        assert_eq!(host.sees(Event::New(Word::Show)), []);
    }
}
