use super::*;
fn app_and_session() -> (Cagents, CardId, TerminalSession) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    let CardKind::Terminal(session) = &app.durable.cards[0].kind else {
        unreachable!()
    };
    let session = session.clone();
    app.lifecycle.register(
        card,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        Instant::now(),
    );
    (app, card, session)
}
#[test]
fn pending_start_failure_does_not_promise_a_fresh_terminal() {
    let (mut app, card, _) = app_and_session();
    let mut pane =
        crate::workspace_model::views::Pane::from_card(app.card_state(card).unwrap(), None)
            .unwrap();
    pane.pending_terminal_start = true;
    let mut view = crate::workspace_model::views::View::empty(crate::model::ChannelId::new());
    view.panes.push(pane);
    app.workspace_model.views = vec![view];
    app.fail_runtime(card, "completion save refused".into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.consequence, "Try again to reconnect or restart it.");
    assert!(!details.copy_text().contains("new terminal"));
}

#[test]
fn creation_failure_copies_its_classification_and_next_step_without_backend_text() {
    let (mut app, card, session) = app_and_session();
    let _ = app.workspace.resize_viewport(1200.0);
    assert_eq!(
        app.workspace.visibility(card),
        Some(VisibilityClass::Visible)
    );
    app.fail_terminal_creation(
        card,
        "The workspace refused launch with token backend-secret",
        true,
    );
    let report = app.terminal_details(card).unwrap().copy_text();
    assert!(report.contains("Code: start_failed"));
    assert!(report.contains(&format!("Terminal: {}", session.id)));
    assert!(report.contains("Fix the problem above, then choose Try again."));
    assert!(!report.contains("backend-secret"));
    assert!(!app.terminal_creation_without_transcript(card));
    drop(app.terminal_transcript_probes());
    assert!(app.terminal_failure.probes.contains_key(&card));

    app.fail_terminal_creation(
        card,
        "terminal worker failed to start: pin terminal launch directory /repo: No such file or directory (os error 2)",
        true,
    );
    let details = app.terminal_details(card).unwrap();
    let report = details.copy_text();
    assert!(report.contains("Code: terminal_directory_missing"));
    assert!(report.contains("Restore the folder and choose Try again"));
    assert!(!report.contains("pin terminal launch directory"));
    assert!(details.exit.is_none());
    assert!(app.terminal_creation_without_transcript(card));
    drop(app.terminal_transcript_probes());
    assert!(!app.terminal_failure.probes.contains_key(&card));
}

#[test]
fn diagnostics_copy_uses_known_fields_and_never_raw_errors_or_launch_secrets() {
    let (_, _, mut session) = app_and_session();
    session.launch.arguments = vec!["--api-key=argument-secret".into()];
    session
        .launch
        .environment
        .insert("TOKEN".into(), "environment-secret".into());
    session.resume_hint = Some("resume-secret".into());
    session.transcript_path = Some("/arbitrary/transcript-secret".into());
    session.launch.working_directory = PathBuf::from(format!(
        "/workspace/\u{202e}{}\u{200b}\n\u{1b}",
        "x".repeat(1000)
    ));
    session.continuity = TerminalContinuity::Failed {
        typed_error: RuntimeError {
            code: "unknown-code-secret".into(),
            message: "backend-secret\nAuthorization: Bearer token".into(),
        },
        retryable: false,
    };
    let details = Details::capture(&session, None);
    let copied = details.copy_text();
    assert_eq!(details.code, "terminal_unavailable");
    assert!(details.cwd.chars().count() <= 240);
    assert!(!details.cwd.chars().any(char::is_control));
    assert!(!details.cwd.contains('\u{202e}'));
    for secret in [
        "argument-secret",
        "environment-secret",
        "resume-secret",
        "transcript-secret",
        "unknown-code-secret",
        "backend-secret",
        "Bearer",
    ] {
        assert!(!copied.contains(secret), "copied {secret}");
    }
    assert!(
        !copied.contains("Ended at"),
        "there is no recorded launch/failure timestamp"
    );
}
#[test]
fn failure_capture_preserves_typed_code_before_generic_residency_is_written() {
    let (mut app, card, _) = app_and_session();
    app.set_residency(
        card,
        Residency::Failed {
            typed_error: RuntimeError {
                code: "start_failed".into(),
                message: "secret raw error".into(),
            },
            retryable: true,
        },
    );
    app.fail_runtime(card, "different secret".into());
    let Some(CardRuntime::Failed(Failure::Terminal(details))) = app.cards.get(&card) else {
        panic!("typed terminal failure missing")
    };
    assert_eq!(details.code, "start_failed");
    assert!(!details.copy_text().contains("secret"));
}
#[test]
fn first_hydrating_failure_uses_the_assigned_typed_code() {
    let (mut app, card, _) = app_and_session();
    app.fail_runtime(card, "first backend secret".into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "runtime_hydration_failed");
    assert_eq!(details.message, "The terminal could not be restored.");
    assert!(!details.copy_text().contains("secret"));
    assert!(details.exit.is_none());
}
#[test]
fn a_terminal_the_daemon_lost_does_not_promise_reconnecting() {
    let (mut app, card, _) = app_and_session();
    // The saved proof from before the restart is what made this misleading.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "terminal_not_hosted");
    assert_eq!(details.message, "This terminal is no longer running.");
    assert_eq!(details.consequence, RETRY_SHELL);
}
#[test]
fn a_lost_terminal_names_what_retry_will_actually_do() {
    let (_, _, session) = app_and_session();
    let live = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let lost = |launch: LaunchRecipe| TerminalSession {
        continuity: live.clone(),
        launch,
        ..session.clone()
    };
    let cwd = session.launch.working_directory.clone();
    let agent = |arguments: &[&str]| {
        let mut launch = LaunchRecipe::shell(cwd.clone()).unwrap();
        launch.program = "claude".into();
        launch.arguments = arguments.iter().map(|&argument| argument.into()).collect();
        launch
    };
    for (launch, expected) in [
        (
            agent(&["--resume", "12345678-1234-4234-8234-123456789abc"]),
            RETRY_RESUME,
        ),
        (agent(&[]), retry_picker("Claude Code").as_str()),
        (
            LaunchRecipe::shell(cwd.clone()).unwrap(),
            "Try again starts a new shell in this pane.",
        ),
        (
            LaunchRecipe {
                program: "fixture-build".into(),
                ..LaunchRecipe::shell(cwd.clone()).unwrap()
            },
            RETRY_FRESH,
        ),
    ] {
        assert_eq!(replacement_consequence(&lost(launch)), expected);
    }
}
#[test]
fn a_terminal_its_own_daemon_retired_does_not_promise_a_replacement() {
    let (mut app, card, _) = app_and_session();
    let proof = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("same"),
    };
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let mut other = proof.clone();
    other.host_incarnation = crate::model::HostIncarnation::new("later");
    assert_eq!(
        missing_terminal_message(session, &other, &[]),
        TERMINAL_DAEMON_RESTARTED
    );
    other.boot_id = crate::model::BootId::new("later-boot");
    assert_eq!(
        missing_terminal_message(session, &other, &[]),
        TERMINAL_NOT_HOSTED
    );
    let message = missing_terminal_message(session, &proof, &[]);
    assert_eq!(message, TERMINAL_RETIRED);
    app.fail_runtime(card, message.into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "terminal_retired");
    assert_eq!(details.message, "This terminal is no longer running.");
    assert_eq!(details.consequence, RETRY_BLOCKED_RETIRED);
}
#[test]
fn a_terminal_with_no_live_proof_promises_the_launch_it_will_get() {
    let (mut app, card, session) = app_and_session();
    let mut launch = session.launch.clone();
    launch.program = "claude".into();
    launch.arguments.clear();
    // The recovery plan would open a picker, but with no live proof Retry
    // takes the fresh launch and never reaches that plan.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: launch.clone(),
        last_exit: None,
    };
    session.launch = launch;
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "terminal_not_hosted");
    assert_eq!(details.consequence, RETRY_FRESH);
}
#[test]
fn each_missing_terminal_says_what_applies_to_it() {
    let (_, _, restarted) = app_and_session();
    for (message, code, consequence) in [
        (TERMINAL_MOVED, "terminal_moved", RECONNECT),
        (
            TERMINAL_DAEMON_RESTARTED,
            "terminal_daemon_restarted",
            &after_check_consequence(&restarted),
        ),
        (
            TERMINAL_SUPERSEDED,
            "terminal_superseded",
            &blocked_consequence(&restarted),
        ),
    ] {
        let (mut app, card, _) = app_and_session();
        app.fail_runtime(card, message.into());
        let details = app.terminal_details(card).unwrap();
        assert_eq!(details.code, code);
        assert_eq!(details.consequence, consequence);
        // The shared notice log names the pane, then says what it says.
        let pane = app.notice_pane_name(card).unwrap();
        assert_eq!(
            app.missing_terminal_notice(card),
            Some(format!("{pane}: {}", details.message))
        );
    }
}
#[test]
fn an_unlisted_identity_opens_its_own_transcript_and_a_listed_one_needs_its_receipt() {
    let (_, _, session) = app_and_session();
    let listed = |launch: LaunchRecipe| {
        let mut descriptor =
            crate::terminal::ipc::TerminalDescriptor::relaunchable(session.id, launch, None);
        descriptor.session.id = session.id;
        descriptor
    };
    assert!(matches!(listed_transcript(&session, Vec::new()), Ok(None)));
    let other = crate::terminal::ipc::TerminalDescriptor::relaunchable(
        TerminalId::new(),
        session.launch.clone(),
        None,
    );
    assert!(matches!(listed_transcript(&session, vec![other]), Ok(None)));
    // Listed with no receipt, or under another command: never by path alone.
    let mut changed = session.launch.clone();
    changed.program = "fixture-other".into();
    for descriptor in [listed(session.launch.clone()), listed(changed)] {
        assert!(matches!(
            listed_transcript(&session, vec![descriptor]),
            Err(transcript_location::Unavailable::MetadataMissing)
        ));
    }
}
#[test]
fn a_repeated_retry_does_not_show_the_last_refusal_as_its_progress() {
    let (_, _, session) = app_and_session();
    let mut details = Details::capture(&session, None);
    details.consequence = RETRY_REFUSED.into();
    assert_eq!(details.attempt_caption(), "Trying again.");
    details.consequence = RETRY_RESUME.into();
    assert_eq!(details.attempt_caption(), RETRY_RESUME);
}
#[test]
fn terminal_creation_and_retry_notices_keep_user_requests_during_an_outage() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    for requested in [false, true] {
        let (mut app, card, _) = app_and_session();
        app.fail_terminal_creation(card, DAEMON_OUTAGE_ERROR, requested);
        let notice = app.status.take().unwrap();
        assert_eq!(notice.key, Some(NoticeKey::TerminalStart(card)));
        assert_eq!(notice.details.as_deref(), Some(DAEMON_OUTAGE_ERROR));
        assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
    }

    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let terminal = session.id;
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err(DAEMON_OUTAGE_ERROR.into()),
    }));
    let notice = app.status.take().unwrap();
    assert!(notice.message.contains("Nothing was started."));
    assert_eq!(notice.details.as_deref(), Some(DAEMON_OUTAGE_ERROR));
    assert!(!notice.replaced_by(&DAEMON_OUTAGE));
}

