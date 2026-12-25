use super::*;
use crate::{Install, State, Tree, Wanted, Withdrawn, layout::tests::Fixture};
use std::{
    cell::Cell,
    io::{BufRead, BufReader, Write},
    time::Duration,
};

/// What 0.2.20 says, letter by letter. A later version adds lines here for
/// what it says and changes none: computers are updated at different times.
const ASKS_0_2_20: [&str; 6] = [
    r#"{"ask":"hello"}"#,
    r#"{"ask":"status"}"#,
    r#"{"ask":"prepare"}"#,
    r#"{"ask":"prepare","version":"0.2.21"}"#,
    r#"{"ask":"go","version":"0.2.21","press":"5e1f","by":"laptop","ago":5}"#,
    r#"{"ask":"watch"}"#,
];
const ANSWERS_0_2_20: [&str; 11] = [
    r#"{"hello":{"version":"0.2.20","target":"x86_64-unknown-linux-gnu","asks":["hello","status","prepare","go","watch"]}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","ready":"0.2.21","preparing":{"state":"fetching","version":"0.2.22","received":5,"size":9},"wanted":"0.2.21","presses":["5e1e","5e1f"],"failed":[{"version":"0.2.19","reason":"It did not open"}],"withdrawn":["0.2.18"]}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","preparing":{"state":"failed","why":"It needs 300 MB more space on the disk"}}}"#,
    r#"{"status":{"running":"unknown","serving":false,"selected":"0.2.20","ready":"0.2.21"}}"#,
    r#"{"status":{"running":"0.2.20","serving":true,"selected":"0.2.20","ready":"0.2.21","wanted":"0.2.21","trouble":"It is still restoring","presses":["5e1f"]}}"#,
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
                ..Running::default()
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

    pub(super) fn wants(&self, version: &str) {
        let wanted = Wanted {
            version: version.into(),
            ..Wanted::default()
        };
        self.change(|state| {
            assert!(state.want(wanted));
        });
    }

    pub(super) fn is_ready(&self, tree: usize) {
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
    // Also where the failure is forgotten, nothing begins anew.
    asked.change(|state| state.failed.clear());
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), Refused::OVER);
    assert_eq!(asked.status().wanted, None);

    assert_eq!(outcome(&asked.answer(&go("0.2.21", "two"))), "accepted");
    assert_eq!(asked.status().presses, ["one", "two"]);
    assert!(asked.status().failed.is_empty());
    let nameless = Ask {
        press: Some("\n".into()),
        ..go("0.2.21", "")
    };
    assert_eq!(outcome(&asked.answer(&nameless)), Refused::UNREADABLE);
}

/// What failed for want of room on the disk is tried again by itself, so
/// whoever repeats that press must not take it for over.
#[test]
fn a_press_lasts_as_long_as_its_version_is_wanted() {
    let asked = Asked::new();
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), "accepted");
    let (tree, pause) = (&asked.trees[1], Duration::from_secs(60));
    asked
        .install()
        .refuse(&asked.fixture.lock(), tree, "no room", Some(pause))
        .unwrap();
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), "accepted");
    let status = asked.status();
    assert_eq!(status.wanted.as_deref(), Some("0.2.21"));
    assert_eq!(status.failed[0].reason, "no room");
    // Once a temporary pause expires, it is no longer reported as failed.
    asked
        .install()
        .refuse(
            &asked.fixture.lock(),
            tree,
            "took too long",
            Some(Duration::ZERO),
        )
        .unwrap();
    assert!(asked.status().failed.is_empty());
}

