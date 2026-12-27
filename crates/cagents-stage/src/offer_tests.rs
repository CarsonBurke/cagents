use super::*;
use crate::{
    build::tests::{TARGET, World},
    narrate,
};
use cagents_install::{Wanted, signature::Purpose};
use serde_json::json;
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Mutex, MutexGuard, PoisonError},
};

const OK: &str = "echo '{\"ok\":true}'";

/// A version whose programs are scripts. `try_out` is what its service does
/// when it is asked to use the copies in `$2`.
fn version(version: &str, try_out: &str) -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let script = |name: &str| {
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo {name} {version}; exit; fi\n{try_out}\n"
        )
        .into_bytes()
    };
    vec![
        ("bin/cagents", "base", script("cagents")),
        ("bin/cagents-ui", "desktop", script("cagents-ui")),
        ("bin/cagentsd", "base", script("cagentsd")),
    ]
}

/// Held by the one test that runs: a program one of them starts takes along
/// what another one has open for writing, and that cannot be run then.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn offer(world: &World) -> Result<Option<Tree>> {
    world.stager(false).offer(&mut |_| ())
}

/// Somebody presses the button for `version`.
fn want(world: &World, version: &str) {
    let lock = world.install.lock().unwrap();
    let wanted = Wanted {
        version: version.into(),
        ..Wanted::default()
    };
    let press = |state: &mut State| assert!(state.want(wanted));
    world.install.update_state(&lock, press).unwrap();
}

fn next(world: &World) -> Option<String> {
    let next = world.install.next().unwrap();
    next.map(|tree| tree.version().to_owned())
}

#[test]
fn a_version_is_offered_once_both_have_used_the_copies() {
    let _alone = alone();
    // The new one finds nothing, then what it left itself, and the installed
    // one after that what is left by then.
    let after =
        |left: &str| format!("[ \"$1$3$(ls \"$2\" | tr -d '\\n')\" = --try-out{left} ] && {OK}");
    let world = World::new("0.2.20", &version("0.2.20", &after("--backab")));
    let new = format!(
        "{}\n{} && touch \"$2/b\"\n[ -f \"$2/a\" ] || touch \"$2/a\"",
        after(""),
        after("--backa")
    );
    world.publish("0.2.21", &version("0.2.21", &new), &[]);
    let mut said = Vec::new();
    let last = narrate(&world.stager(false), &mut said);
    let Event::Ready { version, tree } = &last else {
        panic!("{last:?}");
    };
    assert_eq!(version, "0.2.21");
    assert!(tree.join("bin/cagentsd").exists());
    let said: Vec<Event> = String::from_utf8(said)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [Event::Found { .. }, .., Event::Trying { .. }, ready] = &said[..] else {
        panic!("{said:?}");
    };
    assert_eq!(*ready, last);
    assert_eq!(next(&world).unwrap(), "0.2.21");
    assert!(world.install.state().staged.unwrap().tried);
    // Nothing of what is private is left, and what runs is what ran.
    assert!(!world.install.incoming().join("try-out").exists());
    assert_eq!(world.install.current().unwrap().version(), "0.2.20");
    assert!(world.install.prefix().join("start").exists());
    // Another look finds it ready.
    let mut events = Vec::new();
    let again = world.stager(false).offer(&mut |event| events.push(event));
    assert_eq!(again.unwrap().unwrap().version(), "0.2.21");
    assert!(events.is_empty(), "{events:?}");
}

#[test]
fn a_version_that_cannot_use_the_copies_is_not_offered() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let refuse = |answer: &str| {
        let new = version("0.2.21", &format!("echo starting; echo '{answer}'"));
        world.publish("0.2.21", &new, &[]);
        let error = offer(&world).unwrap_err();
        assert!(next(&world).is_none());
        error.to_string()
    };
    // The disk was full, which it may not be the next time.
    let full = r#"{"ok":false,"reason":"the disk is full","passing":true}"#;
    assert_eq!(refuse(full), "the disk is full");
    assert!(world.install.state().failed.is_empty());
    let broken = r#"{"ok":false,"reason":"it cannot read your chats"}"#;
    assert_eq!(refuse(broken), "it cannot read your chats");
    assert_eq!(world.install.state().failed.len(), 1);
    // It is left alone from now on, until somebody asks for it.
    assert!(offer(&world).unwrap().is_none());
    want(&world, "0.2.21");
    assert_eq!(
        offer(&world).unwrap_err().to_string(),
        "it cannot read your chats"
    );
}

