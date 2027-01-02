use super::*;

#[test]
fn a_source_build_never_schedules_installation_inspection() {
    // The test binary runs from target/, like any source build.
    assert!(!crate::update::runs_from_installation());
    assert!(
        !crate::instance::update_in_progress(),
        "an update in progress would also keep inspection off"
    );
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui = State::new();
    app.settings.check_for_updates = false;
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    for focused in [true, false, true] {
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            main, focused,
        ))));
        assert_eq!(app.update_subscription().units(), 0);
        assert!(!app.update_ui.watch_installation);
        assert!(!app.update_ui.inspecting);
    }
    drop(app.update_update_ui(Action::InspectInstallation));
    assert!(
        !app.update_ui.inspecting,
        "a source build has no installation to inspect"
    );
    // Only the installation gate held it back.
    app.update_ui.watch_installation = true;
    drop(app.update_update_ui(Action::InspectInstallation));
    assert!(app.update_ui.inspecting);
}

#[test]
fn an_installed_window_inspects_while_focused_and_when_focus_or_the_daemon_changes() {
    assert!(
        !crate::instance::update_in_progress(),
        "an update in progress would keep inspection off"
    );
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = false;
    app.update_ui.watch_installation = true;
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    app.refresh_ui.focused = true;
    let worker = usize::from(crate::instance::NAME != "development");
    assert_eq!(app.update_subscription().units(), worker + 1);
    let inspected = |app: &mut Cagents| {
        let started = app.update_ui.inspecting;
        drop(app.update_update_ui(Action::InstallationInspected(None)));
        started
    };
    for (window, focused) in [(window::Id::unique(), true), (main, true), (main, false)] {
        drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
            window, focused,
        ))));
        assert!(!inspected(&mut app));
    }
    assert_eq!(
        app.update_subscription().units(),
        worker,
        "an unfocused window keeps noticing newly started jobs without polling its installation"
    );
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
    assert!(inspected(&mut app), "regaining focus inspects at once");

    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Responsive,
    )));
    assert!(!inspected(&mut app), "an unchanged daemon is no news");
    drop(app.update(Message::DaemonHealth(
        crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::now(),
        },
    )));
    assert!(
        inspected(&mut app),
        "a daemon an install restarted is inspected without waiting for a tick"
    );
}

/// A stopped update's message is usually the windows' own reports, which
/// each window has already shown; only something it has not said is new.
#[test]
fn a_failed_update_does_not_repeat_what_this_window_reported() {
    let report = "2 saved panes are waiting for your projects to load: \u{201c}A\u{201d}, \u{201c}B\u{201d}.";
    for (message, shown) in [
        (
            format!(
                "primary: recovery-incomplete: {report}; window-2: recovery-incomplete: {report}"
            ),
            false,
        ),
        ("installed daemon startup failed".to_owned(), true),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.startup_gate = crate::app::startup_gate::State::fixture_reported_saying(report);
        let job = UpdateJob {
            id: "stopped".into(),
            version: "0.1.3+local.new".into(),
            phase: UpdatePhase::Failed,
            message,
            log_path: "/nonexistent/update.log".into(),
            confirmation: None,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        };
        app.update_ui.job = Some(job.clone());
        app.status = None;
        drop(app.update_update_ui(Action::Polled(
            Some("stopped".into()),
            Ok(Some(Box::new(job))),
        )));
        assert_eq!(app.status.is_some(), shown, "{:?}", app.status);
        assert!(app.update_ui.failed().is_some());
    }
}

#[test]
fn a_completed_update_shows_success_and_keeps_the_pane_notice() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let pane = TransientNotice::warning(Raised::Background, "Gemini could not reconnect.");
    app.status = Some(pane.clone());
    let mut job = UpdateJob {
        id: "updated".into(),
        version: "0.2.3".into(),
        phase: UpdatePhase::Installing,
        message: "Installing".into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    app.update_ui.job = Some(job.clone());
    job.phase = UpdatePhase::Complete;
    job.message = "Updated to cagents 0.2.3\n\nGemini could not reconnect.".into();
    for _ in 0..2 {
        drop(app.update_update_ui(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        )));
    }
    assert_eq!(app.status, Some(pane));
    let [entry] = app.notices.entries.make_contiguous() else {
        panic!("expected one completion notice");
    };
    assert_eq!(entry.notice.message, "Updated to cagents 0.2.3");
    assert_eq!(
        entry.notice.details.as_deref(),
        Some("Gemini could not reconnect.")
    );
    assert_eq!(entry.repeats, 1);
    assert!(app.update_ui.failed().is_none());
}

#[test]
fn about_keeps_the_rollback_failure_until_a_later_release_is_available() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let rollback = "cagents 9.1.1 could not start, so cagents 9.1.0 was put back and your windows reopened with it.";
    let job = UpdateJob {
        id: "rolled-back".into(),
        version: "9.1.1".into(),
        phase: UpdatePhase::Failed,
        message: rollback.into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(job))))));
    drop(
        app.update_update_ui(Action::Checked(Ok(UpdateState::Current {
            version: "9.1.0".into(),
        }))),
    );
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, rollback.trim_end_matches('.'));
    assert!(summary.failed);
    assert!(summary.available.is_none());
    assert!(summary.can_check);

    let digest = [0u8; 32];
    let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
    let release = serde_json::from_value(serde_json::json!({
        "version": "9.1.2",
        "url": "https://example.invalid/release",
        "metadata": digest,
        "archive": asset("cagents.tar.gz"),
        "checksums": asset("SHA256SUMS"),
        "installer": asset("install.sh"),
    }))
    .unwrap();
    drop(app.update_update_ui(Action::Checked(Ok(UpdateState::Available { release }))));
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, "cagents 9.1.2 is available");
    assert!(!summary.failed);
    assert_eq!(summary.available.unwrap().0, "9.1.2");

    // An external installation can leave the failed job on disk.
    for installed in ["9.1.1+local.abc", "9.1.10"] {
        drop(
            app.update_update_ui(Action::Checked(Ok(UpdateState::Current {
                version: installed.into(),
            }))),
        );
        let summary = app.summarize_updates(false);
        assert_eq!(summary.status, "cagents is up to date", "{installed}");
        assert!(!summary.failed, "{installed}");
        assert!(summary.available.is_none(), "{installed}");
    }
}

/// A window reopened by an older worker can first read that worker's
/// failure while it still verifies this build. The update reports it as
/// finishing, so the window keeps asking until the verdict is in.
#[test]
fn a_reopened_window_waits_out_an_older_workers_verification() {
    let finishing = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "0.2.4".into(),
        phase: UpdatePhase::Installing,
        message: "Finishing the update".into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let open = || {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(finishing.clone()))))));
        assert!(app.update_ui.updating(), "the window keeps polling");
        assert!(app.update_ui.failed().is_none());
        assert!(app.status.is_none(), "no failure is said while it finishes");
        for _ in 0..3 {
            drop(app.update_update_ui(Action::Polled(
                Some(finishing.id.clone()),
                Ok(Some(Box::new(finishing.clone()))),
            )));
        }
        assert!(app.update_ui.updating());
        app
    };

    // The target's verifier proved the service: the window says so.
    let mut app = open();
    let mut completed = finishing.clone();
    completed.phase = UpdatePhase::Complete;
    completed.message = "Updated to cagents 0.2.4".into();
    drop(app.update_update_ui(Action::Polled(
        Some(finishing.id.clone()),
        Ok(Some(Box::new(completed))),
    )));
    assert!(!app.update_ui.updating());
    assert!(app.update_ui.failed().is_none());
    let [entry] = app.notices.entries.make_contiguous() else {
        panic!("expected one completion notice");
    };
    assert_eq!(entry.notice.message, "Updated to cagents 0.2.4");
    assert_eq!(entry.notice.details, None);

    // The verification never settled: the recorded failure is shown.
    let mut app = open();
    let mut failed = finishing.clone();
    failed.phase = UpdatePhase::Failed;
    failed.message = "Fresh readiness verification is pending".into();
    drop(app.update_update_ui(Action::Polled(
        Some(finishing.id.clone()),
        Ok(Some(Box::new(failed))),
    )));
    assert!(!app.update_ui.updating());
    assert!(app.update_ui.failed().is_some());
    assert!(app.status.is_some());
    assert!(app.notices.entries.is_empty());
}

/// A refusal names what held the update back, once, as a refusal rather than
/// a failure or a cancelled download, with the way on from it.
#[test]
fn a_refused_update_shows_its_reasons_not_a_cancellation() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let refusal = crate::update::impact::Refusal {
        sessions: vec![crate::update::impact::RefusedSession {
            title: "Claude".into(),
            reason: crate::update::impact::STOPPED_WITH_UNSETTLED_WORK.into(),
        }],
        blockers: Vec::new(),
        expired: false,
    };
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "9.8.7".into(),
        phase: UpdatePhase::Failed,
        message: refusal.message(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: Some(refusal.clone()),
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let reason = "Claude: Its provider stopped but may still hold unfinished work. \
                      Close this conversation to release it.";
    // A window that watches the review end, or opens after it, says why.
    let mut reviewing = job.clone();
    reviewing.phase = UpdatePhase::AwaitingConfirmation;
    reviewing.refusal = None;
    app.update_ui.job = Some(reviewing);
    let poll = |app: &mut Cagents| {
        drop(app.update(Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        ))));
    };
    poll(&mut app);
    let entry = |app: &Cagents| app.notices.recent().next().cloned();
    let told = entry(&app).expect("the refusal is reported");
    assert_eq!(told.notice.severity, NoticeSeverity::Warning);
    assert_eq!(told.notice.raised, Raised::Asked);
    assert_eq!(
        told.notice.message,
        "Update not installed: 1 chat or terminal needed attention."
    );
    assert_eq!(told.notice.details.as_deref(), Some(reason));
    // The next check finds the same record and has nothing to add.
    poll(&mut app);
    assert_eq!(entry(&app).unwrap().repeats, 1);
    // The header is for what there is to do, not for what went wrong.
    assert!(!app.has_update_control());
    // With no release known to try again with, a check finds one.
    let [check] = &app.logged_actions(&told)[..] else {
        panic!("one way on");
    };
    assert_eq!(check.label, "Check for updates");
    assert!(matches!(check.message, Message::UpdateUi(Action::CheckNow)));
    app.update_ui.checking = true;
    assert!(app.logged_actions(&told).is_empty(), "it is checking");
    app.update_ui.checking = false;
    let digest = [0u8; 32];
    let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
    let release = serde_json::from_value(serde_json::json!({
        "version": "9.8.7",
        "url": "https://example.invalid/release",
        "metadata": digest,
        "archive": asset("cagents.tar.zst"),
        "checksums": asset("SHA256SUMS"),
        "installer": asset("install.sh"),
    }))
    .unwrap();
    app.update_ui.result = Some(UpdateState::Available { release });
    let [again] = &app.logged_actions(&told)[..] else {
        panic!("one way on");
    };
    assert_eq!(again.label, "Try again");
    assert!(matches!(again.message, Message::UpdateUi(Action::Apply)));
    // An installed build needs only the windows reopened.
    app.update_ui.superseded = Some(PathBuf::from("/nonexistent/current/bin/cagents-ui"));
    let [reopen] = &app.logged_actions(&told)[..] else {
        panic!("one way on");
    };
    assert_eq!(reopen.label, "Reopen windows");
    assert!(matches!(reopen.message, Message::UpdateUi(Action::Restart)));
    // Another attempt takes over from what this one said.
    let mut next = job.clone();
    next.id = uuid::Uuid::new_v4().to_string();
    next.phase = UpdatePhase::Starting;
    next.refusal = None;
    drop(app.update(Message::UpdateUi(Action::Applied(Ok(Box::new(next))))));
    assert!(app.notices.recent().next().is_none());
    // A window that predates the refusal field reads the same record as
    // a failure, still with every reason.
    let earlier = startup_gate::update_failure(&job.message);
    assert_eq!(
        earlier.summary,
        "Update not installed: 1 chat or terminal needs attention"
    );
    assert_eq!(
        earlier.notice.details.as_deref(),
        Some(reason.trim_end_matches('.'))
    );
}

fn failed_job(message: &str) -> UpdateJob {
    UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "9.8.7".into(),
        phase: UpdatePhase::Failed,
        message: message.into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    }
}

/// Dismissing or hiding what a failed update said settles it: no later look
/// at the same attempt, from this window or another, brings it back, and the
/// next attempt that fails is heard.
#[test]
fn a_failed_update_put_away_comes_back_only_for_another_attempt() {
    let poll = |app: &mut Cagents, job: &UpdateJob| {
        let expected = app.update_ui.job.as_ref().map(|job| job.id.clone());
        drop(app.update(Message::UpdateUi(Action::Polled(
            expected,
            Ok(Some(Box::new(job.clone()))),
        ))));
    };
    let ways: [fn(u64) -> Message; 4] = [
        Message::DismissNotice,
        |_| Message::DismissAllNotices,
        |_| Message::DismissStatus,
        |id| {
            Message::NoticeRow(crate::app::notice_row::Action::PutAway(
                crate::app::notice_row::Source::Logged(id),
            ))
        },
    ];
    for put_away in ways {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let job = failed_job("The download was incomplete.");
        poll(&mut app, &job);
        let told = app.notices.answers().next().expect("told once").clone();
        assert_eq!(
            told.notice.message,
            "Update failed: The download was incomplete."
        );
        drop(app.update(put_away(told.id)));
        assert_eq!(app.update_ui.put_aside.as_ref(), Some(&job.id));
        for _ in 0..2 {
            poll(&mut app, &job);
        }
        assert!(app.notices.answers().next().is_none());

        poll(&mut app, &failed_job("The download was incomplete."));
        assert!(app.notices.answers().next().is_some(), "a new attempt");
    }

    // Another window put it away: it leaves this one too, and a window that
    // opens later never raises it.
    let job = failed_job("The download was incomplete.");
    let put_aside = |app: &mut Cagents| {
        let expected = app.update_ui.job.as_ref().map(|job| job.id.clone());
        drop(app.update(Message::UpdateUi(Action::PolledPutAside(
            expected,
            Box::new(job.clone()),
        ))));
        assert!(app.notices.recent().next().is_none());
    };
    let mut app = crate::app::tests::context_inspector_test_app(false);
    poll(&mut app, &job);
    assert!(app.notices.answers().next().is_some());
    put_aside(&mut app);
    put_aside(&mut crate::app::tests::context_inspector_test_app(false));
}

