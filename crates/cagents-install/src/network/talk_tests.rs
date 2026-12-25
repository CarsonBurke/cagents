use super::{tests::Asked, *};
use crate::{Checked, State, Target, Tree};

fn target(version: &str, press: Option<&str>) -> Target {
    Target {
        version: version.into(),
        press: press.map(Into::into),
        agent: false,
    }
}

fn old() -> Status {
    Status {
        running: Some("0.2.20".into()),
        selected: Some("0.2.20".into()),
        serving: true,
        ..Status::default()
    }
}

fn says(status: Status) -> Answer {
    Answer {
        status: Some(status),
        ..Answer::default()
    }
}

fn accepts() -> Answer {
    Answer {
        go: Some(Accepted { accepted: true }),
        ..Answer::default()
    }
}

fn word(turn: Turn) -> String {
    match turn {
        Turn::Ask(ask) => ask.ask,
        Turn::Listen => "listen".into(),
        Turn::Over { again: true } => "again later".into(),
        Turn::Over { again: false } => "done".into(),
    }
}

/// Getting ready, the press, the switch and the first minute there are one
/// conversation.
#[test]
fn a_linked_computer_is_brought_along_in_one_conversation() {
    let mut talk = Talk::new("laptop", vec![target("0.2.21", None)]);
    assert_eq!(talk.begin().ask, HELLO);
    assert_eq!(talk.standing(), None);
    let hello = Answer {
        hello: Some(Hello::default()),
        ..Answer::default()
    };
    assert_eq!(word(talk.hear(hello)), WATCH);
    assert_eq!(word(talk.hear(says(old()))), PREPARE);
    // This was on its way before the question arrived there.
    assert_eq!(word(talk.hear(says(old()))), "listen");
    assert_eq!(word(talk.hear(accepts())), WATCH);
    let fetching = Status {
        preparing: Some(Preparing {
            state: "fetching".into(),
            ..Preparing::default()
        }),
        ..old()
    };
    assert_eq!(word(talk.hear(says(fetching.clone()))), "listen");
    assert!(talk.standing().unwrap().may_be_ready_soon());

    // Pressed here, before it is ready there.
    let pressed = target("0.2.21", Some("one"));
    let go = Turn::Ask(Ask {
        version: Some("0.2.21".into()),
        press: Some("one".into()),
        by: Some("laptop".into()),
        ..Ask::new(GO)
    });
    assert_eq!(talk.aim(vec![pressed.clone()]), go);
    assert_eq!(talk.aim(vec![pressed]), Turn::Listen);
    assert_eq!(word(talk.hear(accepts())), WATCH);
    let told = Status {
        wanted: Some("0.2.21".into()),
        presses: vec!["one".into()],
        ..fetching
    };
    assert_eq!(word(talk.hear(says(told.clone()))), "listen");
    let first_minute = Status {
        running: Some("0.2.21".into()),
        ..told
    };
    assert_eq!(word(talk.hear(says(first_minute.clone()))), "listen");
    assert_eq!(talk.standing().unwrap().state, computer::UPDATED);
    let done = Status {
        selected: Some("0.2.21".into()),
        ..first_minute
    };
    assert_eq!(word(talk.hear(says(done))), "done");
}

#[test]
fn nothing_is_said_twice_in_one_conversation() {
    let mut talk = Talk::new("laptop", vec![target("0.2.21", None)]);
    assert_eq!(word(talk.hear(says(old()))), PREPARE);
    assert_eq!(word(talk.hear(accepts())), WATCH);
    let full = Status {
        preparing: Some(Preparing {
            state: Preparing::FAILED.into(),
            why: Some("It needs 300 MB more space on the disk".into()),
            ..Preparing::default()
        }),
        ..old()
    };
    assert_eq!(word(talk.hear(says(full))), "again later");
    let standing = talk.standing().unwrap();
    assert!(standing.says.is_some());
    assert!(!standing.may_be_ready_soon());
}

/// What a computer was off for comes first, then what is new.
#[test]
fn one_that_was_off_catches_up_and_then_gets_ready() {
    let aims = vec![target("0.2.21", Some("one")), target("0.2.22", None)];
    let mut talk = Talk::new("laptop", aims);
    assert_eq!(word(talk.hear(says(old()))), GO);
    assert_eq!(word(talk.hear(accepts())), WATCH);
    let done = Status {
        running: Some("0.2.21".into()),
        selected: Some("0.2.21".into()),
        ..old()
    };
    assert_eq!(word(talk.hear(says(done))), PREPARE);
    assert_eq!(talk.standing().unwrap().state, computer::PREPARING);
}