#[test]
fn a_refused_retry_keeps_what_the_pane_knew_and_says_this_press_did_nothing() {
    for (message, code) in [
        (TERMINAL_NOT_HOSTED, "terminal_not_hosted"),
        (TERMINAL_DAEMON_RESTARTED, "terminal_daemon_restarted"),
        (TERMINAL_RETIRED, "terminal_retired"),
        (TERMINAL_SUPERSEDED, "terminal_superseded"),
    ] {
        let (mut app, card, _) = app_and_session();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("old-host"),
            boot_id: crate::model::BootId::new("old-boot"),
            host_incarnation: crate::model::HostIncarnation::new("old"),
        };
        let terminal = session.id;
        app.fail_runtime(card, message.into());
        let before = app.terminal_details(card).unwrap();
        assert_eq!(before.code, code);
        drop(app.retry_card(card));
        let attempt = &app.terminal_failure.attempts[&card];
        let operation = attempt.operation;
        assert_eq!(
            attempt.details.attempt_title() == "Checking terminal…",
            matches!(code, "terminal_retired" | "terminal_superseded"),
            "{code} shows no launch it can rule out"
        );
        drop(app.update_terminal_failure(Action::RetryFinished {
            card,
            operation,
            terminal,
            result: Err("terminal fixture still has a live process (42); preserving it".into()),
        }));
        let after = app.terminal_details(card).unwrap();
        assert_eq!(after.code, code);
        assert_eq!(after.message, before.message);
        // Every missing terminal says the same thing about this press.
        assert_eq!(after.consequence, before.consequence);
        let said = after.retry_refusal.as_deref().unwrap();
        assert!(said.starts_with("Nothing was started."), "{said}");
        assert!(after.copy_text().contains(said));
        let notice = app.status.as_ref().unwrap();
        let pane = app.notice_pane_name(card).unwrap();
        assert_eq!(
            notice.message,
            format!("{pane}: Nothing was started. {}", before.message)
        );
        assert_eq!(
            notice.details.as_deref(),
            Some("terminal fixture still has a live process (42); preserving it"),
        );
        assert_eq!(notice.key, Some(NoticeKey::TerminalStart(card)));
        // Pressing again doesn't present the refusal as progress.
        assert_eq!(after.attempt_caption(), "Trying again.");
        assert_eq!(after.attempt_title(), "Checking terminal…");
    }
}
#[test]
fn a_retry_that_starts_after_a_refusal_clears_the_refusal_notice() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    // A live proof keeps the identity across presses, as after a restart.
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let terminal = session.id;
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err("terminal fixture still has a live process (42); preserving it".into()),
    }));
    let refused = app.status.clone().unwrap();
    assert_eq!(refused.key, Some(NoticeKey::TerminalStart(card)));
    app.notices.record(refused);

    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    let session = match &app.card_state(card).unwrap().kind {
        CardKind::Terminal(session) => session.clone(),
        _ => unreachable!(),
    };
    let directory = tempfile::tempdir().unwrap();
    let handle = super::super::tests::unconnected_surface(directory.path(), terminal);
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Ok(Box::new(StartedTerminal {
            handle,
            session,
            spawned: true,
            save_failure: None,
        })),
    }));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    let key = NoticeKey::TerminalStart(card);
    assert!(
        !app.status
            .as_ref()
            .is_some_and(|notice| notice.key.as_ref() == Some(&key))
    );
    assert!(!app.notices.has(key));
}
#[test]
fn a_pane_refused_while_its_daemon_restores_says_so_and_when_retry_helps() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, TERMINALS_RESTORING.into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "terminals_restoring");
    assert_eq!(
        details.message,
        "Terminals are still being restored after Cagents restarted."
    );
    // Without a live proof Retry starts a new terminal; it has nothing
    // to reconnect. This one is a plain shell.
    assert_eq!(details.consequence, RETRY_AFTER_RESTORING_SHELL);
    // Until then a press can't say what it will start.
    assert_eq!(details.attempt_title(), "Checking terminal…");
    assert_eq!(
        details.attempt_caption(),
        "Checking whether restoring has finished."
    );
    let pane = app.notice_pane_name(card).unwrap();
    assert_eq!(
        app.missing_terminal_notice(card).as_deref(),
        Some(format!("{pane}: {}", details.message).as_str())
    );
    let mut live = session.clone();
    live.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    assert_eq!(restoring_consequence(&live), RETRY_AFTER_RESTORING);
    let mut command = session.clone();
    command.launch.arguments = vec!["-c".into(), "make".into()];
    assert_eq!(restoring_consequence(&command), RETRY_AFTER_RESTORING_FRESH);
    let mut agent = session;
    agent.launch.program = "/usr/bin/codex".into();
    agent.launch.arguments = vec![
        "resume".into(),
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
    ];
    assert_eq!(restoring_consequence(&agent), RETRY_AFTER_RESTORING_RESUME);
}
#[test]
fn a_retry_refused_because_terminals_are_still_restoring_says_so() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let terminal = session.id;
    // Whatever the pane said before, and pressed again while restoring.
    for prior in [
        TERMINAL_NOT_HOSTED,
        TERMINALS_RESTORING,
        TERMINALS_RESTORING,
    ] {
        if prior == TERMINAL_NOT_HOSTED {
            app.fail_runtime(card, prior.into());
        }
        drop(app.retry_card(card));
        let operation = app.terminal_failure.attempts[&card].operation;
        drop(app.update_terminal_failure(Action::RetryFinished {
            card,
            operation,
            terminal,
            result: Err(TERMINALS_RESTORING.into()),
        }));
        let details = app.terminal_details(card).unwrap();
        assert_eq!(details.code, "terminals_restoring", "after {prior}");
        assert_eq!(details.consequence, RETRY_AFTER_RESTORING);
        assert_eq!(
            details.retry_refusal.as_deref(),
            Some(RETRY_REFUSED_RESTORING)
        );
        assert!(!details.copy_text().contains("new terminal"));
        let pane = app.notice_pane_name(card).unwrap();
        assert_eq!(
            app.status.as_ref().unwrap().message,
            format!("{pane}: Nothing was started. {}", details.message)
        );
    }
}
/// The folder a terminal ran in can be gone by the time it is started again,
/// which neither a reconnect nor another press alone gets past.
#[test]
fn a_retry_refused_because_the_folder_is_gone_says_so() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let terminal = session.id;
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err("terminal worker failed to start: pin terminal launch directory /repo: No such file or directory (os error 2)".into()),
    }));
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, "terminal_directory_missing");
    assert_eq!(details.message, "This terminal's folder is missing.");
    assert_eq!(details.consequence, RESTORE_FOLDER);
    assert_eq!(
        details.retry_refusal,
        Some(format!("Nothing was started. {RESTORE_FOLDER}"))
    );
    let pane = app.notice_pane_name(card).unwrap();
    assert_eq!(
        app.status.as_ref().unwrap().message,
        format!("{pane}: Nothing was started. This terminal's folder is missing.")
    );
}
/// Once restoring has finished, a press can be refused for another reason.
/// The pane then says that, not that terminals are still being restored.
#[test]
fn a_refusal_after_restoring_finished_replaces_the_restoring_explanation() {
    let sentence = "sleep (PID 42) is still running, so nothing was started.";
    for (refusal, readable) in [
        (sentence, Some(sentence)),
        ("daemon ownership changed during recovery", None),
    ] {
        let (mut app, card, _) = app_and_session();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("old-host"),
            boot_id: crate::model::BootId::new("old-boot"),
            host_incarnation: crate::model::HostIncarnation::new("old"),
        };
        let terminal = session.id;
        app.fail_runtime(card, TERMINALS_RESTORING.into());
        drop(app.retry_card(card));
        let operation = app.terminal_failure.attempts[&card].operation;
        drop(app.update_terminal_failure(Action::RetryFinished {
            card,
            operation,
            terminal,
            result: Err(refusal.into()),
        }));
        let details = app.terminal_details(card).unwrap();
        assert_ne!(details.code, "terminals_restoring", "after {refusal}");
        assert!(
            !details.copy_text().contains("still being restored")
                && !details.copy_text().contains("restoring"),
            "after {refusal}: {}",
            details.copy_text()
        );
        assert_eq!(details.retry_refusal.as_deref(), readable);
    }
}
#[test]
fn a_refusal_recovery_wrote_for_the_reader_is_what_the_pane_shows() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let terminal = session.id;
    app.fail_runtime(card, TERMINAL_DAEMON_RESTARTED.into());
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    let sentence = "sleep (PID 42) is still running, so nothing was started.";
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err(sentence.into()),
    }));
    let after = app.terminal_details(card).unwrap();
    assert_eq!(after.code, "terminal_daemon_restarted");
    assert_eq!(after.retry_refusal.as_deref(), Some(sentence));
}
#[test]
fn a_pane_that_retry_cant_help_does_not_make_it_the_main_action() {
    for (message, blocked) in [
        (TERMINAL_RETIRED, true),
        (TERMINAL_SUPERSEDED, true),
        (TERMINAL_NOT_HOSTED, false),
        (TERMINAL_DAEMON_RESTARTED, false),
    ] {
        let (mut app, card, _) = app_and_session();
        app.fail_runtime(card, message.into());
        assert_eq!(app.terminal_retry_is_blocked(card), blocked, "{message}");
    }
}
#[test]
fn a_pane_that_says_to_open_a_new_terminal_offers_one() {
    let refused = || {
        let (mut app, card, _) = app_and_session();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.launch.program = "claude".into();
        session.launch.arguments = vec![
            "--resume".into(),
            "a1b2c3d4-1111-4111-8111-123456789abc".into(),
            "--unknown-option".into(),
        ];
        session.resume_hint =
            Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
        (app, card)
    };
    let shell = || {
        let (app, card, _) = app_and_session();
        (app, card)
    };
    let command = || {
        let (mut app, card) = shell();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.launch.arguments = vec!["-c".into(), "make".into()];
        (app, card)
    };
    // Made one at a time: four windows are more than a test's stack holds.
    type Window<'a> = &'a dyn Fn() -> (Cagents, CardId);
    let cases: [(Window<'_>, &str, &str, bool); 4] = [
        (&shell, TERMINAL_RETIRED, RETRY_BLOCKED_RETIRED, true),
        (&refused, TERMINAL_SUPERSEDED, RETRY_BLOCKED_REFUSED, true),
        (&shell, TERMINAL_SUPERSEDED, RETRY_BLOCKED_SHELL, false),
        (&command, TERMINAL_SUPERSEDED, RETRY_BLOCKED_FRESH, false),
    ];
    for (window, message, consequence, offered) in cases {
        let (mut app, card) = window();
        app.fail_runtime(card, message.into());
        assert_eq!(app.terminal_details(card).unwrap().consequence, consequence);
        assert_eq!(
            rendered_button(&app, card, "Open new terminal"),
            offered.then_some((true, None)),
            "{consequence}"
        );
        // What stands in Retry's way can still go away.
        assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));
    }
}
#[test]
fn a_picker_is_named_wherever_retry_opens_one() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.program = "claude".into();
    session.launch.arguments = vec![
        "--resume".into(),
        "a1b2c3d4-1111-4111-8111-123456789abc".into(),
    ];
    session.resume_hint =
        Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
    for (message, launches) in [
        (TERMINAL_DAEMON_RESTARTED, true),
        (TERMINAL_SUPERSEDED, false),
    ] {
        app.fail_runtime(card, message.into());
        let details = app.terminal_details(card).unwrap();
        assert!(details.consequence.contains("opens Claude"), "{details:?}");
        assert_eq!(details.expects_no_launch(), !launches);
    }
}
#[test]
fn a_conversation_a_live_terminal_holds_reads_as_held_without_a_proof() {
    let (_, _, mut session) = app_and_session();
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    session.launch.program = "claude".into();
    session.launch.arguments = vec!["--resume".into(), id.into()];
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let daemon = crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("host"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("current"),
    };
    assert_eq!(
        missing_terminal_message(&session, &daemon, &[]),
        TERMINAL_NOT_HOSTED
    );
    let mut live = session.clone();
    live.id = crate::model::TerminalId::new();
    live.continuity = TerminalContinuity::Live {
        host_session_id: daemon.host_session_id.clone(),
        boot_id: daemon.boot_id.clone(),
        host_incarnation: daemon.host_incarnation.clone(),
    };
    let mut descriptor =
        crate::terminal::ipc::TerminalDescriptor::relaunchable(live.id, live.launch.clone(), None);
    descriptor.session = live;
    assert_eq!(
        missing_terminal_message(&session, &daemon, &[descriptor]),
        TERMINAL_SUPERSEDED
    );
}
#[test]
fn with_no_daemon_answering_a_terminal_still_reaches_its_own_saved_output() {
    let (_, _, session) = app_and_session();
    let directory = tempfile::tempdir().unwrap();
    let unanswered = directory.path().join("no-daemon.sock");
    assert!(!matches!(
        fresh_transcript(
            crate::device::DeviceEndpoint::LOCAL,
            &session,
            Some(&unanswered)
        ),
        Err(transcript_location::Unavailable::MetadataMissing)
    ));
}
#[test]
fn a_pane_whose_device_is_away_has_no_transcript_location() {
    let (_, _, session) = app_and_session();
    let away = crate::device::DeviceUnavailable(super::super::device_keys::away());
    assert!(matches!(
        fresh_location(Err(away), &session, None),
        Err(transcript_location::Unavailable::MetadataMissing)
    ));
}
/// The card of a pane whose device is away has no button for the transcript,
/// so it says why.
#[test]
fn a_card_says_that_its_transcripts_device_cant_be_reached() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, "It ended".into());
    let says = |app: &Cagents| {
        rendered_nodes(app, card)
            .iter()
            .any(|(_, label, ..)| label == "Can't reach the device to find the transcript.")
    };
    let operation = probing(&mut app, card, &session);
    assert!(!says(&app), "nothing is known while it is still asked");
    let found = |result| Action::Probed {
        card,
        operation,
        result,
    };
    drop(app.update_terminal_failure(found(Err(
        transcript_location::Unavailable::DeviceUnreachable,
    ))));
    assert!(says(&app));
    assert!(rendered_button(&app, card, "Open transcript folder").is_none());
    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Err(transcript_location::Unavailable::MetadataMissing),
    }));
    assert!(!says(&app), "it answered that there is none");
}
/// A device that didn't answer in time is named on the card, beside a button
/// that looks as it does when it works.
#[test]
fn a_card_says_that_its_transcripts_device_took_too_long() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, "It ended".into());
    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Err(transcript_location::Unavailable::DeviceSilent),
    }));
    assert!(
        rendered_nodes(&app, card)
            .iter()
            .any(|(_, label, ..)| label == "The device took too long to look for the transcript.")
    );
    assert!(rendered_button(&app, card, TRY_UNANSWERED).is_some());
}
/// What is known of a device stands while it is asked again, so no button of
/// the card or of an ended terminal's footer moves beneath the pointer.
#[test]
fn asking_a_device_again_moves_nothing() {
    for why in [
        transcript_location::Unavailable::DeviceUnreachable,
        transcript_location::Unavailable::DeviceSilent,
    ] {
        let (mut app, card, session) = app_and_session();
        app.fail_runtime(card, "It ended".into());
        let _ = app.workspace.resize_viewport(1200.0);
        let operation = probing(&mut app, card, &session);
        drop(app.update_terminal_failure(Action::Probed {
            card,
            operation,
            result: Err(why),
        }));
        let shown = |app: &Cagents| {
            let props = footer_props(app, card, &session);
            (
                buttons_laid_out(app, card, 900.0),
                footer_laid_out(card, &props, 420.0),
            )
        };
        let before = shown(&app);
        app.terminal_failure.probes.get_mut(&card).unwrap().retry_at = Instant::now();
        drop(app.terminal_transcript_probes());
        let probe = &app.terminal_failure.probes[&card];
        assert!(probe.pending && probe.operation != operation, "asked again");
        assert_eq!(shown(&app), before, "{why:?}");
    }
}
/// A narrow ended terminal's footer goes on beneath itself: how it ended reads
/// in full, and no button, the main one above all, is squeezed or cut.
#[test]
fn a_narrow_ended_footer_keeps_its_words_and_buttons_whole() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, "It ended".into());
    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Ok(()),
    }));
    let mut props = footer_props(&app, card, &session);
    let main = {
        let actions = props.actions.as_mut().expect("the footer's own actions");
        actions.relaunch = super::super::terminal_end_ui::TerminalRelaunch::NewTerminal;
        actions.relaunch.label()
    };
    let headline = props.report.headline.clone();
    let (_, wide) = footer_laid_out(card, &props, 1200.0);
    for label in [
        main,
        "Copy details",
        "Open transcript folder",
        headline.as_str(),
    ] {
        assert!(
            wide.iter().any(|(name, _)| name == label),
            "{label}: {wide:?}"
        );
    }
    let sizes = |nodes: &[(String, iced_accessibility::accesskit::Rect)]| {
        nodes
            .iter()
            .map(|(label, at)| (label.clone(), at.width().round(), at.height().round()))
            .collect::<Vec<_>>()
    };
    for width in [330.0, 420.0] {
        let (height, narrow) = footer_laid_out(card, &props, width);
        for (label, at) in &narrow {
            assert!(
                at.x0 >= 0.0
                    && at.x1 <= f64::from(width)
                    && at.y0 >= 0.0
                    && at.y1 <= f64::from(height),
                "{label} at {at:?} in {width}x{height}"
            );
        }
        assert_eq!(sizes(&narrow), sizes(&wide), "{width}");
    }
}
/// In a narrow pane the card's buttons go on beneath each other: none is
/// squeezed or runs out of the card.
#[test]
fn a_narrow_card_keeps_every_button_whole() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, "It ended".into());
    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Ok(()),
    }));
    let sizes = |width| {
        buttons_laid_out(&app, card, width)
            .into_iter()
            .map(|(label, bounds)| {
                assert!(
                    bounds.x0 >= 0.0 && bounds.x1 <= f64::from(width),
                    "{label} at {bounds:?} in {width}"
                );
                (label, bounds.width().round(), bounds.height().round())
            })
            .collect::<Vec<_>>()
    };
    let wide = sizes(900.0);
    for label in ["Copy details", "Open transcript folder", "Close"] {
        assert!(
            wide.iter().any(|(name, ..)| name.starts_with(label)),
            "{wide:?}"
        );
    }
    assert_eq!(sizes(220.0), wide);
}
#[test]
fn what_a_retry_will_do_follows_the_recovery_plan_after_its_check() {
    let (_, _, mut session) = app_and_session();
    session.launch = LaunchRecipe::shell(session.launch.working_directory.clone()).unwrap();
    assert!(after_check_consequence(&session).contains("starts a new shell"));
    assert_eq!(new_terminal_consequence(&session), RETRY_SHELL);
}
#[test]
fn retry_names_the_picker_it_opens_for_a_conversation_it_cannot_confirm() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.program = "claude".into();
    session.launch.arguments = vec![
        "--resume".into(),
        "a1b2c3d4-1111-4111-8111-123456789abc".into(),
    ];
    let exact = crate::model::agent_recovery::resume_recipe(&session.launch).unwrap();
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    // Recognition-only evidence: the agent is still Claude, but which
    // conversation it was last in is withheld.
    session.resume_hint =
        Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
    let picker = crate::model::agent_recovery::picker_recipe(&session.launch).unwrap();
    assert!(matches!(
        super::super::terminal_start_mode(session),
        Ok(super::super::TerminalStartMode::Spawn(recipe)) if recipe == picker
    ));
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        retry_picker("Claude Code")
    );

    // With the exact conversation saved, Retry resumes it as before.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.resume_hint = None;
    assert!(matches!(
        super::super::terminal_start_mode(session),
        Ok(super::super::TerminalStartMode::Spawn(recipe)) if recipe == exact
    ));
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        RETRY_RESUME
    );
}
/// Every button the pane renders, as assistive technology reads it: its
/// label, whether it is enabled, and its description.
fn rendered_buttons(app: &Cagents, card: CardId) -> Vec<(String, bool, Option<String>)> {
    rendered_nodes(app, card)
        .into_iter()
        .filter(|(role, ..)| *role == iced_accessibility::accesskit::Role::Button)
        .map(|(_, label, enabled, description)| (label, enabled, description))
        .collect()
}
/// Every labelled node the pane renders, as assistive technology reads
/// it: its role, label, whether it is enabled, and its description.
fn rendered_nodes(
    app: &Cagents,
    card: CardId,
) -> Vec<(
    iced_accessibility::accesskit::Role,
    String,
    bool,
    Option<String>,
)> {
    nodes_laid_out(app, card, 900.0, |node| {
        Some((
            node.role(),
            node.label()?.to_owned(),
            !node.is_disabled(),
            node.description().map(str::to_owned),
        ))
    })
}
/// Every button of the pane at this width, with where it stands.
fn buttons_laid_out(
    app: &Cagents,
    card: CardId,
    width: f32,
) -> Vec<(String, iced_accessibility::accesskit::Rect)> {
    nodes_laid_out(app, card, width, |node| {
        (node.role() == iced_accessibility::accesskit::Role::Button)
            .then(|| Some((node.label()?.to_owned(), node.bounds()?)))
            .flatten()
    })
}
fn nodes_laid_out<T>(
    app: &Cagents,
    card: CardId,
    width: f32,
    read: impl Fn(&iced_accessibility::accesskit::Node) -> Option<T>,
) -> Vec<T> {
    laid_out(app.card_view(card, true, false), width, read).1
}
fn footer_props(
    app: &Cagents,
    card: CardId,
    session: &TerminalSession,
) -> super::super::terminal_end_ui::EndedTerminalFooterProps {
    app.ended_terminal_footer_props(card, session, false)
}
/// How high an ended terminal's footer is at this width, and everything in it
/// that has a name, with where it stands.
fn footer_laid_out(
    card: CardId,
    props: &super::super::terminal_end_ui::EndedTerminalFooterProps,
    width: f32,
) -> (f32, Vec<(String, iced_accessibility::accesskit::Rect)>) {
    laid_out(
        super::super::terminal_end_ui::ended_terminal_footer_view(card, props),
        width,
        |node| Some((node.label()?.to_owned(), node.bounds()?)),
    )
}
/// The height of `element` at this width, and what `read` finds in it.
fn laid_out<T>(
    mut element: Element<'_, Message>,
    width: f32,
    read: impl Fn(&iced_accessibility::accesskit::Node) -> Option<T>,
) -> (f32, Vec<T>) {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(width, 900.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let found = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|entry| read(entry.node()))
        .collect();
    (node.size().height, found)
}
/// The (enabled, description) of the failure pane's button whose name
/// starts with `name`, as assistive technology reads it.
fn rendered_button(app: &Cagents, card: CardId, name: &str) -> Option<(bool, Option<String>)> {
    let retries: Vec<_> = rendered_buttons(app, card)
        .into_iter()
        .filter(|(label, ..)| label.starts_with(name))
        .map(|(_, enabled, description)| (enabled, description))
        .collect();
    assert!(retries.len() <= 1, "one {name} button");
    retries.into_iter().next()
}
/// A Restart the device refused leaves an ended terminal that failed.
/// Its failure view offers Close, the next attempt and the diagnostics,
/// so the ended footer under it doesn't offer them again; it still says
/// how the process ended.
#[test]
fn a_refused_restart_of_an_ended_terminal_draws_each_control_once() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(3),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    app.fail_runtime(card, "The device refused the Try again".into());
    let buttons: Vec<_> = rendered_buttons(&app, card)
        .into_iter()
        .map(|(label, ..)| label)
        .collect();
    for label in ["Copy details", "Close"] {
        assert_eq!(
            buttons
                .iter()
                .filter(|button| button.starts_with(label))
                .count(),
            1,
            "{label} in {buttons:?}"
        );
    }
    assert!(
        !buttons.iter().any(|button| button == "Restart"),
        "{buttons:?}"
    );
    let labels: Vec<_> = rendered_nodes(&app, card)
        .into_iter()
        .map(|(_, label, ..)| label)
        .collect();
    assert!(
        labels
            .iter()
            .any(|label| label.contains("exited with code 3")),
        "the footer still says how the process ended: {labels:?}"
    );
}
#[test]
fn retry_is_disabled_when_recovery_refuses_to_replay_the_observed_launch() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.program = "claude".into();
    session.launch.arguments = vec![
        "--resume".into(),
        "a1b2c3d4-1111-4111-8111-123456789abc".into(),
        "--unknown-option".into(),
    ];
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    // Recognised as Claude without its current conversation, and the
    // saved launch names one beside an option the picker won't replay.
    session.resume_hint =
        Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
    assert!(super::super::terminal_start_mode(session).is_err());
    assert!(super::super::fresh_terminal_relaunch(session).is_err());
    let saved = session.clone();
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.consequence, RETRY_UNAVAILABLE);
    assert!(details.expects_no_launch());
    assert!(app.terminal_retry_unavailable(card));
    assert_eq!(
        rendered_button(&app, card, "Try again"),
        Some((false, Some(RETRY_UNAVAILABLE.to_owned())))
    );
    assert_eq!(
        rendered_button(&app, card, "Open new terminal"),
        Some((true, None))
    );

    // A Retry message that arrives anyway starts nothing and leaves the
    // pane as it was.
    drop(app.retry_card(card));
    assert!(!app.terminal_retry_pending(card));
    assert!(!app.terminal_start_in_flight(card));
    assert!(matches!(
        &app.card_state(card).unwrap().kind,
        CardKind::Terminal(session) if *session == saved
    ));
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        RETRY_UNAVAILABLE
    );

    // Once observation confirmed the agent is still in the conversation
    // its command names, Retry runs that command again.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.resume_hint =
        Some(serde_json::json!({"version": 3, "recipe": session.launch}).to_string());
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(app.terminal_details(card).unwrap().consequence, RETRY_FRESH);
    assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));

    // A launch that names no conversation has nothing stale to reopen,
    // so Retry reruns it from the beginning, and says so.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.arguments = vec!["--unknown-option".into()];
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    session.resume_hint =
        Some(serde_json::json!({"version": 2, "recipe": session.launch}).to_string());
    assert!(matches!(
        super::super::terminal_start_mode(session),
        Ok(super::super::TerminalStartMode::Spawn(recipe)) if recipe == session.launch
    ));
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(app.terminal_details(card).unwrap().consequence, RETRY_FRESH);
    assert!(!app.terminal_retry_unavailable(card));
    assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));
    assert_eq!(rendered_button(&app, card, "Open new terminal"), None);

    // Nor without an observed launch, as before.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.resume_hint = None;
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(app.terminal_details(card).unwrap().consequence, RETRY_FRESH);
    assert!(!app.terminal_retry_unavailable(card));
    assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));
    assert_eq!(rendered_button(&app, card, "Open new terminal"), None);
}
#[test]
fn open_new_terminal_starts_a_shell_in_the_failed_panes_directory() {
    let (mut app, card, session) = app_and_session();
    let before: Vec<CardId> = app.durable.cards.iter().map(|state| state.id).collect();
    drop(app.update_terminal_failure(Action::NewTerminal(card)));
    let added: Vec<_> = app
        .durable
        .cards
        .iter()
        .filter(|state| !before.contains(&state.id))
        .collect();
    let [added] = added.as_slice() else {
        panic!("exactly one new card, got {}", added.len())
    };
    let CardKind::Terminal(shell) = &added.kind else {
        unreachable!()
    };
    assert_eq!(
        shell.launch.working_directory,
        session.launch.working_directory
    );
    assert!(Action::NewTerminal(card).is_user_action());
}
#[test]
fn a_refused_retry_does_not_suggest_reconnecting() {
    let (mut app, card, _) = app_and_session();
    let live = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = live;
    let terminal = session.id;
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err("cannot serialize terminal recovery".into()),
    }));
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        RETRY_REFUSED
    );
}
#[test]
fn new_failure_on_same_identity_captures_current_typed_state() {
    let (mut app, card, session) = app_and_session();
    app.set_residency(
        card,
        Residency::Failed {
            typed_error: RuntimeError {
                code: "start_failed".into(),
                message: "old secret".into(),
            },
            retryable: true,
        },
    );
    app.fail_runtime(card, "old secret".into());
    assert_eq!(app.terminal_details(card).unwrap().code, "start_failed");
    app.set_residency(
        card,
        Residency::Failed {
            typed_error: RuntimeError {
                code: "runtime_hydration_failed".into(),
                message: "new secret".into(),
            },
            retryable: true,
        },
    );
    app.fail_runtime(card, "new secret".into());
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.terminal, session.id);
    assert_eq!(details.code, "runtime_hydration_failed");
    assert!(!details.copy_text().contains("secret"));
}
#[test]
fn failed_relaunch_reports_new_failure_without_previous_identity_exit() {
    let (mut app, card, mut previous) = app_and_session();
    previous.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(17),
            signal: None,
            occurred_at_unix_ms: 42,
        },
    };
    let ended = Details::capture(&previous, None);
    assert_eq!(ended.code, "process_ended");
    assert!(ended.copy_text().contains("Exit status: 17"));
    assert!(ended.copy_text().contains("Unix milliseconds): 42"));

    let relaunched = fresh_terminal_relaunch(&previous).unwrap();
    assert_ne!(relaunched.id, previous.id);
    app.set_residency(
        card,
        Residency::Failed {
            typed_error: RuntimeError {
                code: "start_failed".into(),
                message: "new failure secret".into(),
            },
            retryable: true,
        },
    );
    let state = app.card_state_mut(card).unwrap();
    state.kind = CardKind::Terminal(relaunched.clone());
    app.fail_runtime(card, "backend secret".into());
    let Some(CardRuntime::Failed(Failure::Terminal(details))) = app.cards.get(&card) else {
        panic!("terminal failure missing")
    };
    assert_eq!(details.terminal, relaunched.id);
    assert_eq!(details.code, "start_failed");
    assert!(details.exit.is_none());
    let copied = details.copy_text();
    assert!(!copied.contains("Exit status"));
    assert!(!copied.contains("Ended at"));
    assert!(!copied.contains("secret"));
}
#[test]
fn known_codex_callback_failure_preserves_recovery_without_raw_backend_text() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.program = "codex".into();
    session.launch.arguments = vec!["login".into()];
    app.fail_runtime(
        card,
        "Address already in use; backend-secret=private".into(),
    );
    let Some(CardRuntime::Failed(failure @ Failure::Terminal(details))) = app.cards.get(&card)
    else {
        panic!("terminal failure missing")
    };
    assert!(account::login::callback_failed(failure));
    assert_eq!(details.code, "login_callback_busy");
    assert!(!details.copy_text().contains("backend-secret"));
}
#[test]
fn exit_copy_keeps_real_status_time_and_redacts_unknown_signal_text() {
    let (_, _, mut session) = app_and_session();
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(17),
            signal: Some("signal secret".into()),
            occurred_at_unix_ms: 42,
        },
    };
    let text = Details::capture(&session, None).copy_text();
    assert!(text.contains("Exit status: 17"));
    assert!(text.contains("Unix milliseconds): 42"));
    assert!(text.contains("Signal: Unspecified signal"));
    assert!(!text.contains("signal secret"));
    let TerminalContinuity::Exited { last_exit } = &mut session.continuity else {
        unreachable!()
    };
    last_exit.signal = Some("Terminated".into());
    assert!(
        Details::capture(&session, None)
            .copy_text()
            .contains("Signal: Terminated")
    );
}
#[test]
fn retry_launching_rejects_repeat_and_failure_settles_actual_start_once() {
    let (mut app, card, _) = app_and_session();
    drop(app.retry_card(card));
    let attempt = app.terminal_failure.attempts[&card].clone();
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let terminal = session.id;
    assert!(app.terminal_start_in_flight(card));
    assert!(app.terminal_retry_view(card).is_some());
    drop(app.retry_card(card));
    assert_eq!(
        app.terminal_failure.attempts[&card].operation,
        attempt.operation
    );
    let action = Action::RetryFinished {
        card,
        operation: attempt.operation,
        terminal,
        result: Err("secret failed start".into()),
    };
    drop(app.update_terminal_failure(action.clone()));
    assert!(!app.terminal_start_in_flight(card));
    assert!(!app.terminal_failure.attempts.contains_key(&card));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Failed(Failure::Terminal(_)))
    ));
    app.begin_terminal_start(card);
    drop(app.update_terminal_failure(action));
    assert!(
        app.terminal_start_in_flight(card),
        "duplicate delivery cannot settle a new start"
    );
    drop(app.finish_terminal_start(card));
}
/// Retry that refuses has to say why where it was pressed, but a raw start
/// error stays out of the pane.
#[test]
fn a_refused_retry_says_why_on_the_pane_and_a_raw_error_does_not() {
    for (error, shown) in [
        ("Process 42 is running, so nothing was started.", true),
        ("secret failed start", false),
    ] {
        let (mut app, card, _) = app_and_session();
        // The window's own start, as after an update, says the same.
        app.fail_runtime(card, error.into());
        let copied = app.terminal_details(card).unwrap().copy_text();
        assert_eq!(copied.contains(error), shown, "{copied}");
        drop(app.retry_card(card));
        let attempt = app.terminal_failure.attempts[&card].clone();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            unreachable!()
        };
        let terminal = session.id;
        drop(app.update_terminal_failure(Action::RetryFinished {
            card,
            operation: attempt.operation,
            terminal,
            result: Err(error.into()),
        }));
        let copied = app.terminal_details(card).unwrap().copy_text();
        assert_eq!(copied.contains(error), shown, "{copied}");
        assert_eq!(
            app.terminal_details(card).unwrap().retry_refusal.is_some(),
            shown
        );
    }
}
#[test]
fn stale_retry_operation_with_same_identity_cannot_replace_newer_loading_surface() {
    let (mut app, card, session) = app_and_session();
    app.begin_terminal_start(card);
    app.begin_terminal_start(card);
    let stale = uuid::Uuid::new_v4();
    let current = uuid::Uuid::new_v4();
    app.terminal_failure.outstanding.insert(stale, card);
    app.terminal_failure.outstanding.insert(current, card);
    app.terminal_failure.attempts.insert(
        card,
        Attempt {
            operation: current,
            details: Details::capture(&session, None),
        },
    );
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation: stale,
        terminal: session.id,
        result: Err("old failure".into()),
    }));
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert_eq!(app.terminal_failure.attempts[&card].operation, current);
    assert!(app.terminal_start_in_flight(card));
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation: current,
        terminal: session.id,
        result: Err("new failure".into()),
    }));
    assert!(!app.terminal_start_in_flight(card));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Failed(Failure::Terminal(_)))
    ));
}
#[test]
fn native_owner_retry_consequence_matches_open_conversation_admission() {
    let (mut app, card, _) = app_and_session();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.program = "codex".into();
    let socket = PathBuf::from("/private-daemon-root")
        .join(format!("cagents-codex-{}", session.id))
        .join("control.sock");
    session.launch.arguments = vec!["--remote".into(), format!("unix://{}", socket.display())];
    session.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
        socket,
        allocator: HostSessionProof {
            host_session_id: "allocator".into(),
            boot_id: "boot".into(),
            host_incarnation: "host".into(),
        },
    });
    transition_terminal_to_relaunchable(
        session,
        crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 42,
        },
    );
    app.set_residency(card, Residency::Hot);
    app.cards.insert(card, CardRuntime::Completed);
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        "Open the existing chat in the chat view."
    );
    let Failure::Terminal(failed) =
        app.terminal_failure_payload(card, TERMINAL_NOT_HOSTED.to_string())
    else {
        unreachable!()
    };
    assert_eq!(
        failed.consequence, "Open the existing chat in the chat view.",
        "Try again switches to the chat, whatever the daemon no longer lists"
    );
    drop(app.retry_card(card));
    assert!(app.chat_start_pending(card));
    assert!(!app.terminal_start_in_flight(card));
}
#[test]
fn terminal_diagnostic_actions_reject_another_incident_or_launch() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let operation = uuid::Uuid::new_v4();
    app.terminal_failure.probes.insert(
        card,
        Probe {
            activation: None,
            operation,
            session,
            saved_context: None,
            available: true,
            unreachable: false,
            unanswered: false,
            pending: false,
            retry_at: Instant::now(),
            failures: 0,
        },
    );
    let copy = app.diagnostic_intent(card).unwrap();
    let reveal = app.transcript_intent(card).unwrap();
    // Another failure with the same classification still owns a new incident.
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(app.diagnostic_intent(card).unwrap().code, copy.code);
    assert_eq!(
        app.update_terminal_failure(Action::Copy(Box::new(copy)))
            .units(),
        0
    );
    assert_eq!(
        app.update_terminal_failure(Action::Reveal(Box::new(reveal)))
            .units(),
        0
    );
    assert_eq!(app.terminal_failure.probes[&card].operation, operation);

    let reveal = app.transcript_intent(card).unwrap();
    assert_eq!(
        app.update_terminal_failure(Action::Reveal(Box::new(reveal)))
            .units(),
        1
    );
    let current = app.terminal_failure.probes[&card].operation;
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    assert!(!app.probe_current(card, current));
}