/// Someone who gave the update up isn't told that it failed.
#[test]
fn an_update_given_up_says_nothing_when_its_job_ends() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let job = awaiting_confirmation();
    app.update_ui.job = Some(job.clone());
    app.update_ui.confirmation = job.confirmation.clone();
    drop(app.update(Message::UpdateUi(Action::CancelApply)));
    let mut ended = failed_job("Update cancelled");
    ended.id = job.id.clone();
    drop(app.update(Message::UpdateUi(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(ended))),
    ))));
    assert!(app.notices.recent().next().is_none());
}

/// A failure the worker told in the machinery's words is said in plain ones,
/// with its own under the notice's details.
#[test]
fn a_failure_told_in_the_machinerys_words_is_said_plainly() {
    for raw in [
        "installed daemon startup failed",
        "could not write /home/someone/.local/bin/cagents: Permission denied",
        "the running cagents service uses protocol 203",
    ] {
        let failure = notice::present_update_failure(&failed_job(raw));
        assert_eq!(
            failure.notice.message,
            "Update failed: something went wrong while updating to 9.8.7."
        );
        assert_eq!(failure.record.technical_details, raw);
        assert!(failure.record.has_disclosure_details());
    }
    // Words that already say what they are about aren't given another lead.
    let rolled_back = "cagents 9.8.7 could not start, so cagents 9.8.6 was put back and your windows reopened with it.";
    let failure = notice::present_update_failure(&failed_job(rolled_back));
    assert_eq!(failure.notice.message, rolled_back);
}

/// What an update would lose is in the person's own words, so all of it is
/// said, whatever they called things and however long it is.
#[test]
fn a_refusal_that_names_what_would_be_lost_is_said_in_full() {
    use crate::app::workspace_model_sync::CLOSE_TO_UPDATE;
    let refusal = |names: &str| {
        format!("A window isn't ready. These changes would be lost: {names}. {CLOSE_TO_UPDATE}")
    };
    let long = format!("deleting the channel “{}”", "Parser ".repeat(40));
    for raw in [
        refusal("naming a channel “Fix daemon socket”"),
        refusal("naming a channel “keep the checkpoint; window-2: /tmp”"),
        refusal(&long),
    ] {
        let failure = notice::present_update_failure(&failed_job(&raw));
        assert_eq!(failure.notice.message, format!("Update failed: {raw}"));
        assert_eq!(failure.record.technical_details, raw);
    }
}

/// An update that left an agent without its console names that agent and the
/// way back, and counts what else wasn't found.
#[test]
fn an_update_that_lost_a_console_names_its_agent() {
    let failure = |missing: usize| {
        notice::present_update_failure(&failed_job(&format!(
            "Update recovery is unverified: 1 of 4 original terminals were verified; missing {missing}, unexpected 0, changed 0. Couldn't reconnect the console of “Fix sign-in”, which is still running. Why: it did not start. Press Try again in the pane to reconnect. The daemon is Ready and answering. Keep the checkpoint and saved panes."
        )))
    };
    let one = failure(1);
    assert_eq!(
        one.summary,
        "Update to 9.8.7 needs attention — couldn't reconnect the console of “Fix sign-in”, which is still running"
    );
    assert_eq!(
        one.notice.message,
        "Update to 9.8.7 needs attention — couldn't reconnect the console of “Fix sign-in”, which is still running. Press Try again in the pane to reconnect."
    );
    assert!(
        one.record
            .technical_details
            .contains("Why: it did not start.")
    );
    assert!(
        failure(3)
            .notice
            .message
            .ends_with(" In all, 3 saved chats and terminals couldn't be verified.")
    );
}

#[test]
fn a_reconciled_historical_failure_clears_the_live_warning() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.job = Some(UpdateJob {
        id: "historical-failure".into(),
        version: "0.1.3+local.old".into(),
        phase: UpdatePhase::Failed,
        message: "installed daemon startup failed".into(),
        log_path: "/nonexistent/update.log".into(),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    });
    drop(app.update_update_ui(Action::Polled(Some("historical-failure".into()), Ok(None))));
    assert!(app.update_ui.job.is_none());
    assert!(!app.update_ui.poll_retry);
    assert!(!app.has_update_control());
}

#[test]
fn an_update_that_could_not_start_says_so_in_plain_words() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let raw = "spawn failed: /home/user/.local/bin/cagents (os error 13)";
    drop(app.update_update_ui(Action::Applied(Err(raw.into()))));
    drop(app.update_update_ui(Action::Polled(None, Ok(None))));
    let notice = app.status.take().expect("the refused start is said");
    assert_eq!(notice.message, "Couldn't start the update.");
    assert_eq!(notice.details.as_deref(), Some(raw));

    // A status that can't be read is asked for again. It says nothing about
    // the update, so nothing is said.
    drop(app.update_update_ui(Action::Polled(
        None,
        Err("permission denied (os error 13)".into()),
    )));
    assert!(app.status.is_none());
    assert!(!app.has_update_control());

    // Passive About check failure stays quiet on global app.status and omits
    // raw transport errors from the About summary status line.
    app.status = None;
    app.update_ui.checking = true;
    app.update_ui.check_origin = CheckOrigin::About;
    drop(app.update_update_ui(Action::Checked(Err(
        "curl: (6) Could not resolve host: api.github.com".into(),
    ))));
    assert!(app.status.is_none());
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, "Could not check for updates");
    assert!(!summary.status.contains("curl"));
    assert!(!summary.noticed, "only About says it");
}

#[test]
fn a_background_check_that_cannot_connect_stays_quiet_and_backs_off() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.checking = true;
    drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
    // Nothing was being updated, so nothing failed.
    assert!(app.status.is_none());
    assert!(app.update_ui.check_error.is_none());
    assert!(!app.has_update_control());
    assert_eq!(app.update_ui.check_failures, 1);
    // The About page says when the backed-off retry runs, not the
    // six-hour cadence it will return to.
    app.settings.check_for_updates = true;
    assert_eq!(
        app.summarize_updates(false).detail,
        "Could not reach the release server; retrying in about 2 minutes."
    );
    assert_eq!(next_check_label(0), "Checks again every six hours.");
    assert_eq!(
        next_check_label(7),
        "Could not reach the release server; retrying in about 2 hours."
    );
    assert_eq!(next_check_label(40), "Checks again every six hours.");
    assert_eq!(background_check_interval(1), FIRST_CHECK_RETRY);
    assert_eq!(background_check_interval(2), FIRST_CHECK_RETRY * 2);
    assert_eq!(background_check_interval(40), CHECK_INTERVAL);
    assert_eq!(background_check_interval(0), CHECK_INTERVAL);

    // A check the user asked for says why it failed, where they asked.
    app.update_ui.checking = true;
    app.status = None;
    app.update_ui.check_origin = CheckOrigin::Person;
    drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
    assert!(app.update_ui.check_error.is_some());
    // The header control that sent it is gone, so a notice says why.
    assert!(app.status.is_some());
    let summary = app.summarize_updates(false);
    assert!(summary.failed && summary.noticed);
    assert_eq!(app.update_ui.check_origin, CheckOrigin::Background);

    // Success clears both the failure and the backoff.
    app.update_ui.checking = true;
    drop(
        app.update_update_ui(Action::Checked(Ok(UpdateState::Unsupported {
            reason: "fixture".into(),
        }))),
    );
    assert_eq!(app.update_ui.check_failures, 0);
    assert!(app.update_ui.check_error.is_none());
    assert!(app.update_ui.last_checked.is_some());
}

#[test]
fn a_release_installed_by_its_installer_offers_its_command() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let digest = [0u8; 32];
    let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
    let release = serde_json::from_value(serde_json::json!({
        "version": "9.8.7",
        "url": "https://example.invalid/release",
        "metadata": digest,
        "archive": asset("cagents.tar.gz"),
        "checksums": asset("SHA256SUMS-macos"),
        "installer": asset("install-macos.sh"),
    }))
    .unwrap();
    let command = "curl -fsSL https://example.invalid/install-macos.sh | sh -s -- --version 9.8.7";
    app.update_ui.checking = true;
    drop(
        app.update_update_ui(Action::Checked(Ok(UpdateState::InstallerAvailable {
            release,
            command: command.into(),
        }))),
    );
    let summary = app.summarize_updates(false);
    assert_eq!(
        summary.status,
        "cagents 9.8.7 is available. Copy the installer command and run it in \
             Terminal; it explains how to stop cagents first."
    );
    // Nothing in this window applies it, so nothing waits on a job.
    assert!(summary.available.is_none());
    assert!(summary.apply_blocker.is_none());
    assert_eq!(
        summary.installer,
        Some(("https://example.invalid/release".into(), command.into()))
    );
    app.status = None;
    drop(app.update_update_ui(Action::CopyInstallerCommand));
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some("Copied the installer command")
    );
    // Without such a release there is nothing to copy.
    app.status = None;
    app.update_ui.result = None;
    drop(app.update_update_ui(Action::CopyInstallerCommand));
    assert!(app.status.is_none());
}

#[test]
fn about_checks_by_itself_and_offers_a_button_only_to_recover_or_when_off() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = true;
    assert!(app.about_check_due(), "never checked");
    app.update_ui.last_attempt = Some(std::time::Instant::now());
    assert!(!app.about_check_due(), "a fresh check is not repeated");
    app.update_ui.last_attempt =
        std::time::Instant::now().checked_sub(ABOUT_STALE + Duration::from_secs(1));
    assert!(app.update_ui.last_attempt.is_some());
    assert!(app.about_check_due(), "an old check is");

    // Starting offline is no failure: background retries stay quiet.
    app.update_ui.check_failures = 1;
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, "Not checked yet");
    assert!(!summary.failed);
    assert_eq!(summary.check_label, Some("Try again"));
    app.update_ui.check_failures = 0;

    app.update_ui.result = Some(UpdateState::Current {
        version: "9.1.0".into(),
    });
    app.update_ui.last_checked = Some(std::time::SystemTime::now());
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, "cagents is up to date");
    assert_eq!(summary.check_label, None, "current, so nothing to press");

    // A failed check after a good one says so, not "up to date".
    app.update_ui.check_failures = 1;
    let summary = app.summarize_updates(false);
    assert_eq!(summary.status, "Could not check for updates");
    assert!(summary.failed);
    assert!(summary.detail.starts_with("Last successful check"));
    assert_eq!(summary.check_label, Some("Try again"));
    app.update_ui.checking = true;
    assert_eq!(
        app.summarize_updates(false).check_label,
        None,
        "nothing to press while a check runs"
    );
    app.update_ui.checking = false;
    app.update_ui.check_failures = 0;

    // A check About ran that fails shows there, and leaves the
    // background check's backoff alone.
    app.update_ui.checking = true;
    app.update_ui.check_origin = CheckOrigin::About;
    drop(app.update_update_ui(Action::Checked(Err("network is unreachable".into()))));
    assert_eq!(app.update_ui.check_failures, 0);
    assert!(app.update_ui.check_error.is_some());
    assert_eq!(app.summarize_updates(false).check_label, Some("Try again"));
    app.update_ui.check_error = None;

    // A failed update is recovered from its log; checking changes nothing.
    let mut failed = awaiting_confirmation();
    failed.version = "9.2.0".into();
    failed.phase = UpdatePhase::Failed;
    failed.confirmation = None;
    app.update_ui.job = Some(failed);
    let summary = app.summarize_updates(false);
    assert!(summary.failed);
    assert!(summary.open_log);
    assert_eq!(summary.check_label, None);
    app.update_ui.job = None;

    app.settings.check_for_updates = false;
    assert!(!app.about_check_due(), "off means only on request");
    assert_eq!(
        app.summarize_updates(false).check_label,
        Some("Check for updates")
    );
}

#[test]
fn automatic_checks_can_be_turned_off() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = false;
    drop(app.update_update_ui(Action::Check));
    assert!(!app.update_ui.checking);
    assert_eq!(
        app.summarize_updates(false).detail,
        "Automatic checks are off."
    );
}

