use super::*;
use crate::{Install, State, Tree, Wanted, Withdrawn, layout::tests::Fixture};
use std::{
    cell::Cell,
    io::{BufRead, BufReader, Write},
    time::Duration,
};

/// What 0.2.20 says, letter by letter. A later version adds lines here for
/// what it says and changes none: computers are updated at different times.
const ASKS_0_2_20: [&str; 5] = [
    r#"{"ask":"hello"}"#,
    r#"{"ask":"status"}"#,
    r#"{"ask":"prepare","version":"0.2.21"}"#,
    r#"{"ask":"go","version":"0.2.21","press":"5e1f","by":"laptop"}"#,
    r#"{"ask":"watch"}"#,
];
const ANSWERS_0_2_20: [&str; 9] = [
    r#"{"hello":{"version":"0.2.20","target":"x86_64-unknown-linux-gnu","asks":["hello","status","prepare","go","watch"]}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","ready":"0.2.21","preparing":{"state":"fetching","version":"0.2.22","received":5,"size":9},"wanted":"0.2.21","presses":["5e1e","5e1f"],"failed":[{"version":"0.2.19","reason":"It did not open"}],"withdrawn":["0.2.18"]}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","preparing":{"state":"failed","why":"It needs 300 MB more space on the disk"}}}"#,
    r#"{"status":{"serving":false,"cant":"It was built from source"}}"#,
    r#"{"prepare":{"accepted":true}}"#,
    r#"{"go":{"accepted":true}}"#,
    r#"{"refused":{"why":"It did not open","retry":false,"reason":"failed"}}"#,
    r#"{"refused":{"why":"something else is changing this installation","retry":true}}"#,
    r#"{"unsupported":"dance"}"#,
];

#[test]
fn every_release_that_speaks_this_is_understood() {
    for said in ASKS_0_2_20 {
        let ask: Ask = serde_json::from_str(said).unwrap();
        assert_eq!(ask.line(), format!("{said}\n"));
    }
    for said in ANSWERS_0_2_20 {
        assert_eq!(Answer::read(said).unwrap().line(), format!("{said}\n"));
    }
    // What a later one adds is passed over, and a greeting is no answer.
    let later = r#"{"status":{"serving":true,"mood":"good","failed":[{"why":1}]},"at":5}"#;
    let status = Answer::read(later).unwrap().status.unwrap();
    assert!(status.serving);
    for greeting in ["Welcome to fw16", "", "{}", r#"{"weather":"fine"}"#, "5"] {
        assert_eq!(Answer::read(greeting), None, "{greeting}");
    }
}

#[test]
fn versions_are_compared_as_releases() {
    assert!(later("0.2.21", "0.2.20"));
    assert!(later("0.2.100", "0.2.20"));
    assert!(!later("0.2.20", "0.2.20"));
    assert!(!later("0.2.20+local", "0.2.20"));
    assert!(!later("0.2.20", "0.2.20+local"));
    assert!(!later("newest", "0.2.20"));
    assert!(reaches("0.2.20+local", "0.2.20"));
    assert!(!reaches("0.2.20", "newest"));
    assert!(is_release("0.2.21") && !is_release("0.2.21+local"));
}

fn go(version: &str, press: &str) -> Ask {
    Ask {
        version: Some(version.into()),
        press: Some(press.into()),
        by: Some("laptop".into()),
        ..Ask::new(GO)
    }
}

/// The word a refusal gives, or that it was accepted.
fn outcome(answer: &Answer) -> &str {
    match answer {
        Answer {
            refused: Some(refused),
            ..
        } => refused.reason.as_deref().unwrap_or("later"),
        Answer { go: Some(it), .. }
        | Answer {
            prepare: Some(it), ..
        } if it.accepted => "accepted",
        _ => "something else",
    }
}

/// A service that a test has say what it likes.
#[derive(Default)]
struct Told {
    running: Option<Running>,
    /// How often it was to look.
    looks: Cell<usize>,
}

impl Told {
    fn runs(tree: &Tree) -> Self {
        Self {
            running: Some(Running {
                version: tree.version().into(),
                serving: true,
                tree: Some(tree.root().into()),
                preparing: None,
            }),
            ..Self::default()
        }
    }
}