#[test]
fn old_reveal_reply_cannot_release_a_new_activation() {
    let (mut app, card, session) = app_and_session();
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let old = uuid::Uuid::new_v4();
    app.terminal_failure.probes.insert(
        card,
        Probe {
            activation: None,
            operation: old,
            session,
            saved_context: None,
            available: true,
            unreachable: false,
            unanswered: false,
            pending: false,
            retry_at: Instant::now(),
            failures: 0,
        },
    );
    let intent = app.transcript_intent(card).unwrap();
    drop(app.update_terminal_failure(Action::Reveal(Box::new(intent))));
    let current = app.terminal_failure.probes[&card].operation;
    assert_ne!(old, current);
    assert!(app.terminal_failure.probes[&card].pending);
    drop(app.update_terminal_failure(Action::Revealed {
        card,
        operation: old,
        result: Err(transcript_location::Unavailable::Changed),
    }));
    assert!(app.terminal_failure.probes[&card].pending);
    assert!(app.terminal_failure.probes[&card].available);
}
#[test]
fn transcript_probe_is_fenced_by_operation_and_exact_current_launch() {
    let (mut app, card, session) = app_and_session();
    let operation = uuid::Uuid::new_v4();
    app.terminal_failure.probes.insert(
        card,
        Probe {
            activation: None,
            operation,
            session,
            saved_context: None,
            available: false,
            unreachable: false,
            unanswered: false,
            pending: true,
            retry_at: Instant::now(),
            failures: 0,
        },
    );
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation: uuid::Uuid::new_v4(),
        result: Ok(()),
    }));
    assert!(!app.terminal_failure.probes[&card].available);
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch.arguments.push("new launch".into());
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Ok(()),
    }));
    assert!(!app.terminal_failure.probes[&card].available);
}
thread_local! {
    /// Deadlines of the probe retry timers armed on this test thread.
    pub(super) static ARMED: std::cell::RefCell<Vec<Instant>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}