#[test]
fn self_managed_release_checks_keep_wake_subscription_and_catch_up_after_sleep() {
    let watched = |app: &Cagents, installed: bool| {
        !cosmic::iced::advanced::subscription::into_recipes(
            app.computer_wake_subscription_for(installed),
        )
        .is_empty()
    };

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = true;
    app.update_ui.service_gets_versions = false;
    assert!(app.checks_by_itself());
    assert!(
        watched(&app, true),
        "installed self-managed windows watch for computer wake"
    );
    assert!(
        !watched(&app, false),
        "development builds do not schedule release checks or wake ticks"
    );

    // Boot-clock elapsed time across sleep makes overdue release checks due.
    let attempt_boot = Duration::from_secs(1_000);
    app.update_ui.last_attempt = Some(std::time::Instant::now());
    app.update_ui.last_attempt_boot = Some(attempt_boot);
    assert!(!app.update_check_due_at(
        Some(attempt_boot + Duration::from_secs(60)),
        Duration::from_secs(30)
    ));
    assert!(app.update_check_due_at(
        Some(attempt_boot + CHECK_INTERVAL),
        Duration::from_secs(5 * 60 * 60)
    ));
    assert!(
        app.about_check_due_at(Some(attempt_boot + ABOUT_STALE)),
        "About staleness counts boot time across sleep too"
    );
    assert!(!app.about_check_due_at(Some(attempt_boot + Duration::from_secs(60))));

    // Backoff retries after a failed background check also catch up on wake.
    app.update_ui.check_failures = 1;
    assert!(!app.update_check_due_at(
        Some(attempt_boot + FIRST_CHECK_RETRY - Duration::from_secs(1)),
        Duration::from_secs(60)
    ));
    assert!(app.update_check_due_at(
        Some(attempt_boot + FIRST_CHECK_RETRY),
        Duration::from_secs(120)
    ));
    app.update_ui.check_failures = 0;

    // An in-flight check or active update job suppresses wake catch-up.
    app.update_ui.checking = true;
    assert!(!app.update_check_due_at(Some(attempt_boot + CHECK_INTERVAL), CHECK_INTERVAL));
    app.update_ui.checking = false;

    app.update_ui.applying = true;
    assert!(!watched(&app, true));
    assert!(!app.update_check_due_at(Some(attempt_boot + CHECK_INTERVAL), CHECK_INTERVAL));
    app.update_ui.applying = false;

    // When the background service handles updates itself, the window does not
    // keep the wake subscription or run self-managed wake checks.
    app.update_ui.service_gets_versions = true;
    stands(&mut app, serde_json::json!({"here": {"running": "0.2.20"}}));
    assert!(!app.checks_by_itself());
    assert!(!watched(&app, true));
    assert!(!app.update_check_due_at(Some(attempt_boot + CHECK_INTERVAL), CHECK_INTERVAL));

    // Turning automatic checks off also stops the wake subscription and check.
    app.update_ui.service_gets_versions = false;
    app.settings.check_for_updates = false;
    assert!(!watched(&app, true));
    assert!(!app.update_check_due_at(Some(attempt_boot + CHECK_INTERVAL), CHECK_INTERVAL));
}

/// The service reads the choice from the settings file, so it is asked only
/// once that is saved, and the window forgets the release it found before.
#[test]
fn choosing_nightlies_looks_again_at_once() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.service_gets_versions = true;
    stands(&mut app, serde_json::json!({"here": {"running": "0.2.20"}}));
    app.update_ui.result = Some(UpdateState::Available {
        release: Box::new(fixture_release("0.2.21")),
    });
    drop(app.update(Message::SettingsChanged {
        field: SettingsField::EarlyUpdates,
        value: "true".into(),
    }));
    assert!(app.settings.early_updates);
    // The save failed.
    drop(app.update_update_ui(Action::NightliesChosen));
    assert!(!app.face_check_in_flight());
    assert!(app.update_ui.result.is_some());
    app.settings_persistence.base = std::sync::Arc::new(app.settings.clone());
    drop(app.update_update_ui(Action::NightliesChosen));
    assert!(app.face_check_in_flight());
    assert!(app.update_ui.result.is_none());
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Checking for updates…");
}

/// The service looks too, but says nothing of a look that found nothing.
#[test]
fn choosing_nightlies_with_automatic_checks_off_says_what_was_found() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = false;
    app.settings.early_updates = true;
    app.settings_persistence.base = std::sync::Arc::new(app.settings.clone());
    app.update_ui.service_gets_versions = true;
    let running =
        |checking: bool| serde_json::json!({"here": {"running": "0.2.21", "checking": checking}});
    stands(&mut app, running(false));
    drop(app.update_update_ui(Action::NightliesChosen));
    assert!(app.face_check_in_flight());
    assert_eq!(app.update_ui.checking, crate::update::discovers_releases());
    app.update_ui.checking = true;
    app.update_ui.checked_nightlies = true;
    let about = |app: &Cagents| app.summarize_updates(false).face.unwrap();
    assert_eq!(about(&app).stands, "Checking for updates…");
    stands(&mut app, running(true));
    drop(app.update_update_ui(Action::ServiceCheckAsked(Ok(()))));
    let current = UpdateState::Current {
        version: "0.2.21".into(),
    };
    drop(app.update_update_ui(Action::Checked(Ok(current))));
    assert_eq!(about(&app).stands, "Checking for updates…");
    stands(&mut app, running(false));
    assert_eq!(about(&app).stands, "cagents is up to date");
    assert_eq!(about(&app).check, Some("Check for updates"));
}

#[test]
fn about_says_that_a_version_is_a_nightly() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut release = fixture_release("0.2.22");
    release.nightly = true;
    app.update_ui.result = Some(UpdateState::Available {
        release: Box::new(release),
    });
    assert_eq!(
        app.summarize_updates(false).status,
        "Nightly 0.2.22 is available"
    );
    let offer = serde_json::json!({
        "here": {"running": "0.2.21"},
        "offer": {"version": "0.2.22", "nightly": true},
    });
    stands(&mut app, offer);
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Nightly 0.2.22 is ready");
    assert_eq!(about.offer.as_deref(), Some("0.2.22"));
}

/// What a check found that began before the choice is not what it asks for.
#[test]
fn a_check_from_before_nightlies_were_chosen_says_nothing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.checking = true;
    app.settings.early_updates = true;
    let found = UpdateState::Current {
        version: "0.2.20".into(),
    };
    drop(app.update_update_ui(Action::Checked(Ok(found.clone()))));
    assert!(app.update_ui.result.is_none());
    app.update_ui.checked_nightlies = true;
    drop(app.update_update_ui(Action::Checked(Ok(found))));
    assert!(app.update_ui.result.is_some());
}

#[test]
fn check_times_read_as_elapsed_time() {
    let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let ago = |seconds| elapsed_label(now - Duration::from_secs(seconds), now);
    assert_eq!(ago(5), "just now");
    assert_eq!(ago(60), "1 min ago");
    assert_eq!(ago(3 * 3_600 + 5), "3 hours ago");
}

/// A verified update waiting for the person to confirm it, as a poll
/// reports it once its review is ready.
pub(in crate::app) fn awaiting_confirmation() -> UpdateJob {
    UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: crate::update::REVIEW_READY.into(),
        log_path: "/fixture/update.log".into(),
        confirmation: Some(crate::update::UpdateConfirmation {
            terminal_command: None,
            stop: None,
            nonce: uuid::Uuid::new_v4().to_string(),
            preview: crate::update::impact::Preview {
                from_version: String::new(),
                windows: 0,
                stopped: Vec::new(),
                stopped_windows: Vec::new(),
                labels: Default::default(),
                editors: Vec::new(),
                candidate: crate::update::impact::Candidate {
                    version: "new".into(),
                    protocol: 32,
                    digest: "verified".into(),
                },
                replaces_daemon: false,
                daemon: None,
            },
            expires_at_unix_ms: u64::MAX,
        }),
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    }
}

/// Starts the update `job` describes, as Update does, and returns the
/// poll that brings its review up.
pub(in crate::app) fn review_ready(app: &mut Cagents, job: UpdateJob) -> Message {
    let mut started = job.clone();
    started.phase = UpdatePhase::Starting;
    started.confirmation = None;
    drop(app.update_update_ui(Action::Applied(Ok(Box::new(started)))));
    Message::UpdateUi(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job))),
    ))
}

/// The review takes the keyboard when it comes up, from a poll or from
/// the header control that reopens it, and keeps the focus the person
/// gave it while later polls refresh it.
#[test]
fn the_update_review_takes_the_keyboard_once_as_it_comes_up() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let job = awaiting_confirmation();
    let poll = review_ready(&mut app, job.clone());
    let opening = app.update(poll);
    fn dialog(app: &Cagents) -> Element<'_, Message> {
        cosmic::Application::dialog(app).expect("the review is up")
    }
    assert_eq!(
        crate::app::tests::focused_element(dialog(&app), opening),
        Some(cancel_id()),
        "it opens on Cancel"
    );
    let refresh = app.update(Message::UpdateUi(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job.clone()))),
    )));
    assert_eq!(
        crate::app::tests::focused_element(dialog(&app), refresh),
        None,
        "a poll refreshing the open review moves nothing"
    );
    // Looking at a session the review names sets it aside, as
    // `Action::ShowSession` does; the header control brings it back.
    app.update_ui.set_aside = Some(job.id.clone());
    app.update_ui.confirmation = None;
    let reopening = app.update(Message::UpdateUi(Action::ReviewJob));
    assert_eq!(
        crate::app::tests::focused_element(dialog(&app), reopening),
        Some(cancel_id()),
        "reopening it from the header opens on Cancel again"
    );
}

/// An update prepared from outside the window takes its review away. The
/// window may yet stay, so the pane has the keyboard.
#[test]
fn preparing_an_update_gives_back_the_keyboard_its_review_had() {
    use crate::app::tests::Keyboard;
    use crate::instance::{UiUpdateAction, UiUpdateRequest};

    let mut app = crate::app::tests::context_inspector_test_app(false);
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    drop(app.workspace.resize_viewport(1600.0));
    let poll = review_ready(&mut app, awaiting_confirmation());
    let mut window = Keyboard::new(&mut app);
    let review = window.app.update(poll);
    window.run_operations(review);
    assert_eq!(window.focused(), Some(cancel_id()));

    let (response, _answer) = std::sync::mpsc::sync_channel(1);
    let prepare = window.app.update(Message::UiUpdate(UiUpdateRequest {
        action: UiUpdateAction::Prepare,
        response,
    }));
    window.run_operations(prepare);
    assert!(window.app.window_exit.update_prepared);
    assert!(window.app.update_ui.confirmation.is_none());
    let pane = crate::settings_widgets::search_id();
    assert_eq!(window.focused(), Some(pane));
}

#[test]
fn closing_the_dialog_that_deferred_an_update_review_reads_the_latest_job() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let job = awaiting_confirmation();
    let poll = review_ready(&mut app, job.clone());
    app.device_ui.open = true;
    drop(app.update(poll));
    assert!(app.update_ui.review_deferred);
    assert!(app.update_ui.confirmation.is_none());
    assert!(!app.update_ui.polling);

    drop(app.update(Message::Device(device_ui::Action::Close)));
    assert!(!app.update_ui.review_deferred);
    assert!(app.update_ui.polling);
    assert!(app.update_ui.confirmation.is_none());

    drop(app.update(Message::UpdateUi(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job))),
    ))));
    assert!(app.update_ui.confirmation.is_some());
}

/// An update that a window refused asks its review again. A window with
/// something open that the update would lose says so and stays usable, and
/// shows the review once that is dealt with; any other shows it with the
/// reason.
#[test]
fn a_refused_updates_review_says_why_and_leaves_the_refusing_window_usable() {
    const REASON: &str = "A window isn't ready to update. Save or discard open editor changes.";
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let first = awaiting_confirmation();
    let mut renewed = awaiting_confirmation();
    renewed.id.clone_from(&first.id);
    renewed.message = REASON.into();
    let poll = review_ready(&mut app, first);
    drop(app.update(poll));
    let review = |app: &Cagents| {
        crate::app::chat_ui::tests::texts(
            app.update_dialog().expect("the review is up"),
            iced::Size::new(1200.0, 900.0),
        )
    };
    assert!(!review(&app).iter().any(|text| text.contains("isn't ready")));

    let polled = || {
        Message::UpdateUi(Action::Polled(
            Some(renewed.id.clone()),
            Ok(Some(Box::new(renewed.clone()))),
        ))
    };
    drop(app.update(polled()));
    assert!(review(&app).iter().any(|text| text == REASON));

    let (card, opened) = app.add_pull_requests_card("/fixture".into());
    drop(opened);
    let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
        panic!("a pull request pane")
    };
    let ticket = pane.review.fixture_existing_checkout_pending();
    let selection = pane.review.selection_generation();
    drop(app.update(polled()));
    assert!(!app.modal_is_open(), "the checkout stays in reach");
    assert!(app.notice_stands(NoticeKey::UpdateWaiting));
    let waits_for = |app: &Cagents, reason: &str| {
        app.status
            .iter()
            .chain(app.notices.recent().map(|entry| &entry.notice))
            .any(|notice| {
                notice.key == Some(NoticeKey::UpdateWaiting) && notice.message.contains(reason)
            })
    };

    // Another blocker takes the first one's place, and gives it back.
    let checkout = app.window_update_blocker().unwrap();
    assert!(waits_for(&app, &checkout));
    app.settings_ui
        .pending
        .insert(SettingsField::TerminalFontSize, (0, "18".into()));
    let pending = app.window_update_blocker().unwrap();
    drop(app.update(polled()));
    assert!(waits_for(&app, &pending) && !waits_for(&app, &checkout));
    app.settings_ui.pending.clear();
    drop(app.update(polled()));
    assert!(waits_for(&app, &checkout) && !waits_for(&app, &pending));

    drop(app.update(Message::PullRequestReview {
        card,
        action: pull_request_review::Action::ExistingCheckout(
            pull_request_review::checkout_ui::Action::Finished {
                generation: selection,
                ticket,
                result: Err("The checkout was refused.".into()),
            },
        ),
    }));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    assert!(!app.notice_stands(NoticeKey::UpdateWaiting));
    drop(app.update(polled()));
    assert!(app.update_ui.confirmation.is_some());
}