impl Service for Told {
    fn running(&self) -> Option<Running> {
        self.running.clone()
    }

    fn look(&self) -> Result<(), Refused> {
        self.looks.set(self.looks.get() + 1);
        Ok(())
    }
}

pub(super) struct Asked {
    pub(super) fixture: Fixture,
    pub(super) trees: Vec<Tree>,
}

impl Asked {
    pub(super) fn new() -> Self {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        Self { fixture, trees }
    }

    pub(super) fn install(&self) -> &Install {
        &self.fixture.install
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        let lock = self.fixture.lock();
        self.install().update_state(&lock, change).unwrap();
    }

    fn wants(&self, version: &str) {
        let wanted = Wanted {
            version: version.into(),
            ..Wanted::default()
        };
        self.change(|state| {
            assert!(state.want(wanted));
        });
    }

    fn is_ready(&self, tree: usize) {
        let next = Some(&self.trees[tree]);
        self.install().set_next(&self.fixture.lock(), next).unwrap();
    }

    fn here<'a>(&self, service: &'a Told) -> Here<'a> {
        Here {
            version: "0.2.20",
            install: Install::at(self.install().prefix()),
            service,
            agent: false,
        }
    }

    fn answer(&self, ask: &Ask) -> Answer {
        answer_to(ask, &self.here(&Told::runs(&self.trees[0])))
    }

    fn status(&self) -> Status {
        self.answer(&Ask::new(STATUS)).status.unwrap()
    }
}

/// A failure counts for one press: hearing of that one again, as after a lost
/// connection, tries nothing again, and pressing again does.
#[test]
fn a_press_is_followed_once() {
    let asked = Asked::new();
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), "accepted");
    let status = asked.status();
    assert_eq!(status.wanted.as_deref(), Some("0.2.21"));
    assert_eq!(status.presses, ["one"]);
    let by = |asked: &Asked| asked.install().state().wanted.unwrap().by;
    assert_eq!(by(&asked).as_deref(), Some("laptop"));

    let lock = asked.fixture.lock();
    asked
        .install()
        .refuse(&lock, &asked.trees[1], "it did not open", None)
        .unwrap();
    drop(lock);
    assert_eq!(asked.status().wanted, None);
    let again = asked.answer(&go("0.2.21", "one"));
    assert_eq!(outcome(&again), Refused::FAILED);
    assert_eq!(again.refused.unwrap().why, "it did not open");
    assert_eq!(asked.status().wanted, None);
    assert_eq!(asked.status().failed.len(), 1);

    assert_eq!(outcome(&asked.answer(&go("0.2.21", "two"))), "accepted");
    assert_eq!(asked.status().presses, ["one", "two"]);
    assert!(asked.status().failed.is_empty());
    let nameless = Ask {
        press: Some("\n".into()),
        ..go("0.2.21", "")
    };
    assert_eq!(outcome(&asked.answer(&nameless)), Refused::UNREADABLE);
}

#[test]
fn what_is_asked_for_is_no_way_back_and_no_way_around() {
    let asked = Asked::new();
    // It has that already.
    assert_eq!(outcome(&asked.answer(&go("0.2.20", "a"))), "accepted");
    assert_eq!(asked.status().wanted, None);
    assert_eq!(outcome(&asked.answer(&go("0.2.22", "b"))), "accepted");
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "c"))), "accepted");
    assert_eq!(asked.status().wanted.as_deref(), Some("0.2.22"));
    assert_eq!(asked.status().presses, ["b"]);

    asked.change(|state| {
        state.withdrawn = vec![Withdrawn {
            version: "0.2.23".into(),
            reason: "it lost messages".into(),
            go_back: true,
        }];
    });
    let withdrawn = asked.answer(&go("0.2.23", "d"));
    assert_eq!(outcome(&withdrawn), Refused::WITHDRAWN);
    for version in ["0.2.30+local", "../0.2.30", "", "newest"] {
        let answer = asked.answer(&go(version, "e"));
        assert_eq!(outcome(&answer), Refused::UNREADABLE, "{version}");
    }
    assert_eq!(asked.status().wanted.as_deref(), Some("0.2.22"));

    let nobody = Told::default();
    let agent = Here {
        agent: true,
        ..asked.here(&nobody)
    };
    assert_eq!(
        outcome(&answer_to(&go("0.2.23", "f"), &agent)),
        Refused::CALLER
    );
    let source = Here {
        install: Err(crate::Error::NotInstalled),
        ..asked.here(&nobody)
    };
    assert_eq!(
        outcome(&answer_to(&go("0.2.23", "g"), &source)),
        Refused::CANT
    );
    let status = answer_to(&Ask::new(STATUS), &source).status.unwrap();
    assert!(status.cant.is_some() && status.running.is_none() && !status.serving);
}

