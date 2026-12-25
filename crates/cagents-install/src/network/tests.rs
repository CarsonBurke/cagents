use super::*;
use crate::{Checked, Install, State, Withdrawn, layout::tests::Fixture};
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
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
const ANSWERS_0_2_20: [&str; 8] = [
    r#"{"hello":{"version":"0.2.20","target":"x86_64-unknown-linux-gnu","asks":["hello","status","prepare","go","watch"]}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","ready":"0.2.21","wanted":"0.2.21","press":"5e1f","failed":[{"version":"0.2.21","reason":"it did not open","press":"5e1e"}],"withdrawn":["0.2.18"],"trouble":"it needs 300 MB more space on the disk"}}"#,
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

struct Asked {
    fixture: Fixture,
    trees: Vec<crate::Tree>,
}

impl Asked {
    fn new() -> Self {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21", "0.2.22"]);
        Self { fixture, trees }
    }

    fn install(&self) -> &Install {
        &self.fixture.install
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        let lock = self.fixture.lock();
        self.install().update_state(&lock, change).unwrap();
    }

    fn here<'a>(&self, service: &'a dyn Fn() -> Option<Service>) -> Here<'a> {
        Here {
            version: "0.2.20",
            install: Install::at(self.install().prefix()),
            service,
            agent: false,
        }
    }

    fn answer(&self, ask: &Ask) -> Answer {
        let tree = self.trees[0].root().to_owned();
        self.answer_while(ask, "0.2.20", tree)
    }

    /// While the service is of `version`, in `tree`.
    fn answer_while(&self, ask: &Ask, version: &str, tree: PathBuf) -> Answer {
        let service = || {
            Some(Service {
                version: version.into(),
                serving: true,
                tree: Some(tree.clone()),
            })
        };
        answer_to(ask, &self.here(&service))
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
    assert_eq!(status.press.as_deref(), Some("one"));
    let by = |asked: &Asked| asked.install().state().wanted.unwrap().by;
    assert_eq!(by(&asked).as_deref(), Some("laptop"));

    let refuse = |asked: &Asked| {
        let lock = asked.fixture.lock();
        asked
            .install()
            .refuse(&lock, &asked.trees[1], "it did not open", None)
            .unwrap();
    };
    refuse(&asked);
    assert_eq!(asked.status().wanted, None);
    let again = asked.answer(&go("0.2.21", "one"));
    assert_eq!(outcome(&again), Refused::FAILED);
    assert_eq!(again.refused.unwrap().why, "it did not open");
    assert_eq!(asked.status().wanted, None);
    assert_eq!(asked.status().failed.len(), 1);

    assert_eq!(outcome(&asked.answer(&go("0.2.21", "two"))), "accepted");
    assert_eq!(asked.status().press.as_deref(), Some("two"));
    assert!(asked.status().failed.is_empty());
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
    assert_eq!(asked.status().press.as_deref(), Some("b"));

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

    let nobody = || None;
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
fn it_says_whether_it_is_ready_and_what_is_in_the_way() {
    let asked = Asked::new();
    let prepare = Ask {
        version: Some("0.2.21".into()),
        ..Ask::new(PREPARE)
    };
    let looked = |error: Option<&str>, at| {
        asked.change(|state| {
            state.checked = Some(Checked {
                at,
                version: None,
                error: error.map(Into::into),
            });
        });
    };
    // What went wrong before it was asked is no answer.
    looked(Some("no network"), 5);
    assert_eq!(outcome(&asked.answer(&prepare)), "accepted");
    assert_eq!(asked.status().trouble, None);
    let state = asked.install().state();
    assert!(to_prepare(asked.install(), &state));
    let at = state.prepare.unwrap().at;
    looked(Some("no space"), at + 1);
    assert_eq!(asked.status().trouble.as_deref(), Some("no space"));
    // Asked once more, it looks once more.
    asked.change(|state| state.prepare.as_mut().unwrap().at = 1);
    assert_eq!(outcome(&asked.answer(&prepare)), "accepted");
    assert!(asked.install().state().prepare.unwrap().at >= at);

    let next = &asked.trees[1];
    let lock = asked.fixture.lock();
    asked.install().set_next(&lock, Some(next)).unwrap();
    drop(lock);
    assert!(!to_prepare(asked.install(), &asked.install().state()));
    let status = asked.status();
    assert_eq!(status.ready.as_deref(), Some("0.2.21"));
    assert_eq!(status.trouble, None);
    // In its first minute it runs already and isn't kept yet.
    let status = asked
        .answer_while(&Ask::new(STATUS), "0.2.21", next.root().to_owned())
        .status
        .unwrap();
    assert_eq!(status.ready, None);
    assert_eq!(status.running.as_deref(), Some("0.2.21"));
    assert_eq!(status.selected.as_deref(), Some("0.2.20"));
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
            service: &|| None,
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
    asked.change(|state| state.want("0.2.21", None));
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
    use Computer as Is;
    let prepare = Target {
        version: "0.2.21".into(),
        press: None,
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
        (Step::Prepare, Is::PREPARING, false)
    );
    assert_eq!(stands(&old, &pressed), (Step::Go, Is::PREPARING, false));
    let ready = Status {
        ready: some("0.2.21"),
        ..old.clone()
    };
    assert_eq!(stands(&ready, &prepare), (Step::Done, Is::READY, false));
    assert_eq!(stands(&ready, &pressed), (Step::Go, Is::UPDATING, false));
    let told = Status {
        wanted: some("0.2.21"),
        press: some("one"),
        ..ready.clone()
    };
    assert_eq!(stands(&told, &pressed), (Step::Wait, Is::UPDATING, false));
    // Somebody pressed there as well, for the same version or a later one.
    let other = Status {
        press: some("two"),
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
        ..told
    };
    assert_eq!(
        stands(&starting, &pressed),
        (Step::Wait, Is::UPDATING, false)
    );
    let done = Status {
        serving: true,
        ..starting
    };
    assert_eq!(stands(&done, &pressed), (Step::Done, Is::UPDATED, false));
    let off = Status {
        selected: some("0.2.22"),
        ..Status::default()
    };
    assert_eq!(stands(&off, &pressed), (Step::Done, Is::UPDATED, false));

    let failed = Status {
        failed: vec![Failure {
            version: "0.2.21".into(),
            reason: "it did not open".into(),
            press: some("one"),
        }],
        ..old.clone()
    };
    assert_eq!(stands(&failed, &pressed), (Step::Done, Is::WENT_BACK, true));
    let again = Target {
        press: some("two"),
        ..pressed.clone()
    };
    assert_eq!(stands(&failed, &again).0, Step::Go);
    let full = Status {
        trouble: some("no space"),
        ..old.clone()
    };
    assert_eq!(stands(&full, &prepare), (Step::Prepare, Is::CANT, true));
    assert_eq!(stands(&full, &pressed), (Step::Go, Is::PREPARING, true));
    for never in [
        Status {
            cant: some("a system package"),
            ..old.clone()
        },
        Status {
            withdrawn: vec!["0.2.21".into()],
            ..old
        },
    ] {
        assert_eq!(stands(&never, &pressed), (Step::Done, Is::CANT, true));
    }
}

#[test]
fn a_later_version_is_followed_once_it_has_proven_itself() {
    let there = Status {
        running: Some("0.2.21".into()),
        selected: Some("0.2.21".into()),
        serving: true,
        ..Status::default()
    };
    let state = State::default();
    let later = Some("0.2.21".to_owned());
    assert_eq!(follows("0.2.20", &state, &there), later);
    assert_eq!(follows("0.2.21", &state, &there), None);
    assert_eq!(follows("0.2.22", &state, &there), None);
    let first_minute = Status {
        selected: Some("0.2.20".into()),
        ..there.clone()
    };
    assert_eq!(follows("0.2.20", &state, &first_minute), None);
    let source = Status {
        running: Some("0.2.21+local".into()),
        selected: Some("0.2.21+local".into()),
        ..there.clone()
    };
    assert_eq!(follows("0.2.20", &state, &source), None);

    let asked = Asked::new();
    let lock = asked.fixture.lock();
    let install = asked.install();
    install
        .refuse(&lock, &asked.trees[1], "you went back", None)
        .unwrap();
    assert_eq!(follows("0.2.20", &install.state(), &there), None);
}

#[test]
fn it_goes_on_once_it_is_ready_and_has_proven_itself() {
    let asked = Asked::new();
    let (install, trees) = (asked.install(), &asked.trees);
    let due = |running: usize| {
        let due = due(install, &trees[running]).unwrap();
        due.map(|tree| tree.version().to_owned())
    };
    let later = Some("0.2.22".to_owned());
    install
        .set_next(&asked.fixture.lock(), Some(&trees[2]))
        .unwrap();
    assert_eq!(due(0), None, "nobody asked");
    // A later one than was asked for will do.
    asked.change(|state| state.want("0.2.21", None));
    assert_eq!(due(0), later);
    assert_eq!(due(1), None, "it runs what was asked for");
    asked.change(|state| state.want("0.2.22", None));
    assert_eq!(due(1), None, "it has yet to prove itself");
    assert_eq!(due(2), None);
    asked.change(|state| state.want("0.2.23", None));
    assert_eq!(due(0), None, "that one isn't ready");
}