fn armed() -> Vec<Instant> {
    ARMED.with(|armed| std::mem::take(&mut *armed.borrow_mut()))
}
fn probing(app: &mut Cagents, card: CardId, session: &TerminalSession) -> uuid::Uuid {
    let operation = uuid::Uuid::new_v4();
    let failures = app
        .terminal_failure
        .probes
        .get(&card)
        .map_or(0, |probe| probe.failures);
    app.terminal_failure.probes.insert(
        card,
        Probe {
            activation: None,
            operation,
            session: session.clone(),
            saved_context: None,
            available: false,
            unreachable: false,
            unanswered: false,
            pending: true,
            retry_at: Instant::now(),
            failures,
        },
    );
    operation
}
#[test]
fn a_background_probe_settles_during_a_queued_close() {
    let (mut app, card, session) = app_and_session();
    let operation = probing(&mut app, card, &session);
    app.queue_card_close(card, false);
    assert!(app.pane_close_owned(card));
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Ok(()),
    }));
    let probe = &app.terminal_failure.probes[&card];
    assert!(probe.available && !probe.pending);
}

/// The update tail retries an unavailable probe, but nothing else may run
/// that tail by then, so the reply arms its own retry at the probe's
/// retry time. A found transcript arms nothing and resets the backoff.
#[test]
fn an_unavailable_probe_arms_its_retry_and_an_available_one_does_not() {
    let (mut app, card, session) = app_and_session();
    armed();
    let operation = probing(&mut app, card, &session);
    let before = Instant::now();
    assert_eq!(
        app.update_terminal_failure(Action::Probed {
            card,
            operation,
            result: Err(transcript_location::Unavailable::MetadataMissing),
        })
        .units(),
        1
    );
    let probe = &app.terminal_failure.probes[&card];
    assert_eq!(armed(), vec![probe.retry_at]);
    assert!(probe.retry_at >= before + PROBE_RETRY_BASE);
    assert!(!probe.pending && !probe.available);

    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Ok(()),
    }));
    assert!(armed().is_empty());
    assert_eq!(app.terminal_failure.probes[&card].failures, 0);
}
/// Delivering the timer reprobes a visible ended terminal whose retry time
/// has come, carrying its failure count forward. A probe's answer and its
/// retry project only the probe stage; the projection oracle checks that
/// against the full projection, unsettled, so the retry's own stage must
/// start the probe.
#[test]
fn a_due_retry_probes_again() {
    use super::super::terminal_output_tests::projections;
    let (mut app, card, session) = app_and_session();
    app.cards.insert(card, CardRuntime::Completed);
    let _ = app.workspace.resize_viewport(1200.0);
    assert_eq!(
        app.workspace.visibility(card),
        Some(VisibilityClass::Visible)
    );
    let operation = probing(&mut app, card, &session);
    // Project the arrangement, then judge each update as it stands.
    drop(app.project_workspace(false));
    super::super::projection_oracle::disable_settling();
    let projected = projections();
    drop(app.update(Message::TerminalFailure(Action::Probed {
        card,
        operation,
        result: Err(transcript_location::Unavailable::MetadataMissing),
    })));
    assert!(!app.terminal_failure.probes[&card].pending);
    // The retry time is due by the next update, as when its timer fires.
    app.terminal_failure.probes.get_mut(&card).unwrap().retry_at = Instant::now();
    drop(app.update(Message::TerminalFailure(Action::ProbeRetryDue)));
    let probe = &app.terminal_failure.probes[&card];
    assert_ne!(probe.operation, operation, "a new probe started");
    assert!(probe.pending);
    assert_eq!(probe.failures, 1);
    assert_eq!(projections(), projected, "neither projected everything");
}
/// Retries back off and stop arming timers, so an idle app with a lost
/// transcript goes quiet. A remote transcript is never armed for.
#[test]
fn retries_back_off_then_wait_for_other_updates_and_never_arm_remotely() {
    let (_, _, session) = app_and_session();
    let now = Instant::now();
    let mut probe = Probe {
        activation: None,
        operation: uuid::Uuid::new_v4(),
        session,
        saved_context: None,
        available: false,
        unreachable: false,
        unanswered: false,
        pending: true,
        retry_at: now,
        failures: 0,
    };
    let delays = (0..8)
        .map(|_| probe.unavailable(now).map(|at| at - now))
        .collect::<Vec<_>>();
    let secs = |s| Some(Duration::from_secs(s));
    assert_eq!(
        delays,
        [
            secs(10),
            secs(20),
            secs(40),
            secs(80),
            secs(160),
            None,
            None,
            None
        ]
    );
    assert_eq!(probe.retry_at - now, PROBE_RETRY_MAX);
}
#[test]
fn a_device_transcript_is_found_where_its_saved_path_names_it() {
    let (_, _, mut session) = app_and_session();
    let folder = PathBuf::from("/device/data/cagents/transcripts");
    let name = format!("{}.log", session.id);
    session.transcript_path = Some(folder.join(&name));
    assert_eq!(
        device_transcript(&session),
        Ok((folder.clone(), name.clone()))
    );
    session.transcript_path = Some(folder.join("other.log"));
    assert_eq!(
        device_transcript(&session),
        Err(transcript_location::Unavailable::UnsafeStorage)
    );
    session.transcript_path = Some(PathBuf::from(&name));
    assert_eq!(
        device_transcript(&session),
        Err(transcript_location::Unavailable::UnsafeStorage)
    );
    session.transcript_path = None;
    assert_eq!(
        device_transcript(&session),
        Err(transcript_location::Unavailable::NothingSaved)
    );

    let entry = |name: &str, directory, symlink| crate::device_service::Entry {
        name: name.into(),
        directory,
        symlink,
    };
    let listing = |entries| {
        Ok(crate::device_service::Reply::Directory {
            path: folder.clone(),
            entries,
        })
    };
    assert!(lists_transcript(
        listing(vec![
            entry("a.log", false, false),
            entry(&name, false, false)
        ]),
        &name
    ));
    assert!(!lists_transcript(
        listing(vec![entry("a.log", false, false)]),
        &name
    ));
    assert!(!lists_transcript(
        listing(vec![entry(&name, false, true)]),
        &name
    ));
    assert!(!lists_transcript(
        listing(vec![entry(&name, true, false)]),
        &name
    ));
    assert!(!lists_transcript(
        Err(crate::control::ControlError::ConnectionClosed),
        &name
    ));
}