#[test]
fn names_from_elsewhere_are_kept_short_and_plain() {
    let asked = Asked::new();
    let ask = Ask {
        by: Some(format!("lap\u{1b}[31mtop\n{}", "x".repeat(5000))),
        ..go("0.2.21", &"p".repeat(5000))
    };
    assert_eq!(outcome(&asked.answer(&ask)), "accepted");
    let wanted = asked.install().state().wanted.unwrap();
    let by = wanted.by.unwrap();
    assert!(by.starts_with("lap[31mtopxx") && by.len() == 100, "{by}");
    assert_eq!(wanted.press.unwrap().len(), 100);
    // It is the same press however long its name.
    assert_eq!(outcome(&asked.answer(&ask)), "accepted");
    let unknown = asked.answer(&Ask::new(&"dance".repeat(100)));
    assert_eq!(unknown.unsupported.unwrap().len(), 100);
}

#[test]
fn the_service_gets_ready_what_isnt_yet() {
    let asked = Asked::new();
    let mut service = Told::runs(&asked.trees[0]);
    let prepare = |service: &Told, version: &str| {
        let ask = Ask {
            version: Some(version.into()),
            ..Ask::new(PREPARE)
        };
        let answer = answer_to(&ask, &asked.here(service));
        assert_eq!(outcome(&answer), "accepted");
        service.looks.take()
    };
    assert_eq!(prepare(&service, "0.2.21"), 1);
    assert_eq!(prepare(&service, "0.2.20"), 0);
    asked.is_ready(1);
    assert_eq!(prepare(&service, "0.2.21"), 0);
    assert_eq!(prepare(&service, "0.2.22"), 1);
    // Wanting to run it is another question.
    assert_eq!(asked.install().state(), State::default());
    for (press, looks) in [("one", 1), ("one", 1), ("", 0)] {
        answer_to(&go("0.2.21", press), &asked.here(&service));
        assert_eq!(service.looks.take(), looks, "{press:?}");
    }
    asked.change(|state| *state = State::default());

    let status = |service: &Told| {
        let answer = answer_to(&Ask::new(STATUS), &asked.here(service));
        answer.status.unwrap()
    };
    let preparing = Preparing {
        state: "fetching".into(),
        version: Some("0.2.22".into()),
        received: 5,
        size: 9,
        why: None,
    };
    service.running.as_mut().unwrap().preparing = Some(preparing.clone());
    let both = status(&service);
    assert_eq!(both.ready.as_deref(), Some("0.2.21"));
    assert_eq!(both.preparing, Some(preparing));
    // In its first minute it runs already and isn't kept yet.
    let first_minute = status(&Told::runs(&asked.trees[1]));
    assert_eq!(first_minute.ready, None);
    assert_eq!(first_minute.running.as_deref(), Some("0.2.21"));
    assert_eq!(first_minute.selected.as_deref(), Some("0.2.20"));
}

