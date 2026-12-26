use super::{tests::Asked, *};
use crate::{Checked, Failed, State, Target};

#[test]
fn a_computer_is_told_only_what_it_doesnt_know_yet() {
    use computer as is;
    let prepare = Target {
        version: "0.2.21".into(),
        ..Target::default()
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
    // It has that already, and is told so that the press counts there.
    let off = Status {
        selected: some("0.2.22"),
        ..Status::default()
    };
    assert_eq!(stands(&off, &prepare), (Step::Done, is::UPDATED, false));
    assert_eq!(stands(&off, &pressed), (Step::Go, is::UPDATED, false));
    let counted = Status {
        presses: vec!["one".into()],
        ..off.clone()
    };
    assert_eq!(stands(&counted, &pressed), (Step::Done, is::UPDATED, false));
    let packaged = Status {
        cant: some("a system package"),
        ..off
    };
    assert_eq!(
        stands(&packaged, &pressed),
        (Step::Done, is::UPDATED, false)
    );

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
    // It had gone on to a later one, which concerns only this press.
    let later_failed = Status {
        failed: vec![Failure {
            version: "0.2.22".into(),
            ..Failure::default()
        }],
        ..failed
    };
    assert_eq!(
        stands(&later_failed, &pressed),
        (Step::Done, is::WENT_BACK, true)
    );
    assert_eq!(stands(&later_failed, &prepare).0, Step::Prepare);
    // Somebody there chose another version meanwhile.
    let otherwise = Status {
        wanted: None,
        ..told.clone()
    };
    assert_eq!(stands(&otherwise, &pressed), (Step::Done, is::READY, false));
    let nothing = Status {
        ready: None,
        ..otherwise
    };
    assert_eq!(stands(&nothing, &pressed), (Step::Done, is::CANT, true));

    // Its service doesn't go on by itself, or isn't there.
    let stuck = Status {
        trouble: some("It is still restoring"),
        ..told.clone()
    };
    assert_eq!(stands(&stuck, &pressed), (Step::Wait, is::CANT, true));
    let nobody = |status: &Status| Status {
        running: None,
        serving: false,
        ..status.clone()
    };
    assert_eq!(
        stands(&nobody(&told), &pressed),
        (Step::Later, is::ASLEEP, true)
    );
    assert_eq!(stands(&nobody(&old), &pressed).0, Step::Go);
    assert_eq!(
        stands(&nobody(&old), &prepare),
        (Step::Later, is::ASLEEP, true)
    );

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
    let offline = at_it(Preparing::OFFLINE, None);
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
        assert_eq!(stands(&never, &pressed), (Step::Later, is::CANT, true));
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
        checked: Some(Checked {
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
        failed: vec![Failed {
            tree: "0.2.21-1".into(),
            version: "0.2.21".into(),
            reason: "you went back".into(),
            at: 1,
            retry: None,
        }],
        ..state.clone()
    };
    assert!(!follows(&went_back, "0.2.21", &there));
    // An expired temporary try-out pause does not block following once ready.
    let expired = State {
        failed: vec![Failed {
            tree: "0.2.21-1".into(),
            version: "0.2.21".into(),
            reason: "trying out took too long".into(),
            at: 1,
            retry: Some(2),
        }],
        ..state
    };
    assert!(follows(&expired, "0.2.21", &there));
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