/// A device that takes the request and never answers, as over a link that
/// hangs, is given up on once the check's time is up, and may be tried again.
#[test]
fn a_transcript_check_gives_up_on_a_device_that_never_answers() {
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
            ServerResponse, read_frame, write_frame,
        },
    };
    let (mut app, card, mut session) = app_and_session();
    session.transcript_path =
        Some(PathBuf::from("/device/data/cagents/transcripts").join(format!("{}.log", session.id)));
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let device = std::thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("silent-device"),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new("fixture-incarnation"),
        };
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        let asked: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        // Holds the connection without a word until the check hangs up.
        let _ = read_frame::<ClientEnvelope>(&mut peer);
        asked.request
    });

    let started = Instant::now();
    let result = device_transcript_folder(
        crate::device::DeviceEndpoint::LOCAL,
        &session,
        Some(&socket),
        started + Duration::from_secs(1),
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(matches!(
        device.join().unwrap(),
        ClientRequest::DeviceOperation { .. }
    ));
    let silent = transcript_location::Unavailable::DeviceSilent;
    assert_eq!(result, Err(silent));

    // The pane stops saying that it's checking, and says why.
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    let _ = app.workspace.resize_viewport(1200.0);
    let operation = probing(&mut app, card, &session);
    drop(app.update_terminal_failure(Action::Probed {
        card,
        operation,
        result: Err(silent),
    }));
    let props = app.terminal_diagnostics_props(card);
    assert!(props.unanswered);
    assert!(!app.terminal_failure.probes[&card].checking());
    assert!(props.transcript.is_some(), "the folder can still be opened");

    // Asking again on its own doesn't take the button away.
    app.terminal_failure.probes.get_mut(&card).unwrap().retry_at = Instant::now();
    drop(app.terminal_transcript_probes());
    assert!(app.terminal_failure.probes[&card].pending);
    let props = app.terminal_diagnostics_props(card);
    assert!(props.unanswered);
    assert!(!app.terminal_failure.probes[&card].checking());
    let try_again = props.transcript.expect("the folder can still be opened");

    // Pressed, it asks again, and says the same where the person looks.
    drop(app.update_terminal_failure(Action::Reveal(Box::new(try_again))));
    assert!(app.terminal_failure.probes[&card].checking());
    let operation = app.terminal_failure.probes[&card].operation;
    drop(app.update_terminal_failure(Action::Prepared {
        card,
        operation,
        result: Err(silent),
    }));
    assert_eq!(
        app.status.as_ref().map(|notice| notice.message.as_str()),
        Some("The device didn't answer in time, so its transcript folder didn't open. Try again")
    );
    let props = app.terminal_diagnostics_props(card);
    assert!(props.unanswered && props.transcript.is_some());
}