#[test]
fn transient_status_failure_keeps_observing_and_revokes_stale_confirmation() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let job = awaiting_confirmation();
    let confirmation = job.confirmation.clone().unwrap();
    app.update_ui.job = Some(job.clone());
    app.update_ui.confirmation = Some(confirmation);
    drop(app.update_update_ui(Action::Polled(
        Some(job.id.clone()),
        Err("temporary read failure".into()),
    )));
    assert!(app.update_ui.poll_retry && app.update_ui.updating());
    assert_eq!(app.update_ui.job.as_ref().unwrap().id, job.id);
    assert!(app.update_ui.confirmation.is_none());
    assert!(app.update_ui.job.as_ref().unwrap().confirmation.is_none());
    drop(app.update_update_ui(Action::ReviewJob));
    assert!(app.update_ui.confirmation.is_none());
    drop(app.update_update_ui(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job))),
    )));
    assert!(!app.update_ui.poll_retry);
    assert!(app.status.is_none());
    assert!(app.update_ui.confirmation.is_some());
}

fn custom_widget_ids(element: &mut Element<'_, Message>) -> Vec<String> {
    use cosmic::iced::advanced::widget::Tree;
    use iced_accessibility::id::Internal;

    fn walk(tree: &Tree, out: &mut Vec<String>) {
        if let Some(widget::Id(Internal::Custom(_, name))) = &tree.id {
            out.push(name.to_string());
        }
        for child in &tree.children {
            walk(child, out);
        }
    }

    let mut ids = Vec::new();
    walk(&Tree::new(element.as_widget_mut()), &mut ids);
    ids
}

fn position(ids: &[String], name: &str) -> Option<usize> {
    ids.iter().position(|id| id == name)
}

#[test]
fn the_update_icon_sits_immediately_right_of_the_alerts() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.update_ui.superseded = Some(PathBuf::from("/nonexistent/current/bin/cagents-ui"));
    let update_only = custom_widget_ids(&mut app.view());
    assert!(
        !update_only.iter().any(|id| id == "chrome.notices"),
        "available updates must not duplicate their toolbar icon in Notices"
    );
    app.notices.record(TransientNotice::warning(
        Raised::Background,
        "A saved notice",
    ));
    app.window_geometry.width = 1600.0;
    let card = app.workspace.focused().expect("a focused pane");

    // The header keeps the update control beside the alerts whether the
    // pane's inspector is open or closed: the inspector no longer takes
    // the header's controls.
    for open in [true, false] {
        if open {
            app.open_pane_inspector_now(card);
        } else {
            drop(app.set_pane_inspector_open(card, false));
            app.settle_pane_inspectors();
        }
        let ids = custom_widget_ids(&mut app.view());
        assert!(
            !ids.iter().any(|id| id == "update.review"),
            "available updates stay in the toolbar instead of mounting a banner"
        );
        assert_eq!(
            ids.iter()
                .filter(|id| id.as_str() == "application-update")
                .count(),
            1,
            "exactly one update icon, inspector open {open}: {ids:?}"
        );
        assert!(
            !ids.iter()
                .any(|id| id == "command.toggle-context-inspector"),
            "the window-level inspector toggle is gone: {ids:?}"
        );
        let alerts = position(&ids, "chrome.notices").expect("alerts are shown");
        let update = position(&ids, "application-update").expect("update is shown");
        assert!(
            alerts < update,
            "the update icon is right of the alerts, inspector open {open}: {ids:?}"
        );
        let toggle = card_control_id(card, "inspector.toggle").to_string();
        assert_eq!(
            ids.iter().filter(|id| **id == toggle).count(),
            1,
            "the pane mounts its own toggle once, inspector open {open}: {ids:?}"
        );
    }
}

#[test]
fn live_session_confirmation_is_modal_and_cancel_never_starts_an_update() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.confirmation = Some(crate::update::UpdateConfirmation {
        terminal_command: None,
        stop: None,
        nonce: uuid::Uuid::new_v4().to_string(),
        preview: crate::update::impact::Preview {
            from_version: String::new(),
            windows: 0,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
            editors: Vec::new(),
            candidate: crate::update::impact::Candidate {
                version: "9.8.7".into(),
                protocol: 32,
                digest: "verified".into(),
            },
            replaces_daemon: false,
            daemon: None,
        },
        expires_at_unix_ms: u64::MAX,
    });
    assert!(app.modal_is_open());
    assert!(!app.update_ui.applying);
    let confirmation = app.update_ui.confirmation.clone();
    drop(app.update_update_ui(Action::ConfirmApply("stale-preview".into())));
    assert!(app.update_ui.confirmation.is_some());
    drop(app.update_update_ui(Action::CancelApply));
    assert!(app.update_ui.confirmation.is_none());
    assert!(!app.modal_is_open());
    assert!(!app.update_ui.applying);
    // Old status files may retain a preview after helper death. A terminal
    // phase is never an actionable confirmation, even for that old shape.
    drop(app.update_update_ui(Action::Polled(
        None,
        Ok(Some(Box::new(UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "9.8.7".into(),
            phase: UpdatePhase::Failed,
            message: "Helper exited".into(),
            log_path: "/nonexistent/update.log".into(),
            confirmation,
            refusal: None,
            in_flight: Vec::new(),
            recorded_by: None,
        }))),
    )));
    assert!(app.update_ui.confirmation.is_none());
    assert!(!app.modal_is_open());
    assert_eq!(
        app.status.as_ref().unwrap().message,
        "Update failed: Helper exited"
    );
}

#[test]
fn terminal_confirmation_failure_keeps_the_command_in_the_notice_summary() {
    let command = "Stopping live work needs confirmation in a terminal. Run `cagents daemon upgrade --version 9.8.7` from a system terminal outside cagents.";
    let details = "The running background service (old) cannot hand these over.\nUpdating stops them:\n\n  build · Release Details: rollout · alpha\n      shell running `cargo test`\n";
    let failure = startup_gate::update_failure(&format!("{command} Details: {details}"));
    assert_eq!(failure.summary, command.trim_end_matches('.'));
    assert_eq!(failure.notice.message, command);
    assert_eq!(failure.notice.details.as_deref(), Some(details));
}

#[test]
fn a_stop_preview_keeps_its_terminal_instructions_and_cannot_submit_confirm() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut confirmation = daemon_preview(Vec::new());
    confirmation.stop = Some(
        serde_json::from_value(serde_json::json!({
            "from_version": "old",
            "items": [],
        }))
        .unwrap(),
    );
    let mut job = awaiting(&confirmation);
    job.message =
        "To update to 9.8.7, run `cagents daemon upgrade --version 9.8.7` in a terminal.".into();
    assert_eq!(confirmation_message(&confirmation, Some(&job)), job.message);
    assert_eq!(confirmation_details(&confirmation, Some(&job)), job.message);
    assert_eq!(
        confirmation_message(&confirmation, None),
        "Stopping live work needs confirmation in a terminal."
    );
    app.update_ui.job = Some(job.clone());
    app.update_ui.confirmation = Some(confirmation.clone());
    let ids = custom_widget_ids(&mut app.update_dialog().expect("instructions are shown"));
    assert!(ids.iter().any(|id| id == "update.cancel"));
    drop(app.update_update_ui(Action::ConfirmApply(confirmation.nonce)));
    assert!(app.update_ui.confirmation.is_some());
    assert!(app.update_ui.submitted_confirmation.is_none());
    assert_eq!(app.update_ui.job.as_ref().unwrap().message, job.message);
}

pub(in crate::app) fn daemon_preview(
    sessions: Vec<crate::update::impact::SessionImpact>,
) -> crate::update::UpdateConfirmation {
    use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof};
    crate::update::UpdateConfirmation {
        terminal_command: None,
        stop: None,
        nonce: uuid::Uuid::new_v4().to_string(),
        preview: crate::update::impact::Preview {
            from_version: String::new(),
            windows: 0,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
            editors: Vec::new(),
            candidate: crate::update::impact::Candidate {
                version: "9.8.7".into(),
                protocol: 32,
                digest: "verified".into(),
            },
            replaces_daemon: true,
            daemon: Some(crate::update::impact::DaemonImpact {
                capability: crate::terminal_ipc::ShutdownCapability {
                    proof: HostSessionProof {
                        host_session_id: HostSessionId::new("host"),
                        boot_id: BootId::new("boot"),
                        host_incarnation: HostIncarnation::new("daemon"),
                    },
                    token: "token".into(),
                    inventory_generation: 1,
                    live_terminals: sessions.len() as u64,
                    background_subagents: 0,
                    background_identity: String::new(),
                    expires_at_unix_ms: i64::MAX,
                },
                policy: crate::update::impact::Policy::WhenIdle,
                sessions,
                blockers: Vec::new(),
            }),
        },
        expires_at_unix_ms: u64::MAX,
    }
}

pub(in crate::app) fn session(
    title: &str,
    disposition: crate::update::impact::Disposition,
) -> crate::update::impact::SessionImpact {
    crate::update::impact::SessionImpact {
        id: crate::model::TerminalId::new(),
        kind: crate::update::impact::SessionKind::NativeChat,
        title: title.into(),
        identity: title.into(),
        disposition,
        reason: format!("Why {title} is {}", disposition.label()).into(),
        paired_input_pending: false,
        input_only_consent: None,
        interrupted_subagents: Vec::new(),
    }
}

pub(in crate::app) fn awaiting(confirmation: &crate::update::UpdateConfirmation) -> UpdateJob {
    UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "9.8.7".into(),
        phase: UpdatePhase::AwaitingConfirmation,
        message: crate::update::REVIEW_READY.into(),
        log_path: "/fixture/update.log".into(),
        confirmation: Some(confirmation.clone()),
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    }
}

#[test]
fn the_first_review_offers_either_update_decision() {
    use crate::update::impact::{Disposition, SessionCause};

    let mut awaiting_delivery = session("Delivery", Disposition::WaitsForIdle);
    awaiting_delivery.reason = SessionCause::PendingDelivery;
    let mut working = session("Lead", Disposition::WaitsForIdle);
    working.interrupted_subagents.push("child".into());
    let mixed = daemon_preview(vec![working.clone(), awaiting_delivery.clone()]);
    assert_eq!(initial_interruptions(&mixed), None);
    assert_eq!(
        interruption_choice_summary(interruptions_available(&mixed).unwrap()),
        "Updating now interrupts one running chat and then reopens it. One background agent will stop. Messages already being delivered finish before the update starts."
    );
    assert!(interruptions_available(&daemon_preview(vec![awaiting_delivery])).is_none());
    let confirmation = daemon_preview(vec![working]);
    assert_eq!(
        interruption_choice_summary(initial_interruptions(&confirmation).unwrap()),
        "Updating now interrupts one running chat and then reopens it. One background agent will stop."
    );

    for (id, now) in [
        (confirm_id(), true),
        (widget::Id::new("update.when-idle"), false),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let poll = review_ready(&mut app, awaiting(&confirmation));
        drop(app.update(poll));
        let (mut messages, _) = crate::app::dialog_ui::tests::key_control(
            app.update_dialog().unwrap(),
            id,
            crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
        );
        assert_eq!(messages.len(), 1);
        assert!(match (&messages[0], now) {
            (Message::UpdateUi(Action::ConfirmInterrupt(nonce)), true)
            | (Message::UpdateUi(Action::ConfirmApply(nonce)), false) => {
                nonce == &confirmation.nonce
            }
            _ => false,
        });
        drop(app.update(messages.pop().unwrap()));
        assert!(app.update_ui.confirmation.is_none());
        assert_eq!(
            app.update_ui.submitted_confirmation,
            Some(confirmation.nonce.clone())
        );
    }
}

/// A running conversation with input still on its way is offered both
/// updates, so its row says which one waits for the turn: "the update waits"
/// contradicted the button beside it, which interrupts the turn.
#[test]
fn a_running_conversations_row_agrees_with_both_update_choices() {
    use crate::update::impact::Disposition;

    let mut working = session("Code review", Disposition::WaitsForIdle);
    working.paired_input_pending = true;
    let confirmation = daemon_preview(vec![working]);
    assert!(
        initial_interruptions(&confirmation).is_some_and(|impact| impact.terminal_input_waits),
        "the dialog offers to interrupt once the input arrives"
    );
    let details = preview_details(&confirmation.preview);
    assert!(
        details.contains("Finishing its turn; updating when idle waits for it."),
        "{details}"
    );
    assert!(!details.contains("its turn; the update waits"), "{details}");
}

/// The copied details say what the dialog does: the interruptions listed
/// beside a wait for background tasks come after it.
#[test]
fn a_wait_for_background_tasks_says_nothing_is_interrupted_yet() {
    use crate::update::impact::{Disposition, Policy, SessionCause};

    let mut waiting = session("Index", Disposition::WaitsForIdle);
    waiting.reason = SessionCause::BackgroundUnstoppable;
    let mut confirmation = daemon_preview(vec![
        waiting,
        session("Code review", Disposition::Interrupted),
    ]);
    confirmation.preview.daemon.as_mut().unwrap().policy = Policy::Interrupt;
    let details = preview_details(&confirmation.preview);
    assert!(details.contains("Index — Waits for tasks"), "{details}");
    assert!(
        details.contains("Nothing is interrupted until the background tasks"),
        "{details}"
    );
}

