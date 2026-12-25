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
        computer: None,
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

    // Another window's update replaces the background service without this
    // one seeing it gone: the new one is asked what it runs, once.
    let bind = |app: &mut Cagents, id: &str| {
        let _ = app.update_notifications(notification_ui::Action::HostDisconnected);
        let _ = app.update_notifications(notification_ui::Action::HostBound(
            crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(id),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new(id),
            },
        ));
    };
    app.device_update_ui.release.asked = true;
    for _ in 0..2 {
        bind(&mut app, "old");
        assert_eq!(need(&app), Some(Need::Behind("0.0.1".into())));
    }
    bind(&mut app, "new");
    assert_eq!(need(&app), None);
    assert!(app.device_update_ui.release.asked, "the new one is asked");
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    bind(&mut app, "new");
    assert_eq!(need(&app), Some(Need::Behind("0.0.1".into())));

    // Updated from here, the window's own device is reached at once, started
    // if need be; another device, or one the window can use, is left alone.
    assert!(!app.updated_device_awaits_start("build-host"));
    app.daemon_health_ui.health = crate::daemon_health::State::Incompatible {
        since: std::time::SystemTime::UNIX_EPOCH,
        actual: 1,
    };
    assert!(app.updated_device_awaits_start("build-host"));
    assert!(!app.updated_device_awaits_start("other-host"));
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

    let _ = app.update_device_update(Action::Dismiss);
    let _ = app.update_device_update(Action::Behind("0.0.1".into(), None));
    assert_eq!(need(&app), None);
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
        computer: None,
    });
    assert!(app.device_update_banner().is_some());
    let _ = app.update_device_update(Action::Start("rr".into()));
    assert!(app.device_update_ui.run.is_none());
}

/// An offer made for a row's computer is for that one. Found to be another's
/// when it is taken up, it goes, and says why.
#[test]
fn an_offer_whose_name_moved_is_withdrawn() {
    let mut app = app();
    let _ = app.update_device_update(Action::Offer {
        device: "studio".into(),
        need: Need::Install,
        blocked: None,
        replace: false,
        computer: Some(ElsewhereComputer {
            target: "studio".into(),
            device_id: None,
        }),
    });
    let _ = app.update_device_update(Action::Start("studio".into()));
    assert_eq!(app.device_update_running(), Some("studio"));
    let reason = "studio is another computer now, so nothing was done there.";
    let _ = app.update_device_update(Action::Moved(reason.into()));
    assert!(app.device_update_ui.run.is_none());
    assert_eq!(app.device_update_ui.offer, None);
    assert_eq!(app.status.as_ref().unwrap().message, reason);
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
        let _ = app.update_device_update(Action::Committed);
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
        let mut committed = 0;
        let result = read_result(lines.iter().map(|line| (*line).to_owned()), || {
            committed += 1;
        });
        (result, committed)
    };
    let updated = r#"{"ok":true,"data":{"state":"updated"}}"#;
    assert_eq!(
        read(&[r#"{"event":"cancel","available":false}"#, updated]),
        (updated.to_owned(), 1)
    );
    assert_eq!(cancelled(updated), None);
    // One it doesn't know is no result either.
    let output = r#"{"ok":true,"data":{"state":"cancelled","message":"Update cancelled. Nothing changed on rr."}}"#;
    let (result, committed) = read(&[r#"{"event":"later"}"#, output]);
    assert_eq!(committed, 0);
    assert_eq!(
        cancelled(&result).as_deref(),
        Some("Update cancelled. Nothing changed on rr.")
    );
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

/// A window whose only project's change counts were just asked for.
fn app_reading_change_counts() -> (Cagents, ProjectId) {
    let mut app = app();
    let project_id = ProjectId::new();
    let repository = PathBuf::from("/srv/device-only/demo/.git");
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project_id,
        RepositoryId(project_id.as_uuid()),
        "demo".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    )];
    let generation = app.repository_load.next_generation(project_id);
    drop(app.device_project_loaded(
        project_id,
        generation,
        Ok(crate::device_service::Navigation {
            repository,
            worktrees: vec![crate::device_service::NavigationWorktree {
                path: "/srv/device-only/demo".into(),
                branch: Some("refs/heads/main".into()),
                ..Default::default()
            }],
        }),
    ));
    assert!(app.device_ui.statuses.reading(project_id));
    (app, project_id)
}

/// A device too old to count its checkouts' changes is asked for them as
/// soon as it was updated from this window, not ten minutes on. Updating
/// another device asks this one nothing.
#[test]
fn a_finished_update_reads_the_change_counts_it_was_too_old_for() {
    let (mut app, project_id) = app_reading_change_counts();
    app.sidebar_model.device = Some("rr".into());
    app.device_statuses_read(
        project_id,
        Err(crate::device_service::ReadFailure::Failed(format!(
            "{}: unknown variant `Statuses`",
            cagents_source_control::UNREADABLE_REQUEST
        ))),
    );
    // The short rest after that answer is over by the time an update ends.
    app.device_ui.statuses.wake(project_id);
    drop(app.read_device_statuses(project_id, false));
    assert!(!app.device_ui.statuses.reading(project_id), "too old");

    for (updated, reads) in [("other", false), ("rr", true)] {
        running(&mut app, updated, Need::Update(Some(208)));
        drop(app.update_device_update(Action::Finished(Ok(success()))));
        assert_eq!(
            app.device_ui.statuses.reading(project_id),
            reads,
            "{updated} was updated"
        );
    }
}

/// Every checkout of every project is a lot to read at once, so an update
/// reads none in a window that was missing nothing: this computer's, or that
/// of a device that has answered.
#[test]
fn a_finished_update_reads_no_change_counts_where_none_were_missing() {
    for device in [None, Some("rr")] {
        let (mut app, project_id) = app_reading_change_counts();
        app.sidebar_model.device = device.map(str::to_owned);
        app.device_statuses_read(project_id, Ok(Vec::new()));
        // Only what was missing decides, not that it was read a moment ago.
        app.device_ui.statuses.wake(project_id);

        running(&mut app, "rr", Need::Update(Some(208)));
        drop(app.update_device_update(Action::Finished(Ok(success()))));
        assert!(!app.device_ui.statuses.reading(project_id), "{device:?}");
    }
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
        update_arguments("rr", Some(&lost)),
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
        update_arguments("rr", Some(&another)),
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
        update_arguments("rr", None),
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