/// A transcript among more than one listing holds is asked for by its own
/// place in the folder, and an older device for the listing it knows.
#[test]
fn a_transcript_in_a_long_folder_is_asked_for_by_its_place() {
    use crate::device_service::{Entry, Operation, Reply};
    let folder = PathBuf::from("/device/data/cagents/transcripts");
    let name = "7c1a3c52-6f1e-4a53-9d67-0c7a4d1b2e90.log";
    let Operation::ListPage {
        path,
        after: Some(after),
    } = transcript_listing(folder.clone(), name, true)
    else {
        panic!("a page")
    };
    assert_eq!(path, folder);
    let mut saved = [
        "00000000-0000-4000-8000-000000000000.log",
        "7c1a3c52-6f1e-4a53-9d67-0c7a4d1b2e8f.log",
        name,
        "7c1a3c52-6f1e-4a53-9d67-0c7a4d1b2e91.log",
    ];
    saved.sort_unstable();
    assert_eq!(
        saved.into_iter().find(|saved| *saved > after.as_str()),
        Some(name),
        "it leads the page"
    );
    assert!(lists_transcript(
        Ok(Reply::DirectoryPage {
            path: folder.clone(),
            entries: vec![Entry {
                name: name.into(),
                directory: false,
                symlink: false,
            }],
            more: true,
        }),
        name
    ));
    assert_eq!(
        transcript_listing(folder.clone(), name, false),
        Operation::List { path: folder }
    );
}

