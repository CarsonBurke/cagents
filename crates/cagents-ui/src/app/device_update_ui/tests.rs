use super::*;

fn app() -> Cagents {
    super::super::tests::context_inspector_test_app(false)
}

fn offer(app: &mut Cagents, device: &str, need: Need) {
    let _ = app.update_device_update(Action::Offer {
        device: device.into(),
        need,
        blocked: None,
        replace: true,
    });
}

/// An update in progress, as `Start` leaves it, without starting the CLI.
fn running(app: &mut Cagents, device: &str, need: Need) {
    app.device_update_ui.run = Some(Run {
        device: device.into(),
        need,
        status: RunStatus::Running(format!("Checking {device}…")),
        cancel: Cancel::of(None),
    });
}

fn success() -> Success {
    Success {
        unchanged: false,
        note: None,
    }
}

#[test]
fn a_device_command_reports_a_mismatch_with_the_devices_protocol() {
    assert_eq!(
        mismatch(
            r#"{"ok":false,"error":{"kind":"device_incompatible","message":"…","details":{"device":"rr","protocol":208,"expected":210}}}"#
        ),
        Some(208)
    );
    // Another failure, or a mismatch without its details, is not offered.
    assert_eq!(
        mismatch(r#"{"ok":false,"error":{"kind":"device","message":"ssh: no route"}}"#),
        None
    );
    assert_eq!(
        mismatch(r#"{"ok":false,"error":{"kind":"device_incompatible","message":"…"}}"#),
        None
    );
    assert_eq!(mismatch("ssh: Could not resolve hostname"), None);
}

#[test]
fn an_update_check_names_what_the_device_lacks() {
    let check = |state: &str, protocol: &str| {
        checked(&format!(
            r#"{{"ok":true,"command":"device.update.check","data":{{"device":"rr","state":"{state}","protocol":{protocol},"expected":210,"note":null}}}}"#
        ))
        .map(|checked| checked.need)
    };
    assert_eq!(check("install", "null"), Some(Some(Need::Install)));
    assert_eq!(check("update", "208"), Some(Some(Need::Update(Some(208)))));
    // A device whose daemon did not answer still needs the update.
    assert_eq!(check("update", "null"), Some(Some(Need::Update(None))));
    assert_eq!(
        check("update_when_stopped", "263"),
        Some(Some(Need::UpdateWhenStopped(263)))
    );
    assert_eq!(check("newer", "212"), Some(Some(Need::Newer(212))));
    assert_eq!(check("compatible", "null"), Some(None));
    // An older release that works is offered its update only where this
    // computer can send it.
    let older = |blocked: &str| {
        checked(&format!(
            r#"{{"ok":true,"data":{{"state":"older","protocol":null,"version":"0.0.1","blocked":{blocked},"note":null}}}}"#
        ))
        .unwrap()
        .need
    };
    assert_eq!(older("null"), Some(Need::Behind("0.0.1".into())));
    assert_eq!(older(r#""It wasn't installed with install.sh.""#), None);
    // Or where there is a command to run on it instead.
    let installer = checked(
        r#"{"ok":true,"data":{"state":"older","protocol":null,"version":"0.0.1","blocked":"Run this on the Mac:","install_command":"install cagents","note":null}}"#,
    )
    .unwrap();
    assert_eq!(installer.need, Some(Need::Behind("0.0.1".into())));
    assert_eq!(
        installer.blocked,
        Some(Blocked {
            reason: "Run this on the Mac:".into(),
            command: Some("install cagents".into()),
        })
    );
    // One without cagents that this computer can't install it on says why.
    let refused = checked(
        r#"{"ok":true,"data":{"state":"install","protocol":null,"blocked":"rr is a Linux aarch64 computer.","note":null}}"#,
    )
    .unwrap();
    assert_eq!(refused.need, Some(Need::Install));
    assert_eq!(
        refused.blocked,
        Some("rr is a Linux aarch64 computer.".to_owned().into())
    );
    // A check that refused, as a development build or a device not installed
    // with install.sh does, inspected nothing.
    assert!(checked(r#"{"ok":false,"error":{"kind":"device","message":"…"}}"#).is_none());
    let note = checked(
        r#"{"ok":true,"data":{"state":"compatible","protocol":null,"note":"Set it to ~/.local/bin/cagents."}}"#,
    )
    .unwrap()
    .note;
    assert_eq!(note.as_deref(), Some("Set it to ~/.local/bin/cagents."));
}

/// A usable device on an older release is offered its update without being
/// called unusable, and is left alone once that is dismissed.
#[test]
fn a_usable_device_on_an_older_release_is_offered_its_update_once() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_OLDER_RELEASE";
    const TEST: &str = "app::device_update_ui::tests::a_usable_device_on_an_older_release_is_offered_its_update_once";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    crate::device::save(crate::device::Device {
        name: "build-host".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("build-host")).unwrap();
    let mut app = app();
    let need = |app: &Cagents| app.device_update_subject().map(|subject| subject.need);
    assert_eq!(need(&app), None);
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    assert_eq!(need(&app), Some(Need::Behind("0.0.1".into())));

    // An outage says so, rather than offering an update that can't be sent.
    app.daemon_health_ui.health = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };
    assert_eq!(need(&app), None);
    app.daemon_health_ui.health = crate::daemon_health::State::Responsive;

    // One that is to be updated there starts no update from here.
    let blocked = Blocked {
        reason: "Run this on the Mac:".into(),
        command: Some("install cagents".into()),
    };
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), Some(blocked)));
    assert!(app.device_update_banner().is_some());
    let _ = app.update_device_update(Action::Start("build-host".into()));
    assert!(app.device_update_ui.run.is_none());

    // Neither does one this window can't use at all, which says what to do
    // instead.
    let actual = 208;
    app.device_update_ui.release = Release::default();
    let instead = || Blocked {
        reason: "Run this on the Mac:".into(),
        command: Some("install cagents".into()),
    };
    let blocked = |app: &Cagents| {
        app.device_update_subject()
            .and_then(|subject| subject.blocked.cloned())
    };
    // An answer about a service that came back usable meanwhile says nothing.
    let _ = app.update_device_update(Action::Blocked(instead()));
    assert_eq!(app.device_update_ui.release.blocked, None);
    app.daemon_health_ui.health = crate::daemon_health::State::Incompatible {
        since: std::time::SystemTime::UNIX_EPOCH,
        actual,
    };
    assert_eq!(need(&app), Some(Need::Update(Some(actual))));
    assert_eq!(blocked(&app), None);
    // Nor does one about a service that was usable then.
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    assert_eq!(app.device_update_ui.release.older, None);
    let _ = app.update_device_update(Action::Blocked(instead()));
    assert_eq!(blocked(&app), Some(instead()));
    let _ = app.update_device_update(Action::Start("build-host".into()));
    let _ = app.update_device_update(Action::StartWhenIdle("build-host".into()));
    assert!(app.device_update_ui.run.is_none());
    app.daemon_health_ui.health = crate::daemon_health::State::Responsive;
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    assert_eq!(need(&app), Some(Need::Behind("0.0.1".into())));

    let _ = app.update_device_update(Action::Dismiss);
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    assert_eq!(need(&app), None);

    // An update that waits there is shown all the same, whoever started it.
    let found = |phase, cancels| UnderWay {
        id: "new".into(),
        version: "0.2.21".into(),
        phase,
        message: "1 chat still finishing: api".into(),
        cancels,
    };
    let read = |app: &mut Cagents, found| {
        let read = app.device_update_ui.reads;
        let _ = app.update_device_update(Action::UnderWay(read, found));
    };
    let cancelling = |app: &Cagents| app.waiting_update().map(|(_, waits)| waits.cancelling);
    use crate::update::UpdatePhase::{Installing, WaitingForIdle};
    read(&mut app, Some(Some(found(WaitingForIdle, false))));
    assert_eq!(cancelling(&app), Some(false));
    assert!(app.device_update_banner().is_some());
    // This device can't be asked to cancel it; the next one can.
    let _ = app.update_device_update(Action::Cancel);
    assert_eq!(cancelling(&app), Some(false));
    read(&mut app, Some(Some(found(WaitingForIdle, true))));
    let _ = app.update_device_update(Action::Cancel);
    assert_eq!(cancelling(&app), Some(true));
    // Read again meanwhile, or not to be read, it is still being cancelled.
    read(&mut app, Some(Some(found(WaitingForIdle, true))));
    read(&mut app, None);
    assert_eq!(cancelling(&app), Some(true));
    let job = || Some("new".to_owned());
    let refused = NotCancelled {
        message: "ssh: no route".into(),
        too_late: false,
    };
    let _ = app.update_device_update(Action::CancelAnswered(job(), Err(refused)));
    assert_eq!(cancelling(&app), Some(false));
    assert_eq!(app.status.as_ref().unwrap().message, "ssh: no route");
    // An answer read before counts no more.
    let _ = app.update_device_update(Action::UnderWay(0, Some(None)));
    assert_eq!(cancelling(&app), Some(false));
    let _ = app.update_device_update(Action::Cancel);
    let _ = app.update_device_update(Action::CancelAnswered(job(), Ok(())));
    assert_eq!(cancelling(&app), None);
    assert_eq!(
        app.status.as_ref().unwrap().message,
        cancelled_there("build-host")
    );
    // One that can't be read again may be over, so it is no longer shown.
    read(&mut app, Some(Some(found(WaitingForIdle, true))));
    assert_eq!(cancelling(&app), Some(false));
    read(&mut app, None);
    assert!(app.device_update_ui.under_way.is_none());
    // Once it installs, there is nothing to wait for.
    read(&mut app, Some(Some(found(Installing, true))));
    assert_eq!(cancelling(&app), None);
}

/// A window asks about its device's cagents again when what answers changes,
/// and only what this computer may be able to update.
#[test]
fn a_device_is_asked_about_each_version_that_answers_once() {
    use crate::daemon_health::State;
    let since = std::time::SystemTime::UNIX_EPOCH;
    let speaks = |actual| Question::of(&State::Incompatible { since, actual });
    assert_eq!(Question::of(&State::Responsive), Some(Question::Release));
    assert_eq!(speaks(208), Some(Question::Update(208)));
    assert_eq!(speaks(crate::terminal_ipc::PROTOCOL_VERSION + 1), None);
    // It can only be updated once its service has stopped.
    assert_eq!(speaks(263), None);
    assert_eq!(Question::of(&State::Unreachable { since }), None);
}

#[test]
fn a_device_on_a_retired_protocol_does_not_offer_live_update() {
    let mut app = app();
    let need = Need::of_protocol(263);
    assert_eq!(need, Need::UpdateWhenStopped(263));
    assert!(!need.sendable());
    offer(&mut app, "fixture", need);
    let _ = app.update_device_update(Action::Start("fixture".into()));
    assert!(app.device_update_ui.run.is_none());
}

#[test]
fn a_finished_update_reports_what_changed_and_what_to_do() {
    assert_eq!(
        outcome(
            true,
            r#"{"ok":true,"data":{"state":"updated"}}"#,
            Vec::new()
        ),
        Ok(success())
    );
    assert_eq!(
        outcome(
            true,
            r#"{"ok":true,"data":{"state":"compatible","note":"Set this device's executable to /h/.local/bin/cagents."}}"#,
            Vec::new()
        ),
        Ok(Success {
            unchanged: true,
            note: Some("Set this device's executable to /h/.local/bin/cagents.".into()),
        })
    );
}

#[test]
fn a_wait_names_what_it_waits_for_and_no_key_a_window_lacks() {
    let mut shown = Vec::new();
    let stderr = [
        "The update installs once input sent to these terminals reaches their programs:",
        "  build",
        "  shell",
        "Ctrl-C cancels the update.",
        "build's program has read its input.",
    ];
    let (report, failed) = read_progress(stderr.into_iter().map(str::to_owned), |line| {
        shown.push(line);
    });
    assert_eq!(
        shown[2],
        "The update installs once input sent to these terminals reaches their programs: build, shell"
    );
    assert_eq!(shown[3..], ["build's program has read its input."]);
    assert!(!report.iter().any(|line| line.contains("Ctrl-C")));
    assert_eq!(failed, None);
}

#[test]
fn a_wait_for_chats_keeps_their_names_in_view() {
    let mut shown = Vec::new();
    let stderr = [
        "The update installs once these chats finish their current turn:",
        "  api",
        "  web",
        "New messages to them wait and are sent after the update. Ctrl-C cancels the update; nothing has been interrupted.",
        "api finished.",
    ];
    read_progress(stderr.into_iter().map(str::to_owned), |line| {
        shown.push(line);
    });
    assert_eq!(
        shown[3..],
        [
            "The update installs once these chats finish their current turn: api, web. New messages to them wait and are sent after the update.",
            "api finished.",
        ]
    );
    // Terminals it waits for as well are named after them.
    shown.clear();
    let stderr = [
        "The update installs once these chats finish their current turn:",
        "  api",
        "New messages to them wait and are sent after the update.",
        "It also waits until input sent to this terminal reaches its program:",
        "  build",
    ];
    read_progress(stderr.into_iter().map(str::to_owned), |line| {
        shown.push(line);
    });
    assert_eq!(
        shown.last().unwrap(),
        "The update installs once these chats finish their current turn: api. New messages to them wait and are sent after the update. It also waits until input sent to this terminal reaches its program: build"
    );
}

/// The device holds the wait, so a window that asked for one says how it ends
/// rather than that it is being installed.
#[test]
fn an_update_when_idle_is_the_devices_to_wait_for() {
    assert_eq!(
        update_arguments("rr", None, true),
        [
            "--json",
            "device",
            "update",
            "rr",
            "--controlled",
            "--yes",
            "--wait-for-idle"
        ]
    );
    let unsettled = Unsettled {
        lost: true,
        before: None,
    };
    assert!(!update_arguments("rr", Some(&unsettled), true).contains(&"--wait-for-idle"));

    for asked in [false, true] {
        let mut cancel = Cancel::of(None).when_idle(true);
        if asked {
            cancel.ask();
        }
        // Its cagents can't be asked to cancel it.
        assert!(!cancel.withdraw(false));
        assert_eq!(cancel.stage(), CancelStage::Waiting(Later::Never));
    }

    // A first install has no chats to wait for.
    let mut app = app();
    offer(&mut app, "fresh", Need::Install);
    let _ = app.update_device_update(Action::StartWhenIdle("fresh".into()));
    assert!(app.device_update_ui.run.is_none());
}

#[test]
fn a_failed_update_keeps_the_devices_explanation_without_its_progress() {
    let error = "rr has work that would stop: a native turn in api.";
    // The CLI writes its progress and then the failure's JSON to stderr.
    let stderr = [
        "Checking rr…".to_owned(),
        "Sending cagents 0.2.5 to rr: 40%".into(),
        "Kept: 3 terminals".into(),
        "Disk is 100% full".into(),
        format!(r#"{{"ok":false,"error":{{"kind":"device","message":"{error}"}}}}"#),
    ];
    let mut shown = Vec::new();
    let (report, failed) = read_progress(stderr.into_iter(), |line| shown.push(line));
    assert_eq!(shown.len(), 4, "the JSON is not progress: {shown:?}");
    let failure = outcome(false, &failed.unwrap(), report).unwrap_err();
    assert_eq!(failure.error, error);
    assert_eq!(
        failure.report.as_deref(),
        Some("Kept: 3 terminals\nDisk is 100% full")
    );
    // A CLI that died before printing its result still fails, and says so.
    let failure = outcome(false, "", Vec::new()).unwrap_err();
    assert_eq!(failure.error, "The update stopped without saying why.");
    assert_eq!(failure.report, None);
    // Success needs the CLI's word as well as its exit status.
    assert!(outcome(true, "", Vec::new()).is_err());
}

#[test]
fn a_failed_switch_offers_an_update_until_it_is_dismissed() {
    let mut app = app();
    assert!(app.device_update_banner().is_none());
    offer(&mut app, "rr", Need::Update(Some(208)));
    assert!(app.device_update_banner().is_some());
    assert!(!app.device_update_replaces_health());
    let _ = app.update_device_update(Action::Dismiss);
    assert!(app.device_update_banner().is_none());
    assert_eq!(app.device_update_ui.offer, None);
}

#[test]
fn an_update_this_computer_cannot_send_is_never_started() {
    let mut app = app();
    offer(&mut app, "new", Need::Newer(212));
    let _ = app.update_device_update(Action::Start("new".into()));
    assert!(app.device_update_ui.run.is_none());
    let _ = app.update_device_update(Action::Offer {
        device: "rr".into(),
        need: Need::Update(Some(208)),
        blocked: Some(
            "cagents on rr was not installed with install.sh."
                .to_owned()
                .into(),
        ),
        replace: true,
    });
    assert!(app.device_update_banner().is_some());
    let _ = app.update_device_update(Action::Start("rr".into()));
    assert!(app.device_update_ui.run.is_none());
}

#[test]
fn a_running_update_cannot_be_dismissed_or_started_twice() {
    let mut app = app();
    offer(&mut app, "fresh", Need::Install);
    running(&mut app, "fresh", Need::Install);
    let _ = app.update_device_update(Action::Dismiss);
    assert!(app.device_update_ui.offer.is_some());
    let _ = app.update_device_update(Action::Start("fresh".into()));
    assert!(matches!(
        &app.device_update_ui.run,
        Some(Run { status: RunStatus::Running(line), .. }) if line == "Checking fresh…"
    ));
    // Being offered the same device again keeps the update it is running.
    offer(&mut app, "fresh", Need::Install);
    assert!(matches!(
        app.device_update_ui.run,
        Some(Run {
            status: RunStatus::Running(_),
            ..
        })
    ));
}

#[test]
fn a_cancelled_update_is_offered_again_once_the_cli_says_so() {
    let mut app = app();
    offer(&mut app, "rr", Need::Update(None));
    running(&mut app, "rr", Need::Update(None));
    let stage = |app: &Cagents| app.device_update_ui.run.as_ref().unwrap().cancel.stage();
    assert_eq!(stage(&app), CancelStage::Offered);
    let _ = app.update_device_update(Action::Cancel);
    assert_eq!(stage(&app), CancelStage::Asked);
    assert_eq!(app.device_update_running(), Some("rr"));
    let message = "Update cancelled. Nothing changed on rr.";
    let _ = app.update_device_update(Action::Cancelled(message.into()));
    assert!(app.device_update_ui.run.is_none());
    assert!(app.device_update_ui.offer.is_some());
    assert_eq!(app.status.as_ref().unwrap().message, message);
}

/// Cancel goes at the handover. Pressed as that began, it is answered with
/// what happens instead, and the update goes on.
#[test]
fn a_cancel_that_comes_too_late_says_so_and_the_update_goes_on() {
    for (asked, stage) in [
        (false, CancelStage::Withdrawn),
        (true, CancelStage::TooLate),
    ] {
        let mut app = app();
        offer(&mut app, "rr", Need::Update(None));
        running(&mut app, "rr", Need::Update(None));
        if asked {
            let _ = app.update_device_update(Action::Cancel);
        }
        let _ = app.update_device_update(Action::Committed(false));
        let _ = app.update_device_update(Action::Cancel);
        let run = app.device_update_ui.run.as_ref().unwrap();
        assert_eq!(run.cancel.stage(), stage);
        assert!(app.device_update_banner().is_some());
        let _ = app.update_device_update(Action::Finished(Ok(success())));
        assert_eq!(app.device_update_ui.offer, None);
    }
}

#[test]
fn the_clis_events_are_told_from_its_result() {
    let read = |lines: &[&str]| {
        let mut committed = Vec::new();
        let result = read_result(lines.iter().map(|line| (*line).to_owned()), |on_device| {
            committed.push(on_device);
        });
        (result, committed)
    };
    let updated = r#"{"ok":true,"data":{"state":"updated"}}"#;
    assert_eq!(
        read(&[r#"{"event":"cancel","available":false}"#, updated]),
        (updated.to_owned(), vec![false])
    );
    let waits = r#"{"event":"cancel","available":false,"on_device":true}"#;
    assert_eq!(read(&[waits, updated]).1, [true]);
    assert_eq!(cancelled(updated), None);
    // One it doesn't know is no result either.
    let output = r#"{"ok":true,"data":{"state":"cancelled","message":"Update cancelled. Nothing changed on rr."}}"#;
    let (result, committed) = read(&[r#"{"event":"later"}"#, output]);
    assert!(committed.is_empty());
    assert_eq!(
        cancelled(&result).as_deref(),
        Some("Update cancelled. Nothing changed on rr.")
    );
}

fn failure(error: &str) -> Failure {
    Failure {
        error: error.into(),
        report: None,
        unsettled: None,
    }
}

/// The device cancels an update that waits there. The update then fails, before
/// or after the device's answer arrives, and is shown as cancelled either way.
#[test]
fn a_waiting_update_is_cancelled_by_its_device() {
    let waiting = || {
        let mut app = app();
        offer(&mut app, "rr", Need::Update(None));
        running(&mut app, "rr", Need::Update(None));
        app.device_update_ui.run.as_mut().unwrap().cancel = Cancel::of(None).when_idle(true);
        let _ = app.update_device_update(Action::Committed(true));
        app
    };
    let stage = |app: &Cagents| app.device_update_ui.run.as_ref().unwrap().cancel.stage();
    let ended = || Action::Finished(Err(failure("rr's daemon did not switch.")));
    let answer = |answer| Action::CancelAnswered(None, answer);
    let refused = |too_late| {
        Err(NotCancelled {
            message: "Not cancelled.".into(),
            too_late,
        })
    };

    for answered_first in [true, false] {
        let mut app = waiting();
        assert_eq!(stage(&app), CancelStage::Waiting(Later::Offered));
        let _ = app.update_device_update(Action::Cancel);
        assert_eq!(stage(&app), CancelStage::Waiting(Later::Asked));
        assert!(app.device_update_banner().is_some());
        let mut events = [answer(Ok(())), ended()];
        if !answered_first {
            events.reverse();
        }
        let [first, second] = events;
        let _ = app.update_device_update(first);
        assert_eq!(app.device_update_running(), Some("rr"));
        let _ = app.update_device_update(second);
        assert!(app.device_update_ui.run.is_none());
        assert!(app.device_update_ui.offer.is_some());
        assert_eq!(app.status.as_ref().unwrap().message, cancelled_there("rr"));
    }

    // Too late, it goes on; not reached, it can be asked again.
    for (too_late, after) in [
        (true, CancelStage::TooLate),
        (false, CancelStage::Waiting(Later::Offered)),
    ] {
        let mut app = waiting();
        let _ = app.update_device_update(Action::Cancel);
        let _ = app.update_device_update(answer(refused(too_late)));
        assert_eq!(stage(&app), after);
        assert_eq!(app.status.is_some(), !too_late);
    }
    // One that failed by itself meanwhile did fail.
    let mut app = waiting();
    let _ = app.update_device_update(Action::Cancel);
    let _ = app.update_device_update(ended());
    let _ = app.update_device_update(answer(refused(false)));
    assert!(matches!(
        &app.device_update_ui.run,
        Some(Run {
            status: RunStatus::Failed { .. },
            ..
        })
    ));
}

/// Cancel pressed as the device took over is passed on to it, and one that is
/// only followed can be cancelled for as long as it waits.
#[test]
fn cancelling_moves_to_the_device_with_the_update() {
    let mut cancel = Cancel::of(None).when_idle(true);
    assert!(!cancel.ask());
    assert!(cancel.withdraw(true));
    assert_eq!(cancel.stage(), CancelStage::Waiting(Later::Asked));
    assert!(!cancel.withdraw(true), "it is asked once");

    let lost = Unsettled {
        lost: true,
        before: None,
    };
    let mut cancel = Cancel::of(Some(&lost));
    assert!(!cancel.withdraw(true));
    assert_eq!(cancel.stage(), CancelStage::Waiting(Later::Offered));
    assert!(!cancel.withdraw(false));
    assert_eq!(cancel.stage(), CancelStage::Withdrawn);
}

#[test]
fn a_device_says_which_update_it_is_going_through() {
    let read = |under_way: &str| {
        read_under_way_output(&format!(
            r#"{{"ok":true,"data":{{"device":"rr","under_way":{under_way}}}}}"#
        ))
    };
    assert_eq!(read("null"), Some(None));
    assert_eq!(
        read(
            r#"{"id":"new","version":"0.2.21","phase":"WaitingForIdle","message":"1 chat still finishing: api","cancels":true}"#
        ),
        Some(Some(UnderWay {
            id: "new".into(),
            version: "0.2.21".into(),
            phase: crate::update::UpdatePhase::WaitingForIdle,
            message: "1 chat still finishing: api".into(),
            cancels: true,
        }))
    );
    assert_eq!(read(r#"{"id":"new"}"#), None);
    assert_eq!(read_under_way_output(r#"{"ok":true,"data":{}}"#), None);

    let refused = not_cancelled(
        r#"{"ok":false,"error":{"kind":"device_update_too_late","message":"Too late to cancel."}}"#,
    );
    assert!(refused.too_late);
    assert_eq!(refused.message, "Too late to cancel.");
    assert!(!not_cancelled("").too_late);
}

/// Pressed before the CLI has started, Cancel still reaches it; and so does
/// the window's going, as the end of its input.
#[test]
fn a_cancel_reaches_the_cli_whenever_it_is_pressed() {
    let heard = |before: bool, after: bool| {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut cancel = Cancel::of(None);
        let control = cancel.control();
        if before {
            cancel.ask();
        }
        control.attach(child.stdin.take().unwrap());
        if after {
            cancel.ask();
        }
        drop((cancel, control));
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    };
    assert_eq!(heard(true, false), "cancel\n");
    assert_eq!(heard(false, true), "cancel\n");
    assert_eq!(heard(true, true), "cancel\n");
    assert_eq!(heard(false, false), "");
}

#[test]
fn another_device_waits_for_the_running_update() {
    let mut app = app();
    offer(&mut app, "rr", Need::Update(Some(208)));
    running(&mut app, "rr", Need::Update(Some(208)));
    offer(&mut app, "fresh", Need::Install);
    // The strip keeps following rr's update, and says why fresh is not
    // offered yet.
    assert_eq!(
        app.device_update_ui
            .offer
            .as_ref()
            .map(|offer| offer.device.as_str()),
        Some("rr")
    );
    assert!(app.status.is_some());
    let _ = app.update_device_update(Action::Finished(Ok(success())));
    assert_eq!(app.device_update_ui.offer, None);
    assert!(app.device_update_ui.run.is_none());
}

#[test]
fn a_failed_update_stays_offered_for_another_try() {
    let mut app = app();
    offer(&mut app, "rr", Need::Update(Some(208)));
    running(&mut app, "rr", Need::Update(Some(208)));
    let _ = app.update_device_update(Action::Finished(Err(Failure {
        error: "ssh: connection refused".into(),
        report: None,
        unsettled: None,
    })));
    assert!(matches!(
        &app.device_update_ui.run,
        Some(Run { status: RunStatus::Failed { error, .. }, .. }) if error == "ssh: connection refused"
    ));
    assert!(app.device_update_ui.offer.is_some());
    assert!(app.device_update_banner().is_some());
    // A result with no update running changes nothing.
    let _ = app.update_device_update(Action::Finished(Ok(success())));
    assert!(app.device_update_ui.offer.is_some());
}

/// What the CLI says when it can't tell how the update ended is kept apart
/// from a failure, and trying again looks for that update, starting none.
#[test]
fn an_update_whose_end_is_unknown_is_looked_for_rather_than_sent_again() {
    let output = r#"{"ok":false,"error":{"kind":"device_update_unsettled","message":"Lost the connection to rr.","details":{"lost":true,"before":"earlier"}}}"#;
    let failure = outcome(false, output, vec!["client_loop: Broken pipe".into()]).unwrap_err();
    let lost = Unsettled {
        lost: true,
        before: Some("earlier".into()),
    };
    assert_eq!(failure.unsettled.as_ref(), Some(&lost));
    assert_eq!(
        update_arguments("rr", Some(&lost), false),
        [
            "--json",
            "device",
            "update",
            "rr",
            "--controlled",
            "--follow",
            "--before",
            "earlier"
        ]
    );
    let another = output.replace(r#"true,"before":"earlier""#, r#"false,"before":null"#);
    let another = outcome(false, &another, Vec::new())
        .unwrap_err()
        .unsettled
        .unwrap();
    assert_eq!(
        update_arguments("rr", Some(&another), false),
        [
            "--json",
            "device",
            "update",
            "rr",
            "--controlled",
            "--follow"
        ]
    );
    assert_eq!(
        update_arguments("rr", None, false),
        ["--json", "device", "update", "rr", "--controlled", "--yes"]
    );
    // An ordinary failure is one, and sends again.
    let refused = outcome(
        false,
        r#"{"ok":false,"error":{"kind":"device","message":"no space left"}}"#,
        Vec::new(),
    )
    .unwrap_err();
    assert_eq!(refused.unsettled, None);

    let mut app = app();
    offer(&mut app, "rr", Need::Update(None));
    running(&mut app, "rr", Need::Update(None));
    let _ = app.update_device_update(Action::Finished(Err(failure)));
    let unsettled = |app: &Cagents| {
        app.device_update_ui
            .run
            .as_ref()
            .and_then(|run| run.status.unsettled().cloned())
    };
    assert_eq!(unsettled(&app), Some(lost));
    assert!(app.device_update_banner().is_some());
    let _ = app.update_device_update(Action::Finished(Ok(success())));
    assert!(app.device_update_ui.offer.is_some(), "it isn't running now");
}

#[test]
fn a_finished_update_clears_its_offer_and_says_so() {
    let mut app = app();
    offer(&mut app, "rr", Need::Update(None));
    running(&mut app, "rr", Need::Update(None));
    let _ = app.update_device_update(Action::Progress("Sending cagents 0.2.5 to rr: 10%".into()));
    assert!(matches!(
        &app.device_update_ui.run,
        Some(Run { status: RunStatus::Running(line), .. }) if line.ends_with("10%")
    ));
    let _ = app.update_device_update(Action::Finished(Ok(success())));
    assert_eq!(app.device_update_ui.offer, None);
    assert!(app.device_update_ui.run.is_none());
    assert!(app.status.is_some());
    assert!(app.device_update_banner().is_none());
}

#[test]
fn an_update_retry_explains_why_a_busy_device_operation_prevents_opening() {
    let mut app = app();
    app.device_ui.devices.push("fixture-device".into());
    offer(&mut app, "fixture-device", Need::Install);
    running(&mut app, "fixture-device", Need::Install);
    drop(app.update_device(device_ui::Action::OpenAt("/remote/project".into())));
    assert!(app.device_ui.busy());

    drop(app.update(Message::DeviceUpdate(Action::Finished(Ok(success())))));

    assert!(app.device_ui.busy());
    let messages = app
        .notices
        .recent()
        .map(|entry| entry.notice.message.as_str())
        .collect::<Vec<_>>();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("now has cagents"))
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("Wait for the current device operation"))
    );
}

#[test]
fn an_update_does_not_retry_after_the_destination_has_opened() {
    let mut app = app();
    let device = "fixture-device";
    let index = app.device_ui.devices.len();
    app.device_ui.devices.push(device.into());
    offer(&mut app, device, Need::Install);
    running(&mut app, device, Need::Install);

    drop(app.update_device(device_ui::Action::OpenDeviceWindow(index)));
    assert!(app.device_ui.busy());
    drop(app.update_device(device_ui::Action::DeviceOpened {
        device: device.into(),
        result: Ok(None),
        replace: false,
        source_token: None,
    }));
    drop(app.update(Message::DeviceUpdate(Action::Finished(Ok(success())))));

    assert!(!app.device_ui.busy());
    assert!(app.window_exit.exit.is_none());
    assert!(app.device_update_ui.offer.is_none());
}

#[test]
fn a_failed_commands_message_is_what_a_failed_open_reports() {
    assert_eq!(
        error_message(
            r#"{"ok":false,"error":{"kind":"launch","message":"could not connect to device rr"}}"#
        )
        .as_deref(),
        Some("could not connect to device rr")
    );
    assert_eq!(
        error_message(r#"{"ok":false,"error":{"kind":"launch","message":""}}"#),
        None
    );
    assert_eq!(error_message("not json"), None);
}
