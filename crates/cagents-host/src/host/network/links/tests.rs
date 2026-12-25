use std::sync::{Arc, Mutex, MutexGuard};

use super::*;
use crate::install::network::{
    Accepted, Answer, Failure, GO, HELLO, Hello, PREPARE, Preparing, WATCH,
};

const MINUTE: Duration = Duration::from_secs(60);

/// Every conversation: whom it is with, what was asked, and whether it goes on.
#[derive(Default)]
struct Calls(Vec<(String, Vec<Ask>, bool)>);

struct Phone {
    calls: Arc<Mutex<Calls>>,
    number: usize,
}

impl Line for Phone {
    fn ask(&mut self, ask: &Ask) -> io::Result<()> {
        lock(&self.calls).0[self.number].1.push(ask.clone());
        Ok(())
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        lock(&self.calls).0[self.number].2 = false;
    }
}

fn lock(calls: &Mutex<Calls>) -> MutexGuard<'_, Calls> {
    calls.lock().unwrap_or_else(|error| error.into_inner())
}

struct World {
    links: Links,
    calls: Arc<Mutex<Calls>>,
    now: Instant,
    reached: Option<SystemTime>,
}

impl World {
    fn new() -> Self {
        let calls = Arc::<Mutex<Calls>>::default();
        let dial = {
            let calls = Arc::clone(&calls);
            move |number: u64, device: &Device| {
                if device.host == "broken" {
                    return Err(io::Error::other("no ssh here"));
                }
                let mut known = lock(&calls);
                known.0.push((device.name.clone(), Vec::new(), true));
                assert_eq!(known.0.len() as u64, number);
                let calls = Arc::clone(&calls);
                let number = known.0.len() - 1;
                Ok(Box::new(Phone { calls, number }) as Box<dyn Line>)
            }
        };
        Self {
            links: Links::new("laptop".into(), Box::new(dial)),
            calls,
            now: Instant::now(),
            reached: None,
        }
    }

    fn aim(&mut self, names: &[&str], aims: &[Target]) {
        let asked = names.iter().map(|name| (linked(name), aims.to_vec()));
        self.links.aim(asked.collect(), self.now);
        self.tick(Duration::ZERO);
    }

    fn tick(&mut self, later: Duration) {
        self.now += later;
        self.links.tick(self.now, |_| self.reached);
    }

    fn hears(&mut self, number: u64, heard: Heard) {
        self.links.hear(number, heard, self.now);
    }

    fn answers(&mut self, number: u64, answer: Answer) {
        self.hears(number, Heard::Answer(Box::new(answer)));
    }

    /// How it is, after the greeting.
    fn is(&mut self, number: u64, status: Status) {
        self.answers(
            number,
            Answer {
                hello: Some(Hello::default()),
                ..Answer::default()
            },
        );
        self.says(number, status);
    }

    fn says(&mut self, number: u64, status: Status) {
        self.answers(
            number,
            Answer {
                status: Some(status),
                ..Answer::default()
            },
        );
    }

    fn accepts(&mut self, number: u64) {
        self.answers(
            number,
            Answer {
                go: Some(Accepted { accepted: true }),
                ..Answer::default()
            },
        );
    }

    fn calls(&self) -> usize {
        lock(&self.calls).0.len()
    }

    fn asked(&self, number: usize) -> Vec<String> {
        let calls = lock(&self.calls);
        let asked = &calls.0[number - 1].1;
        asked.iter().map(|ask| ask.ask.clone()).collect()
    }

    fn goes_on(&self, number: usize) -> bool {
        lock(&self.calls).0[number - 1].2
    }

    fn computers(&self) -> Vec<(String, String, Option<String>)> {
        let computers = self.links.computers().into_iter();
        computers.map(|it| (it.name, it.state, it.says)).collect()
    }

    fn states(&self) -> Vec<String> {
        self.computers().into_iter().map(|it| it.1).collect()
    }
}

fn linked(name: &str) -> Linked {
    Linked {
        device: Device {
            name: name.into(),
            host: name.into(),
            executable: "cagents".into(),
        },
        together: name != "server",
    }
}