#[test]
fn a_successful_try_out_clears_an_expired_failure_for_that_tree() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let flag = world.install.prefix().join("allow-try-out");
    let gated = format!(
        "[ -f '{}' ] && {OK} || echo '{{\"ok\":false,\"reason\":\"temporarily busy\"}}'",
        flag.display()
    );
    world.publish("0.2.21", &version("0.2.21", &gated), &[]);
    assert_eq!(offer(&world).unwrap_err().to_string(), "temporarily busy");
    assert_eq!(world.install.state().failed.len(), 1);

    // Expire the temporary pause and allow the next try-out to succeed.
    let lock = world.install.lock().unwrap();
    world
        .install
        .update_state(&lock, |state| {
            state.failed[0].retry = Some(state.failed[0].at);
        })
        .unwrap();
    drop(lock);
    fs::write(&flag, "").unwrap();

    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
    assert!(world.install.state().failed.is_empty());
}

#[test]
fn a_concurrent_permanent_refusal_during_try_out_is_preserved() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let outcome = world.stager(false).offer(&mut |event| {
        if matches!(event, Event::Trying { .. }) {
            let name = world.install.state().staged.unwrap().tree;
            let tree = world.install.tree(&name).unwrap();
            let lock = world.install.lock().unwrap();
            world
                .install
                .refuse(&lock, &tree, "somebody went back", None)
                .unwrap();
        }
    });
    assert!(matches!(outcome, Err(Error::Busy)), "{outcome:?}");
    assert!(next(&world).is_none());
    let failed = world.install.state().failed;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].version, "0.2.21");
    assert_eq!(failed[0].reason, "somebody went back");
    assert_eq!(failed[0].retry, None);
}

#[test]
fn a_version_without_a_way_back_is_not_offered() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", "exit 1"));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let error = offer(&world).unwrap_err().to_string();
    assert_eq!(error, "there would be no way back from cagents 0.2.21");
    // Versions from before there was one are not asked.
    let world = World::new("0.2.19", &version("0.2.19", "exit 1"));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
}

#[test]
fn a_program_that_does_not_start_says_what_is_missing() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let mut new = version("0.2.21", OK);
    let mut publish = |script: &str| {
        new[1].2 = format!("#!/bin/sh\n{script}\n").into_bytes();
        world.publish("0.2.21", &new, &[]);
        match offer(&world).unwrap_err() {
            Error::Unfit { reason, detail, .. } => (reason, detail),
            error => panic!("{error}"),
        }
    };
    let missing = "error while loading shared libraries: libwayland-client.so.0: cannot open \
                   shared object file: No such file or directory";
    let (reason, _) = publish(&format!("echo 'cagents-ui: {missing}' >&2; exit 127"));
    assert_eq!(
        reason,
        "cagents 0.2.21 needs libwayland-client.so.0, which this computer does not have"
    );
    let (reason, detail) = publish("kill -SEGV $$");
    assert_eq!(reason, "cagents 0.2.21 does not start on this computer");
    assert!(detail.contains("signal"), "{detail}");
    let (reason, _) = publish("echo cagents-ui 0.2.20");
    assert_eq!(reason, "cagents 0.2.21 does not start on this computer");
}

#[test]
fn only_what_worked_before_has_to_work() {
    let _alone = alone();
    let without_screen = |number: &str| {
        let mut files = version(number, OK);
        files[1].2 = b"#!/bin/sh\nexit 127\n".to_vec();
        files
    };
    let world = World::new("0.2.20", &without_screen("0.2.20"));
    world.publish("0.2.21", &without_screen("0.2.21"), &[]);
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
}

#[test]
fn what_a_program_says_besides_makes_no_difference() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    // More than is read of it.
    let talk = "i=0; while [ $i -lt 2000 ]; do i=$((i+1)); \
                echo 'one line of what it does, about fifty letters long'; done";
    let mut new = version("0.2.21", &format!("{talk}\n{OK}\necho a warning >&2"));
    new[1].2 = b"#!/bin/sh\necho a warning >&2\necho cagents-ui 0.2.21\n".to_vec();
    world.publish("0.2.21", &new, &[]);
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
}