#[test]
fn a_refusal_is_told_and_only_some_are_worth_another_try() {
    let refusal = |reason: Option<&str>, retry| {
        let mut talk = Talk::new("laptop", vec![target("0.2.21", Some("one"))]);
        assert_eq!(word(talk.hear(says(old()))), GO);
        let turn = talk.hear(Answer {
            refused: Some(Refused {
                why: "why".into(),
                retry,
                reason: reason.map(Into::into),
            }),
            ..Answer::default()
        });
        let standing = talk.standing().unwrap();
        assert_eq!(standing.says.as_deref(), Some("why"));
        assert!(!standing.may_be_ready_soon());
        (word(turn), standing.state)
    };
    assert_eq!(
        refusal(Some(Refused::CANT), false),
        ("done".into(), computer::CANT)
    );
    assert_eq!(
        refusal(Some(Refused::FAILED), false),
        ("done".into(), computer::WENT_BACK)
    );
    assert_eq!(
        refusal(None, true),
        ("again later".into(), computer::PREPARING)
    );
}

#[test]
fn one_with_nothing_to_do_is_only_asked_how_it_is() {
    let mut talk = Talk::new("laptop", Vec::new());
    assert_eq!(word(talk.hear(says(old()))), "done");
    assert_eq!(talk.standing(), None);
    assert!(talk.there().is_some());
}

/// Others follow a press only once the version works here, and never one that
/// didn't.
#[test]
fn a_press_reaches_the_others_once_the_version_works_here() {
    let asked = Asked::new();
    let install = asked.install();
    let lock = asked.fixture.lock();
    let [old, new, newer] = &asked.trees[..] else {
        unreachable!()
    };
    let pressed =
        |name: &str, agent| press(install, &lock, old, new.version(), name, agent).unwrap();
    let aims = |running: &Tree, proven, coming| {
        super::aims(&install.state(), running.version(), proven, coming)
    };
    assert_eq!(aims(old, true, None), []);
    let ready = target("0.2.21", None);
    assert_eq!(aims(old, true, Some("0.2.21")), [ready.clone()]);
    assert_eq!(aims(old, true, Some("0.2.21+local")), []);

    let state = pressed("one", false);
    assert_eq!(state.wanted.unwrap().version, "0.2.21");
    assert_eq!(aims(old, true, Some("0.2.21")), [ready.clone()]);
    assert_eq!(aims(new, false, Some("0.2.21")), [ready]);
    let go = target("0.2.21", Some("one"));
    assert_eq!(aims(new, true, None), [go.clone()]);
    assert_eq!(
        aims(new, true, Some("0.2.22")),
        [go.clone(), target("0.2.22", None)]
    );

    // An agent takes nothing back from the person, who can add to an agent's.
    assert_eq!(pressed("two", true).target, Some(go));
    let agents = press(install, &lock, new, newer.version(), "three", true).unwrap();
    assert!(agents.target.unwrap().agent);
    let persons = press(install, &lock, new, newer.version(), "four", false).unwrap();
    assert_eq!(persons.target, Some(target("0.2.22", Some("four"))));

    // It doesn't work here.
    let target = persons.target.unwrap();
    let stale = || is_stale(&target, &install.state(), new.version());
    assert!(!stale());
    install
        .refuse(&lock, newer, "It did not open", None)
        .unwrap();
    assert!(stale());
    assert_eq!(aims(new, true, None), []);

    // Another press since is another one.
    let again = press(install, &lock, new, newer.version(), "five", false).unwrap();
    let kept = forget(install, &lock, &target).unwrap();
    assert_eq!(kept.target, again.target);
    let forgotten = forget(install, &lock, &again.target.unwrap()).unwrap();
    assert_eq!(forgotten.target, None);
}

/// Somebody named it here, or takes versions early. The others neither get it
/// ready nor go on to it, also once it runs here.
#[test]
fn a_version_that_is_not_offered_to_everybody_stays_here() {
    let asked = Asked::new();
    let install = asked.install();
    let lock = asked.fixture.lock();
    let offered = |version: &str| {
        let change = |state: &mut State| {
            state.checked = Some(Checked {
                at: 1,
                version: Some(version.into()),
                error: None,
            });
        };
        install.update_state(&lock, change).unwrap()
    };
    let [old, new, _] = &asked.trees[..] else {
        unreachable!()
    };
    press(install, &lock, old, "0.2.21", "one", false).unwrap();
    let state = offered("0.2.20");
    let target = state.target.clone().unwrap();
    for (running, coming) in [(old, Some("0.2.21")), (new, None), (new, Some("0.2.22"))] {
        assert_eq!(super::aims(&state, running.version(), true, coming), []);
    }
    // It is still to run here.
    assert!(!is_stale(&target, &state, old.version()));
    assert!(is_stale(&target, &state, new.version()));

    let state = offered("0.2.21");
    assert!(!is_stale(&target, &state, new.version()));
    assert_eq!(
        super::aims(&state, new.version(), true, Some("0.2.22")),
        [target]
    );
}

#[test]
fn one_that_is_off_is_asked_ever_more_rarely() {
    let minutes: Vec<_> = (1..=6).map(|times| pause(times).as_secs() / 60).collect();
    assert_eq!(minutes, [1, 2, 5, 15, 60, 60]);
}