fn target(version: &str, press: Option<&str>) -> Target {
    Target {
        version: version.into(),
        press: press.map(Into::into),
        agent: false,
    }
}

fn runs(version: &str) -> Status {
    Status {
        running: Some(version.into()),
        selected: Some(version.into()),
        serving: true,
        ..Status::default()
    }
}

#[test]
fn the_button_waits_for_those_that_get_ready_and_for_nobody_else() {
    let mut world = World::new();
    assert!(!world.links.waits());
    world.aim(&["mac", "desk", "server"], &[target("0.2.21", None)]);
    assert_eq!(world.calls(), 2, "one is updated apart");
    assert_eq!(world.asked(1), [HELLO]);
    assert_eq!(world.states(), ["unknown", "unknown", "apart"]);
    assert!(world.links.waits());

    world.is(1, runs("0.2.20"));
    assert_eq!(world.asked(1), [HELLO, WATCH, PREPARE]);
    world.hears(2, Heard::Ended(Ended::Away));
    assert_eq!(world.states(), ["preparing", "asleep", "apart"]);
    assert!(world.links.waits());
    world.accepts(1);
    world.says(
        1,
        Status {
            ready: Some("0.2.21".into()),
            ..runs("0.2.20")
        },
    );
    assert_eq!(world.states(), ["ready", "asleep", "apart"]);
    assert!(!world.links.waits());
    assert!(!world.goes_on(1), "nothing is left to say");
    assert!(!world.links.finished(), "one has yet to answer");
}

#[test]
fn a_press_reaches_each_in_the_conversation_it_has() {
    let mut world = World::new();
    world.aim(&["mac"], &[target("0.2.21", None)]);
    world.is(1, runs("0.2.20"));
    world.accepts(1);
    world.aim(&["mac"], &[target("0.2.21", Some("one"))]);
    world.says(1, runs("0.2.20"));
    assert_eq!(world.calls(), 1);
    assert_eq!(world.asked(1), [HELLO, WATCH, PREPARE, WATCH, GO]);
    world.accepts(1);
    world.says(1, runs("0.2.21"));
    assert_eq!(world.states(), ["updated"]);
    assert!(world.links.finished());
    assert_eq!(
        world.links.theirs().collect::<Vec<_>>(),
        [("mac", &runs("0.2.21"))]
    );
    // It isn't called again, also once the press is forgotten.
    world.tick(100 * MINUTE);
    world.aim(&["mac"], &[]);
    world.links.wake(world.now);
    world.tick(100 * MINUTE);
    assert_eq!(world.calls(), 1);
    assert_eq!(world.states(), ["updated"]);
    // The next version is another matter.
    world.aim(&["mac"], &[target("0.2.22", None)]);
    assert_eq!(world.calls(), 2);
    assert_eq!(world.states(), ["unknown"]);
}

#[test]
fn one_that_sleeps_is_called_ever_more_rarely_until_something_changes() {
    let mut world = World::new();
    world.aim(&["mac"], &[target("0.2.21", Some("one"))]);
    // It never says a word.
    world.tick(FIRST_WORD + Duration::from_secs(1));
    assert!(!world.goes_on(1));
    assert_eq!(world.states(), ["asleep"]);
    let mut pauses = Vec::new();
    for number in 2..=6 {
        let since = world.now;
        while world.calls() < number {
            world.tick(MINUTE / 2);
        }
        pauses.push(world.now.duration_since(since).as_secs() / 60);
        world.hears(number as u64, Heard::Ended(Ended::Away));
    }
    assert_eq!(pauses, [1, 2, 5, 15, 60]);

    // A window reaches it.
    world.tick(MINUTE);
    assert_eq!(world.calls(), 6);
    world.reached = Some(SystemTime::now());
    world.tick(MINUTE);
    assert_eq!(world.calls(), 7);
    world.hears(7, Heard::Ended(Ended::Away));
    world.tick(MINUTE / 2);
    assert_eq!(world.calls(), 7, "once");
    // This computer wakes up.
    world.links.wake(world.now);
    world.tick(Duration::ZERO);
    assert_eq!(world.calls(), 8);
    // What an older conversation still says is not heard.
    world.hears(7, Heard::Ended(Ended::Failed("why".into())));
    assert!(world.goes_on(8));
    assert_eq!(world.states(), ["asleep"]);
}