/// The list and the copied details say a crashed chat already stopped, not
/// that the update restarts it.
#[test]
fn a_chat_whose_provider_already_stopped_says_so_in_the_details() {
    use crate::update::impact::{Disposition, SessionCause};

    let mut chat = session("Code review", Disposition::Resumes);
    chat.reason = SessionCause::ProviderEnded;
    let details = preview_details(&daemon_preview(vec![chat]).preview);
    assert!(
        details.contains(
            "Code review — Already stopped\nIts provider already stopped. The saved chat is kept.\n"
        ),
        "{details}"
    );
}

#[test]
fn paired_terminal_input_offers_no_interruption_choice() {
    use crate::update::impact::Disposition;

    let mut chat = session("Code review", Disposition::Resumes);
    chat.paired_input_pending = true;
    let confirmation = daemon_preview(vec![chat]);
    assert!(initial_interruptions(&confirmation).is_none());
    assert!(interruptions_available(&confirmation).is_none());
    assert!(policy_choice(confirmation.preview.daemon.as_ref().unwrap()).is_none());
    let details = preview_details(&confirmation.preview);
    assert!(
        details.contains("Code review — Waits for input"),
        "{details}"
    );
    assert!(
        details.contains("Input sent to this chat's terminal"),
        "{details}"
    );
}

#[test]
fn paired_terminal_input_keeps_the_active_turn_visible() {
    use crate::update::impact::{Disposition, Policy};

    let mut chat = session("Code review", Disposition::Interrupted);
    chat.paired_input_pending = true;
    let mut confirmation = daemon_preview(vec![chat]);
    let daemon = confirmation.preview.daemon.as_mut().unwrap();
    daemon.policy = Policy::Interrupt;
    assert!(daemon.settling_terminal_input());
    assert!(policy_choice(daemon).is_some());
    let details = preview_details(&confirmation.preview);
    assert!(
        details.contains("Its current turn is interrupted."),
        "{details}"
    );
    assert!(
        details.contains("Input sent to this chat's terminal"),
        "{details}"
    );
}

#[test]
fn the_waiting_review_shows_recovery_before_offering_interruption() {
    use crate::update::{
        impact::Disposition,
        source_inspection::{StoppedKind, StoppedPane},
    };
    let ordinary = session("lead", Disposition::WaitsForIdle);
    let paused = session("review", Disposition::WaitsForIdle);
    let mut confirmation = daemon_preview(vec![ordinary, paused.clone()]);
    confirmation.preview.stopped.push(StoppedPane {
        pane: paused.id,
        kind: StoppedKind::Chat,
        label: paused.title,
        reason: "its conversation could not be confirmed".into(),
        recovery: "Reopen its tab after the update.".into(),
    });
    assert!(initial_interruptions(&confirmation).is_none());
    let job = awaiting(&confirmation);
    let wait = IdleWait {
        job: &job,
        confirmation: &confirmation,
    };
    let rows = wait.remaining();
    assert_eq!(rows[0].0, paused.id);
    assert!(
        rows[0]
            .2
            .ends_with("Its conversation could not be confirmed. Reopen its tab after the update.")
    );
    assert_eq!(
        interruption_choice_summary(interruptions_available(wait.confirmation).unwrap()),
        "Updating now interrupts 2 running chats. See the list for any steps to reopen chats."
    );
}

/// A terminal the update waits for is named as one, with what it waits
/// for and how to end the wait; updating now interrupts no terminal, so
/// a wait for terminals alone offers no such choice.
#[test]
fn a_wait_for_terminal_input_says_so_and_offers_only_cancelling() {
    use crate::update::impact::{Disposition, SessionCause, SessionKind};
    let mut shell = session("zsh", Disposition::WaitsForIdle);
    shell.kind = SessionKind::Terminal;
    shell.reason = SessionCause::TerminalInputSettling;
    let confirmation = daemon_preview(vec![shell.clone()]);
    let mut job = awaiting(&confirmation);
    job.phase = UpdatePhase::WaitingForIdle;
    let wait = IdleWait {
        job: &job,
        confirmation: &confirmation,
    };
    assert_eq!(wait.label(), "1 terminal still delivering input");
    let rows = wait.remaining();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].2.contains("hasn't reached its program yet"),
        "{}",
        rows[0].2
    );
    assert!(interruptions_available(wait.confirmation).is_none());
    assert_eq!(
        waiting_summary(1, 1),
        "It starts as soon as the input sent to this terminal reaches its program."
    );
    let mixed = daemon_preview(vec![session("lead", Disposition::WaitsForIdle), shell]);
    let job = awaiting(&mixed);
    let wait = IdleWait {
        job: &job,
        confirmation: &mixed,
    };
    assert_eq!(
        wait.label(),
        "1 chat still finishing and 1 terminal still delivering input"
    );
    assert_eq!(
        waiting_summary(2, 1),
        "It starts as soon as 1 chat finishes its current work and the input sent to 1 terminal reaches its program. Nothing has been interrupted; new messages to the chats wait and are sent after the update."
    );
    assert_eq!(
        waiting_summary(2, 0),
        "It starts as soon as these 2 chats finish their current work. Nothing has been interrupted; new messages to them wait and are sent after the update."
    );
}

/// After "Update when idle" the review goes away, and the header says the
/// update is waiting and for how many. Its popover lists who remains,
/// shrinking as each goes idle, and explains what updating now would
/// interrupt. Dismissing it leaves the approval in place.
#[test]
fn a_confirmed_idle_wait_stays_visible_and_offers_a_way_out() {
    use crate::update::impact::{Disposition, Policy};
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let confirmation = daemon_preview(vec![
        session("lead", Disposition::WaitsForIdle),
        session("ci", Disposition::WaitsForIdle),
        session("notes", Disposition::Resumes),
    ]);
    assert!(waits_for_idle(&confirmation.preview));
    let mut job = awaiting(&confirmation);
    let poll = review_ready(&mut app, job.clone());
    drop(app.update(poll));
    assert!(app.idle_wait().is_none(), "the review speaks for itself");
    drop(app.update_update_ui(Action::ConfirmApply(confirmation.nonce.clone())));
    job.phase = UpdatePhase::WaitingForIdle;
    let poll = |app: &mut Cagents, job: &UpdateJob| {
        drop(app.update(Message::UpdateUi(Action::Polled(
            Some(job.id.clone()),
            Ok(Some(Box::new(job.clone()))),
        ))));
    };
    poll(&mut app, &job);
    assert!(
        app.update_ui.confirmation.is_none(),
        "the confirmed review stays away"
    );
    // Another window, or this one reopened, finds the wait confirmed
    // already: it shows the same chip, not the review over its work.
    let mut other = crate::app::tests::context_inspector_test_app(true);
    let poll_other = review_ready(&mut other, job.clone());
    drop(other.update(poll_other));
    assert!(other.update_ui.confirmation.is_none());
    assert!(!other.modal_is_open());
    assert_eq!(
        other.idle_wait().unwrap().label(),
        "2 chats still finishing"
    );
    assert_eq!(app.idle_wait().unwrap().label(), "2 chats still finishing");
    let ids = custom_widget_ids(&mut app.view());
    assert_eq!(
        ids.iter()
            .filter(|id| id.as_str() == WAITING_CONTROL_ID)
            .count(),
        1,
        "{ids:?}"
    );

    drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
    assert!(app.update_popup_is_open());
    assert!(!app.modal_is_open(), "waiting blocks no work");
    assert_eq!(
        app.waiting_focus_ring(),
        [WAITING_CLOSE_ID, WAITING_CANCEL_ID, WAITING_NOW_ID]
    );

    // One finishes its turn: the list shrinks where the person is looking.
    job.confirmation
        .as_mut()
        .unwrap()
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions[0]
        .disposition = Disposition::Resumes;
    poll(&mut app, &job);
    assert!(app.update_popup_is_open());
    let wait = app.idle_wait().unwrap();
    assert_eq!(wait.label(), "1 chat still finishing");
    assert_eq!(
        wait.remaining()
            .into_iter()
            .map(|(_, title, _)| title)
            .collect::<Vec<_>>(),
        ["ci"]
    );

    drop(other.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
    drop(other.update(Message::ChromeUi(chrome_ui::Action::Close)));
    assert!(!other.update_popup_is_open());
    assert!(other.update_ui.submitted_confirmation.is_none());
    assert!(other.idle_wait().is_some());

    // The button submits the scope shown in the popover directly.
    let (mut messages, _) = crate::app::dialog_ui::tests::key_control(
        app.waiting_popover(&wait),
        widget::Id::new(WAITING_NOW_ID),
        crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
    );
    assert!(matches!(messages.as_slice(),
        [Message::UpdateUi(Action::InterruptWaiting(nonce))] if nonce == &confirmation.nonce
    ));
    drop(app.update(messages.pop().unwrap()));
    assert!(!app.update_popup_is_open());
    assert_eq!(
        app.update_ui.submitted_confirmation.as_ref(),
        Some(&confirmation.nonce)
    );
    assert!(app.update_ui.confirmation.is_none());
    // A stale choice has a notice while the live job stays visible.
    let notice = crate::update::UpdateError::DecisionExpired.to_string();
    drop(app.update_update_ui(Action::Decided {
        job: job.id.clone(),
        nonce: confirmation.nonce.clone(),
        result: Err(ChoiceFailure::Superseded(notice.clone())),
    }));
    assert_eq!(app.status.as_ref().unwrap().message, notice);

    // The interruption review that follows updates now: its button
    // doesn't promise a wait, even for a delivery still on its way.
    let mut interrupt = job.confirmation.clone().unwrap();
    interrupt.preview.daemon.as_mut().unwrap().policy = Policy::Interrupt;
    assert!(!waits_for_idle(&interrupt.preview));

    // A wait that moves on takes its popover with it.
    drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
    assert!(app.update_popup_is_open());
    job.phase = UpdatePhase::ClosingWindows;
    poll(&mut app, &job);
    assert!(app.idle_wait().is_none());
    assert!(!app.update_popup_is_open());
    drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleUpdate)));
    assert!(
        !app.update_popup_is_open(),
        "nothing to open once it moved on"
    );
}

/// A blocked review offers no update: confirming it from a window would
/// save and freeze every window only for the worker to refuse it. The
/// update becomes available by itself once a poll finds nothing holding
/// it back.
#[test]
fn a_blocked_review_offers_the_update_once_nothing_holds_it_back() {
    use crate::update::impact::Disposition;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut blocked = daemon_preview(vec![
        session("Shell · project", Disposition::Continues),
        session("Codex · project", Disposition::Blocked),
    ]);
    blocked.terminal_command = Some("cagents daemon upgrade --version 9.8.7".into());
    let handoff = "If this can't be resolved, cancel this review and run `cagents daemon upgrade --version 9.8.7` from a system terminal outside cagents to review stopping that work.";
    let mut job = awaiting(&blocked);
    let poll = review_ready(&mut app, job.clone());
    drop(app.update(poll));
    fn enter(app: &Cagents) -> Vec<Message> {
        crate::app::dialog_ui::tests::key_control(
            app.update_dialog().expect("the review is up"),
            confirm_id(),
            crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
        )
        .0
    }
    assert!(
        enter(&app).is_empty(),
        "the held-back update can't be pressed"
    );
    drop(app.update_update_ui(Action::ConfirmApply(blocked.nonce.clone())));
    assert!(
        app.update_ui.submitted_confirmation.is_none(),
        "nor confirmed by a stale press"
    );
    assert!(app.update_ui.confirmation.is_some(), "the review stays up");
    assert_eq!(
        terminal_handoff(&blocked).as_deref(),
        Some(handoff),
        "waiting is not the only way on"
    );
    assert!(confirmation_details(&blocked, Some(&job)).ends_with(&format!("\n{handoff}\n")));

    let mut resolved = blocked.clone();
    resolved.preview.daemon.as_mut().unwrap().sessions[1].disposition = Disposition::Continues;
    job.confirmation = Some(resolved.clone());
    drop(app.update(Message::UpdateUi(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job))),
    ))));
    assert!(
        matches!(
            enter(&app).as_slice(),
            [Message::UpdateUi(Action::ConfirmApply(nonce))] if *nonce == resolved.nonce
        ),
        "the update is available once nothing holds it back"
    );
    assert!(
        terminal_handoff(&resolved).is_none(),
        "nor sends the person to a terminal"
    );
}