/// A device's transcript folder opens in Device files, which stand in for
/// this computer's file manager in a device window.
#[test]
fn a_device_transcript_folder_opens_in_device_files() {
    let (mut app, card, session) = app_and_session();
    let operation = probing(&mut app, card, &session);
    let folder = PathBuf::from("/device/data/cagents/transcripts");
    drop(app.update_terminal_failure(Action::Prepared {
        card,
        operation,
        result: Ok(Permit(Arc::new(Mutex::new(Some(Located::Device {
            folder: folder.clone(),
            name: "a.log".into(),
        }))))),
    }));
    let probe = &app.terminal_failure.probes[&card];
    assert!(!probe.pending && probe.activation.is_none());
    assert!(app.device_ui.open);
    assert_eq!(app.device_ui.path, folder.display().to_string());
}

/// A folder found for an earlier check, or for a pane since closed,
/// opens nothing.
#[test]
fn a_stale_device_transcript_folder_opens_nothing() {
    let (mut app, card, session) = app_and_session();
    let earlier = probing(&mut app, card, &session);
    let current = probing(&mut app, card, &session);
    assert_ne!(earlier, current);
    drop(app.update_terminal_failure(Action::Prepared {
        card,
        operation: earlier,
        result: Ok(Permit(Arc::new(Mutex::new(Some(Located::Device {
            folder: "/device/data/cagents/transcripts".into(),
            name: "a.log".into(),
        }))))),
    }));
    assert!(!app.device_ui.open);
    assert!(app.terminal_failure.probes[&card].pending);
}

/// A reveal that finds the transcript gone arms the same retry.
#[test]
fn a_failed_reveal_arms_a_retry() {
    let (mut app, card, session) = app_and_session();
    armed();
    let operation = probing(&mut app, card, &session);
    assert_eq!(
        app.update_terminal_failure(Action::Revealed {
            card,
            operation,
            result: Err(transcript_location::Unavailable::Changed),
        })
        .units(),
        1
    );
    let probe = &app.terminal_failure.probes[&card];
    assert_eq!(armed(), vec![probe.retry_at]);
    assert!(!probe.available && !probe.pending);
}