/// macOS ends a program whose signature it saw half written.
#[test]
fn a_program_that_was_put_together_here_runs() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let mut new = version("0.2.21", OK);
    let this = fs::read(std::env::current_exe().unwrap()).unwrap();
    new.push(("share/this", "base", this));
    world.publish("0.2.21", &new, &[]);
    let program = offer(&world).unwrap().unwrap().root().join("share/this");
    let status = Command::new(program).arg("--list").status().unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn what_is_spoiled_is_not_fetched_every_hour() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let flip = |bytes: &mut Vec<u8>| bytes.iter_mut().for_each(|byte| *byte ^= 1);
    world.pieces("0.2.21", flip);
    assert!(matches!(offer(&world), Err(Error::Spoiled { .. })));
    world.pieces("0.2.21", flip);
    assert!(offer(&world).unwrap().is_none());
    // Unless somebody asks for it.
    want(&world, "0.2.21");
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
}

#[test]
fn copies_that_were_left_go_even_if_there_is_nothing_to_try() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.20", &version("0.2.20", OK), &[]);
    let left = world.install.incoming().join("try-out/stores");
    let look: [&dyn Fn(); 2] = [&|| assert!(offer(&world).unwrap().is_none()), &|| {
        forget_copies(&world.install).unwrap()
    }];
    for look in look {
        fs::create_dir_all(&left).unwrap();
        look();
        assert!(!left.parent().unwrap().exists());
    }
    // They are in use while an attempt is going on.
    fs::create_dir_all(&left).unwrap();
    let _only = only_one(&world.install).unwrap();
    forget_copies(&world.install).unwrap();
    assert!(left.exists());
}

#[test]
fn an_offer_that_was_taken_back_is_none() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let tree = offer(&world).unwrap().unwrap();
    let status = |number: u64, targets: &[&str]| {
        json!({"number": number, "withdrawn": [
            {"version": "0.2.21", "reason": "it is slow", "targets": targets}]})
    };
    let say = |status| world.say(Purpose::Status, status);
    let taken_back = || world.stager(false).taken_back(&tree).unwrap();
    // For other computers only.
    say(status(1, &["another-target"]));
    assert!(offer(&world).unwrap().is_some());
    assert_eq!(taken_back(), None);
    say(status(2, &["another-target", TARGET]));
    assert_eq!(
        taken_back().unwrap(),
        "cagents 0.2.21 was taken back: it is slow"
    );
    assert!(offer(&world).unwrap().is_none());
    assert!(next(&world).is_none());
    // Who presses the button for it is told so.
    want(&world, "0.2.21");
    let error = offer(&world).unwrap_err();
    assert!(matches!(error, Error::Gone { .. }), "{error}");
    assert_eq!(world.install.state().wanted, None);
    // The version that replaces it is offered, and the other one goes.
    world.publish("0.2.22", &version("0.2.22", OK), &[]);
    say(status(3, &[]));
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.22");
    assert_eq!(next(&world).unwrap(), "0.2.22");
    assert!(!tree.root().exists());
}

#[test]
fn a_way_back_is_not_refused_as_taken_back() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let v20 = world.install.current().unwrap();
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let v21 = offer(&world).unwrap().unwrap();
    let lock = world.install.lock().unwrap();
    world.install.keep(&lock, &v21).unwrap();
    drop(lock);
    world.publish("0.2.22", &version("0.2.22", OK), &[]);
    let v22 = offer(&world).unwrap().unwrap();
    world.say(
        Purpose::Status,
        json!({"number": 1, "withdrawn": [
            {"version": "0.2.20", "reason": "it is slow"},
            {"version": "0.2.21", "reason": "it is slow"}
        ]}),
    );
    world.latest("0.2.19");
    let stager = world.stager(false);
    // Going back to current (during trial) or previous (after trial) stays allowed.
    assert_eq!(stager.taken_back(&v21).unwrap(), None);
    assert_eq!(stager.taken_back(&v20).unwrap(), None);
    // Moving forward to a version that is no longer offered is still refused.
    assert_eq!(
        stager.taken_back(&v22).unwrap().as_deref(),
        Some("cagents 0.2.22 is not offered at the moment")
    );
}

#[test]
fn a_known_withdrawal_still_refuses_a_new_version_while_offline() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let v21 = offer(&world).unwrap().unwrap();
    let lock = world.install.lock().unwrap();
    world
        .install
        .update_state(&lock, |state| {
            state.withdrawn = vec![cagents_install::Withdrawn {
                version: "0.2.21".into(),
                reason: "it is slow".into(),
                go_back: false,
            }];
        })
        .unwrap();
    drop(lock);
    world.offline(true);
    assert_eq!(
        world.stager(false).taken_back(&v21).unwrap().as_deref(),
        Some("cagents 0.2.21 was taken back: it is slow")
    );
}