/// Looking at the session that blocks an update must not cost the
/// verified download, and the review must come back unprompted.
#[test]
fn a_review_set_aside_for_a_blocking_session_returns_once_nothing_blocks() {
    use crate::update::impact::Disposition;
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].clone();
    let CardKind::Terminal(terminal) = &card.kind else {
        panic!("the fixture opens on a terminal");
    };
    let mut blocking = session("Codex · project", Disposition::Blocked);
    blocking.id = terminal.id;
    let blocked = daemon_preview(vec![
        session("Claude Code · project", Disposition::Resumes),
        blocking.clone(),
    ]);
    let job = awaiting(&blocked);
    app.update_ui.job = Some(job.clone());
    app.update_ui.confirmation = Some(blocked.clone());
    assert!(app.session_card(blocking.id).is_some());
    assert!(
        app.session_card(crate::model::TerminalId::new()).is_none(),
        "a session held by another window offers no way to it here"
    );
    let ids = custom_widget_ids(&mut app.update_dialog().expect("the review is open"));
    assert!(
        ids.iter().any(|id| id == "update.copy"),
        "the whole preview can be copied: {ids:?}"
    );

    drop(app.update_update_ui(Action::ShowSession(blocking.id)));
    assert!(!app.modal_is_open());
    assert!(app.update_ui.updating(), "the update is still pending");
    // The worker republishes the same blocked preview twice a second.
    drop(app.update_update_ui(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(job.clone()))),
    )));
    assert!(!app.modal_is_open());

    // The update control asks for the review back.
    drop(app.update_update_ui(Action::ReviewJob));
    assert!(app.modal_is_open());
    drop(app.update_update_ui(Action::ShowSession(blocking.id)));

    // Closing the session changes the preview, and with it the nonce.
    let mut resolved = job.clone();
    resolved.confirmation = Some(daemon_preview(vec![session(
        "Claude Code · project",
        Disposition::Resumes,
    )]));
    drop(app.update_update_ui(Action::Polled(
        Some(job.id.clone()),
        Ok(Some(Box::new(resolved))),
    )));
    assert!(app.modal_is_open());
    assert!(app.update_ui.set_aside.is_none());
}

/// At the minimum 900x600 window with 150% interface scale, a long
/// review scrolls, and Cancel and the update stay whole and inside the
/// window.
#[test]
fn update_actions_stay_in_reach_at_the_scaled_minimum_window() {
    use crate::update::impact::Disposition;
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let review = daemon_preview(
        (0..12)
            .map(|index| session(&format!("Codex · project {index}"), Disposition::Resumes))
            .collect(),
    );
    app.update_ui.job = Some(awaiting(&review));
    app.update_ui.confirmation = Some(review);
    for id in ["update.cancel", "update.confirm"] {
        let geometry = |window| {
            super::super::dialog_ui::tests::action_geometry(
                app.update_dialog().unwrap(),
                window,
                &widget::Id::new(id),
            )
        };
        let (_, _, _, natural) = geometry(iced::Size::new(1200.0, 900.0));
        let (window, _, _, control) = geometry(iced::Size::new(600.0, 400.0));
        assert!(
            control.height == natural.height
                && control.y >= 0.0
                && control.y + control.height <= window.height,
            "{id} must stay whole and inside the window: {control:?}, not {natural:?}"
        );
    }
}

#[test]
fn the_preview_counts_what_blocks_it_and_copies_as_one_text() {
    use crate::update::impact::Disposition;
    let mut confirmation = daemon_preview(vec![
        session("Shell · project", Disposition::Continues),
        session("Codex · project", Disposition::Blocked),
    ]);
    let daemon = confirmation.preview.daemon.as_mut().unwrap();
    assert_eq!(
        attention_summary(daemon).unwrap(),
        "1 chat or terminal is holding this update back. The update becomes available as soon as this is resolved."
    );
    assert!(policy_choice(daemon).is_none());
    daemon.sessions[1].disposition = Disposition::WaitsForIdle;
    assert!(attention_summary(daemon).is_none());
    assert!(policy_choice(daemon).is_some());
    daemon
        .blockers
        .push("Wait for starting sessions to finish opening.".into());
    assert!(
        attention_summary(daemon)
            .unwrap()
            .starts_with("The background service is")
    );
    daemon.sessions[1].disposition = Disposition::Blocked;
    assert!(attention_summary(daemon).unwrap().starts_with(
        "1 chat or terminal and the background service are holding this update back."
    ));
    daemon
        .blockers
        .push(crate::update::impact::UNRESOLVED_CHECKPOINT.into());
    assert_eq!(
        attention_summary(daemon).unwrap(),
        "1 chat or terminal and the background service are holding this update back, and waiting will not clear it."
    );
    daemon.blockers.pop();
    daemon.sessions[1].disposition = Disposition::WaitsForIdle;
    let details = preview_details(&confirmation.preview);
    assert!(details.starts_with("Update to 9.8.7\n"));
    assert!(
        details
            .contains("Shell · project — Continues\nThe chat and its running work stay alive.\n")
    );
    assert!(details.ends_with(
        "Chats and terminals are still starting. Wait for them to finish opening before updating.\n"
    ));
}

/// The review tells chats of one project apart by the names the sidebar has
/// for them, and says which panes the update leaves for the person to reopen,
/// also those without a session in the daemon, as the terminal's review does.
#[test]
fn the_review_names_panes_as_the_sidebar_does_and_says_which_come_back_paused() {
    use crate::update::{
        impact::Disposition,
        source_inspection::{StoppedKind, StoppedPane},
    };
    let first = session("Codex · project", Disposition::Resumes);
    let second = session("Codex · project", Disposition::Resumes);
    let blocked = session("Shell · project", Disposition::Blocked);
    let gone = crate::model::TerminalId::new();
    let mut confirmation = daemon_preview(vec![first.clone(), second.clone(), blocked]);
    let preview = &mut confirmation.preview;
    preview.labels.names = [
        (first.id, "Fix the parser".to_owned()),
        (second.id, "Write the docs".to_owned()),
    ]
    .into();
    for (pane, label) in [(second.id, "saved name"), (gone, "Deploy notes")] {
        preview.stopped.push(StoppedPane {
            pane,
            kind: StoppedKind::Chat,
            label: label.into(),
            reason: "its conversation could not be confirmed".into(),
            recovery: "Reopen its tab after the update.".into(),
        });
    }

    let recovery = "Its conversation could not be confirmed. Reopen its tab after the update.";
    let details = preview_details(preview);
    assert!(
        details.contains("\nFix the parser — Resumes\n"),
        "{details}"
    );
    for name in ["Write the docs", "Deploy notes"] {
        assert!(
            details.contains(&format!("\n{name} — Comes back paused\n{recovery}\n")),
            "{details}"
        );
    }
    assert!(!details.contains("Codex · project"), "{details}");
    assert!(!details.contains("saved name"), "{details}");

    // What else holds the update back changes nothing of that.
    let daemon = preview.daemon.as_mut().unwrap();
    daemon
        .blockers
        .push("Wait for starting sessions to finish opening.".into());
    let details = preview_details(preview);
    assert!(
        details.contains(&format!(
            "\nWrite the docs — Comes back paused\n{recovery}\n"
        )),
        "{details}"
    );

    // Without a daemon to replace, a pane may still need its hand.
    preview.daemon = None;
    let details = preview_details(preview);
    assert!(
        details.contains(&format!("\nDeploy notes — Comes back paused\n{recovery}\n")),
        "{details}"
    );
}

#[test]
fn copied_review_keeps_diagnostics_out_and_preserves_recovery_actions() {
    use crate::update::impact::{Disposition, STOPPED_WITH_UNSETTLED_WORK};
    let raw = "Cannot join existing Codex daemon at /run/private.socket: Source transport failed";
    let mut blocked = session("Conversation", Disposition::Blocked);
    blocked.reason = raw.into();
    let mut confirmation = daemon_preview(vec![blocked]);
    let daemon = confirmation.preview.daemon.as_mut().unwrap();
    daemon.blockers.push(raw.into());
    daemon
        .blockers
        .push("Wait for starting sessions to finish opening.".into());

    let details = preview_details(&confirmation.preview);
    for internal in [raw, "/run/", "socket", "daemon", "Source", "transport"] {
        assert!(!details.contains(internal), "{details}");
    }
    assert!(
        details.contains("Let its work finish, then try again"),
        "{details}"
    );
    assert!(details.contains("try the update again"), "{details}");
    assert!(
        details.contains("Chats and terminals are still starting. Wait for them to finish opening before updating."),
        "{details}"
    );

    confirmation.preview.daemon.as_mut().unwrap().sessions[0].reason =
        STOPPED_WITH_UNSETTLED_WORK.into();
    let details = preview_details(&confirmation.preview);
    assert!(
        details.contains("Close this chat before updating."),
        "{details}"
    );
}

/// The restart saves and closes every window, so it must lose to anything
/// that would refuse to be saved, and it must run exactly once.
#[test]
fn a_superseded_window_reopens_only_when_nothing_holds_it_open() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.watch_installation = true;
    let installed = PathBuf::from("/nonexistent/current/bin/cagents-ui");
    app.update_ui.superseded = Some(installed.clone());
    app.settings_ui.reset_confirm = true;

    drop(app.update_update_ui(Action::Restart));
    assert!(
        !app.update_ui.restarting,
        "a window showing a confirmation dialog must not be closed under it"
    );
    assert!(app.has_update_control());

    app.settings_ui.reset_confirm = false;
    drop(app.update_update_ui(Action::Restart));
    assert!(app.update_ui.restarting);

    // A second tick must neither re-spawn the helper nor forget which
    // executable this window is being replaced by.
    drop(app.update_update_ui(Action::InspectInstallation));
    drop(app.update_update_ui(Action::Restart));
    assert_eq!(app.update_ui.superseded, Some(installed));

    drop(app.update_update_ui(Action::Applied(Err("helper unavailable".into()))));
    assert!(
        !app.update_ui.restarting,
        "a helper that never closed this window must not block later attempts"
    );
}

fn fixture_release(version: &str) -> crate::update::Release {
    let digest = [0u8; 32];
    let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
    serde_json::from_value(serde_json::json!({
        "version": version,
        "url": format!("https://example.invalid/release/{version}"),
        "metadata": digest,
        "archive": asset("cagents.tar.zst"),
        "checksums": asset("SHA256SUMS"),
        "installer": asset("install.sh"),
    }))
    .unwrap()
}

#[test]
fn clicking_update_refreshes_the_feed_and_falls_back_gracefully_when_offline_or_slow() {
    let cached = fixture_release("0.2.12");
    let newer = fixture_release("0.2.15");
    let older = fixture_release("0.2.10");

    // Newer release discovered on click replaces the stale cached release.
    match resolve_apply_release(
        cached.clone(),
        Ok(UpdateState::Available {
            release: Box::new(newer.clone()),
        }),
    ) {
        ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.15"),
        _ => panic!("expected newer release to be selected"),
    }

    // Offline/error check falls back seamlessly to the already-cached release.
    match resolve_apply_release(cached.clone(), Err("network unreachable".into())) {
        ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.12"),
        _ => panic!("expected cached fallback when offline"),
    }

    // A stale mirror reporting an older version never downgrades below cached.
    match resolve_apply_release(
        cached.clone(),
        Ok(UpdateState::Available {
            release: Box::new(older),
        }),
    ) {
        ApplyFeedResolution::Apply(selected) => assert_eq!(selected.version, "0.2.12"),
        _ => panic!("expected cached release to win over older feed entry"),
    }

    // Already up to date avoids an unnecessary apply.
    assert!(matches!(
        resolve_apply_release(
            cached.clone(),
            Ok(UpdateState::Current {
                version: "0.2.15".into(),
            })
        ),
        ApplyFeedResolution::AlreadyCurrent { version } if version == "0.2.15"
    ));

    // Bounded refresh times out while the check still runs, rather than
    // blocking Apply until it ends.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let (finish_check, check_finishes) = std::sync::mpsc::channel();
    let timed_out = runtime.block_on(refresh_feed_bounded(
        Duration::from_millis(25),
        move |_cancel| {
            let _ = check_finishes.recv_timeout(crate::test_timing::EVENTUALLY);
            Ok(UpdateState::Current {
                version: "0.2.15".into(),
            })
        },
    ));
    assert_eq!(
        timed_out.err().as_deref(),
        Some("release feed refresh timed out")
    );
    finish_check
        .send(())
        .expect("bounded feed refresh must not block on a slow feed");

    // ApplyRefreshed updates displayed target version & release notes URL seamlessly.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.update_ui.result = Some(UpdateState::Available {
        release: Box::new(cached.clone()),
    });
    app.update_ui.applying = true;
    drop(app.update_update_ui(Action::ApplyRefreshed {
        cached: Box::new(cached.clone()),
        refreshed: Ok(UpdateState::Available {
            release: Box::new(newer.clone()),
        }),
    }));
    assert_eq!(
        app.release_notes_for("0.2.15"),
        Some("https://example.invalid/release/0.2.15")
    );
    assert!(app.update_ui.applying);

    // AlreadyCurrent clears applying and reports up-to-date concisely.
    drop(app.update_update_ui(Action::ApplyRefreshed {
        cached: Box::new(cached),
        refreshed: Ok(UpdateState::Current {
            version: "0.2.15".into(),
        }),
    }));
    assert!(!app.update_ui.applying);
    assert!(matches!(
        app.update_ui.result,
        Some(UpdateState::Current { ref version }) if version == "0.2.15"
    ));
    assert!(
        app.status
            .as_ref()
            .is_some_and(|notice| notice.message.contains("already up to date"))
    );
}