/// The desktop may ask which application opens the folder. The action is free
/// again meanwhile, and a failure after that says so without withdrawing a
/// transcript that is still there.
#[test]
fn a_reveal_that_fails_after_its_handover_keeps_the_action() {
    let (mut app, card, session) = app_and_session();
    armed();
    let operation = probing(&mut app, card, &session);
    app.terminal_failure
        .probes
        .get_mut(&card)
        .unwrap()
        .available = true;
    drop(app.update_terminal_failure(Action::Revealed {
        card,
        operation,
        result: Ok(()),
    }));
    assert!(!app.terminal_failure.probes[&card].pending);
    assert!(app.status.is_none());

    let failed = transcript_location::Unavailable::DesktopUnavailable;
    drop(app.update_terminal_failure(Action::RevealFailed(card, failed)));
    let probe = &app.terminal_failure.probes[&card];
    assert!(probe.available && !probe.pending);
    assert!(armed().is_empty(), "nothing is checked again");
    let notice = app.status.as_ref().unwrap();
    assert_eq!(notice.message, failed.to_string());
}

/// The pane of an agent the daemon holds without its console says that the
/// agent still runs and why its console doesn't show it, before and after a
/// Retry that couldn't reconnect it.
#[test]
fn a_disconnected_console_says_its_agent_still_runs_and_why() {
    use crate::chat::unfinished::{CONSOLE_DISCONNECTED as KIND, Chat, Fact, Reply};
    let (mut app, card, session) = app_and_session();
    let CardKind::Terminal(saved) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    // A live proof keeps the identity across presses, as after a restart.
    saved.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("old-host"),
        boot_id: crate::model::BootId::new("old-boot"),
        host_incarnation: crate::model::HostIncarnation::new("old"),
    };
    let told = |reason: &str| {
        let chat = Chat {
            session: session.id,
            provider: crate::agent::Provider::Claude,
            conversation: None,
            title: None,
            fact: Fact {
                kind: KIND.into(),
                words: "console disconnected".into(),
                unfinished: false,
                at_ms: None,
                detail: Some(reason.into()),
                restarted_at_ms: None,
                pull_request: None,
            },
        };
        Message::NotificationUi(notification_ui::Action::Unfinished(Reply {
            chats: vec![chat],
            ..Reply::default()
        }))
    };
    let labels = |app: &Cagents| {
        rendered_nodes(app, card)
            .into_iter()
            .map(|(_, label, ..)| label)
            .collect::<Vec<_>>()
    };
    app.fail_runtime(card, TERMINAL_DAEMON_RESTARTED.into());
    drop(app.update(told("the first reason")));
    let shown = labels(&app);
    let says = |shown: &[String], text: &str| shown.iter().any(|label| label.contains(text));
    assert!(says(&shown, "This agent is still running."), "{shown:?}");
    assert!(says(&shown, "the first reason"), "{shown:?}");
    assert!(!says(&shown, "daemon restarted"), "{shown:?}");
    assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));
    assert!(rendered_button(&app, card, "Close").is_some());
    let copied = app.terminal_details(card).unwrap().copy_text();
    assert!(
        copied.contains("Try again reconnects the console."),
        "{copied}"
    );
    assert!(!copied.contains("the first reason"), "{copied}");

    drop(app.retry_card(card));
    let attempt = app.terminal_failure.attempts[&card].clone();
    assert_eq!(attempt.details.attempt_title(), "Reconnecting console…");
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation: attempt.operation,
        terminal: session.id,
        result: Err("the daemon's refusal".into()),
    }));
    let notice = app.status.take().unwrap();
    assert!(
        notice
            .message
            .ends_with("The console couldn't be reconnected."),
        "{}",
        notice.message
    );
    assert_eq!(notice.details.as_deref(), Some("the daemon's refusal"));
    drop(app.update(told("the second reason")));
    let shown = labels(&app);
    assert!(says(&shown, "the second reason"), "{shown:?}");
}

#[test]
fn agent_terminal_refused_for_closed_project_offers_reopen_project() {
    let (mut app, card, session) = app_and_session();
    let directory = session.launch.working_directory.clone();
    let repository = directory.join(".git");
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model
        .agents
        .push(crate::agent_execution::Agent {
            name: Some("shop-agent".into()),
            id: crate::model::AgentId::from_uuid(card.as_uuid()),
            origin: crate::agent_execution::Origin::User,
            spec: crate::agent_execution::Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
                surface: crate::agent_execution::Surface::Terminal,
                target: crate::agent_execution::Target {
                    repository: repository.clone(),
                    directory: directory.clone(),
                    placement: None,
                },
            },
            placement: crate::agent_execution::Placement::Worktree {
                repository: PathBuf::from("/code/other/.git"),
                path: PathBuf::from("/code/other"),
            },
            session: Some(crate::agent_execution::HostedSession::Terminal(
                session.clone(),
            )),
            console: None,
            created_ms: 0,
            closed: false,
        });

    let refusal = "The target project is not open. `cagents project open /code/shop` opens it";

    // While the project is NOT closed, the refusal keeps its ordinary code.
    app.fail_terminal_creation(card, refusal, true);
    assert!(!app.terminal_closed_project(card));
    assert_ne!(app.failed_pane_lead(card), FailedPaneLead::ReopenProject);

    // Once the project is closed, creation failure offers Reopen project.
    app.workspace_model.closed_projects.push(repository.clone());
    app.fail_terminal_creation(card, refusal, true);
    assert!(app.terminal_closed_project(card));
    assert_eq!(app.failed_pane_lead(card), FailedPaneLead::ReopenProject);
    assert_eq!(
        rendered_button(&app, card, "Reopen project"),
        Some((true, None))
    );
    assert_eq!(rendered_button(&app, card, "Try again"), None);

    // Runtime failure refusal also classifies as PROJECT_CLOSED and offers Reopen project.
    app.fail_runtime(card, refusal.into());
    assert!(app.terminal_closed_project(card));
    assert_eq!(app.terminal_details(card).unwrap().code, PROJECT_CLOSED);
    assert_eq!(app.failed_pane_lead(card), FailedPaneLead::ReopenProject);
    assert_eq!(
        rendered_button(&app, card, "Reopen project"),
        Some((true, None))
    );
}

/// The daemon starts a worktree's setup commands once. A pane whose terminal
/// didn't open, was lost or has ended names the command that runs them, and
/// never offers to run the saved one again.
#[test]
fn setup_terminals_name_the_command_that_runs_them_again() {
    let (mut app, card, _) = app_and_session();
    let recipe = crate::worktree_setup::launch_recipe("/repo-feature".into(), "npm ci".into());
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.launch = recipe.clone();
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: recipe.clone(),
        last_exit: None,
    };

    // An older daemon's refusal, and a start that failed halfway.
    for reason in [
        "Worktree setup was interrupted; review and explicitly resume it instead of replaying its saved recipe",
        "terminal worker failed to start",
    ] {
        app.fail_terminal_creation(card, reason, true);
        let Some(CardRuntime::Failed(failure)) = app.cards.get(&card) else {
            unreachable!()
        };
        assert_eq!(
            failure.creation_guidance(),
            Some(SETUP_NOT_STARTED_GUIDANCE)
        );
        // Retry can still attach to a start that went on, or start one whose
        // commands are trusted again.
        assert_eq!(rendered_button(&app, card, "Try again"), Some((true, None)));
        assert_eq!(
            rendered_button(&app, card, "Open new terminal"),
            Some((true, None))
        );
    }
    // This daemon's own reason already names it.
    app.fail_terminal_creation(
        card,
        "The setup commands didn't start. Enter `cagents work setup run .`",
        true,
    );
    let Some(CardRuntime::Failed(failure)) = app.cards.get(&card) else {
        unreachable!()
    };
    assert_eq!(failure.creation_guidance(), None);
    // The copied details don't quote that reason, so they name it too.
    let details = app.terminal_details(card).unwrap();
    assert_eq!(details.code, SETUP_NOT_STARTED);
    assert_eq!(details.consequence, SETUP_NOT_STARTED_GUIDANCE);

    // Its daemon is gone, so nothing says how far it got.
    app.fail_runtime(card, TERMINAL_NOT_HOSTED.into());
    assert_eq!(
        app.terminal_details(card).unwrap().consequence,
        SETUP_RUNS_ONCE
    );
    assert_eq!(
        rendered_button(&app, card, "Try again"),
        Some((false, Some(SETUP_RUNS_ONCE.to_owned())))
    );
    assert_eq!(
        rendered_button(&app, card, "Open new terminal"),
        Some((true, None))
    );

    // It ended, however it went.
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe,
        last_exit: Some(crate::model::TerminalExit {
            code: Some(1),
            signal: None,
            occurred_at_unix_ms: 1,
        }),
    };
    let ended = session.clone();
    assert!(super::super::fresh_terminal_relaunch(&ended).is_err());
    let relaunch = app.terminal_relaunch(card, &ended);
    assert_eq!(relaunch.label(), "Open new terminal");
    assert_eq!(relaunch.explanation(&ended), SETUP_RUNS_ONCE);
}