#[test]
fn a_connection_carries_many_questions_and_tells_what_changes() {
    let asked = Asked::new();
    let (questions, mut ask) = std::io::pipe().unwrap();
    let (answers, output) = std::io::pipe().unwrap();
    let mut answers = BufReader::new(answers);
    let mut hear = || {
        let mut line = String::new();
        answers.read_line(&mut line).unwrap();
        Answer::read(&line).unwrap()
    };
    let prefix = asked.install().prefix().to_owned();
    let served = std::thread::spawn(move || {
        let here = Here {
            version: "0.2.20",
            install: Install::at(&prefix),
            service: &Told::default(),
            agent: false,
        };
        serve(questions, output, &here)
    });
    ask.write_all(b"\n{\"ask\":\"hello\"}\nnot json\n{\"ask\":\"dance\"}\n")
        .unwrap();
    assert_eq!(hear().hello.unwrap().version, "0.2.20");
    assert_eq!(outcome(&hear()), Refused::UNREADABLE);
    assert_eq!(hear().unsupported.as_deref(), Some("dance"));

    ask.write_all(Ask::new(WATCH).line().as_bytes()).unwrap();
    assert_eq!(hear().status.unwrap().wanted, None);
    asked.wants("0.2.21");
    assert_eq!(hear().status.unwrap().wanted.as_deref(), Some("0.2.21"));
    // The next question ends that.
    ask.write_all(go("0.2.22", "a").line().as_bytes()).unwrap();
    assert_eq!(outcome(&hear()), "accepted");
    ask.write_all(b"{\"ask\":\"status\"}\n{\"ask\":\"sta")
        .unwrap();
    assert_eq!(hear().status.unwrap().wanted.as_deref(), Some("0.2.22"));
    drop(ask);
    assert_eq!(outcome(&hear()), Refused::UNREADABLE);
    served.join().unwrap().unwrap();
}

#[test]
fn a_computer_is_told_only_what_it_doesnt_know_yet() {
    use computer as is;
    let prepare = Target {
        version: "0.2.21".into(),
        press: None,
        agent: false,
    };
    let pressed = Target {
        press: Some("one".into()),
        ..prepare.clone()
    };
    let some = |it: &str| Some(it.to_owned());
    let old = Status {
        running: some("0.2.20"),
        selected: some("0.2.20"),
        serving: true,
        ..Status::default()
    };
    let stands = |status: &Status, target| {
        let (step, state, says) = stands(status, target);
        (step, state, says.is_some())
    };
    assert_eq!(
        stands(&old, &prepare),
        (Step::Prepare, is::PREPARING, false)
    );
    assert_eq!(stands(&old, &pressed), (Step::Go, is::PREPARING, false));
    let ready = Status {
        ready: some("0.2.21"),
        ..old.clone()
    };
    assert_eq!(stands(&ready, &prepare), (Step::Done, is::READY, false));
    assert_eq!(stands(&ready, &pressed), (Step::Go, is::UPDATING, false));
    let told = Status {
        wanted: some("0.2.21"),
        presses: vec!["one".into()],
        ..ready.clone()
    };
    assert_eq!(stands(&told, &pressed), (Step::Wait, is::UPDATING, false));
    // Somebody pressed there as well, for the same version or a later one.
    let other = Status {
        presses: vec!["two".into()],
        ..told.clone()
    };
    assert_eq!(stands(&other, &pressed).0, Step::Go);
    let later = Status {
        wanted: some("0.2.22"),
        ..other
    };
    assert_eq!(stands(&later, &pressed).0, Step::Wait);

    let starting = Status {
        running: some("0.2.21"),
        serving: false,
        ..told.clone()
    };
    assert_eq!(
        stands(&starting, &pressed),
        (Step::Wait, is::UPDATING, false)
    );
    let first_minute = Status {
        serving: true,
        ..starting
    };
    assert_eq!(
        stands(&first_minute, &pressed),
        (Step::Wait, is::UPDATED, false)
    );
    let done = Status {
        selected: some("0.2.21"),
        ..first_minute
    };
    assert_eq!(stands(&done, &pressed), (Step::Done, is::UPDATED, false));
    let off = Status {
        selected: some("0.2.22"),
        ..Status::default()
    };
    assert_eq!(stands(&off, &pressed), (Step::Done, is::UPDATED, false));

    let failed = Status {
        failed: vec![Failure {
            version: "0.2.21".into(),
            reason: "It did not open".into(),
        }],
        wanted: None,
        ready: None,
        ..told.clone()
    };
    assert_eq!(stands(&failed, &pressed), (Step::Done, is::WENT_BACK, true));
    assert_eq!(stands(&failed, &prepare), (Step::Done, is::CANT, true));
    let again = Target {
        press: some("two"),
        ..pressed.clone()
    };
    assert_eq!(stands(&failed, &again).0, Step::Go);
    // Somebody there chose another version meanwhile.
    let otherwise = Status {
        wanted: None,
        ..told
    };
    assert_eq!(stands(&otherwise, &pressed), (Step::Done, is::READY, false));

    let at_it = |state: &str, why: Option<&str>| Status {
        preparing: Some(Preparing {
            state: state.into(),
            why: why.map(Into::into),
            ..Preparing::default()
        }),
        ..old.clone()
    };
    for goes_on in ["fetching", "a later word"] {
        let status = at_it(goes_on, None);
        assert_eq!(
            stands(&status, &prepare),
            (Step::Wait, is::PREPARING, false)
        );
    }
    let offline = at_it(Preparing::OFFLINE, Some("there is no network"));
    assert_eq!(
        stands(&offline, &prepare),
        (Step::Wait, is::PREPARING, true)
    );
    let full = at_it(Preparing::FAILED, Some("no space"));
    assert_eq!(stands(&full, &prepare), (Step::Prepare, is::CANT, true));
    assert_eq!(stands(&full, &pressed), (Step::Go, is::PREPARING, true));
    for never in [
        Status {
            cant: some("a system package"),
            ..old.clone()
        },
        Status {
            withdrawn: vec!["0.2.21".into()],
            ..old.clone()
        },
    ] {
        assert_eq!(stands(&never, &pressed), (Step::Done, is::CANT, true));
    }
}