#[test]
fn a_restored_release_is_no_longer_refused_as_taken_back() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let v21 = offer(&world).unwrap().unwrap();
    world.say(
        Purpose::Status,
        json!({"number": 1, "withdrawn": [{"version": "0.2.21", "reason": "it is slow"}]}),
    );
    assert_eq!(
        world.stager(false).taken_back(&v21).unwrap().as_deref(),
        Some("cagents 0.2.21 was taken back: it is slow")
    );
    assert_eq!(world.install.state().status_number, 1);
    assert_eq!(world.install.state().withdrawn.len(), 1);
    world.say(Purpose::Status, json!({"number": 2, "withdrawn": []}));
    assert_eq!(world.stager(false).taken_back(&v21).unwrap(), None);
    let state = world.install.state();
    assert_eq!(state.status_number, 2);
    assert!(state.withdrawn.is_empty());
}

#[test]
fn an_older_release_for_everybody_takes_back_the_newer_one() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let tree = offer(&world).unwrap().unwrap();
    let taken_back = || world.stager(false).taken_back(&tree).unwrap();
    assert_eq!(taken_back(), None);
    world.latest("0.2.20");
    let gone = "cagents 0.2.21 is not offered at the moment";
    assert_eq!(taken_back().unwrap(), gone);
    assert!(offer(&world).unwrap().is_none());
    assert!(next(&world).is_none());
    // Who pressed the button before that is told so, once.
    want(&world, "0.2.21");
    assert_eq!(offer(&world).unwrap_err().to_string(), gone);
    assert_eq!(world.install.state().wanted, None);
    assert!(offer(&world).unwrap().is_none());
    // Somebody who asks for this very one gets it, and it stays.
    let asked = Stager {
        first: Some("0.2.21"),
        ..world.stager(false)
    };
    want(&world, "0.2.21");
    assert!(asked.offer(&mut |_| {}).unwrap().is_some());
    let lock = world.install.lock().unwrap();
    let press = |state: &mut State| assert!(state.wanted.take().is_some());
    world.install.update_state(&lock, press).unwrap();
    drop(lock);
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.21");
    assert_eq!(next(&world).unwrap(), "0.2.21");
    assert_eq!(taken_back(), None);
    // Until everybody is offered a newer one.
    world.publish("0.2.22", &version("0.2.22", OK), &[]);
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.22");
}