#[test]
fn park_idle_confirmation_offers_one_click_action_and_distinguishes_live_blockers() {
    use crate::update::impact::{Disposition, SessionCause, SessionKind};

    let mut app = crate::app::tests::context_inspector_test_app(false);
    let mut terminal = session("Shell · project", Disposition::Continues);
    terminal.kind = SessionKind::Terminal;
    let mut idle_one = session("Old Codex · repo", Disposition::Blocked);
    idle_one.reason = SessionCause::idle_cannot_carry("stale provider state");
    let mut idle_two = session("Old Claude · repo", Disposition::Blocked);
    idle_two.reason = SessionCause::idle_cannot_carry("provider process exited");

    let mut confirmation = daemon_preview(vec![terminal.clone(), idle_one, idle_two]);
    confirmation.terminal_command = Some("cagents daemon upgrade --version 9.8.7".into());
    let (label, digest) =
        park_idle_offer(&confirmation).expect("park-idle action should be offered");
    assert_eq!(label, "Update anyway (park 2 idle chats)");
    assert!(
        terminal_handoff(&confirmation).is_none(),
        "parkable idle sessions must not send the user to an external terminal"
    );
    let summary = attention_summary(confirmation.preview.daemon.as_ref().unwrap()).unwrap();
    assert!(
        summary.contains("2 idle chats cannot be carried"),
        "{summary}"
    );

    let job = awaiting(&confirmation);
    let poll = review_ready(&mut app, job);
    drop(app.update(poll));

    let (messages, _) = crate::app::dialog_ui::tests::key_control(
        app.update_dialog().expect("the review is open"),
        confirm_id(),
        crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Enter),
    );
    assert_eq!(messages.len(), 1);
    assert!(matches!(
        &messages[0],
        Message::UpdateUi(Action::ConfirmParkIdle {
            nonce,
            items_digest,
        }) if nonce == &confirmation.nonce && items_digest == &digest
    ));

    // A stale digest is ignored; the matching digest submits the choice.
    drop(app.update_update_ui(Action::ConfirmParkIdle {
        nonce: confirmation.nonce.clone(),
        items_digest: "stale-digest".into(),
    }));
    assert!(app.update_ui.confirmation.is_some());
    assert!(app.update_ui.submitted_confirmation.is_none());

    drop(app.update(messages.into_iter().next().unwrap()));
    assert!(app.update_ui.confirmation.is_none());
    assert_eq!(
        app.update_ui.submitted_confirmation.as_deref(),
        Some(confirmation.nonce.as_str())
    );

    // Once a genuine live blocker is present, park-idle is NOT offered.
    let mut live_blocker = session("Running build", Disposition::Blocked);
    live_blocker.kind = SessionKind::Terminal;
    live_blocker.reason = SessionCause::TerminalCannotCarry;
    confirmation
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .push(live_blocker);
    assert!(park_idle_offer(&confirmation).is_none());
    assert!(terminal_handoff(&confirmation).is_some());
}

#[test]
fn census_and_lineage_dumps_render_as_concise_notices_with_on_demand_disclosure() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let raw_dump = "Update recovery is unverified: 0 of 0 original terminals were verified; \
            missing 0, unexpected 3, changed 0. The ready daemon's identity or inventory differs \
            from the pre-update census; 2 of 5 original native chats have exact issued lineage to \
            the serving owner (3 missing, 1 unexpected). Keep the checkpoint and saved panes. \
            Run `cagents --no-start daemon status` and `cagents --no-start terminal list` before \
            retrying the staged update; do not delete recovery state.";
    let job = UpdateJob {
        id: "census-dump-job".into(),
        version: "0.2.16".into(),
        phase: UpdatePhase::Failed,
        message: raw_dump.into(),
        log_path: PathBuf::from("/tmp/cagents-update-census.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    drop(app.update_update_ui(Action::Polled(None, Ok(Some(Box::new(job.clone()))))));
    let notice = app.status.take().expect("concise update notice recorded");
    assert_eq!(notice.severity, NoticeSeverity::Warning);
    assert!(notice.details.is_none(), "raw dump must not appear inline");
    assert!(
        notice.message.len() <= 160,
        "headline should be compact: {}",
        notice.message
    );
    assert!(
        notice.message.contains("Update to 0.2.16 needs attention"),
        "{}",
        notice.message
    );
    assert!(
        notice
            .message
            .contains("3 saved chats and terminals couldn't be verified"),
        "{}",
        notice.message
    );
    for jargon in [
        "original terminals",
        "exact issued lineage",
        "pre-update census",
        "Keep the checkpoint",
        "--no-start",
    ] {
        assert!(
            !notice.message.contains(jargon),
            "headline leaked internal jargon {jargon:?}: {}",
            notice.message
        );
    }

    // About page summary also stays concise and jargon-free.
    app.update_ui.result = Some(UpdateState::Current {
        version: "0.2.15".into(),
    });
    let about = app.summarize_updates(false);
    assert!(about.failed);
    assert!(
        !about.status.contains("exact issued lineage") && !about.status.contains("--no-start"),
        "About status leaked jargon: {}",
        about.status
    );

    // On-demand disclosure exposes toggle, copy, and log actions in notices.
    app.notices.record(notice);
    let entry_id = app.notices.recent().next().unwrap().id;
    let focus_ids = app.update_notice_focus_ids(entry_id, &job.id);
    assert_eq!(
        focus_ids,
        vec![
            notice::notice_toggle_details_id(entry_id),
            notice::notice_copy_details_id(entry_id),
            notice::notice_open_log_id(entry_id),
        ]
    );
    assert!(!app.update_ui.notice_records[&job.id].details_expanded);
    drop(app.update_update_ui(Action::ToggleNoticeDetails(job.id.clone())));
    assert!(app.update_ui.notice_records[&job.id].details_expanded);
    let report = app.update_ui.notice_records[&job.id].clipboard_report();
    assert!(report.contains("exact issued lineage"));
    assert!(report.contains("/tmp/cagents-update-census.log"));
    drop(app.update_update_ui(Action::CopyNoticeDetails(job.id.clone())));
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some("Copied update details")
    );

    // Verbose completion with unreconnected panes summarizes cleanly and
    // survives subsequent polls without self-deleting.
    let mut complete = job.clone();
    complete.phase = UpdatePhase::Complete;
    complete.message = format!(
        "Updated to cagents 0.2.16\n\n3 saved panes could not reconnect. {}",
        "diagnostic line ".repeat(24)
    );
    let (complete_notice, record) = notice::present_update_complete(&complete);
    assert_eq!(
        complete_notice.message,
        "Updated to 0.2.16 — 3 saved panes couldn't reconnect"
    );
    assert!(complete_notice.details.is_none());
    assert!(record.is_some());

    let mut installing = complete.clone();
    installing.phase = UpdatePhase::Installing;
    app.notices.entries.clear();
    app.update_ui.job = Some(installing);
    for _ in 0..2 {
        drop(app.update_update_ui(Action::Polled(
            Some(complete.id.clone()),
            Ok(Some(Box::new(complete.clone()))),
        )));
    }
    assert_eq!(
        app.notices.entries.len(),
        1,
        "subsequent polls of a completed job must not withdraw its verbose completion notice"
    );
    assert_eq!(
        app.notices.entries[0].notice.message,
        "Updated to 0.2.16 — 3 saved panes couldn't reconnect"
    );
    assert!(app.update_ui.notice_records.contains_key(&complete.id));

    // Census dumps with `missing 0` and trailing digits (e.g. version or
    // status code) must not fabricate a missing session count.
    let mut trailing_digits_job = job;
    trailing_digits_job.message = "Update recovery is unverified: 0 of 0 original terminals \
            were verified; missing 0, unexpected 2, changed 0. The ready daemon's identity or \
            inventory differs from the pre-update census for 0.2.16"
        .into();
    let presentation = notice::present_update_failure(&trailing_digits_job);
    assert!(
        !presentation
            .notice
            .message
            .contains("16 saved chats and terminals"),
        "trailing version digits must not be parsed as missing count: {}",
        presentation.notice.message
    );
    assert!(
        presentation
            .notice
            .message
            .contains("saved chats and terminals couldn't be verified"),
        "{}",
        presentation.notice.message
    );
}

fn stands(app: &mut Cagents, status: serde_json::Value) {
    let status = serde_json::from_value(status).unwrap();
    drop(app.update_update_ui(Action::Stands(Box::new(status))));
}

fn said(app: &Cagents) -> Vec<String> {
    app.notices
        .recent()
        .map(|entry| entry.notice.message.clone())
        .collect()
}

#[test]
fn the_service_offers_one_button_and_a_press_shows_at_once() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.window_geometry.width = 1600.0;
    stands(&mut app, serde_json::json!({"here": {"running": "0.2.20"}}));
    assert!(!app.has_update_control());
    assert!(app.update_summary().face.is_none());

    let offer = serde_json::json!({
        "here": {"running": "0.2.20"},
        "offer": {"version": "0.2.21"},
    });
    stands(&mut app, offer.clone());
    assert!(app.has_update_control());
    let ids = custom_widget_ids(&mut app.view());
    assert_eq!(
        ids.iter()
            .filter(|id| id.as_str() == WAITING_CONTROL_ID)
            .count(),
        1,
        "{ids:?}"
    );
    let about = app.update_summary().face.expect("About says it too");
    assert_eq!(about.stands, "0.2.21 is ready");
    assert_eq!(about.offer.as_deref(), Some("0.2.21"));

    drop(app.update_update_ui(Action::UpdateTo("0.2.21".into())));
    let about = app.update_summary().face.unwrap();
    assert_eq!(about.stands, "Updating to 0.2.21");
    assert_eq!(about.offer, None, "one press is enough");

    // It couldn't begin: the button is back, and says why it did nothing.
    let pressed = crate::update::face::Button::Updating {
        version: "0.2.21".into(),
    };
    drop(app.update_update_ui(Action::Answered {
        pressed,
        answer: Err("the disk is full".into()),
    }));
    let about = app.update_summary().face.unwrap();
    assert_eq!(about.offer.as_deref(), Some("0.2.21"));
    assert_eq!(said(&app), ["Couldn't update to 0.2.21"]);
    drop(app.update_update_ui(Action::UpdateTo("0.2.21".into())));
    assert!(said(&app).is_empty());
}

/// A release as this window's own check finds it.
fn found(version: &str) -> UpdateState {
    let digest = [0u8; 32];
    let asset = |name| serde_json::json!({"name": name, "size": 1, "sha256": digest});
    let release = serde_json::from_value(serde_json::json!({
        "version": version,
        "url": "https://example.invalid/release",
        "metadata": digest,
        "archive": asset("cagents.tar.zst"),
        "checksums": asset("SHA256SUMS"),
        "installer": asset("install.sh"),
    }))
    .unwrap();
    UpdateState::Available { release }
}

#[test]
fn a_window_leaves_the_offer_to_a_service_that_gets_versions_itself() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = true;
    app.update_ui.service_gets_versions = true;
    app.update_ui.result = Some(found("0.2.21"));
    assert!(app.has_update_control(), "an older service has none to say");
    assert!(app.checks_by_itself());

    // It is still fetching, or the version didn't work here.
    for here in [
        serde_json::json!({"running": "0.2.20", "preparing": "0.2.21"}),
        serde_json::json!({
            "running": "0.2.20",
            "went_back": {"version": "0.2.21", "reason": ""},
        }),
        serde_json::json!({"running": "0.2.20"}),
    ] {
        stands(&mut app, serde_json::json!({ "here": here }));
        assert!(!app.has_update_control(), "{here}");
        assert!(app.update_control().is_none(), "{here}");
        let about = app.summarize_updates(false).face.expect("About says it");
        assert_eq!((about.offer, about.check), (None, None), "{here}");
    }
    assert!(!app.checks_by_itself());
    assert!(!app.about_check_due());

    // What still offers the found one gets it from the service.
    drop(app.update_update_ui(Action::Apply));
    assert!(!app.update_ui.applying);
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Updating to 0.2.21");
}

#[test]
fn a_person_looks_for_a_version_where_nothing_else_does() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = false;
    app.update_ui.service_gets_versions = true;
    let status = serde_json::json!({"here": {"running": "0.2.21", "back": "0.2.20"}});
    stands(&mut app, status);
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Not checked yet");
    assert_eq!(about.check, Some("Check for updates"));
    assert_eq!(about.back.as_deref(), Some("0.2.20"));

    drop(app.update_update_ui(Action::Checked(Ok(found("0.2.22")))));
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "cagents 0.2.22 is available");
    assert_eq!(about.offer.as_deref(), Some("0.2.22"));
    assert_eq!(about.check, None);
    assert!(about.notes.is_some());

    drop(app.update_update_ui(Action::UpdateTo("0.2.22".into())));
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Updating to 0.2.22");
    assert_eq!((about.offer, about.check), (None, None));

    let status = serde_json::json!({"here": {"running": "0.2.22", "back": "0.2.21"}});
    stands(&mut app, status);
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Up to date");
    assert_eq!(
        (about.offer, about.check),
        (None, Some("Check for updates"))
    );
}

#[test]
fn about_goes_back_to_the_version_before() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let status = serde_json::json!({"here": {"running": "0.2.21", "back": "0.2.20"}});
    stands(&mut app, status);
    assert!(
        !app.has_update_control(),
        "the header only offers what is new"
    );
    let about = app.update_summary().face.unwrap();
    assert_eq!(about.stands, "Up to date");
    assert_eq!(about.back.as_deref(), Some("0.2.20"));

    drop(app.update_update_ui(Action::GoBack("0.2.20".into())));
    let about = app.update_summary().face.unwrap();
    assert_eq!(about.stands, "Going back to 0.2.20");
    assert_eq!(about.back, None, "one press is enough");

    let pressed = crate::update::face::Button::GoingBack {
        version: "0.2.20".into(),
    };
    drop(app.update_update_ui(Action::Answered {
        pressed,
        answer: Ok(Some(crate::update::direct::Answer::Failed(
            "the disk is full".into(),
        ))),
    }));
    assert_eq!(said(&app), ["Couldn't go back to 0.2.20"]);
    let about = app.update_summary().face.unwrap();
    assert_eq!(about.back.as_deref(), Some("0.2.20"));
}