/// Somebody who goes back from a version has the last word over the press that
/// brought it, however late that one is repeated.
#[test]
fn a_press_for_what_is_there_already_counts_too() {
    let asked = Asked::new();
    let install = asked.install();
    install
        .keep(&asked.fixture.lock(), &asked.trees[1])
        .unwrap();
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), "accepted");
    assert_eq!(asked.status().presses, ["one"]);

    install
        .keep(&asked.fixture.lock(), &asked.trees[0])
        .unwrap();
    install
        .refuse(
            &asked.fixture.lock(),
            &asked.trees[1],
            "somebody went back",
            None,
        )
        .unwrap();
    let again = asked.answer(&go("0.2.21", "one"));
    assert_eq!(outcome(&again), Refused::FAILED);
    assert_eq!(asked.status().wanted, None);
}

/// Another computer's press does not pull this one back onto a version that
/// failed here or that somebody explicitly went back from, whether that press
/// happened before or after. A newer release, a local press here, or retrying
/// a temporary try-out pause still goes through.
#[test]
fn a_remote_press_does_not_undo_a_permanent_refusal() {
    let asked = Asked::new();
    let went_back = |ago: u64| {
        let lock = asked.fixture.lock();
        let (install, tree) = (asked.install(), &asked.trees[1]);
        install
            .refuse(&lock, tree, "somebody went back", None)
            .unwrap();
        let change = |state: &mut State| state.failed[0].at -= ago;
        install.update_state(&lock, change).unwrap();
    };
    let pressed = |press: &str, ago| Ask {
        ago: Some(ago),
        ..go("0.2.21", press)
    };
    went_back(60);
    // An earlier press, a brand-new press (as from running `cagents update`
    // on another computer), and a skewed clock all stay refused.
    for (press, ago, skew) in [("one", 3600, 0), ("two", 5, 0), ("three", 0, 1_000_000)] {
        if skew > 0 {
            asked.change(|state| state.failed[0].at += skew);
        }
        let refused = asked.answer(&pressed(press, ago));
        assert_eq!(outcome(&refused), Refused::FAILED);
        assert_eq!(refused.refused.unwrap().why, "somebody went back");
        let status = asked.status();
        assert_eq!(status.wanted, None);
        assert!(status.presses.iter().any(|it| it == press));
        assert_eq!(status.failed.len(), 1);
    }
    // A newer release is unaffected.
    assert_eq!(outcome(&asked.answer(&go("0.2.22", "four"))), "accepted");
    assert_eq!(asked.status().wanted.as_deref(), Some("0.2.22"));

    // A temporary refusal (such as a try-out pause) can still be retried by a
    // new press once whatever was in the way is resolved.
    asked.change(|state| *state = State::default());
    let lock = asked.fixture.lock();
    asked
        .install()
        .refuse(
            &lock,
            &asked.trees[1],
            "needs a library",
            Some(Duration::from_secs(3600)),
        )
        .unwrap();
    drop(lock);
    assert_eq!(outcome(&asked.answer(&pressed("five", 0))), "accepted");
    assert_eq!(asked.status().wanted.as_deref(), Some("0.2.21"));

    // A local press on this computer still clears its own permanent refusal.
    went_back(0);
    let lock = asked.fixture.lock();
    let local = super::press(
        asked.install(),
        &lock,
        &asked.trees[0],
        "0.2.21",
        "local",
        false,
        false,
    )
    .unwrap();
    assert_eq!(local.wanted.unwrap().version, "0.2.21");
    assert!(local.failed.is_empty());
}

#[test]
fn a_remote_press_for_the_same_wanted_version_keeps_its_try_count() {
    let asked = Asked::new();
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "one"))), "accepted");
    asked.change(|state| {
        state.wanted.as_mut().unwrap().tries = 2;
    });
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "two"))), "accepted");
    assert_eq!(asked.install().state().wanted.unwrap().tries, 2);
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
    // Not "c", which may still be needed if nothing comes of the later one.
    assert_eq!(asked.status().presses, ["a", "b"]);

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
    // One that was taken back is in nobody's way.
    asked.change(|state| state.withdrawn[0].version = "0.2.22".into());
    assert_eq!(outcome(&asked.answer(&go("0.2.21", "c"))), "accepted");
    assert_eq!(asked.status().wanted.as_deref(), Some("0.2.21"));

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

