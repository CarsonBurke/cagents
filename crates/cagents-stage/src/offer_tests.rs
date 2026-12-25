use super::*;
use crate::{
    build::tests::{TARGET, World},
    narrate,
};
use cagents_install::{Wanted, signature::Purpose};
use serde_json::json;
use std::sync::{Mutex, MutexGuard, PoisonError};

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
    let lock = world.install.lock().unwrap();
    world
        .install
        .update_state(&lock, |state| {
            state.want(Wanted {
                version: "0.2.21".into(),
                ..Wanted::default()
            });
        })
        .unwrap();
    drop(lock);
    assert_eq!(
        offer(&world).unwrap_err().to_string(),
        "it cannot read your chats"
    );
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
fn an_offer_that_was_taken_back_is_none() {
    let _alone = alone();
    let world = World::new("0.2.20", &version("0.2.20", OK));
    world.publish("0.2.21", &version("0.2.21", OK), &[]);
    let tree = offer(&world).unwrap().unwrap();
    let status = |number: u64, targets: &[&str]| {
        json!({"number": number, "withdrawn": [
            {"version": "0.2.21", "reason": "it is slow", "targets": targets}]})
    };
    let say = |version: &str, status| {
        let path = format!("download/v{version}/release-status.json");
        world.sign(Purpose::Status, &path, &status);
    };
    // For other computers only.
    say("0.2.21", status(1, &["another-target"]));
    assert!(offer(&world).unwrap().is_some());
    assert_eq!(world.stager(false).taken_back("0.2.21").unwrap(), None);
    say("0.2.21", status(2, &["another-target", TARGET]));
    let taken_back = world.stager(false).taken_back("0.2.21").unwrap().unwrap();
    assert_eq!(taken_back.reason, "it is slow");
    assert_eq!(world.stager(false).taken_back("0.2.20").unwrap(), None);
    assert!(offer(&world).unwrap().is_none());
    assert!(next(&world).is_none());
    // The version that replaces it is offered, and the other one goes.
    world.publish("0.2.22", &version("0.2.22", OK), &[]);
    say("0.2.22", status(3, &[]));
    assert_eq!(offer(&world).unwrap().unwrap().version(), "0.2.22");
    assert_eq!(next(&world).unwrap(), "0.2.22");
    assert!(!tree.root().exists());
}

#[test]
fn a_program_that_does_not_end_is_ended_with_all_it_started() {
    let _alone = alone();
    let folder = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "sleep 60 & echo $!; wait"]);
    let refusal = run(&mut command, folder.path(), Duration::from_millis(500));
    assert!(refusal.is_err_and(|refusal| refusal.passing));
    assert!(started.elapsed() < Duration::from_secs(20));
    let child = fs::read_to_string(folder.path().join("output")).unwrap();
    let child: libc::pid_t = child.trim().parse().unwrap();
    // It is gone once whoever adopted it has noticed.
    // SAFETY: signal 0 only asks whether the process is there.
    while unsafe { libc::kill(child, 0) } == 0 {
        assert!(started.elapsed() < Duration::from_secs(20));
        thread::sleep(LOOK_EVERY);
    }
}
