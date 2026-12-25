use super::{tests::Asked, *};
use crate::{Checked, State, Target, Tree};
use std::slice::from_ref;

fn target(version: &str, press: Option<&str>) -> Target {
    Target {
        version: version.into(),
        press: press.map(Into::into),
        ..Target::default()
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
        Turn::Retry => "again soon".into(),
        Turn::Later => "again later".into(),
        Turn::Done => "done".into(),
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
    let Turn::Ask(go) = talk.aim(vec![pressed.clone()]) else {
        panic!("it isn't told");
    };
    assert!(go.ago.is_some());
    let expected = Ask {
        version: Some("0.2.21".into()),
        press: Some("one".into()),
        by: Some("laptop".into()),
        ago: go.ago,
        ..Ask::new(GO)
    };
    assert_eq!(go, expected);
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
    assert_eq!(word(talk.hear(says(full))), "again soon");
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
        presses: vec!["one".into()],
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
        assert!(standing.says.as_ref().unwrap().ends_with("why"));
        assert!(!standing.may_be_ready_soon());
        (word(turn), standing.state)
    };
    assert_eq!(
        refusal(Some(Refused::CANT), false),
        ("again later".into(), computer::CANT)
    );
    assert_eq!(
        refusal(Some(Refused::FAILED), false),
        ("done".into(), computer::WENT_BACK)
    );
    assert_eq!(
        refusal(None, true),
        ("again soon".into(), computer::PREPARING)
    );
}

/// It had its outcome there, which it says of itself.
#[test]
fn a_press_that_is_over_there_is_looked_up() {
    let mut talk = Talk::new("laptop", vec![target("0.2.21", Some("one"))]);
    assert_eq!(word(talk.hear(says(old()))), GO);
    let over = Answer {
        refused: Some(Refused::because(Refused::OVER, "why")),
        ..Answer::default()
    };
    assert_eq!(word(talk.hear(over)), WATCH);
    let over = Status {
        presses: vec!["one".into()],
        ..old()
    };
    assert_eq!(word(talk.hear(says(over))), "done");
    assert_eq!(talk.standing().unwrap().state, computer::CANT);
}

/// Only somebody there can help it, but the later aims may still be reached.
#[test]
fn one_that_cannot_is_asked_again_much_later() {
    let aims = vec![target("0.2.21", Some("one")), target("0.2.22", None)];
    let mut talk = Talk::new("laptop", aims);
    let taken_back = Status {
        withdrawn: vec!["0.2.21".into()],
        ..old()
    };
    let ready = Status {
        ready: Some("0.2.22".into()),
        ..taken_back.clone()
    };
    assert_eq!(word(talk.hear(says(taken_back))), PREPARE);
    assert_eq!(word(talk.hear(accepts())), WATCH);
    assert_eq!(word(talk.hear(says(ready))), "again later");
    assert_eq!(talk.standing().unwrap().state, computer::CANT);
}

#[test]
fn one_with_nothing_to_do_is_only_asked_how_it_is() {
    let mut talk = Talk::new("laptop", Vec::new());
    assert_eq!(word(talk.hear(says(old()))), "done");
    assert_eq!(talk.standing(), None);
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
        |name: &str, agent| press(install, &lock, old, new.version(), name, false, agent).unwrap();
    let aims = |running: &Tree, proven, coming| {
        super::aims(&install.state(), running.version(), proven, coming)
    };
    offered(install, &lock, "0.2.22");
    assert_eq!(aims(old, true, None), []);
    let ready = target("0.2.21", None);
    assert_eq!(aims(old, true, Some("0.2.21")), from_ref(&ready));
    assert_eq!(aims(old, true, Some("0.2.21+local")), []);

    let state = pressed("one", false);
    assert_eq!(state.wanted.unwrap().version, "0.2.21");
    let go = state.targets[0].clone();
    assert!(go.at > 0);
    let one = target("0.2.21", Some("one"));
    assert_eq!(
        Target {
            at: 0,
            ..go.clone()
        },
        one
    );
    let ready = Target { at: go.at, ..ready };
    assert_eq!(aims(old, true, Some("0.2.21")), from_ref(&ready));
    assert_eq!(aims(new, false, Some("0.2.21")), [ready]);
    assert_eq!(aims(new, true, None), from_ref(&go));
    assert_eq!(
        aims(new, true, Some("0.2.22")),
        [go.clone(), target("0.2.22", None)]
    );

    // An agent narrows nothing that the person wants, who can add to an agent's.
    assert_eq!(pressed("two", true).targets, from_ref(&go));
    press(install, &lock, new, newer.version(), "three", false, true).unwrap();
    let state = install.state();
    let agents = Target {
        agent: true,
        at: state.targets[1].at,
        ..target("0.2.22", Some("three"))
    };
    assert_eq!(state.targets, [go.clone(), agents.clone()]);
    // Where agents may do nothing, the person's still arrives.
    let all = super::aims(&state, "0.2.22", true, None);
    assert_eq!(aims_for(true, &all), from_ref(&agents));
    let ready = Target {
        press: None,
        ..agents
    };
    assert_eq!(aims_for(false, &all), [go, ready]);
    let persons = press(install, &lock, new, newer.version(), "four", false, false).unwrap();
    let [target] = &persons.targets[..] else {
        panic!("the person's press replaces the others");
    };
    assert_eq!(target.press.as_deref(), Some("four"));
    assert!(!target.agent);

    // It doesn't work here.
    let stale = || is_stale(target, &install.state(), new.version());
    assert!(!stale());
    install
        .refuse(&lock, newer, "It did not open", None)
        .unwrap();
    assert!(stale());
    assert_eq!(aims(new, true, None), []);

    // Another press since is another one.
    let again = press(install, &lock, new, newer.version(), "five", false, false).unwrap();
    let kept = forget(install, &lock, target).unwrap();
    assert_eq!(kept.targets, again.targets);
    let forgotten = forget(install, &lock, &again.targets[0]).unwrap();
    assert_eq!(forgotten.targets, []);
}