#[test]
fn what_is_ready_here_is_followed_once_it_has_proven_itself_there() {
    let there = Status {
        running: Some("0.2.21".into()),
        selected: Some("0.2.21".into()),
        serving: true,
        ..Status::default()
    };
    let offered = |version: &str| State {
        checked: Some(crate::state::Checked {
            at: 1,
            version: Some(version.into()),
            error: None,
        }),
        ..State::default()
    };
    let state = offered("0.2.21");
    assert!(follows(&state, "0.2.21", &there));
    // Nobody pressed for that one, here or there.
    assert!(!follows(&offered("0.2.22"), "0.2.22", &there));
    // It was asked for by name there, before everybody is offered it.
    assert!(!follows(&offered("0.2.20"), "0.2.21", &there));
    let first_minute = Status {
        selected: Some("0.2.20".into()),
        ..there.clone()
    };
    assert!(!follows(&state, "0.2.21", &first_minute));
    let taken_back = Status {
        withdrawn: vec!["0.2.21".into()],
        ..there.clone()
    };
    assert!(!follows(&state, "0.2.21", &taken_back));
    let went_back = State {
        failed: vec![crate::state::Failed {
            tree: "0.2.21-1".into(),
            version: "0.2.21".into(),
            reason: "you went back".into(),
            at: 1,
            retry: None,
        }],
        ..state
    };
    assert!(!follows(&went_back, "0.2.21", &there));
}

#[test]
fn it_goes_on_once_it_is_ready_and_has_proven_itself() {
    let asked = Asked::new();
    let has_to = |running: usize| match own(asked.install(), &asked.trees[running]).unwrap() {
        Own::Nothing => "nothing".to_owned(),
        Own::Prepare(version) => format!("prepare {version}"),
        Own::Update(tree) => format!("update to {}", tree.version()),
    };
    asked.is_ready(2);
    assert_eq!(has_to(0), "nothing", "nobody asked");
    // A later one than was asked for will do.
    asked.wants("0.2.21");
    assert_eq!(has_to(0), "update to 0.2.22");
    assert_eq!(has_to(1), "nothing", "it runs what was asked for");
    asked.wants("0.2.22");
    assert_eq!(has_to(1), "nothing", "it has yet to prove itself");
    assert_eq!(has_to(2), "nothing");
    asked.wants("0.2.23");
    assert_eq!(has_to(0), "prepare 0.2.23");
}