#[test]
fn an_update_is_told_once_and_again_when_every_computer_has_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let linked = |updated: Option<&str>, state: &str| {
        serde_json::json!({
            "here": {"running": "0.2.21", "updated": updated},
            "computers": [{"name": "laptop", "state": state}],
        })
    };
    stands(&mut app, linked(Some("0.2.20"), "asleep"));
    assert_eq!(said(&app), ["Updated to 0.2.21 (1 of 2 computers)"]);
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(
        entry.notice.details.as_deref(),
        Some("laptop updates when it's back")
    );
    stands(&mut app, linked(None, "asleep"));
    assert_eq!(said(&app), ["Updated to 0.2.21 (1 of 2 computers)"]);
    assert_eq!(app.notices.recent().next().unwrap().repeats, 1);
    stands(&mut app, linked(None, "updated"));
    assert_eq!(said(&app), ["Both computers run 0.2.21"]);

    app.notices.clear();
    stands(&mut app, linked(None, "asleep"));
    stands(&mut app, linked(None, "updated"));
    assert!(said(&app).is_empty(), "it is no news any more");
}

#[test]
fn linked_computer_progress_updates_the_single_notice_in_place() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let three = |updated: Option<&str>, workstation: &str, laptop: &str| {
        serde_json::json!({
            "here": {"running": "0.2.21", "updated": updated},
            "computers": [
                {"name": "workstation", "state": workstation},
                {"name": "laptop", "state": laptop},
            ],
        })
    };

    stands(&mut app, three(Some("0.2.20"), "updating", "asleep"));
    assert_eq!(said(&app), ["Updated to 0.2.21 (1 of 3 computers)"]);
    assert_eq!(app.notices.entries.len(), 1);
    let entry = app.notices.recent().next().unwrap();
    assert_eq!(
        entry.notice.details.as_deref(),
        Some("laptop updates when it's back")
    );
    assert_eq!(entry.repeats, 1);

    let about = app.update_summary().face.expect("About face present");
    assert_eq!(
        about.linked_computers,
        ["workstation — updating…", "laptop — updates when it's back",]
    );

    // Identical follow-up status does not spam or bump repeats.
    stands(&mut app, three(None, "updating", "asleep"));
    assert_eq!(said(&app), ["Updated to 0.2.21 (1 of 3 computers)"]);
    assert_eq!(app.notices.entries.len(), 1);
    assert_eq!(app.notices.recent().next().unwrap().repeats, 1);

    // Second computer finishes: single notice updates in place to 2 of 3.
    stands(&mut app, three(None, "updated", "asleep"));
    assert_eq!(said(&app), ["Updated to 0.2.21 (2 of 3 computers)"]);
    assert_eq!(app.notices.entries.len(), 1);
    assert_eq!(
        app.notices
            .recent()
            .next()
            .unwrap()
            .notice
            .details
            .as_deref(),
        Some("laptop updates when it's back")
    );

    // Third computer finishes: single notice updates in place to All 3,
    // clearing exception details and stopping further updates.
    stands(&mut app, three(None, "updated", "updated"));
    assert_eq!(said(&app), ["All 3 computers run 0.2.21"]);
    assert_eq!(app.notices.entries.len(), 1);
    assert_eq!(app.notices.recent().next().unwrap().notice.details, None);

    // Once all computers finished, later changes do not re-open the notice.
    app.notices.clear();
    stands(&mut app, three(None, "updated", "asleep"));
    stands(&mut app, three(None, "updated", "updated"));
    assert!(said(&app).is_empty());
}

#[test]
fn dismissing_or_superseding_updated_notice_stops_linked_progress_reopens() {
    let three = |running: &str, updated: Option<&str>, workstation: &str, laptop: &str| {
        serde_json::json!({
            "here": {"running": running, "updated": updated},
            "computers": [
                {"name": "workstation", "state": workstation},
                {"name": "laptop", "state": laptop},
            ],
        })
    };

    // Dismissing or hiding the updated notice stops later progress updates
    // from popping it back open.
    let ways: [fn(u64) -> Message; 4] = [
        Message::DismissNotice,
        |_| Message::DismissAllNotices,
        |_| Message::DismissStatus,
        |id| {
            Message::NoticeRow(crate::app::notice_row::Action::PutAway(
                crate::app::notice_row::Source::Logged(id),
            ))
        },
    ];
    for put_away in ways {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        stands(
            &mut app,
            three("0.2.21", Some("0.2.20"), "updating", "asleep"),
        );
        let id = app.notices.recent().next().unwrap().id;
        drop(app.update(put_away(id)));
        stands(&mut app, three("0.2.21", None, "updated", "asleep"));
        stands(&mut app, three("0.2.21", None, "updated", "updated"));
        assert!(
            app.notices.answers().next().is_none(),
            "dismissed or hidden updated notice must not re-open"
        );
    }

    // If this computer moves to a different version seen elsewhere while
    // waiting on linked computers, do not falsely announce the new version.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    stands(
        &mut app,
        three("0.2.21", Some("0.2.20"), "updating", "asleep"),
    );
    app.notices.clear();
    stands(&mut app, three("0.2.22", None, "updated", "updated"));
    assert!(said(&app).is_empty());
    // Nor does returning to 0.2.21 without `updated` re-open it.
    stands(&mut app, three("0.2.21", None, "updated", "updated"));
    assert!(said(&app).is_empty());

    // Apart-only computers do not leave `said_updated` waiting.
    let mut app = crate::app::tests::context_inspector_test_app(false);
    stands(
        &mut app,
        serde_json::json!({
            "here": {"running": "0.2.21", "updated": "0.2.20"},
            "computers": [{"name": "server", "state": "apart"}],
        }),
    );
    assert_eq!(said(&app), ["Updated to 0.2.21"]);
    app.notices.clear();
    stands(&mut app, three("0.2.21", None, "updated", "updated"));
    assert!(
        said(&app).is_empty(),
        "apart-only update must not leave said_updated waiting"
    );
}

#[test]
fn a_version_that_did_not_work_is_told_until_somebody_has_seen_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let back = serde_json::json!({
        "here": {
            "running": "0.2.20",
            "went_back": {"version": "0.2.21", "reason": "It didn't start"},
        },
    });
    stands(&mut app, back.clone());
    let words = "Your chats and terminals are still running on cagents 0.2.20. cagents 0.2.21 didn't work here: It didn't start.";
    assert_eq!(said(&app), [words]);
    stands(&mut app, back);
    assert_eq!(said(&app), [words]);
    // Another window's person has closed it.
    stands(&mut app, serde_json::json!({"here": {"running": "0.2.20"}}));
    assert!(said(&app).is_empty());
}

#[test]
fn concurrent_window_press_does_not_show_failure_when_switch_is_underway_or_done() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let pressed = crate::update::face::Button::Updating {
        version: "0.2.21".into(),
    };
    // Service already moved to updating when this window's press hit the switch.
    stands(
        &mut app,
        serde_json::json!({"here": {"running": "0.2.20", "updating": "0.2.21"}}),
    );
    drop(app.update_update_ui(Action::Answered {
        pressed: pressed.clone(),
        answer: Err("connection closed".into()),
    }));
    assert!(said(&app).is_empty());

    // Or the service already arrived at the target version (or a newer one).
    stands(&mut app, serde_json::json!({"here": {"running": "0.2.22"}}));
    drop(app.update_update_ui(Action::Answered {
        pressed: pressed.clone(),
        answer: Err("The background service is stopping".into()),
    }));
    assert!(said(&app).is_empty());

    // An explicit refusal from the service is still shown.
    drop(app.update_update_ui(Action::Answered {
        pressed,
        answer: Ok(Some(crate::update::direct::Answer::Failed(
            "cagents 0.2.21 was taken back".into(),
        ))),
    }));
    assert_eq!(said(&app), ["Couldn't update to 0.2.21"]);
}

#[test]
fn going_back_by_choice_shows_quiet_notice_without_whats_new_action() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    stands(
        &mut app,
        serde_json::json!({"here": {"running": "0.2.20", "updated": "0.2.21"}}),
    );
    assert_eq!(said(&app), ["0.2.20 is back"]);
    let back_entry = app.notices.recent().next().unwrap();
    assert_eq!(
        back_entry.notice.key,
        Some(NoticeKey::WentBackByChoice("0.2.20".into()))
    );
    assert!(
        app.logged_actions(back_entry).is_empty(),
        "going back by choice must not offer What's new"
    );

    // Moving forward to a newer version still offers What's new.
    stands(
        &mut app,
        serde_json::json!({"here": {"running": "0.2.21", "updated": "0.2.20"}}),
    );
    let forward_entry = app.notices.recent().next().unwrap();
    assert_eq!(forward_entry.notice.message, "Updated to 0.2.21");
    assert_eq!(
        forward_entry.notice.key,
        Some(NoticeKey::Updated("0.2.21".into()))
    );
    let actions = app.logged_actions(forward_entry);
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].label, "What's new");
}

#[test]
fn header_update_chip_is_short_and_calm_while_switching() {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};

    let inspect_chip = |app: &Cagents| -> (String, Option<String>, bool) {
        let mut control = app.face_control().expect("header chip shown");
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(control.as_widget());
        let layout_node = control.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 60.0)),
        );
        let nodes = control.as_widget().a11y_nodes(
            Layout::new(&layout_node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let button = crate::app::chat_ui::test_support::a11y_nodes(&nodes)
            .map(iced_accessibility::A11yNode::node)
            .find(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .expect("chip exposes a button");
        (
            button.label().unwrap_or_default().to_owned(),
            button.description().map(str::to_owned),
            !button.is_disabled(),
        )
    };

    let mut app = crate::app::tests::context_inspector_test_app(true);
    stands(
        &mut app,
        serde_json::json!({
            "here": {"running": "0.2.20"},
            "offer": {"version": "0.2.21"},
        }),
    );
    assert_eq!(
        inspect_chip(&app),
        (
            "Update".into(),
            Some("Update to 0.2.21 — chats and terminals carry on".into()),
            true,
        )
    );

    drop(app.update_update_ui(Action::UpdateTo("0.2.21".into())));
    assert_eq!(
        inspect_chip(&app),
        (
            "Updating…".into(),
            Some("Updating to 0.2.21 — chats and terminals carry on".into()),
            false,
        )
    );

    stands(
        &mut app,
        serde_json::json!({"here": {"running": "0.2.21", "updating": "0.2.20"}}),
    );
    assert_eq!(
        inspect_chip(&app),
        (
            "Going back…".into(),
            Some("Going back to 0.2.20 — chats and terminals carry on".into()),
            false,
        )
    );
}

#[test]
fn about_face_surfaces_skipped_and_offline_trouble_truthfully() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.settings.check_for_updates = true;
    app.update_ui.service_gets_versions = true;

    // Skipped version after went_back notice is dismissed stays truthful and troubled.
    stands(
        &mut app,
        serde_json::json!({
            "here": {
                "running": "0.2.20",
                "skipped": {"version": "0.2.21", "reason": "It didn't start"},
            },
        }),
    );
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(
        about.stands,
        "Skipped 0.2.21 — It didn't start. Waiting for a newer version."
    );
    assert!(about.trouble);
    assert_eq!(about.check, None);

    // Routine offline-since-start renders in calm tone (not destructive) with an enabled
    // "Check again" button, including in development/fixture builds.
    stands(
        &mut app,
        serde_json::json!({
            "here": {
                "running": "0.2.20",
                "offline": true,
            },
        }),
    );
    for development in [false, true] {
        let about = app.summarize_updates(development).face.unwrap();
        assert_eq!(about.stands, crate::update::face::OFFLINE_SINCE_START);
        assert!(
            !about.trouble,
            "routine offline must not use destructive tone"
        );
        assert_eq!(about.check, Some("Check again"));
        assert!(about.can_check);
    }

    // Clicking "Check again" guards against double-clicks and immediately shows checking state.
    drop(app.update_update_ui(Action::CheckNow));
    assert!(app.face_check_in_flight());
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Checking for updates…");
    assert!(!about.trouble);
    assert_eq!(about.check, None);

    // A second press while in flight is a no-op and does not trigger a window check.
    drop(app.update_update_ui(Action::CheckNow));
    assert!(!app.update_ui.checking);

    // Completing the request clears the in-flight guard.
    drop(app.update_update_ui(Action::ServiceCheckAsked(Ok(()))));
    assert!(!app.face_check_in_flight());

    // Service-reported checking state shows "Checking for updates…" with no button.
    stands(
        &mut app,
        serde_json::json!({
            "here": {
                "running": "0.2.20",
                "checking": true,
            },
        }),
    );
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "Checking for updates…");
    assert!(!about.trouble);
    assert_eq!(about.check, None);
    drop(app.update_update_ui(Action::CheckNow));
    assert!(!app.update_ui.checking);

    // Hard trouble renders in destructive tone and offers an enabled "Check again".
    stands(
        &mut app,
        serde_json::json!({
            "here": {
                "running": "0.2.20",
                "trouble": "It needs more space",
            },
        }),
    );
    let about = app.summarize_updates(false).face.unwrap();
    assert_eq!(about.stands, "It needs more space");
    assert!(about.trouble);
    assert_eq!(about.check, Some("Check again"));
    assert!(about.can_check);

    // While updating, CheckNow is a no-op.
    stands(
        &mut app,
        serde_json::json!({
            "here": {
                "running": "0.2.20",
                "updating": "0.2.21",
            },
        }),
    );
    drop(app.update_update_ui(Action::CheckNow));
    assert!(!app.update_ui.checking);
}