fn offered(install: &crate::Install, lock: &crate::Lock, version: &str) -> State {
    let change = |state: &mut State| {
        state.checked = Some(Checked {
            at: 1,
            version: Some(version.into()),
            error: None,
        });
    };
    install.update_state(lock, change).unwrap()
}

/// The older one it names may be all it knows.
#[test]
fn an_agent_lowers_nothing_and_a_person_does() {
    let asked = Asked::new();
    let install = asked.install();
    let lock = asked.fixture.lock();
    let [old, new, newer] = &asked.trees[..] else {
        unreachable!()
    };
    let wants = |by: &Tree, version: &Tree, name: &str, agent| {
        let state = press(install, &lock, by, version.version(), name, false, agent).unwrap();
        (
            state.wanted.map(|wanted| wanted.version),
            state.targets.last().unwrap().press.clone().unwrap(),
        )
    };
    let version = |tree: &Tree| Some(tree.version().to_owned());
    assert_eq!(
        wants(old, newer, "one", false),
        (version(newer), "one".into())
    );
    assert_eq!(wants(old, new, "two", true), (version(newer), "one".into()));
    assert_eq!(
        wants(old, newer, "three", true),
        (version(newer), "one".into())
    );
    assert_eq!(
        wants(old, new, "four", false),
        (version(new), "four".into())
    );
    assert_eq!(
        wants(old, newer, "five", true),
        (version(newer), "five".into())
    );
    assert_eq!(
        wants(old, new, "six", true),
        (version(newer), "five".into())
    );
    // Pressed for what runs already, it is for the others alone.
    install
        .update_state(&lock, |state| state.wanted = None)
        .unwrap();
    assert_eq!(wants(newer, newer, "seven", false), (None, "seven".into()));
}

/// What everybody is offered can be taken back by offering an older one again,
/// so naming that is no more than pressing the button.
#[test]
fn only_naming_what_nobody_is_offered_is_remembered() {
    let asked = Asked::new();
    let install = asked.install();
    let lock = asked.fixture.lock();
    let old = &asked.trees[0];
    offered(install, &lock, "0.2.21");
    let wanted = |version: &str, press: &str, named, agent| {
        let state = super::press(install, &lock, old, version, press, named, agent);
        let wanted = state.unwrap().wanted.unwrap();
        (wanted.press.unwrap(), wanted.named)
    };
    assert_eq!(wanted("0.2.21", "one", true, false), ("one".into(), false));
    assert_eq!(wanted("0.2.22", "two", true, false), ("two".into(), true));
    // Nor is it forgotten because somebody presses without a name.
    assert_eq!(wanted("0.2.22", "three", false, true), ("two".into(), true));
    assert_eq!(
        wanted("0.2.22", "four", false, false),
        ("four".into(), true)
    );
}

/// Somebody named it here, or takes versions early. The others neither get it
/// ready nor go on to it, also once it runs here.
#[test]
fn a_version_that_is_not_offered_to_everybody_stays_here() {
    let asked = Asked::new();
    let install = asked.install();
    let lock = asked.fixture.lock();
    let offered = |version| offered(install, &lock, version);
    let [old, new, _] = &asked.trees[..] else {
        unreachable!()
    };
    let state = press(install, &lock, old, "0.2.21", "one", false, false).unwrap();
    let target = state.targets[0].clone();
    // As long as nobody knows what is offered, it is neither told nor over.
    let aims = super::aims(&state, new.version(), true, Some("0.2.22"));
    assert_eq!(aims, []);
    assert!(!is_told(&target, &aims));
    assert!(!is_stale(&target, &state, new.version()));

    let state = offered("0.2.20");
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
        from_ref(&target)
    );
    // It is taken back, also from those who run it.
    let state = State {
        withdrawn: vec![crate::Withdrawn {
            version: "0.2.21".into(),
            reason: "It loses files".into(),
            go_back: true,
        }],
        ..state
    };
    assert_eq!(super::aims(&state, new.version(), true, None), []);
    assert_eq!(super::aims(&state, old.version(), true, Some("0.2.21")), []);
    assert!(is_stale(&target, &state, new.version()));
}

#[test]
fn one_that_is_off_is_asked_ever_more_rarely() {
    let minutes: Vec<_> = (1..=6).map(|times| pause(times).as_secs() / 60).collect();
    assert_eq!(minutes, [1, 2, 5, 15, 60, 60]);
}