/// What a version printed as it failed may be long, and a line that is too
/// long would end every conversation until that is forgotten.
#[test]
fn no_answer_is_too_long_to_be_read() {
    let asked = Asked::new();
    let long = "\u{1f980}\n".repeat(2_000);
    asked.change(|state| {
        for number in 0..16 {
            let press = format!("{number:0>100}");
            state.want(Wanted {
                version: "0.2.21".into(),
                press: Some(press),
                ..Wanted::default()
            });
        }
    });
    let lock = asked.fixture.lock();
    for number in 0..16 {
        let (tree, version) = (format!("tree-{number}"), format!("0.2.{number}"));
        let install = asked.install();
        install
            .refuse_named(&lock, &tree, &version, &long, None)
            .unwrap();
    }
    asked
        .install()
        .refuse(&lock, &asked.trees[1], &long, None)
        .unwrap();
    drop(lock);
    let mut service = Told::runs(&asked.trees[0]);
    let running = service.running.as_mut().unwrap();
    running.trouble = Some(long.clone());
    running.preparing = Some(Preparing {
        why: Some(long.clone()),
        ..Preparing::default()
    });
    let here = asked.here(&service);
    let answer = answer_to(&Ask::new(STATUS), &here);
    let status = answer.status.as_ref().unwrap();
    assert_eq!((status.failed.len(), status.presses.len()), (16, 16));
    assert!(answer.line().len() < 32 * 1024);
    let refused = answer_to(&go("0.2.21", &format!("{:0>100}", 5)), &here);
    assert_eq!(outcome(&refused), Refused::FAILED);
    assert!(refused.line().len() < 2048);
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
    // Whatever is offered there.
    let any = answer_to(&Ask::new(PREPARE), &asked.here(&service));
    assert_eq!((outcome(&any), service.looks.take()), ("accepted", 1));
    // Wanting to run it is another question.
    assert_eq!(asked.install().state(), State::default());
    for (version, press, looks) in [
        ("0.2.21", "one", 1),
        ("0.2.21", "one", 1),
        ("0.2.21", "", 0),
        ("0.2.20", "two", 0),
    ] {
        answer_to(&go(version, press), &asked.here(&service));
        assert_eq!(service.looks.take(), looks, "{version} {press:?}");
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
        loop {
            let mut line = String::new();
            answers.read_line(&mut line).unwrap();
            // Nothing changed for a while.
            if line != "\n" {
                return Answer::read(&line).unwrap();
            }
        }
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

/// Neither side may wait for good on a connection that ended without a word.
#[test]
fn who_watches_is_told_that_somebody_is_still_there() {
    let asked = Asked::new();
    let (questions, mut ask) = std::io::pipe().unwrap();
    let (answers, output) = std::io::pipe().unwrap();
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
    ask.write_all(Ask::new(WATCH).line().as_bytes()).unwrap();
    let mut lines = BufReader::new(answers).lines().map(Result::unwrap);
    assert!(Answer::read(&lines.next().unwrap()).is_some());
    assert_eq!(lines.next().unwrap(), "");
    assert_eq!(lines.next().unwrap(), "");
    // It ends with the questions, although nobody asked it to stop.
    drop(ask);
    served.join().unwrap().unwrap();
}

#[test]
fn a_question_without_an_end_is_not_read_for_good() {
    let asked = Asked::new();
    let mut said = Vec::new();
    let question = std::io::Cursor::new(vec![b'a'; 65 * 1024]);
    serve(question, &mut said, &asked.here(&Told::default())).unwrap();
    let said = String::from_utf8(said).unwrap();
    assert_eq!(said.lines().count(), 1);
    assert_eq!(outcome(&Answer::read(&said).unwrap()), Refused::UNREADABLE);
}