#[test]
fn one_that_goes_away_in_the_middle_is_asked_again() {
    let mut world = World::new();
    world.aim(&["mac"], &[target("0.2.21", Some("one"))]);
    world.is(1, runs("0.2.20"));
    world.accepts(1);
    let fetching = |received| Status {
        wanted: Some("0.2.21".into()),
        presses: vec!["one".into()],
        preparing: Some(Preparing {
            state: "fetching".into(),
            received,
            ..Preparing::default()
        }),
        ..runs("0.2.20")
    };
    for received in 0..4 {
        world.tick(6 * MINUTE);
        assert!(world.goes_on(1));
        world.says(1, fetching(received));
    }
    world.tick(SILENCE + MINUTE);
    assert!(!world.goes_on(1));
    assert_eq!(world.states(), ["preparing"]);
    assert!(!world.links.finished());
    world.tick(MINUTE);
    assert_eq!(world.calls(), 2);
    world.is(2, fetching(5));
    assert_eq!(world.asked(2), [HELLO, WATCH], "it knows already");
}

#[test]
fn what_a_person_should_know_is_a_sentence() {
    let mut world = World::new();
    world.aim(&["old", "full", "back"], &[target("0.2.21", Some("one"))]);
    world.hears(1, Heard::Ended(Ended::Older));
    world.hears(
        2,
        Heard::Ended(Ended::Failed("The login was refused".into())),
    );
    world.is(
        3,
        Status {
            presses: vec!["one".into()],
            failed: vec![Failure {
                version: "0.2.21".into(),
                reason: "It ended while it opened a chat".into(),
            }],
            ..runs("0.2.20")
        },
    );
    let [old, full, back] = &world.computers()[..] else {
        panic!("one is missing");
    };
    assert_eq!(old.1, "older");
    assert!(old.2.as_ref().unwrap().contains("from before 0.2.20"));
    assert_eq!(full.2.as_deref(), Some("The login was refused"));
    assert_eq!(back.1, "went_back");
    assert_eq!(
        back.2.as_deref(),
        Some(
            "cagents 0.2.21 didn't work there, so 0.2.20 is back. It ended while it opened a chat"
        )
    );
    assert!(!world.links.waits());
    // One may do better soon, the others not before somebody helps them.
    assert_eq!(world.calls(), 3);
    world.tick(MINUTE);
    assert_eq!(world.calls(), 4);
    world.hears(
        4,
        Heard::Ended(Ended::Failed("The login was refused".into())),
    );
    world.links.aim(
        ["old", "back"]
            .map(|name| (linked(name), vec![target("0.2.21", Some("one"))]))
            .into(),
        world.now,
    );
    assert!(world.links.finished());
    world.tick(CANT - 2 * MINUTE);
    assert_eq!(world.calls(), 4);
    world.tick(2 * MINUTE);
    assert_eq!(world.calls(), 6);
}

/// What it runs there, this computer may follow.
#[test]
fn one_that_is_ready_is_asked_now_and_then_whether_it_went_on() {
    let mut world = World::new();
    world.aim(&["mac"], &[target("0.2.21", None)]);
    let ready = Status {
        ready: Some("0.2.21".into()),
        ..runs("0.2.20")
    };
    world.is(1, ready);
    world.tick(READY - MINUTE);
    assert_eq!(world.calls(), 1);
    world.tick(MINUTE);
    assert_eq!(world.calls(), 2);
    world.is(2, runs("0.2.21"));
    assert_eq!(world.states(), ["updated"]);
    let (_, there) = world.links.theirs().next().unwrap();
    assert_eq!(there.running.as_deref(), Some("0.2.21"));
}

#[test]
fn one_that_cannot_be_called_holds_nobody_up() {
    let mut world = World::new();
    world.aim(&["broken"], &[target("0.2.21", None)]);
    assert_eq!(
        world.computers()[0].2.as_deref(),
        Some("It can't be reached: no ssh here")
    );
    assert!(!world.links.waits());
    assert!(!world.links.finished());
}