#[test]
fn an_offer_goes_before_the_one_that_replaces_it_is_here() {
    let _alone = alone();
    let world = World::new("0.2.19", &version("0.2.19", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    assert!(offer(&world).unwrap().is_some());
    world.publish("0.2.20", &version("0.2.20", OK), &[]);
    let flip = |bytes: &mut Vec<u8>| bytes.iter_mut().for_each(|byte| *byte ^= 1);
    world.pieces("0.2.20", flip);
    assert!(matches!(offer(&world), Err(Error::Spoiled { .. })));
    assert!(next(&world).is_none());
    let checked = world.install.state().checked.unwrap();
    assert_eq!(checked.version.unwrap(), "0.2.20");
    assert!(checked.error.is_some());
}

#[test]
fn what_was_taken_back_counts_even_if_it_cannot_be_written_down() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let tree = offer(&world).unwrap().unwrap();
    let withdrawn = json!([{"version": "0.2.21", "reason": "it is slow"}]);
    let status = json!({"number": 1, "withdrawn": withdrawn});
    world.say(Purpose::Status, status);
    let prefix = world.install.prefix();
    let allow = |mode| fs::set_permissions(prefix, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o500);
    let taken_back = world.stager(false).taken_back(&tree);
    let noted = world.install.state().status_number;
    allow(0o700);
    assert_eq!(
        taken_back.unwrap().unwrap(),
        "cagents 0.2.21 was taken back: it is slow"
    );
    // Root can write everywhere.
    // SAFETY: it only reads a number.
    assert_eq!(noted, u64::from(unsafe { libc::geteuid() } == 0));
}

/// The name of the nightly can be written down right after what was taken back
/// could not.
#[test]
fn no_look_offers_what_was_taken_back_but_could_not_be_written_down() {
    let _alone = alone();
    for named in ["0.2.21", "0.2.22"] {
        let world = World::new("0.2.20", &version("0.2.20", OK));
        for newer in ["0.2.21", "0.2.22"] {
            world.publish(newer, &version(newer, OK), &[]);
        }
        world.latest("0.2.20");
        let early = Stager {
            early: true,
            ..world.stager(false)
        };
        world.name_nightly(Some(r#"{"version":"0.2.21"}"#));
        assert!(early.offer(&mut |_| {}).unwrap().is_some());
        world.name_nightly(Some(&json!({ "version": named }).to_string()));
        let withdrawn =
            ["0.2.21", "0.2.22"].map(|it| json!({"version": it, "reason": "it is slow"}));
        world.say(
            Purpose::Status,
            json!({"number": 1, "withdrawn": withdrawn}),
        );
        world.full_until_the_nightly();
        assert!(early.offer(&mut |_| {}).unwrap().is_none(), "{named}");
        assert_eq!(next(&world), None, "{named}");
        // It is written down together with the newer name.
        let noted = world.install.state().withdrawn.len();
        assert_eq!(noted, if named == "0.2.22" { 2 } else { 0 });
    }
}

#[test]
fn a_press_during_a_look_counts_for_the_next_one() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let offered = world.stager(false).offer(&mut |event| {
        if matches!(event, Event::Trying { .. }) {
            world.publish("0.2.22", &version("0.2.22", OK), &[]);
            want(&world, "0.2.22");
        }
    });
    assert_eq!(offered.unwrap().unwrap().version(), "0.2.21");
    assert_eq!(world.install.state().wanted.unwrap().version, "0.2.22");
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.22");
}

#[test]
fn a_nightly_is_offered_only_to_those_who_want_them() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    world.latest("0.2.20");
    world.name_nightly(Some(r#"{"version":"0.2.21"}"#));
    assert!(offer(&world).unwrap().is_none());
    assert_eq!(world.install.state().candidate, None);
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    let offered = || early.offer(&mut |_| {}).unwrap();
    let tree = offered().unwrap();
    assert_eq!(tree.version(), "0.2.21");
    assert_eq!(early.taken_back(&tree).unwrap(), None);
    // A name that is being replaced, or that nobody can read, changes nothing.
    for unusable in [None, Some("{"), Some(r#"{"version":"../0.2.22"}"#)] {
        world.name_nightly(unusable);
        assert_eq!(offered().unwrap().version(), "0.2.21");
    }
    // Whoever turns nightlies off is not offered it any more.
    assert!(offer(&world).unwrap().is_none());
    assert!(next(&world).is_none());
    assert_eq!(offered().unwrap().version(), "0.2.21");
    // Nor is anybody once an older version is named instead.
    world.name_nightly(Some(r#"{"version":"0.2.20"}"#));
    assert!(early.taken_back(&tree).unwrap().is_some());
    assert!(offered().is_none());
    assert!(next(&world).is_none());
}

/// Somebody can update to the one that is ready before the next look finds the
/// newer one, and has it until that is ready too.
#[test]
fn a_newer_nightly_takes_back_none_before_it() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let broken = r#"echo '{"ok":false,"reason":"it cannot read your chats"}'"#;
    world.publish("0.2.22", &version("0.2.22", broken), &[]);
    world.latest("0.2.20");
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    world.name_nightly(Some(r#"{"version":"0.2.21"}"#));
    let tree = early.offer(&mut |_| {}).unwrap().unwrap();
    assert_eq!(tree.version(), "0.2.21");
    world.name_nightly(Some(r#"{"version":"0.2.22"}"#));
    assert_eq!(early.taken_back(&tree).unwrap(), None);
    // The newer one does not work here.
    early.offer(&mut |_| {}).unwrap_err();
    assert_eq!(next(&world).as_deref(), Some("0.2.21"));
}

/// Also where it is ready, before the newer one is.
#[test]
fn a_nightly_that_was_withheld_is_not_offered_until_it_is_named_again() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let broken = r#"echo '{"ok":false,"reason":"it cannot read your chats"}'"#;
    world.publish("0.2.22", &version("0.2.22", broken), &[]);
    world.latest("0.2.20");
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    let look = |named: &str| {
        world.name_nightly(Some(named));
        let _ = early.offer(&mut |_| {});
        next(&world)
    };
    let ready = Some("0.2.21".to_owned());
    assert_eq!(look(r#"{"version":"0.2.21"}"#), ready);
    let tree = world.install.next().unwrap().unwrap();
    world.name_nightly(Some(r#"{"version":"0.2.22","withheld":"0.2.21"}"#));
    assert!(early.taken_back(&tree).unwrap().is_some());
    assert_eq!(look(r#"{"version":"0.2.22","withheld":"0.2.21"}"#), None);
    assert_eq!(world.install.state().withheld.as_deref(), Some("0.2.21"));
    // What cannot be read changes nothing.
    assert_eq!(look(r#"{"version":"0.2.21","withheld":"all"}"#), None);
    assert_eq!(look(r#"{"version":"0.2.21"}"#), ready);
    // All up to the one that was withheld last are, but not the one named.
    assert_eq!(look(r#"{"version":"0.2.23","withheld":"0.2.22"}"#), None);
    assert_eq!(look(r#"{"version":"0.2.21","withheld":"0.2.22"}"#), ready);
    assert_eq!(look(r#"{"version":"0.2.21","withheld":"0.2.21"}"#), None);
    // A release for everybody is no nightly.
    world.latest("0.2.21");
    assert_eq!(look(r#"{"version":"0.2.21","withheld":"0.2.21"}"#), ready);
}

/// Which nightly is the newest matters less than what was taken back.
#[test]
fn a_nightly_taken_back_is_gone_also_while_the_newest_is_unknown() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    world.latest("0.2.20");
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    world.name_nightly(Some(r#"{"version":"0.2.21"}"#));
    let tree = early.offer(&mut |_| {}).unwrap().unwrap();
    world.nightly_offline(true);
    assert_eq!(early.taken_back(&tree).unwrap(), None);
    let withdrawn = json!([{"version": "0.2.21", "reason": "it is slow"}]);
    world.say(
        Purpose::Status,
        json!({"number": 1, "withdrawn": withdrawn}),
    );
    let reason = early.taken_back(&tree).unwrap().unwrap();
    assert!(reason.contains("it is slow"), "{reason}");
}

#[test]
fn a_nightly_gives_way_to_a_newer_release_for_everybody() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    for newer in ["0.2.21", "0.2.22"] {
        world.publish(newer, &version(newer, OK), &[]);
    }
    let early = Stager {
        early: true,
        ..world.stager(false)
    };
    let offered = || early.offer(&mut |_| {}).unwrap().unwrap();
    world.name_nightly(Some(r#"{"version":"0.2.21"}"#));
    assert_eq!(offered().version(), "0.2.22");
    // One that is named but not published keeps nobody from that.
    world.name_nightly(Some(r#"{"version":"0.2.23"}"#));
    assert_eq!(offered().version(), "0.2.22");
    // A nightly that was taken back is offered to nobody.
    world.publish("0.2.23", &version("0.2.23", OK), &[]);
    world.latest("0.2.22");
    let withdrawn = json!([{"version": "0.2.23", "reason": "it is slow"}]);
    world.say(
        Purpose::Status,
        json!({"number": 1, "withdrawn": withdrawn}),
    );
    assert_eq!(offered().version(), "0.2.22");
}

#[test]
fn a_program_that_does_not_end_is_ended_with_all_it_started() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    let current = world.install.current().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let trial = Trial {
        current: &current,
        tree: &current,
        folder: folder.path(),
    };
    let started = Instant::now();
    let run = |script: &str| {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        trial.run(&mut command, Duration::from_millis(500), "it did not start")
    };
    // Its input tells it that somebody still waits.
    let refusal = run("read line; echo closed; sleep 60").err().unwrap();
    assert_eq!(refusal.pause, Some(SHORT_PAUSE));
    assert!(!refusal.detail.contains("closed"), "{}", refusal.detail);
    for (script, ends) in [
        ("sleep 60 & echo $!; wait", false),
        ("sleep 60 & echo $!", true),
    ] {
        assert_eq!(run(script).is_ok(), ends);
        let child = fs::read_to_string(folder.path().join("output")).unwrap();
        let child: libc::pid_t = child.trim().parse().unwrap();
        // It is gone once whoever adopted it has noticed.
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(child, 0) } == 0 {
            assert!(started.elapsed() < Duration::from_secs(20));
            thread::sleep(LOOK_EVERY);
        }
    }
}
