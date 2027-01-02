use super::*;
use crate::model::{BootId, HostIncarnation, HostSessionId};

/// The dialog asks the question its destructive button answers.
#[test]
fn leaving_processes_running_is_asked_by_name() {
    let agent = UnreadableProcess::fixture(1, 10, "ssh-agent");
    assert_eq!(
        leave_running_title(std::slice::from_ref(&agent)),
        "Close pane and leave ssh-agent running?"
    );
    assert_eq!(
        leave_running_title(&[agent, UnreadableProcess::fixture(2, 10, "sshd-session")]),
        "Close pane and leave 2 processes running?"
    );
}

fn routing_intent(probe_only: bool, saved: Option<TerminalSession>) -> CloseIntent {
    CloseIntent {
        card: CardId::new(),
        terminal: TerminalId::new(),
        proof: HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
        completed_source: None,
        saved_source: saved,
        probe_only,
        generation: 0,
        restore_card: None,
        pending: true,
        active: false,
        detail: None,
        unreadable: Vec::new(),
        leave: Vec::new(),
        lingering: Vec::new(),
        running: Vec::new(),
        abandon_exited: false,
        allow_active: false,
        unconfirmed: false,
        leaves_running: false,
        belongs_to_chat: false,
        restore_keyboard_nav: false,
    }
}

#[test]
fn close_asks_for_proof_only_after_the_daemon_declines_the_saved_identity() {
    let app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let session = terminal_source(&app, card);
    let saved = routing_intent(false, Some(session.clone()));
    let no_proof = |_: &TerminalSession, _: &[UnreadableProcess]| -> Result<(), KeptPane> {
        panic!("the daemon answered, so no proof is needed")
    };
    assert!(matches!(
        close_or_prove_gone(&saved, || CloseOutcome::Closed, no_proof),
        CloseOutcome::Closed
    ));
    assert!(matches!(
        close_or_prove_gone(&saved, || CloseOutcome::Active(Vec::new()), no_proof),
        CloseOutcome::Active(_)
    ));
    assert!(matches!(
        close_or_prove_gone(&saved, || CloseOutcome::Unreachable("x".into()), no_proof),
        CloseOutcome::Unreachable(_)
    ));
    assert!(matches!(
        close_or_prove_gone(&saved, || CloseOutcome::Stale, |_, _| Ok(())),
        CloseOutcome::NotHosted
    ));
    assert!(matches!(
        close_or_prove_gone(&saved, || CloseOutcome::Stale, |_, _| Err("why".into())),
        CloseOutcome::Kept(kept) if kept.reason == "why"
    ));
    assert!(matches!(
        close_or_prove_gone(
            &routing_intent(false, None),
            || CloseOutcome::Stale,
            no_proof
        ),
        CloseOutcome::Stale
    ));
}

#[test]
fn a_card_with_a_lost_connection_never_reaches_the_close_request() {
    let app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let session = terminal_source(&app, card);
    let probe = routing_intent(true, Some(session));
    let never = || -> CloseOutcome { panic!("a probe must not send a close") };
    assert!(matches!(
        close_or_prove_gone(&probe, never, |_, _| Ok(())),
        CloseOutcome::NotHosted
    ));
    assert!(matches!(
        close_or_prove_gone(&probe, never, |_, _| Err("still there".into())),
        CloseOutcome::Kept(_)
    ));
}

fn channel_close_fixture() -> (Cagents, CardId, crate::workspace_model::ChannelIncarnation) {
    use crate::workspace_model::{
        ModelChannel,
        views::{Pane, Scope, View},
    };
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let home = crate::workspace_model::ChannelIncarnation {
        registry: uuid::Uuid::new_v4(),
        channel: crate::model::ChannelId::new(),
        creation_ordinal: 4,
    };
    let project = ProjectId::new();
    app.active_workspace = Some("/tmp".into());
    app.workspace_model.identity = home.registry;
    app.workspace_model
        .projects
        .push(crate::workspace_model::ModelProject {
            repository: "/tmp".into(),
            name: "Fixture".into(),
            kind: Default::default(),
            ordinal: 1,
        });
    app.workspace_model.channels.push(ModelChannel {
        id: home.channel,
        repository: "/tmp".into(),
        title: "Retained Home".into(),
        title_source: Default::default(),
        ordinal: home.creation_ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    });
    let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    app.workspace_model.views.push(View {
        scope: Scope::Channel(home.channel),
        revision: 7,
        panes: vec![pane],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    });
    let durable = Arc::make_mut(&mut app.durable);
    durable.active_channel = Some(home.channel);
    durable.channels.push(crate::model::ProjectChannel {
        id: home.channel,
        project_id: project,
        title: "Retained Home".into(),
        title_source: Default::default(),
        ordinal: home.creation_ordinal,
        shared: true,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    // This reducer fixture has no resident worker. Supply its simulated
    // positive-absence receipt before testing canonical Home retirement.
    assert!(app.capture_shared_removal(card));
    assert!(app.accept_shared_removal_receipt(
        card,
        app.terminal_cleanup_authority(card).receipt(
            crate::workspace_model::views::TerminalRemovalBasis::Absent {
                owner: HostSessionProof {
                    host_session_id: "fixture".into(),
                    boot_id: "boot".into(),
                    host_incarnation: "incarnation".into()
                },
                latest_worker: None,
                history_epoch: 0,
            }
        )
    ));
    (app, card, home)
}

fn assert_deferred_home_close(
    app: &mut Cagents,
    card: CardId,
    home: crate::workspace_model::ChannelIncarnation,
) {
    use crate::workspace_model::ModelEdit;
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(
        app.durable
            .channels
            .iter()
            .any(|channel| channel.id == home.channel)
    );
    assert!(
        !app.channel_ui.is_deleting(home.channel),
        "closing a pane is not explicit Home deletion"
    );
    assert!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == home.channel)
            .unwrap()
            .cards
            .is_empty(),
        "persist prunes closed membership after the original Home was captured"
    );
    assert!(app.channel_ui.retire_candidates.contains_key(&home));
    let (send, received) = test_model_channel();
    app.workspace_model_tx = send;
    app.retire_settled_empty_channels();
    assert!(
        received.try_recv().is_err(),
        "the old occupied canonical view is insufficient"
    );
    app.workspace_model.views[0].panes.clear();
    app.workspace_model.views[0].revision = 8;
    app.retire_settled_empty_channels();
    assert_eq!(
        received.try_recv().unwrap(),
        ModelEdit::RetireEmptyChannel {
            home,
            expected_view_revision: 8,
        }
    );
    assert!(received.try_recv().is_err());
}

#[test]
fn final_pane_commit_defers_home_retirement_to_canonical_work_and_view_proof() {
    let (mut app, card, home) = channel_close_fixture();
    app.workspace.request_close(card).unwrap();
    drop(app.commit_card_removal(card, None).unwrap());
    assert_deferred_home_close(&mut app, card, home);
}

#[test]
fn final_offstrip_pane_close_defers_home_retirement_to_canonical_work_and_view_proof() {
    let (mut app, card, home) = channel_close_fixture();
    app.workspace = Cagents::rebuild_workspace(&WorkspaceState::default());
    drop(app.retire_offstrip_card(card));
    assert_deferred_home_close(&mut app, card, home);
}

pub(in crate::app) fn retry_close_fixture() -> (Cagents, CardId) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_residency(card, Residency::Hot);
    retry_close_proof(&mut app, card);
    (app, card)
}

/// Has `card`'s terminal running in the fixture's daemon.
fn retry_close_proof(app: &mut Cagents, card: CardId) {
    let state = app.card_state_mut(card).unwrap();
    let CardKind::Terminal(session) = &mut state.kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
}

#[test]
fn confirming_close_after_a_device_version_change_keeps_the_update_guidance() {
    let failure = close_connection_failure(
        crate::control::ControlError::UnsupportedVersion { actual: 263 },
        Some("fixture-device"),
    );
    assert!(matches!(failure.outcome(), CloseOutcome::Kept(kept)
        if kept.reason.contains("stop its cagents daemon")));
}

#[test]
fn close_anyway_can_only_recheck_absence() {
    let (app, card) = retry_close_fixture();
    let mut intent = routing_intent(false, Some(terminal_source(&app, card)));
    intent
        .leave
        .push(UnreadableProcess::fixture(42, 100, "ssh-agent"));
    assert!(matches!(
        close_or_prove_gone(
            &intent,
            || panic!("Close anyway cannot act on a newly hosted terminal"),
            |_, leave| {
                assert_eq!(leave, &intent.leave);
                Ok(())
            }
        ),
        CloseOutcome::NotHosted
    ));
}

#[test]
fn retry_of_a_cached_shared_terminal_waits_for_the_registry() {
    let (mut app, card) = retry_close_fixture();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let terminal = terminal_source(&app, card);
    app.shared_views.attached.insert(card);
    app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
    drop(app.update(Message::RetryCard(card)));
    assert_eq!(terminal_source(&app, card), terminal);
    assert!(!app.terminal_start_in_flight(card));
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
}

/// What the window owes the terminal `card` held, once its pane is gone.
fn owed(app: &Cagents, card: CardId) -> Option<&crate::model::ReleasingTerminal> {
    app.durable
        .releasing_terminals
        .iter()
        .find(|release| release.card == card)
}

/// A restored ended terminal whose views have not answered yet.
fn restored_ended_terminal() -> (Cagents, CardId) {
    let (mut app, card) = retry_close_fixture();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let identity = uuid::Uuid::new_v4();
    app.workspace_model.identity = identity;
    std::sync::Arc::make_mut(&mut app.durable).workspace_model_identity = Some(identity);
    app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
    assert!(app.shared_views.held_ended.contains(&card));
    (app, card)
}

/// A restored window counts every saved terminal as shared until the
/// registry answers. An ended one closes at once all the same: it asks
/// nothing of the daemon yet, and its release waits for the views to say
/// whether another window shows it. Once they have said none does, it is
/// released as this window's own.
#[test]
fn an_ended_terminal_closes_at_once_after_a_restart() {
    let kept = |app: &Cagents, card: CardId| app.notice_stands(NoticeKey::CloseKept(card));
    let (mut app, card) = restored_ended_terminal();
    drop(app.update(Message::CloseCard(card)));
    assert!(!kept(&app, card), "held as shared, it closes all the same");
    assert_eq!(
        app.terminal_close_state.completed_release, None,
        "nothing is asked of the daemon"
    );
    assert!(app.terminal_close_state.closed_cards.contains(&card));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let release = owed(&app, card).expect("its release is owed");
    assert_eq!(release.authority, None, "decided once the views answer");
    assert_eq!(release.proof, None);
    assert_eq!(app.terminal_release_in_flight(), None);
    assert!(
        app.shared_views.pending.is_empty(),
        "no registry removal is published for it"
    );

    drop(app.release_held_terminals());
    assert_eq!(
        app.terminal_release_in_flight(),
        Some(card),
        "no view lists it, so it is released as this window's own"
    );
    assert!(owed(&app, card).is_some(), "until the daemon says it is");

    // Closed after the views have answered, it is released as it closes.
    let (mut app, card) = restored_ended_terminal();
    drop(app.release_held_terminals());
    assert!(!app.shared_views.attached.contains(&card));
    drop(app.update(Message::CloseCard(card)));
    assert!(!kept(&app, card));
    assert_eq!(
        app.terminal_close_state.completed_release,
        Some(card),
        "its terminal is released and the pane closes"
    );
}

#[test]
fn source_refusal_is_definitive_but_unknown_cleanup_remains_uncertain() {
    use crate::control::ControlError;
    let refusal = |retryable| ControlError::Remote {
        code: crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceConflict,
        message: "The source changed before Close".into(),
        retryable,
    };
    assert!(matches!(
        source_close_outcome(Err(refusal(false))),
        CloseOutcome::SourceChanged
    ));
    assert!(matches!(
        source_close_outcome(Err(refusal(true))),
        CloseOutcome::Unreachable(_)
    ));
    assert!(matches!(
        source_close_outcome(Err(ControlError::ConnectionClosed)),
        CloseOutcome::Unreachable(_)
    ));
    assert!(matches!(
        source_close_outcome(Err(ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::TerminalCloseSourceAbsent,
            message: "The source disappeared".into(),
            retryable: false,
        })),
        CloseOutcome::Stale
    ));
    assert!(matches!(
        source_close_outcome(Ok(TerminalCloseResult::Unknown("retained".into()))),
        CloseOutcome::Unreachable(_)
    ));
}

/// A close the daemon couldn't answer asks whether to close a terminal
/// that may still be running. Its fence holds while the question is open,
/// and dismissing it ends the attempt, so a fresh close of the pane's
/// replacement reaches the daemon rather than being refused for good.
#[test]
fn dismissing_an_unconfirmed_close_allows_fresh_close_of_the_replacement() {
    let (mut app, card) = retry_close_fixture();
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    assert!(app.terminal_close_state.attempts.contains(&intent.terminal));
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Unreachable("reply lost".into()),
    ));
    assert!(
        app.terminal_close_state.attempts.contains(&intent.terminal),
        "nothing resends while the question is open"
    );
    let question = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(question.unconfirmed);
    assert_eq!(question.title(), "Close a terminal that may be running?");
    assert_eq!(question.body(), super::UNCONFIRMED_CLOSE);
    assert!(
        !question.offers_dont_ask_again(),
        "it follows the question about active processes"
    );
    assert!(app.terminal_close_dialog().is_some());
    assert!(app.card_state(card).unwrap().existence.is_open());
    drop(app.cancel_terminal_close());
    assert!(app.terminal_close_state.attempts.is_empty());
    assert!(owed(&app, card).is_none() && !app.terminal_close_state.closed_cards.contains(&card));
    let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    source.launch.arguments.push("replacement".into());
    let replacement = source.clone();
    drop(app.begin_card_close(card));
    let fresh = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(fresh.pending);
    assert_eq!(fresh.saved_source.as_ref(), Some(&replacement));
}

/// A terminal whose connection was lost is only proved gone, never
/// stopped, unless the person says otherwise. When the daemon can't be
/// reached to prove it, Close asks; closing anyway owes a release that
/// may stop it, and keeping the pane owes nothing.
#[test]
fn a_probe_only_close_stops_its_terminal_only_once_the_person_confirms() {
    for confirm in [true, false] {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = true;
        let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
        app.terminal_close_state
            .uncertain_proofs
            .insert(card, proof);
        drop(app.begin_card_close(card));
        let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
        assert!(intent.probe_only, "it is only proved gone");
        assert!(!intent.unconfirmed);
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Unreachable("reply lost".into()),
        ));
        let question = app
            .terminal_close_state
            .intent
            .as_ref()
            .expect("Close asks");
        assert!(question.unconfirmed);
        assert!(app.card_state(card).unwrap().existence.is_open());
        if confirm {
            drop(app.update(Message::ConfirmTerminalClose));
            drop(app.update(Message::CommitClose(card)));
            assert!(!app.card_state(card).unwrap().existence.is_open());
            let release = owed(&app, card).expect("its release is owed");
            assert!(!release.probe_only, "the person chose to stop it");
            assert!(release.allow_active);
        } else {
            drop(app.cancel_terminal_close());
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert!(owed(&app, card).is_none(), "nothing is owed");
        }
    }
}

/// Someone who chose not to be asked about running terminals isn't
/// asked about one Cagents can't reach either: Close closes the pane at
/// once and owes a release that stops the terminal, whether its
/// connection was lost before Close or the daemon couldn't be reached
/// as it closed.
#[test]
fn a_close_not_to_ask_about_closes_a_terminal_it_cant_reach_at_once() {
    // The daemon couldn't be reached as it closed.
    let (mut app, card) = retry_close_fixture();
    app.settings.confirm_terminal_close = false;
    let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
    app.terminal_close_state
        .uncertain_proofs
        .insert(card, proof.clone());
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    assert!(intent.probe_only && intent.pending);
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Unreachable("reply lost".into()),
    ));
    assert!(
        app.terminal_close_state.intent.is_none(),
        "nothing is asked"
    );
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let release = owed(&app, card).expect("its release is owed");
    assert!(release.allow_active && !release.probe_only, "it stops it");

    // Its connection was lost before Close, with no live proof.
    let (mut app, card) = retry_close_fixture();
    app.settings.confirm_terminal_close = false;
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Failed {
        typed_error: crate::model::RuntimeError {
            code: "connection-lost".into(),
            message: "the connection to its daemon was lost".into(),
        },
        retryable: true,
    };
    app.terminal_close_state
        .uncertain_proofs
        .insert(card, proof);
    drop(app.begin_card_close(card));
    assert!(
        app.terminal_close_state.intent.is_none(),
        "nothing is asked"
    );
    assert!(app.terminal_close_dialog().is_none());
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let release = owed(&app, card).expect("its release is owed");
    assert!(release.allow_active && !release.probe_only);
    assert_eq!(app.terminal_release_in_flight(), Some(card), "at once");
}

/// A close confirmed after the daemon couldn't be reached waits before
/// asking it again while it still can't be, and asks at once if it
/// answers again by the time the person confirms.
#[test]
fn a_confirmed_unreachable_close_asks_at_once_once_the_daemon_answers() {
    for unavailable in [true, false] {
        let (mut app, card) = retry_close_fixture();
        if unavailable {
            app.daemon_health_ui.health = crate::daemon_health::State::Unreachable {
                since: std::time::SystemTime::UNIX_EPOCH,
            };
        }
        drop(app.begin_card_close(card));
        let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Unreachable("reply lost".into()),
        ));
        assert!(
            app.terminal_close_state
                .intent
                .as_ref()
                .unwrap()
                .unconfirmed
        );
        drop(app.update(Message::ConfirmTerminalClose));
        drop(app.update(Message::CommitClose(card)));
        assert!(owed(&app, card).is_some());
        assert_eq!(
            app.terminal_release_in_flight(),
            (!unavailable).then_some(card),
            "unavailable: {unavailable}"
        );
    }
}

/// Confirming the question about a terminal Cagents couldn't reach
/// closes nothing once the pane holds another terminal: the person was
/// asked about the one before, and the dialog says so.
#[test]
fn confirming_an_unconfirmed_close_of_a_changed_terminal_closes_nothing() {
    let (mut app, card) = retry_close_fixture();
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Unreachable("reply lost".into()),
    ));
    assert!(
        app.terminal_close_state
            .intent
            .as_ref()
            .unwrap()
            .unconfirmed
    );
    let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    source.id = TerminalId::new();
    drop(app.update(Message::ConfirmTerminalClose));
    let report = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("the dialog stays");
    assert!(!report.unconfirmed);
    assert_eq!(
        report.detail.as_deref(),
        Some(super::TERMINAL_CHANGED_NOTHING_CLOSED)
    );
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(owed(&app, card).is_none(), "nothing is owed");
    // Confirming the report does nothing more.
    drop(app.update(Message::ConfirmTerminalClose));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(owed(&app, card).is_none());
}

/// A confirmed close of an ended shared terminal whose receipt names
/// another source than the removal captured still closes the pane,
/// without saying it was kept.
#[test]
fn a_pane_closing_despite_a_refused_receipt_isnt_said_to_be_kept() {
    let (mut app, card, _) = channel_close_fixture();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let session = session.clone();
    drop(app.ask_completed_terminal_close(card, session, proof.clone(), None));
    drop(app.update(Message::ConfirmTerminalClose));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    assert!(intent.pending && intent.allow_active);
    let mut receipt = app.terminal_cleanup_authority(card).receipt(
        crate::workspace_model::views::TerminalRemovalBasis::Absent {
            owner: proof,
            latest_worker: None,
            history_epoch: 0,
        },
    );
    receipt.capture.as_mut().unwrap().model_sequence += 1;
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::ClosedWithBasis(receipt),
    ));
    assert!(app.terminal_close_state.intent.is_none());
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(
        !app.notice_stands(NoticeKey::CloseKept(card)),
        "{:?}",
        app.status
    );
}

/// Only a release that may stop its terminal follows it to the daemon
/// that adopted it: not one that may only prove it gone, nor one whose
/// person chose to leave processes running.
#[test]
fn only_a_release_that_may_stop_its_terminal_follows_its_adoption() {
    let (mut app, card) = retry_close_fixture();
    app.settings.confirm_terminal_close = false;
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    let mut release = app.owed_release_for(&intent);
    release.probe_only = false;
    assert!(super::may_follow_adoption(&release));
    release.probe_only = true;
    assert!(!super::may_follow_adoption(&release));
    release.probe_only = false;
    release.leave = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
    assert!(!super::may_follow_adoption(&release));
}

/// A close beside processes the person chose to leave running never
/// releases a terminal the daemon hosts, in the foreground or as a
/// release owed after its pane is gone: it only proves it gone.
#[test]
fn leaving_processes_running_never_releases_a_hosted_terminal() {
    use super::super::shared_views::TerminalCleanupAuthority;
    let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
        owner: HostSessionProof {
            host_session_id: HostSessionId::new("host"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        },
        instance: uuid::Uuid::new_v4(),
    };
    let authority = TerminalCleanupAuthority::Local;
    assert!(super::may_release_hosted(&[], &authority, &basis));
    let leave = [UnreadableProcess::fixture(7, 70, "ssh-agent")];
    assert!(!super::may_release_hosted(&leave, &authority, &basis));
}

/// A release follows its terminal's adoption by a restarted daemon only
/// when this window alone showed it, or no window shows it any more: a
/// shared terminal's adopted source is left to the windows that show it.
#[test]
fn only_a_terminal_this_window_alone_showed_is_followed_to_its_adoption() {
    use super::super::shared_views::TerminalCleanupAuthority;
    use super::super::terminal_release::Shown;
    let proof = |incarnation: &str| HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    };
    let (saved, adopted) = (proof("before"), proof("after"));
    let local = TerminalCleanupAuthority::Local;
    let shared = TerminalCleanupAuthority::Shared {
        basis: Some(
            crate::workspace_model::views::TerminalRemovalBasis::Worker {
                owner: saved.clone(),
                instance: uuid::Uuid::new_v4(),
            },
        ),
        capture: None,
    };
    let follows =
        |authority: &TerminalCleanupAuthority, adopted: Option<HostSessionProof>, shown: Shown| {
            super::proof_after_adoption(authority, saved.clone(), adopted, shown)
        };
    for shown in [Shown::Elsewhere, Shown::RemovalOnItsWay, Shown::Nowhere] {
        assert_eq!(
            follows(&local, None, shown).ok(),
            Some((saved.clone(), local.clone()))
        );
        assert_eq!(
            follows(&shared, None, shown).ok(),
            Some((saved.clone(), shared.clone()))
        );
        assert_eq!(
            follows(&local, Some(adopted.clone()), shown).ok(),
            Some((adopted.clone(), local.clone()))
        );
    }
    assert!(
        matches!(
            follows(&shared, Some(adopted.clone()), Shown::Elsewhere),
            Err(Shown::Elsewhere)
        ),
        "the windows that show it hold it"
    );
    assert!(
        matches!(
            follows(&shared, Some(adopted.clone()), Shown::RemovalOnItsWay),
            Err(Shown::RemovalOnItsWay)
        ),
        "waits for its removal to go"
    );
    assert_eq!(
        follows(&shared, Some(adopted.clone()), Shown::Nowhere).ok(),
        Some((adopted, local)),
        "no window shows it any more: it is this window's to release"
    );
}

/// A release whose terminal couldn't be proved gone waits quietly only
/// while it still runs and may only be proved gone, or while the daemon
/// is away; one this window can never prove gone can't be made here;
/// anything else is told of.
#[test]
fn a_kept_release_is_quiet_only_while_its_terminal_runs_or_the_daemon_is_away() {
    use super::super::terminal_release::ReleaseOutcome;
    let quiet = |outcome: ReleaseOutcome| match outcome {
        ReleaseOutcome::NotYet { quiet, .. } => Some(quiet),
        _ => None,
    };
    let kept = |reason: &str| KeptPane::from(reason);
    for still_runs in [
        crate::close_proof::STILL_HOSTED,
        crate::close_proof::CONTINUED,
    ] {
        assert_eq!(
            quiet(super::kept_release_outcome(kept(still_runs), true)),
            Some(true)
        );
        assert_eq!(
            quiet(super::kept_release_outcome(kept(still_runs), false)),
            Some(false)
        );
    }
    for probe_only in [true, false] {
        assert_eq!(
            quiet(super::kept_release_outcome(
                kept(crate::close_proof::UNREACHABLE),
                probe_only
            )),
            Some(true)
        );
        assert_eq!(
            quiet(super::kept_release_outcome(
                kept_for_its_agent(),
                probe_only
            )),
            Some(true),
            "its agent runs on without it"
        );
        assert_eq!(
            quiet(super::kept_release_outcome(
                kept("Cagents needs an update to reach this device's daemon."),
                probe_only
            )),
            Some(false)
        );
        use super::super::daemon_recovery::{CANT_PROVE_HERE, OTHER_DEVICE_PROOF, Unprovable};
        for (reason, unprovable) in [
            (CANT_PROVE_HERE, Unprovable::Here),
            (OTHER_DEVICE_PROOF, Unprovable::OnAnotherComputer),
        ] {
            assert!(matches!(
                super::kept_release_outcome(kept(reason), probe_only),
                ReleaseOutcome::Unprovable(found) if found == unprovable
            ));
        }
    }
    // Processes it can't read are in the way, not the terminal running.
    let mut unreadable = kept(crate::close_proof::STILL_HOSTED);
    unreadable.unreadable = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
    assert_eq!(
        quiet(super::kept_release_outcome(unreadable, true)),
        Some(false)
    );
}

/// A pane that can't be closed because its agent runs on without it.
fn kept_for_its_agent() -> KeptPane {
    let agent = crate::agent_execution::Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: crate::agent_execution::Origin::User,
        spec: crate::agent_execution::Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: crate::agent_execution::Target {
                repository: "/execution/.git".into(),
                directory: "/execution/cwd".into(),
                placement: None,
            },
            surface: crate::agent_execution::Surface::Terminal,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: crate::agent_execution::Placement::Channel(crate::model::ChannelId::new()),
        session: None,
        console: None,
        created_ms: 1,
        closed: false,
    };
    KeptPane::from(crate::close_proof::held_agent_refusal(&agent))
}

/// A device's daemon says it in these words, and may be older or newer than
/// this window, so they stay the same until it says so in another way.
#[test]
fn a_window_knows_a_devices_answer_about_its_running_agent() {
    let kept = "This pane's agent may still be working, but its console couldn't reconnect, so the pane was kept.";
    for then in [
        "Use Retry on the pane to reconnect it.",
        "Press Try again on the pane to reconnect it.",
    ] {
        let sent = KeptPane::from(format!("{kept} {then}"));
        assert!(crate::close_proof::kept_for_held_agent(&sent));
        assert_eq!(
            sent.shown(),
            format!("{kept} Press Try again on the pane to reconnect it.")
        );
    }
    let said = kept_for_its_agent().reason;
    assert!(
        said.starts_with(&format!("{kept} Press Try again on the pane to")),
        "{said}"
    );
}

/// Windows that were released with these sentences compare them whole, so a
/// daemon says them word for word; the person reads the button's name.
#[test]
fn a_window_of_another_version_knows_a_terminal_that_still_runs() {
    for (sent, shown) in [
        (
            "The daemon still has this terminal, so the pane was kept. Use Retry or Reconnect on the pane to use it.",
            "The daemon still has this terminal, so the pane was kept. Press Try again or Reconnect on the pane to use it.",
        ),
        (
            "A running terminal continues this one, so the pane was kept. Use Retry or Reconnect on the pane if it offers them, or stop that terminal and close the pane again.",
            "A running terminal continues this one, so the pane was kept. Press Try again or Reconnect on the pane if it offers them, or stop that terminal and close the pane again.",
        ),
    ] {
        assert!(
            [
                crate::close_proof::STILL_HOSTED,
                crate::close_proof::CONTINUED
            ]
            .contains(&sent)
        );
        assert_eq!(KeptPane::from(sent).shown(), shown);
    }
}

/// #8982: Close asks before it ends an agent that runs on without its
/// console. Once the person agreed, a failure is told rather than asked again.
#[test]
fn a_pane_kept_for_its_running_agent_asks_as_a_working_agent_does() {
    assert!(matches!(
        super::kept_or_active(kept_for_its_agent(), false),
        CloseOutcome::Active(_)
    ));
    assert!(matches!(
        super::kept_or_active(kept_for_its_agent(), true),
        CloseOutcome::Kept(_)
    ));
    let other = KeptPane::from(crate::close_proof::unadopted_refusal(4242));
    assert!(matches!(
        super::kept_or_active(other, false),
        CloseOutcome::Kept(_)
    ));
}

/// A release that couldn't be asked for is quiet only while the daemon
/// is away; one that fails while the daemon answers is told of.
#[test]
fn an_unreachable_release_is_quiet_only_while_the_daemon_is_away() {
    use super::super::terminal_release::ReleaseOutcome;
    assert!(matches!(
        super::unreachable_release_outcome("gone".into(), false),
        ReleaseOutcome::NotYet { quiet: true, .. }
    ));
    assert!(matches!(
        super::unreachable_release_outcome("refused".into(), true),
        ReleaseOutcome::NotYet { quiet: false, .. }
    ));
}

/// The adopted proof of a release's terminal is the live one the
/// answering daemon hosts it under, and only that.
#[test]
fn a_terminal_adopted_after_a_daemon_restart_is_released_under_its_new_proof() {
    let app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let mut source = terminal_source(&app, card);
    let current = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("next"),
    };
    source.continuity = TerminalContinuity::Live {
        host_session_id: current.host_session_id.clone(),
        boot_id: current.boot_id.clone(),
        host_incarnation: current.host_incarnation.clone(),
    };
    let mut descriptor = crate::terminal::ipc::TerminalDescriptor::relaunchable(
        source.id,
        source.launch.clone(),
        source.transcript_path.clone(),
    );
    descriptor.session = source.clone();
    let listed = [descriptor];
    assert_eq!(
        super::adopted_proof(&listed, &source, &current),
        Some(current.clone())
    );
    let unlisted = TerminalSession {
        id: TerminalId::new(),
        ..source.clone()
    };
    assert_eq!(
        super::adopted_proof(&listed, &unlisted, &current),
        None,
        "not hosted"
    );
    let mut relaunched = source.clone();
    relaunched.launch.program = "elsewhere".into();
    assert_eq!(
        super::adopted_proof(&listed, &relaunched, &current),
        None,
        "another terminal listed under its ID"
    );
    let mut succeeded = source.clone();
    succeeded.predecessor = Some(TerminalId::new());
    assert_eq!(
        super::adopted_proof(&listed, &succeeded, &current),
        None,
        "a different lineage under its ID"
    );
    let other = HostSessionProof {
        host_incarnation: HostIncarnation::new("other"),
        ..current.clone()
    };
    assert_eq!(
        super::adopted_proof(&listed, &source, &other),
        None,
        "hosted by another daemon than the one answering"
    );
}

/// A terminal whose connection was lost with no live proof is asked
/// about before the daemon is. Confirmed, its release is asked for at
/// once, not after the wait a failed ask would earn.
#[test]
fn a_confirmed_close_never_asked_of_the_daemon_releases_at_once() {
    let (mut app, card) = retry_close_fixture();
    let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Failed {
        typed_error: crate::model::RuntimeError {
            code: "connection-lost".into(),
            message: "the connection to its daemon was lost".into(),
        },
        retryable: true,
    };
    app.terminal_close_state
        .uncertain_proofs
        .insert(card, proof);
    drop(app.begin_card_close(card));
    let question = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("Close asks first");
    assert!(question.unconfirmed && !question.pending);
    assert!(
        app.terminal_close_state.attempts.is_empty(),
        "nothing was sent"
    );
    drop(app.update(Message::ConfirmTerminalClose));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let release = owed(&app, card).expect("its release is owed");
    assert!(release.allow_active && !release.probe_only);
    assert_eq!(
        app.terminal_release_in_flight(),
        Some(card),
        "asked for at once"
    );
}

/// A shared terminal this window may only prove gone says so when the
/// daemon can't be reached: closing leaves it to the windows that show
/// it, rather than promising to stop it.
#[test]
fn the_question_for_a_terminal_only_proved_gone_says_it_keeps_running() {
    let (mut app, card) = retry_close_fixture();
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_mut().unwrap();
    intent.pending = false;
    intent.unconfirmed = true;
    intent.leaves_running = true;
    assert_eq!(intent.body(), super::UNCONFIRMED_SHARED_CLOSE);
    intent.leaves_running = false;
    assert_eq!(intent.body(), super::UNCONFIRMED_CLOSE);
    // Nor does one the person chose to leave processes running beside.
    intent.leave = vec![UnreadableProcess::fixture(7, 70, "ssh-agent")];
    assert_eq!(intent.body(), super::UNCONFIRMED_LEAVING_CLOSE);
}

/// The daemon refusing a close as changed means another window runs
/// the terminal only for a pane another window may show. A pane only
/// this window shows has no one to leave it to: it stays, says why, and
/// nothing is owed for it.
#[test]
fn a_source_refusal_of_a_pane_only_this_window_shows_keeps_it() {
    let (mut app, card) = retry_close_fixture();
    assert!(!app.source_changed_elsewhere(card));
    drop(app.begin_card_close(card));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::SourceChanged,
    ));
    let report = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("it says why");
    assert_eq!(report.detail.as_deref(), Some(super::TERMINAL_CHANGED));
    assert!(app.terminal_close_state.attempts.is_empty());
    assert!(!app.closes_here_only(card));
    assert!(!app.terminal_close_state.closed_cards.contains(&card));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(owed(&app, card).is_none(), "nothing is owed for it");

    // An ended terminal's release refused as changed keeps its pane too.
    let (mut app, card) = retry_close_fixture();
    app.settings.confirm_terminal_close = false;
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let session = terminal_source(&app, card);
    drop(app.update(Message::CloseCard(card)));
    assert_eq!(app.terminal_close_state.completed_release, Some(card));
    drop(app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(session),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::SourceChanged)),
    }));
    assert!(!app.workspace.is_hidden(card), "it is back");
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(!app.closes_here_only(card));
    assert!(owed(&app, card).is_none());
    assert!(
        app.notices.entries.iter().any(|entry| entry.notice.key
            == Some(NoticeKey::CloseKept(card))
            && entry
                .notice
                .message
                .contains("changed before it could close")),
        "it says why"
    );
}

fn terminal_source(app: &Cagents, card: CardId) -> TerminalSession {
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        unreachable!();
    };
    session.clone()
}

fn queued_terminal(app: &mut Cagents, like: CardId) -> CardId {
    let mut state = super::super::tests::terminal_card_state();
    let card = state.id;
    let mut session = terminal_source(app, like);
    session.id = TerminalId::new();
    state.kind = CardKind::Terminal(session);
    Arc::make_mut(&mut app.durable).cards.push(state);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    card
}

/// A question that closes several terminals names what runs in all of them,
/// and says nothing runs only where that was read.
#[test]
fn closing_several_terminals_lists_what_runs_in_them() {
    let terminals = [(); 3].map(|()| TerminalId::new());
    let runs = |index: usize, programs: &[&str]| Running {
        terminal: terminals[index],
        programs: programs.iter().map(|name| (*name).to_owned()).collect(),
    };
    let says = |terminals: &[TerminalId], read: &[Running]| {
        running_note(terminals, false, read).map(|(said, _)| said)
    };
    let read = [runs(0, &["npm run dev"]), runs(1, &["vim"]), runs(2, &[])];
    for (closed, read, said) in [
        (
            &terminals[..1],
            &read[..],
            "npm run dev is still running in the terminal.",
        ),
        (
            &terminals[..],
            &read[..],
            "npm run dev and vim are still running in the terminals.",
        ),
        (
            &terminals[1..],
            &read[..],
            "vim is still running in one of the terminals.",
        ),
        (
            &terminals[2..],
            &read[..],
            "Nothing is running in the terminal.",
        ),
        (
            &terminals[..],
            &read[2..],
            "Anything running in the terminals stops.",
        ),
    ] {
        assert_eq!(says(closed, read).as_deref(), Some(said));
    }
    assert_eq!(says(&[], &read), None);
    // Beside an agent's own terminal, which the question names itself.
    let (said, _) = running_note(&terminals[2..], true, &read).unwrap();
    assert_eq!(said, "Nothing is running in the other terminal.");
}

/// The answer to a question since closed isn't taken for the open one's.
#[test]
fn what_an_earlier_question_read_is_left_out() {
    let (mut app, card) = restored_ended_terminal();
    drop(app.read_terminals_running([card]));
    let earlier = app.terminal_close_state.running_read;
    drop(app.read_terminals_running([card]));
    let running = Running {
        terminal: terminal_source(&app, card).id,
        programs: vec!["vim".into()],
    };
    app.terminals_running(earlier, vec![running.clone()]);
    assert!(app.terminal_close_state.running.is_empty());
    app.terminals_running(earlier + 1, vec![running.clone()]);
    assert_eq!(app.terminal_close_state.running, [running]);
}

/// Queued panes show that their close is being checked, so one that is
/// turned away can't be allowed to hold up the rest.
#[test]
fn a_pane_that_refuses_its_turn_does_not_strand_the_queue() {
    let (mut app, first) = retry_close_fixture();
    let moving = queued_terminal(&mut app, first);
    let next = queued_terminal(&mut app, first);
    app.mark_pane_moving(moving);
    app.queue_card_close(moving, true);
    app.queue_card_close(next, true);
    drop(app.next_queued_card_close());
    assert!(!app.terminal_close_in_progress(moving));
    assert!(!app.pane_close_owned(moving));
    assert!(app.pane_close_owned(next), "the next pane got its turn");
    assert!(app.terminal_close_state.queued.is_empty());
    // Its own reason stands, under its key, in place of a generic report.
    let reasons = app
        .status
        .iter()
        .chain(app.notices.entries.iter().map(|entry| &entry.notice))
        .filter(|notice| notice.key == Some(NoticeKey::CloseKept(moving)))
        .collect::<Vec<_>>();
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].message.contains("is moving to a channel"));
    // Closing it withdraws the report.
    app.report_status_notice();
    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|state| state.id != moving);
    app.resolve_card_notices();
    assert!(!app.notice_stands(NoticeKey::CloseKept(moving)));
}

/// Not every owner reports back: a retained chat's close can fail, or find
/// its session changed, with nothing to tell the queue.
#[test]
fn a_turn_abandoned_without_settling_still_advances_the_queue() {
    let (mut app, first) = retry_close_fixture();
    let turn = queued_terminal(&mut app, first);
    let behind = queued_terminal(&mut app, first);
    app.queue_card_close(turn, true);
    app.queue_card_close(behind, true);
    drop(app.next_queued_card_close());
    assert!(app.terminal_close_pending(turn));

    drop(app.update(Message::DismissStatus));
    assert_eq!(
        app.terminal_close_state.queued.len(),
        1,
        "its owner still has it"
    );

    app.terminal_close_state.intent = None;
    drop(app.update(Message::DismissStatus));
    assert!(app.terminal_close_state.queued.is_empty());
    assert!(app.terminal_close_pending(behind));
}

/// The exit report can reach the app before the daemon's answer does. By the
/// time the removal commits the pane is gone, and nothing about it may still
/// count as a close the queue has to wait for.
#[test]
fn a_live_pane_closed_on_its_turn_hands_the_queue_on_when_its_exit_won_the_race() {
    let (mut app, first) = retry_close_fixture();
    let turn = queued_terminal(&mut app, first);
    let behind = queued_terminal(&mut app, first);
    app.queue_card_close(turn, true);
    app.queue_card_close(behind, true);
    drop(app.next_queued_card_close());
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the turn is running");
    assert_eq!(intent.card, turn);

    app.retire_ended_terminal(turn, 0, None, true);
    drop(app.update(Message::TerminalCloseFinished {
        card: turn,
        terminal: intent.terminal,
        proof: intent.proof.clone(),
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    drop(app.update(Message::CommitClose(turn)));

    assert!(!app.card_state(turn).unwrap().existence.is_open());
    assert!(!app.pane_close_owned(turn));
    assert!(
        !app.terminal_close_state.attempts.contains(&intent.terminal),
        "a settled close leaves no fence behind"
    );
    assert_eq!(
        app.terminal_close_state
            .intent
            .as_ref()
            .map(|intent| intent.card),
        Some(behind),
        "the pane behind it gets its turn"
    );
}

/// Between the daemon's answer and the commit there is nothing left to ask.
/// A second request could only come back about a pane already gone.
#[test]
fn a_second_close_while_the_removal_commits_asks_the_daemon_nothing() {
    let (mut app, first) = retry_close_fixture();
    drop(app.update(Message::CloseCard(first)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    drop(app.update(Message::TerminalCloseFinished {
        card: first,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    assert!(app.terminal_close_state.intent.is_none());
    drop(app.update(Message::CloseCard(first)));
    assert!(
        app.terminal_close_state.intent.is_none(),
        "no second request"
    );
    drop(app.update(Message::CommitClose(first)));
    assert!(!app.card_state(first).unwrap().existence.is_open());
}

/// Pressing Close again on a pane whose close is running starts nothing, and
/// leaves that close as it was.
#[test]
fn a_second_close_while_its_own_close_runs_starts_nothing() {
    let (mut app, card) = retry_close_fixture();
    drop(app.update(Message::CloseCard(card)));
    let running = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert_eq!(app.close_card_as(card, false, false).units(), 0);
    let after = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close still runs");
    assert_eq!(after.generation, running.generation);
    assert_eq!(after.pending, running.pending);
}

/// The same for an ended terminal, which is released rather than closed.
#[test]
fn a_second_close_while_its_own_release_runs_starts_nothing() {
    let (mut app, card) = retry_close_fixture();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    assert!(app.close_card_as(card, false, false).units() > 0);
    assert_eq!(app.terminal_close_state.completed_release, Some(card));
    assert_eq!(app.close_card_as(card, false, false).units(), 0);
}

/// A pane the daemon has closed but the workspace wouldn't remove is still
/// there, so its Close and Retry have to keep working.
#[test]
fn a_pane_refused_after_its_terminal_closed_can_be_closed_again() {
    let (mut app, first) = retry_close_fixture();
    let holder = queued_terminal(&mut app, first);
    drop(app.update(Message::CloseCard(first)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    let _ = app.workspace.request_close(holder).unwrap();

    app.retire_ended_terminal(first, 0, None, true);
    drop(app.update(Message::TerminalCloseFinished {
        card: first,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    assert!(app.card_state(first).unwrap().existence.is_open());
    let _ = app.workspace.cancel_close(holder);

    assert!(!app.pane_close_owned(first));
    drop(app.update(Message::CloseCard(first)));
    assert!(
        app.pane_close_owned(first),
        "Close runs again instead of doing nothing"
    );
}

/// Whether `card` is in sight: taking room in the strip and mounted.
fn in_sight(app: &Cagents, card: CardId) -> bool {
    app.workspace
        .geometry()
        .card(card)
        .is_some_and(|geometry| geometry.width() > 0.0)
        && app
            .workspace
            .visibility(card)
            .is_some_and(crate::workspace::VisibilityClass::is_mounted)
}

/// The app's own fixture of a pane whose close won't stop to ask.
fn closing_unasked() -> (Cagents, CardId) {
    let (mut app, card) = retry_close_fixture();
    app.settings.confirm_terminal_close = false;
    (app, card)
}

/// Closing a terminal pane that won't stop to ask takes it away before
/// the daemon has answered, and reserves nothing while it waits; the pane
/// and its terminal are removed for good only once the daemon has
/// answered.
#[test]
fn a_closed_terminal_pane_leaves_before_the_daemon_answers() {
    let (mut app, card) = closing_unasked();
    let neighbour = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    assert!(in_sight(&app, card));

    drop(app.update(Message::CloseCard(card)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert!(intent.pending, "the daemon has not answered");
    assert!(!in_sight(&app, card), "the pane has gone");
    assert_eq!(
        app.workspace.pending_close(),
        None,
        "waiting holds no removal another pane needs"
    );
    let next = app
        .workspace
        .focused()
        .expect("another pane has the keyboard");
    assert_ne!(next, card, "with the keyboard");
    assert_eq!(app.durable.focused, Some(next), "saved with it");
    assert!(in_sight(&app, next));
    assert!(in_sight(&app, neighbour));
    assert!(
        app.card_state(card).unwrap().existence.is_open(),
        "nothing is removed until the daemon answers"
    );
    assert!(!app.terminal_close_dialog_visible());

    drop(app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(app.workspace.card(card).is_none());
    assert!(app.terminal_close_state.hidden.is_empty());
    assert_eq!(app.workspace.focused(), Some(next));
    assert!(
        app.notices.entries.is_empty() && app.status.is_none(),
        "a close is not news"
    );
}

/// A close that may stop to ask whether to end what still runs keeps its
/// pane in sight until the daemon answers, so an active terminal never
/// vanishes and comes back with the question (#2068).
#[test]
fn a_terminal_close_that_may_ask_keeps_its_pane_until_the_daemon_answers() {
    let (mut app, card) = retry_close_fixture();
    assert!(app.asks(QUESTION));
    let _neighbour = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::CloseCard(card)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert!(intent.pending);
    assert!(in_sight(&app, card), "the pane stays while it may ask");
    assert_eq!(app.workspace.focused(), Some(card));

    drop(app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Active(Vec::new())),
    }));
    assert!(in_sight(&app, card));
    assert!(app.terminal_close_dialog_visible(), "it asks");
    assert_eq!(
        app.terminal_close_state
            .intent
            .as_ref()
            .unwrap()
            .restore_card,
        Some(card)
    );
}

/// A close that won't ask but finds its terminal changed, or kept by
/// processes it couldn't read, brings the pane back where it was, with
/// the keyboard, and the dialog that says what happened and what can be
/// done.
#[test]
fn a_terminal_close_that_finds_its_terminal_changed_or_unreadable_brings_its_pane_back() {
    let outcomes: [fn() -> CloseOutcome; 2] = [
        || CloseOutcome::Stale,
        || {
            CloseOutcome::Kept(KeptPane {
                reason: "a process could not be read".into(),
                unreadable: vec![UnreadableProcess::fixture(42, 100, "ssh-agent")],
            })
        },
    ];
    for outcome in outcomes {
        let (mut app, card) = closing_unasked();
        let neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        assert!(!in_sight(&app, card));

        let outcome = outcome();
        let label = format!("{outcome:?}");
        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(outcome),
        }));
        assert!(in_sight(&app, card), "{label}: the pane is back");
        assert_eq!(app.workspace.pending_close(), None, "{label}");
        assert!(app.terminal_close_state.hidden.is_empty(), "{label}");
        assert_eq!(app.workspace.focused(), Some(card), "{label}");
        assert!(app.terminal_close_dialog_visible(), "{label}: it says why");
        assert!(app.card_state(card).unwrap().existence.is_open(), "{label}");
        assert!(app.workspace.card(neighbour).is_some(), "{label}");
        assert_eq!(
            app.terminal_close_state
                .intent
                .as_ref()
                .unwrap()
                .restore_card,
            Some(card),
            "{label}: dismissing the dialog returns to the pane"
        );
    }
}

/// A close that won't ask but the daemon couldn't finish, as when it
/// can't be reached or can't yet say the terminal is gone, still closes
/// the pane. The release is owed with the workspace, under the authority
/// and consent the close had, and nothing is sent again meanwhile.
#[test]
fn an_unasked_close_the_daemon_cannot_finish_closes_and_owes_its_release() {
    let outcomes: [fn() -> CloseOutcome; 2] = [
        || CloseOutcome::Unreachable("reply lost".into()),
        || {
            CloseOutcome::Kept(KeptPane {
                reason: "the daemon couldn't say yet".into(),
                unreadable: Vec::new(),
            })
        },
    ];
    for outcome in outcomes {
        let (mut app, card) = closing_unasked();
        let neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        let source = terminal_source(&app, card);

        let outcome = outcome();
        let label = format!("{outcome:?}");
        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof.clone(),
            generation: intent.generation,
            outcome: Box::new(outcome),
        }));
        assert!(!in_sight(&app, card), "{label}: the pane stays gone");
        assert!(!app.terminal_close_dialog_visible(), "{label}");
        assert!(app.terminal_close_state.intent.is_none(), "{label}");
        assert!(app.terminal_close_state.attempts.is_empty(), "{label}");
        assert!(owed(&app, card).is_none(), "{label}: owed once it is gone");
        drop(app.update(Message::CommitClose(card)));
        assert!(
            !app.card_state(card).unwrap().existence.is_open(),
            "{label}"
        );
        assert!(app.workspace.card(neighbour).is_some(), "{label}");
        let release = owed(&app, card).expect("its release is owed");
        assert_eq!(release.source, source, "{label}");
        assert_eq!(release.proof.as_ref(), Some(&intent.proof), "{label}");
        assert_eq!(
            release.authority,
            Some(super::super::shared_views::TerminalCleanupAuthority::Local),
            "{label}"
        );
        assert!(release.allow_active, "{label}");
        assert!(!release.probe_only, "{label}");
        assert_eq!(
            app.terminal_release_in_flight(),
            None,
            "{label}: it is asked for again after a while, not at once"
        );
    }
}

/// A close given up some other way, with nothing left to answer for it,
/// still brings its pane back.
#[test]
fn a_pane_hidden_for_a_close_that_was_dropped_comes_back() {
    let (mut app, card) = closing_unasked();
    let _neighbour = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::CloseCard(card)));
    assert!(!in_sight(&app, card));
    app.terminal_close_state.intent = None;
    drop(app.update(Message::DismissStatus));
    assert!(in_sight(&app, card));
    assert!(app.terminal_close_state.hidden.is_empty());
    assert_eq!(app.workspace.focused(), Some(card));
}

/// A terminal that closes without a dialog keeps an update from taking the
/// window until the daemon has answered, whether it was running or had ended.
#[test]
fn an_update_waits_for_a_terminal_closing_out_of_sight() {
    for ended in [false, true] {
        let (mut app, card) = closing_unasked();
        let _neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        if ended {
            app.retire_ended_terminal(card, 0, None, true);
        }
        assert_eq!(app.window_update_blocker(), None);

        drop(app.update(Message::CloseCard(card)));
        assert!(!in_sight(&app, card), "the pane has gone");
        assert!(!app.other_modal_is_open(), "nothing on screen says so");
        assert!(app.window_update_blocker().is_some());

        app.terminal_close_state.intent = None;
        app.terminal_close_state.completed_release = None;
        assert_eq!(app.window_update_blocker(), None);
    }
}

/// An ended terminal's pane goes at once too when its release won't ask,
/// and stays gone if the release fails, which is then owed; one that may
/// ask stays.
#[test]
fn an_ended_terminal_pane_leaves_before_its_release_is_confirmed() {
    for released in [true, false] {
        let (mut app, card) = closing_unasked();
        let neighbour = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        app.retire_ended_terminal(card, 0, None, true);
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.terminal_close_state.completed_release, Some(card));
        assert!(!in_sight(&app, card), "the pane has gone");
        assert_ne!(app.workspace.focused(), Some(card));
        assert!(in_sight(&app, neighbour));

        let session = terminal_source(&app, card);
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(session.clone()),
            allow_active: true,
            result: if released {
                Ok(Box::new(CompletedCloseOutcome::Closed))
            } else {
                Err("the daemon went away".into())
            },
        }));
        assert!(!in_sight(&app, card), "the pane stays gone");
        drop(app.update(Message::CommitClose(card)));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.card(card).is_none());
        assert_ne!(app.workspace.focused(), Some(card));
        if released {
            assert!(owed(&app, card).is_none());
        } else {
            let release = owed(&app, card).expect("its release is owed");
            assert_eq!(release.source, session);
            assert_eq!(release.proof, None, "an ended terminal is released");
            assert!(release.allow_active);
            assert!(
                app.notices.entries.is_empty() && app.status.is_none(),
                "a release owed is not news"
            );
        }
    }

    let (mut app, card) = retry_close_fixture();
    let _neighbour = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    app.retire_ended_terminal(card, 0, None, true);
    drop(app.update(Message::CloseCard(card)));
    assert_eq!(app.terminal_close_state.completed_release, Some(card));
    assert!(
        in_sight(&app, card),
        "a release that may ask keeps its pane"
    );
}

/// A chat closed while a terminal's close waits on the daemon leaves at
/// once: the hidden terminal holds no removal the chat has to wait for.
/// The terminal's own close still finishes afterwards.
#[test]
fn a_chat_closed_while_a_terminal_closes_leaves_at_once() {
    let (mut app, terminal) = closing_unasked();
    // In the terminal's own strip.
    let directory = terminal_source(&app, terminal).launch.working_directory;
    let chat = crate::app::chat_ui::tests::live_chat_in(
        &mut app,
        crate::agent::Provider::Codex,
        &directory,
        Some("thread-beside-a-closing-terminal"),
    );
    assert!(
        app.workspace.order().any(|id| id == chat),
        "beside the terminal"
    );
    drop(app.update(Message::FocusCard(terminal)));
    assert!(in_sight(&app, terminal));
    drop(app.update(Message::CloseCard(terminal)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert!(intent.pending);
    assert!(!in_sight(&app, terminal));

    drop(app.update(Message::CloseCard(chat)));
    assert!(app.workspace.card(chat).is_none(), "the chat left at once");
    assert!(!app.card_state(chat).unwrap().existence.is_open());
    assert!(
        !app.terminal_close_state.queued.contains(chat),
        "nothing waits for the terminal"
    );
    assert!(!in_sight(&app, terminal), "the terminal is still hidden");
    assert!(app.workspace.is_hidden(terminal));

    drop(app.update(Message::TerminalCloseFinished {
        card: terminal,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    drop(app.update(Message::CommitClose(terminal)));
    assert!(app.workspace.card(terminal).is_none());
    assert!(!app.card_state(terminal).unwrap().existence.is_open());
    assert!(app.terminal_close_state.hidden.is_empty());
}

/// A hidden pane whose terminal closes while another pane's removal holds
/// the strip stays hidden, and is removed once that removal settles; it
/// never comes back for a refusal of its own making. Once it holds the
/// strip's removal itself, other panes wait for it as for any other.
#[test]
fn a_hidden_pane_whose_terminal_closed_waits_for_the_strip() {
    let (mut app, card) = closing_unasked();
    let other = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::CloseCard(card)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert!(app.workspace.is_hidden(card));
    // Another removal takes the strip meanwhile.
    app.workspace.request_close(other).unwrap();

    drop(app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    }));
    assert!(app.workspace.is_hidden(card), "it stays out of sight");
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(
        !app.notice_stands(NoticeKey::CloseKept(card)),
        "{:?}",
        super::super::tests::last_notice(&app)
    );

    let _ = app.workspace.cancel_close(other);
    drop(app.settle_close_queue());
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(card),
        "its removal goes ahead once the strip is free"
    );
    assert!(
        app.another_close_under_way(other),
        "and is waited for like any other"
    );
    drop(app.update(Message::CommitClose(card)));
    assert!(app.workspace.card(card).is_none());
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_state.hidden.is_empty());
}

/// A hidden pane whose close comes back with something to say waits for
/// a dialog another pane opened meanwhile, so the two never open
/// together; it comes back with its own once that one closes. That
/// includes a close the daemon carried out on a terminal another window
/// has since put in the pane, which keeps the pane and says so.
#[test]
fn a_hidden_pane_brings_its_report_back_after_another_dialog() {
    for replaced in [false, true] {
        let (mut app, card) = closing_unasked();
        let _other = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        app.resume_ui.open = true;
        assert!(app.modal_is_open());
        let outcome = if replaced {
            if let Some(CardKind::Terminal(session)) =
                app.card_state_mut(card).map(|state| &mut state.kind)
            {
                session.id = TerminalId::new();
            }
            CloseOutcome::Closed
        } else {
            CloseOutcome::Stale
        };

        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(outcome),
        }));
        assert!(
            app.workspace.is_hidden(card),
            "replaced={replaced}: it waits out of sight"
        );
        assert!(!app.terminal_close_dialog_visible(), "replaced={replaced}");

        let while_blocked = crate::app::terminal_output_tests::projections();
        drop(app.update(Message::ChatUi(chat_ui::Action::Tick)));
        assert_eq!(
            crate::app::terminal_output_tests::projections(),
            while_blocked
        );

        app.resume_ui.open = false;
        let before = crate::app::terminal_output_tests::projections();
        let message = if replaced {
            Message::Viewport {
                generation: app.workspace_view_generation,
                event: WorkspaceViewportEvent::Resized(900.0),
            }
        } else {
            Message::ChatUi(chat_ui::Action::Tick)
        };
        drop(app.update(message));
        assert_eq!(crate::app::terminal_output_tests::projections(), before + 1);
        assert!(
            !app.workspace.is_hidden(card),
            "replaced={replaced}: it is back"
        );
        assert!(
            app.terminal_close_dialog_visible(),
            "replaced={replaced}: with what happened"
        );
        assert!(
            app.terminal_close_state.held_answer.is_none(),
            "replaced={replaced}"
        );
    }
}

/// A hidden pane whose close ended as asked has nothing to bring back, so
/// it goes while another dialog is open rather than wait behind it. So
/// does one the daemon couldn't answer: it closes, owing its release.
#[test]
fn a_hidden_pane_closed_as_asked_goes_beside_another_dialog() {
    for outcome in [
        CloseOutcome::Closed,
        CloseOutcome::Unreachable("reply lost".into()),
    ] {
        let (mut app, card) = closing_unasked();
        let _other = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        app.resume_ui.open = true;
        let label = format!("{outcome:?}");
        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(outcome),
        }));
        assert!(
            app.terminal_close_state.held_answer.is_none(),
            "{label}: nothing waits"
        );
        assert!(
            app.terminal_close_state.intent.is_none(),
            "{label}: the close is over"
        );
        assert!(
            app.terminal_close_state.closed_cards.contains(&card),
            "{label}: and the pane goes"
        );
    }
}

/// A hidden pane that began to start while the daemon was asked comes back to
/// wait for that start, beside another dialog too. Kept until that dialog
/// closes, the answer would close what the start left. Pressed again, Close
/// waits still, rather than ask about the terminal from before the start.
#[tokio::test]
async fn a_hidden_pane_found_absent_while_it_starts_waits_for_the_start_at_once() {
    let (mut app, card) = closing_unasked();
    let _other = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::CloseCard(card)));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("the close is running");
    assert!(app.workspace.is_hidden(card));
    app.resume_ui.open = true;
    app.begin_terminal_start(card);
    drop(app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::NotHosted),
    }));
    assert!(app.terminal_close_state.held_answer.is_none());
    assert!(app.terminal_close_state.intent.is_none());
    assert!(app.close_held(card));
    assert!(!app.workspace.is_hidden(card), "it is back while it starts");
    assert!(app.terminal_close_dialog().is_none());

    app.resume_ui.open = false;
    drop(app.update(Message::CloseCard(card)));
    assert!(app.close_held(card));
    assert!(app.terminal_close_state.intent.is_none());

    drop(app.finish_terminal_start(card));
    assert!(!app.terminal_close_state.closed_cards.contains(&card));
    assert_eq!(carry_held_presses(&mut app).await, 1);
    assert!(
        app.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|again| again.pending && again.generation != intent.generation),
        "the daemon is asked again"
    );
}

/// A pane closed beside an active process, once the person confirmed it,
/// leaves while its own dialog shows the close under way. A close that
/// then finds its terminal changed brings it back with the report in that
/// dialog at once: the dialog it is shown in is not one it waits behind.
/// One the daemon couldn't answer stays closed, and owes its terminal the
/// stop the person confirmed.
#[test]
fn a_confirmed_active_close_comes_back_only_when_its_terminal_changed() {
    for outcome in [
        CloseOutcome::Unreachable("reply lost".into()),
        CloseOutcome::Stale,
    ] {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = true;
        let _other = queued_terminal(&mut app, card);
        drop(app.update(Message::FocusCard(card)));
        drop(app.update(Message::CloseCard(card)));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        assert!(in_sight(&app, card), "it stays while the daemon checks");
        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(CloseOutcome::Active(Vec::new())),
        }));
        assert!(app.terminal_close_dialog_visible(), "it asks");

        drop(app.update(Message::ConfirmTerminalClose));
        let intent = app
            .terminal_close_state
            .intent
            .clone()
            .expect("the close is running");
        assert!(intent.pending);
        assert!(app.workspace.is_hidden(card), "{outcome:?}: it leaves");
        assert!(
            app.terminal_close_dialog_visible(),
            "with the close under way"
        );
        let unreachable = matches!(outcome, CloseOutcome::Unreachable(_));
        drop(app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof.clone(),
            generation: intent.generation,
            outcome: Box::new(outcome.clone()),
        }));
        drop(app.settle_close_queue());
        assert!(
            app.terminal_close_state.held_answer.is_none(),
            "{outcome:?}: nothing waits"
        );
        if unreachable {
            assert!(app.workspace.is_hidden(card), "{outcome:?}: it stays gone");
            assert!(
                app.terminal_close_state.intent.is_none(),
                "{outcome:?}: nothing to say"
            );
            assert!(!app.terminal_close_dialog_visible());
            drop(app.update(Message::CommitClose(card)));
            assert!(!app.card_state(card).unwrap().existence.is_open());
            let release = owed(&app, card).expect("its release is owed");
            assert_eq!(release.proof.as_ref(), Some(&intent.proof));
            assert!(release.allow_active, "as the person confirmed");
            assert!(!release.probe_only);
        } else {
            assert!(!app.workspace.is_hidden(card), "{outcome:?}: it is back");
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert!(
                app.terminal_close_state
                    .intent
                    .as_ref()
                    .is_some_and(|intent| !intent.pending && intent.detail.is_some()),
                "{outcome:?}: with what happened"
            );
            assert!(owed(&app, card).is_none());
        }
    }
}

/// Nothing that leads to a pane reaches one hidden while it closes:
/// Ctrl+Tab passes over it, and a request to focus it, from the sidebar
/// or anywhere else, does nothing and says nothing.
#[test]
fn a_hidden_pane_is_not_a_place_to_go() {
    let (mut app, card) = closing_unasked();
    let other = queued_terminal(&mut app, card);
    let third = queued_terminal(&mut app, card);
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::FocusCard(other)));
    drop(app.update(Message::FocusCard(card)));
    drop(app.update(Message::CloseCard(card)));
    assert!(app.workspace.is_hidden(card));
    let focused = app.workspace.focused().unwrap();
    assert_ne!(focused, card);

    let ctrl_tab = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Tab),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::CTRL,
        text: None,
        repeat: false,
    };
    let mut reached = HashSet::new();
    for _ in 0..4 {
        drop(app.update(Message::KeyEvent {
            event: ctrl_tab.clone(),
            captured: false,
        }));
        let now = app.workspace.focused().unwrap();
        assert_ne!(now, card, "Ctrl+Tab passes over it");
        reached.insert(now);
    }
    assert_eq!(
        reached,
        HashSet::from([other, third]),
        "and every press still goes somewhere"
    );

    let before = app.workspace.focused();
    drop(app.update(Message::FocusCard(card)));
    assert_eq!(app.workspace.focused(), before);
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
    assert_eq!(app.workspace.focused(), before);
    assert!(
        app.status.is_none() && app.notices.entries.is_empty(),
        "nothing says a closed pane is pending removal"
    );

    // Shown another strip, as another worktree's, it is still closing and
    // still no place to go.
    let _ = app.workspace.remove_cards(&HashSet::from([card]));
    assert!(!app.workspace.is_hidden(card));
    let before = app.workspace.focused();
    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card })));
    drop(app.update(Message::FocusCard(card)));
    assert_eq!(app.workspace.focused(), before);
    assert!(
        app.status.is_none() && app.notices.entries.is_empty(),
        "{:?}",
        app.status
    );
}

/// A chat beside a closing terminal that is still starting is owed the
/// keyboard the terminal gave up, until its input is drawn.
#[test]
fn a_hidden_terminal_owes_the_keyboard_to_a_chat_still_starting() {
    let (mut app, card) = closing_unasked();
    let directory = terminal_source(&app, card).launch.working_directory;
    let (chat, _) = crate::app::chat_ui::tests::starting_chat_in(
        &mut app,
        crate::agent::Provider::Codex,
        &directory,
    );
    drop(app.update(Message::FocusCard(card)));
    let order: Vec<_> = app.workspace.shown().collect();
    let index = order.iter().position(|id| *id == card).unwrap();
    let neighbour = order
        .get(index + 1)
        .or_else(|| order.get(index.wrapping_sub(1)))
        .copied();
    assert_eq!(neighbour, Some(chat), "the chat takes over");
    assert!(app.owes_chat_input(chat));
    drop(app.update(Message::CloseCard(card)));
    assert_eq!(app.workspace.focused(), Some(chat));
    assert_eq!(app.input_focus.keyboard_owed, Some(chat));
}

/// Each takes the workspace's only removal once the daemon has answered, so
/// two asked at once would have one refused.
#[test]
fn ended_panes_closed_together_each_wait_their_turn() {
    let (mut app, first) = retry_close_fixture();
    let second = queued_terminal(&mut app, first);
    for card in [first, second] {
        app.retire_ended_terminal(card, 0, None, true);
    }
    app.chrome_ui.closing_group = vec![first, second];
    drop(app.close_pane_group());
    assert_eq!(app.terminal_close_state.completed_release, Some(first));
    assert!(app.terminal_close_in_progress(second));

    let session = terminal_source(&app, first);
    drop(app.update(Message::CompletedTerminalClosed {
        card: first,
        session: Box::new(session),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Closed)),
    }));
    drop(app.update(Message::CommitClose(first)));
    assert!(!app.card_state(first).unwrap().existence.is_open());
    assert_eq!(app.terminal_close_state.completed_release, Some(second));
    for card in [first, second] {
        assert!(
            !app.notice_stands(NoticeKey::CloseKept(card)),
            "neither pane was refused"
        );
    }
}

/// The message that starts a pane would be dropped behind a dialog, and the
/// pane reported as kept. The queue waits for the dialog instead.
#[test]
fn an_open_dialog_holds_the_queue_instead_of_turning_panes_away() {
    let (mut app, first) = retry_close_fixture();
    let behind = queued_terminal(&mut app, first);
    app.queue_card_close(behind, false);
    app.device_ui.open = true;
    drop(app.next_queued_card_close());
    assert_eq!(app.terminal_close_state.queued.len(), 1);
    assert!(app.status.is_none());

    app.device_ui.open = false;
    drop(app.update(Message::DismissStatus));
    assert_eq!(
        app.terminal_close_state
            .intent
            .as_ref()
            .map(|intent| intent.card),
        Some(behind)
    );
}

/// An update drops the message that starts the next pane, so the pane stays
/// queued until the update lets go.
#[test]
fn an_update_holds_the_queue_until_it_lets_go() {
    let (mut app, first) = retry_close_fixture();
    let behind = queued_terminal(&mut app, first);
    app.queue_card_close(behind, false);
    app.window_exit.update_prepared = true;
    drop(app.next_queued_card_close());
    assert_eq!(app.terminal_close_state.queued.len(), 1);
    assert!(app.terminal_close_state.intent.is_none());

    app.window_exit.update_prepared = false;
    drop(app.next_queued_card_close());
    assert_eq!(
        app.terminal_close_state
            .intent
            .as_ref()
            .map(|intent| intent.card),
        Some(behind)
    );
    assert!(app.status.is_none());
}

/// A pane told that it closes once the reader decides about unsaved changes
/// closes when they cancel, and when the question goes with its own pane.
#[test]
fn a_pane_behind_a_question_about_unsaved_changes_closes_once_that_ends() {
    for cancelled in [true, false] {
        let (mut app, first) = retry_close_fixture();
        let behind = queued_terminal(&mut app, first);
        super::super::tests::insert_dirty_repository(&mut app, first);
        drop(app.update(Message::CloseCard(first)));
        app.queue_card_close_behind(behind, first, false);
        drop(app.next_queued_card_close());
        assert!(app.close_waiting_its_turn(behind), "the question holds it");

        if cancelled {
            drop(app.update(Message::CancelRepositoryClose));
        } else {
            app.cards.remove(&first);
            drop(app.update(Message::DismissStatus));
        }
        assert!(app.dialogs.dirty_repository_close.is_none());
        assert!(app.terminal_close_state.queued.is_empty());
        assert_eq!(
            app.terminal_close_state
                .intent
                .as_ref()
                .map(|intent| intent.card),
            Some(behind),
            "cancelled {cancelled}"
        );
    }
}

/// A pane behind a discard dialog or in a group is spoken for, so Retry can't
/// replace its terminal and another pane's close has to wait.
#[test]
fn a_pane_waiting_in_a_dirty_close_or_a_group_is_owned() {
    let (mut app, first) = retry_close_fixture();
    let behind = queued_terminal(&mut app, first);
    let bystander = queued_terminal(&mut app, first);
    app.cards.insert(
        first,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(first))),
    );
    drop(app.update(Message::CloseCard(first)));
    app.dialogs
        .dirty_repository_close
        .as_mut()
        .unwrap()
        .remaining
        .push_back(behind);
    assert!(app.pane_close_owned(first));
    assert!(app.pane_close_owned(behind));
    assert!(!app.pane_close_owned(bystander));
    assert!(app.another_close_under_way(bystander));

    app.dialogs.dirty_repository_close = None;
    assert!(!app.pane_close_owned(behind));
    assert!(!app.another_close_under_way(bystander));

    app.chrome_ui.closing_group = vec![behind];
    assert!(app.pane_close_owned(behind));
    assert!(!app.another_close_under_way(behind));
    assert!(!app.pane_close_owned(bystander));
    assert!(app.another_close_under_way(bystander));
}

/// The commit reached a pane that's still closing, so nothing has been lost
/// until that close finishes without another one.
#[test]
fn a_delivered_commit_is_given_up_only_once_nothing_is_closing_the_pane() {
    let (mut app, first) = retry_close_fixture();
    app.workspace.request_close(first).unwrap();
    app.terminal_close_state
        .queued
        .update(Transition::CommitDelivered {
            card: first,
            reserved: Some(first),
        });
    app.terminal_close_state.completed_release = Some(first);
    drop(app.settle_close_queue());
    assert!(app.workspace.pending_close().is_some());

    app.terminal_close_state.completed_release = None;
    drop(app.settle_close_queue());
    assert!(app.workspace.pending_close().is_none());
    assert!(!app.terminal_close_state.queued.commit_delivered_for(first));
}

/// A close finishing after its first commit sends another, which the first
/// one's record mustn't cancel while it's on its way.
#[test]
fn a_fresh_commit_is_not_mistaken_for_the_delivered_one() {
    let (mut app, first) = retry_close_fixture();
    app.workspace.request_close(first).unwrap();
    app.terminal_close_state
        .queued
        .update(Transition::CommitDelivered {
            card: first,
            reserved: Some(first),
        });
    drop(app.request_card_removal(first));
    drop(app.settle_close_queue());
    assert!(app.workspace.pending_close().is_some());
}

/// Input stops while an update is being prepared, and a dropped commit is
/// never sent again, so its reservation would block every later Close.
#[test]
fn a_removal_dropped_for_an_update_is_given_up() {
    let (mut app, first) = retry_close_fixture();
    app.workspace.request_close(first).unwrap();
    app.terminal_close_state.closed_cards.insert(first);
    app.window_exit.update_prepared = true;
    drop(app.update(Message::CommitClose(first)));
    assert!(app.workspace.pending_close().is_none());
    assert!(app.card_state(first).unwrap().existence.is_open());
    assert!(!app.terminal_close_state.closed_cards.contains(&first));
    assert!(
        app.notice_stands(NoticeKey::CloseKept(first)),
        "the pane stays, so the reader is told"
    );
}

/// Discarding an edit is the close the reader asked for. A pane already
/// queued can't take its place while a message is on its way.
#[test]
fn a_discarded_edit_closes_ahead_of_the_panes_already_queued() {
    let (mut app, first) = retry_close_fixture();
    let behind = queued_terminal(&mut app, first);
    app.cards.insert(
        first,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(first))),
    );
    app.queue_card_close(behind, true);
    drop(app.update(Message::CloseCard(first)));
    assert!(app.dialogs.dirty_repository_close.is_some());
    drop(app.update(Message::DiscardAndCloseRepository(first)));
    assert!(app.dialogs.dirty_repository_close.is_none());
    assert_eq!(
        app.terminal_close_state
            .intent
            .as_ref()
            .map(|intent| intent.card),
        Some(first),
        "the discarded pane's close starts at once"
    );
    assert_eq!(
        app.terminal_close_state
            .queued
            .front()
            .map(|queued| queued.card),
        Some(behind)
    );
}

#[test]
fn panes_turned_away_together_are_reported_together() {
    let (mut app, first) = retry_close_fixture();
    let moving = [
        queued_terminal(&mut app, first),
        queued_terminal(&mut app, first),
    ];
    for card in moving {
        app.mark_pane_moving(card);
        app.queue_card_close(card, true);
    }
    drop(app.next_queued_card_close());
    assert!(app.terminal_close_state.queued.is_empty());
    assert!(
        moving
            .iter()
            .all(|card| !app.terminal_close_in_progress(*card))
    );
    assert_kept_reported(&mut app, &moving);
}

/// Every pane turned away says why under its own key, so none goes without a
/// word, and each report goes with its pane.
fn assert_kept_reported(app: &mut Cagents, cards: &[CardId]) {
    app.report_status_notice();
    for card in cards {
        assert!(
            app.notice_stands(NoticeKey::CloseKept(*card)),
            "the rest would go without a word about them"
        );
    }
}

#[test]
fn panes_turned_away_before_one_that_closes_are_still_reported() {
    let (mut app, first) = retry_close_fixture();
    let moving = [
        queued_terminal(&mut app, first),
        queued_terminal(&mut app, first),
    ];
    let next = queued_terminal(&mut app, first);
    for card in moving {
        app.mark_pane_moving(card);
        app.queue_card_close(card, true);
    }
    app.queue_card_close(next, true);
    drop(app.next_queued_card_close());
    assert!(app.pane_close_owned(next));
    assert_kept_reported(&mut app, &moving);
}

/// Another pane settling behind a refusal mustn't use up the group: the
/// dialog blocks workspace messages, so each pane would be dropped unasked.
#[test]
fn a_visible_dialog_holds_the_queue_until_it_is_dismissed() {
    let (mut app, first) = retry_close_fixture();
    let next = queued_terminal(&mut app, first);
    drop(app.update(Message::CloseCardUnasked(first)));
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    // The terminal changed, so the pane comes back with a report.
    drop(app.update(Message::TerminalCloseFinished {
        card: first,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Stale),
    }));
    assert!(app.terminal_close_dialog_visible());
    app.queue_card_close(next, true);
    drop(app.next_queued_card_close());
    assert_eq!(app.terminal_close_state.queued.len(), 1);
    assert!(app.status.is_none());
    drop(app.update(Message::CancelTerminalClose));
    assert!(app.terminal_close_state.queued.is_empty());
    assert!(app.pane_close_owned(next));
}

#[test]
fn a_close_with_nothing_to_settle_still_advances_the_queue() {
    let (mut app, first) = retry_close_fixture();
    let next = queued_terminal(&mut app, first);
    let unknown = CardId::new();
    app.terminal_close_state.closed_cards.insert(unknown);
    app.queue_card_close(next, true);
    drop(app.request_card_removal(unknown));
    assert!(!app.terminal_close_state.closed_cards.contains(&unknown));
    assert!(app.status.is_some());
    assert!(app.pane_close_owned(next), "the next pane got its turn");
    assert!(app.terminal_close_state.queued.is_empty());

    // A completed terminal's answer that arrives after its pane changed.
    let (mut app, first) = retry_close_fixture();
    let next = queued_terminal(&mut app, first);
    let mut replaced = terminal_source(&app, first);
    replaced.id = TerminalId::new();
    app.queue_card_close(next, true);
    drop(app.completed_terminal_closed(
        first,
        replaced.clone(),
        true,
        Ok(CompletedCloseOutcome::Closed),
    ));
    assert!(
        app.terminal_close_state.queued.is_empty(),
        "the queue moved on"
    );
    assert!(app.pane_close_owned(next));

    // A release the daemon couldn't complete closes its pane all the
    // same, owing the release, and the rest go on once it has gone.
    let (mut app, first) = retry_close_fixture();
    let next = queued_terminal(&mut app, first);
    let current = terminal_source(&app, first);
    app.queue_card_close(next, true);
    let reason = "the daemon closed the connection before responding";
    drop(app.completed_terminal_closed(first, current, true, Err(reason.into())));
    assert_eq!(app.terminal_close_state.completed_release, None);
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(first),
        "its removal goes ahead"
    );
    drop(app.update(Message::CommitClose(first)));
    assert!(!app.card_state(first).unwrap().existence.is_open());
    assert!(owed(&app, first).is_some());
    assert!(
        app.terminal_close_state.queued.is_empty(),
        "the queue moved on"
    );
    assert!(app.pane_close_owned(next));
}

#[test]
fn a_removal_refused_at_commit_still_advances_the_queue() {
    let (mut app, first) = retry_close_fixture();
    let next = queued_terminal(&mut app, first);
    app.terminal_close_state.closed_cards.insert(first);
    app.queue_card_close(next, true);
    // Nothing reserved this removal, so the workspace turns it down.
    drop(app.update(Message::CommitClose(first)));
    assert!(app.card_state(first).unwrap().existence.is_open());
    assert!(!app.terminal_close_state.closed_cards.contains(&first));
    assert!(
        app.terminal_close_state.queued.is_empty(),
        "the queue moved on"
    );
    assert!(app.pane_close_owned(next));
}

/// The dialog's popover keeps widget operations from the strip behind it, so
/// moving focus there would highlight one tab over another pane's contents.
/// The dialog names the pane instead, and the keyboard goes back on Dismiss.
#[test]
fn a_refusal_leaves_the_view_where_it_is() {
    let (mut app, first) = retry_close_fixture();
    let other = queued_terminal(&mut app, first);
    let _ = app.workspace.focus(first);
    app.workspace.take_widget_focus_request();
    app.set_residency(other, Residency::Hot);
    let state = app.card_state_mut(other).unwrap();
    let CardKind::Terminal(session) = &mut state.kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    drop(app.update(Message::CloseCard(other)));
    assert_eq!(app.workspace.focused(), Some(first), "still only checking");
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    assert_eq!(intent.card, other);
    drop(app.update(Message::TerminalCloseFinished {
        card: other,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Kept("The pane was kept.".into())),
    }));
    assert!(app.terminal_close_dialog_visible());
    assert_eq!(app.workspace.focused(), Some(first));
    assert_eq!(
        app.workspace.take_widget_focus_request(),
        None,
        "the next frame would take the keyboard from the dialog"
    );
    drop(app.update(Message::CancelTerminalClose));
    assert_eq!(app.workspace.focused(), Some(first));
}

#[test]
fn queued_close_keeps_its_original_terminal_when_completion_offers_retry() {
    let (mut app, first) = retry_close_fixture();
    let mut second = super::super::tests::terminal_card_state();
    let queued = second.id;
    second.kind = CardKind::Terminal(terminal_source(&app, first));
    let CardKind::Terminal(session) = &mut second.kind else {
        unreachable!();
    };
    session.id = TerminalId::new();
    Arc::make_mut(&mut app.durable).cards.push(second);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.settings.confirm_terminal_close = true;

    // Tasks stay unpolled: the request is owned, but no daemon is used.
    drop(app.update(Message::CloseCardUnasked(first)));
    assert!(app.terminal_close_pending(first));
    assert!(!app.terminal_close_dialog_visible());
    drop(app.update(Message::CloseCardUnasked(queued)));
    let queued_intent = QueuedCardClose {
        card: queued,
        unasked: true,
        preserve_source: false,
    };
    assert_eq!(
        app.terminal_close_state.queued.front(),
        Some(&queued_intent)
    );
    // Both clicks were taken, and neither pane has a dialog to say so.
    assert!(app.terminal_close_in_progress(first));
    assert!(app.terminal_close_in_progress(queued));

    // This is the same completion transition used by TerminalWake.
    app.retire_ended_terminal(queued, 0, None, false);
    app.cards.insert(queued, CardRuntime::Completed);
    let source = terminal_source(&app, queued);
    let residency = app.residency(queued).clone();
    assert!(app.ended_terminal(queued).is_some());
    assert!(app.pane_close_owned(queued));
    assert!(!app.terminal_start_in_flight(queued));
    drop(app.update(Message::RetryCard(queued)));
    assert_eq!(terminal_source(&app, queued), source);
    assert_eq!(*app.residency(queued), residency);
    assert!(matches!(
        app.cards.get(&queued),
        Some(CardRuntime::Completed)
    ));
    assert!(!app.terminal_start_in_flight(queued));
    assert_eq!(
        app.terminal_close_state.queued.front(),
        Some(&queued_intent)
    );
    assert!(app.terminal_close_pending(first));

    // A different completed pane still permits an explicit restart.
    let unrelated = super::super::tests::terminal_card_state();
    let other = unrelated.id;
    Arc::make_mut(&mut app.durable).cards.push(unrelated);
    app.retire_ended_terminal(other, 0, None, false);
    let old_other = terminal_source(&app, other).id;
    drop(app.update(Message::RetryCard(other)));
    assert_ne!(terminal_source(&app, other).id, old_other);
    assert!(app.terminal_start_in_flight(other));
    assert_eq!(terminal_source(&app, queued), source);
}

/// Retry can't relaunch a terminal whose release is under way, and a
/// release that fails doesn't hand the pane back to Retry either: the pane
/// closes, and the original terminal is owed its release.
#[test]
fn completed_release_owns_retry_through_a_failed_release() {
    let (mut app, card) = retry_close_fixture();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let source = terminal_source(&app, card);
    drop(app.update(Message::CloseCard(card)));
    assert!(app.terminal_close_pending(card));
    assert!(app.pane_close_owned(card));
    assert!(app.terminal_close_state.intent.is_none());
    drop(app.update(Message::CancelTerminalClose));
    drop(app.update(Message::RetryCard(card)));
    assert_eq!(terminal_source(&app, card), source);
    assert!(!app.terminal_start_in_flight(card));
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
    assert!(app.terminal_close_pending(card));

    // A reported failure closes the pane all the same, which keeps it
    // from Retry until it has gone.
    drop(app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source.clone()),
        allow_active: false,
        result: Err("fixture release unavailable".into()),
    }));
    assert!(!app.terminal_close_pending(card));
    assert!(app.pane_close_owned(card), "its removal holds it");
    drop(app.update(Message::RetryCard(card)));
    assert_eq!(terminal_source(&app, card), source);
    assert!(!app.terminal_start_in_flight(card));
    drop(app.update(Message::CommitClose(card)));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let release = owed(&app, card).expect("the original's release is owed");
    assert_eq!(release.source, source);
    assert!(
        !release.allow_active,
        "the person never said to stop what it ran"
    );
}

#[test]
fn a_completed_terminal_proven_gone_is_excluded_from_recently_closed() {
    use crate::workspace_model::views::TerminalRemovalBasis;

    let (mut app, card) = retry_close_fixture();
    let owner = terminal_source(&app, card).continuity.live_proof().unwrap();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let session = terminal_source(&app, card);
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(session),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::NotHostedWithBasis(
            super::super::shared_views::TerminalCleanupAuthority::Local.receipt(
                TerminalRemovalBasis::Absent {
                    owner,
                    latest_worker: None,
                    history_epoch: 0,
                },
            ),
        ))),
    }));
    assert!(app.terminal_close_state.proven_gone_cards.contains(&card));
}

#[test]
fn a_completed_terminal_offers_to_close_beside_unreadable_processes() {
    let (mut app, card) = retry_close_fixture();
    let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let source = terminal_source(&app, card);
    let process = UnreadableProcess::fixture(42, 100, "ssh-agent");
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source.clone()),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Kept {
            proof,
            kept: KeptPane {
                reason: "One process could not be read".into(),
                unreadable: vec![process.clone()],
            },
        })),
    }));
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(app.terminal_close_dialog_visible());
    assert!(intent.offers_leaving());
    assert!(!intent.active);
    assert!(app.card_state(card).unwrap().existence.is_open());

    drop(app.update(Message::ConfirmTerminalClose));
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(intent.pending);
    assert_eq!(intent.completed_source.as_ref(), Some(&source));
    assert_eq!(intent.leave, [process]);
    assert!(!intent.active);
}

#[test]
fn completed_close_confirmation_cancel_allows_a_fresh_explicit_retry() {
    let (mut app, card) = retry_close_fixture();
    let proof = terminal_source(&app, card).continuity.live_proof().unwrap();
    app.retire_ended_terminal(card, 0, None, false);
    app.cards.insert(card, CardRuntime::Completed);
    let source = terminal_source(&app, card);
    drop(app.update(Message::CloseCard(card)));
    drop(app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source.clone()),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Active(proof, Vec::new()))),
    }));
    assert!(app.terminal_close_dialog_visible());
    assert!(app.pane_close_owned(card));
    assert!(!app.terminal_close_pending(card));
    drop(app.update(Message::RetryCard(card)));
    assert_eq!(terminal_source(&app, card), source);
    assert!(!app.terminal_start_in_flight(card));

    drop(app.update(Message::CancelTerminalClose));
    assert!(!app.pane_close_owned(card));
    assert!(app.card_state(card).unwrap().existence.is_open());
    drop(app.update(Message::RetryCard(card)));
    let replacement = terminal_source(&app, card);
    assert_ne!(replacement.id, source.id);
    assert_eq!(replacement.predecessor, Some(source.id));
    assert_eq!(replacement.launch, source.launch);
    assert!(app.terminal_start_in_flight(card));
}

#[test]
fn cancelling_one_close_acquires_the_next_before_a_delayed_retry() {
    let (mut app, first) = retry_close_fixture();
    let mut second = super::super::tests::terminal_card_state();
    let queued = second.id;
    let CardKind::Terminal(session) = &mut second.kind else {
        unreachable!();
    };
    session.continuity = terminal_source(&app, first).continuity;
    Arc::make_mut(&mut app.durable).cards.push(second);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.settings.confirm_terminal_close = true;
    drop(app.update(Message::CloseCardUnasked(first)));
    drop(app.update(Message::CloseCardUnasked(queued)));
    assert_eq!(
        app.terminal_close_state.queued.front().unwrap().card,
        queued
    );
    app.retire_ended_terminal(queued, 0, None, false);
    app.cards.insert(queued, CardRuntime::Completed);
    let source = terminal_source(&app, queued);

    // The first owner declines, allowing its normal confirmation/Cancel.
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    drop(app.update(Message::TerminalCloseFinished {
        card: first,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Active(Vec::new())),
    }));
    assert!(app.terminal_close_dialog_visible());
    drop(app.update(Message::CancelTerminalClose));
    assert!(app.terminal_close_state.queued.is_empty());
    assert!(app.terminal_close_state.intent.is_none());
    assert!(app.terminal_close_pending(queued));
    assert!(app.pane_close_owned(queued));

    // The Cancel task is unpolled, so any other input can arrive before
    // its async release runs. Ownership must already fence this Retry.
    drop(app.update(Message::RetryCard(queued)));
    assert_eq!(terminal_source(&app, queued), source);
    assert!(!app.terminal_start_in_flight(queued));
    assert!(matches!(
        app.cards.get(&queued),
        Some(CardRuntime::Completed)
    ));
    drop(app.update(Message::CompletedTerminalClosed {
        card: queued,
        session: Box::new(source.clone()),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Closed)),
    }));
    assert!(app.terminal_close_state.closed_cards.contains(&queued));
    assert_eq!(terminal_source(&app, queued), source);
    assert!(!app.terminal_start_in_flight(queued));
    drop(app.update(Message::CommitClose(queued)));
    assert!(!app.card_state(queued).unwrap().existence.is_open());
    assert!(app.card_state(first).unwrap().existence.is_open());
}

/// An ended terminal's release that fails still closes its pane, owing
/// the release; one that answers for a terminal the pane no longer holds
/// closes nothing.
#[test]
fn completed_close_owes_a_failed_release_and_ignores_a_replaced_card() {
    let exited = |app: &mut Cagents, card: CardId| {
        app.set_residency(card, Residency::Hot);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!();
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(7),
                signal: None,
                occurred_at_unix_ms: 0,
            },
        };
        session.clone()
    };
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let source = exited(&mut app, card);
    let _pending = app.begin_card_close(card);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_pending(card));
    let _ = app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source.clone()),
        allow_active: true,
        result: Err("holder unavailable".into()),
    });
    assert!(!app.terminal_close_pending(card));
    assert!(app.terminal_close_state.closed_cards.contains(&card));
    let _ = app.update(Message::CommitClose(card));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        owed(&app, card).map(|release| &release.source),
        Some(&source)
    );

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let source = exited(&mut app, card);
    let _pending = app.begin_card_close(card);
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!();
    };
    session.id = TerminalId::new();
    let _ = app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Closed)),
    });
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(!app.terminal_close_state.closed_cards.contains(&card));
    assert!(owed(&app, card).is_none());
}

#[test]
fn completed_terminal_with_live_conversation_uses_fenced_close_confirmation() {
    for proven_gone in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.set_residency(card, Residency::Hot);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        let source = session.clone();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("paired"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let _ = app.begin_card_close(card);
        let opening = app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(source.clone()),
            allow_active: true,
            result: Ok(Box::new(CompletedCloseOutcome::Active(
                proof.clone(),
                Vec::new(),
            ))),
        });
        // A routine question opens on its answer, so Enter closes the pane.
        assert_eq!(
            super::super::tests::focused_element(app.terminal_close_dialog().unwrap(), opening),
            Some(confirm_id())
        );
        assert!(matches!(
            super::super::dialog_ui::tests::enter_control(
                app.terminal_close_dialog().unwrap(),
                confirm_id()
            ),
            Message::ConfirmTerminalClose
        ));
        assert!(app.card_state(card).unwrap().existence.is_open());
        let _ = app.update(Message::ConfirmTerminalClose);
        let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
        assert!(intent.pending);
        assert_eq!(intent.completed_source, Some(source));
        assert_eq!(intent.proof, proof);
        let outcome = if proven_gone {
            CloseOutcome::NotHostedWithBasis(app.terminal_cleanup_authority(card).receipt(
                crate::workspace_model::views::TerminalRemovalBasis::Absent {
                    owner: proof,
                    latest_worker: None,
                    history_epoch: 0,
                },
            ))
        } else {
            CloseOutcome::Closed
        };
        let _ = app.update(Message::TerminalCloseFinished {
            card,
            terminal: intent.terminal,
            proof: intent.proof,
            generation: intent.generation,
            outcome: Box::new(outcome),
        });
        assert!(app.terminal_close_state.closed_cards.contains(&card));
        assert_eq!(
            app.terminal_close_state.proven_gone_cards.contains(&card),
            proven_gone
        );
    }
}

#[test]
fn close_dialog_over_a_popup_restores_the_readers_keyboard_nav() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_residency(card, Residency::Hot);
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let source = session.clone();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("paired"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    app.notices
        .record(TransientNotice::warning(Raised::Background, "first"));
    app.core.set_keyboard_nav(true);
    let _ = app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices));
    assert!(app.chrome_ui.is_open());
    assert!(!app.core.keyboard_nav());

    // The completed close's confirmation arrives while the popup still
    // holds the shell's traversal aside.
    let _ = app.begin_card_close(card);
    let _ = app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Active(proof, Vec::new()))),
    });
    assert!(app.terminal_close_dialog().is_some());
    assert!(
        !app.core.keyboard_nav(),
        "the dialog owns Tab while it is open"
    );

    let _ = app.update(Message::CancelTerminalClose);
    assert!(app.terminal_close_state.intent.is_none());
    assert!(!app.chrome_ui.is_open());
    assert!(
        app.core.keyboard_nav(),
        "the reader's traversal survives the popup and the dialog"
    );
}

#[test]
fn completed_confirmation_cannot_close_a_relaunched_card() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    app.set_residency(card, Residency::Hot);
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    let original_continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("paired"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let proof = original_continuity.live_proof().unwrap();
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        },
    };
    let source = session.clone();
    let _ = app.begin_card_close(card);
    let _ = app.update(Message::CompletedTerminalClosed {
        card,
        session: Box::new(source),
        allow_active: true,
        result: Ok(Box::new(CompletedCloseOutcome::Active(proof, Vec::new()))),
    });
    let _ = app.update(Message::ConfirmTerminalClose);
    let intent = app.terminal_close_state.intent.as_ref().unwrap().clone();
    assert!(intent.pending);
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!()
    };
    session.continuity = original_continuity;
    let _ = app.update(Message::TerminalCloseFinished {
        card,
        terminal: intent.terminal,
        proof: intent.proof,
        generation: intent.generation,
        outcome: Box::new(CloseOutcome::Closed),
    });
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(!app.terminal_close_state.closed_cards.contains(&card));
    assert!(
        app.terminal_close_state
            .intent
            .as_ref()
            .unwrap()
            .detail
            .is_some()
    );
}

#[test]
fn an_invisible_pending_close_does_not_block_the_whole_workspace() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    app.core.set_keyboard_nav(true);
    let _close = app.begin_card_close(card);

    assert!(
        app.core.keyboard_nav(),
        "a hidden close keeps keyboard navigation"
    );
    assert!(app.terminal_close_pending(card));
    assert!(!app.modal_is_open());
    assert!(app.dialog().is_none());

    app.settings_ui.reset_confirm = true;
    assert!(
        app.dialog().is_some(),
        "a hidden close cannot mask another dialog"
    );
    app.settings_ui.reset_confirm = false;

    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    let (terminal, proof, generation) = (intent.terminal, intent.proof.clone(), intent.generation);
    app.core.set_keyboard_nav(false);
    let _dialog = app.terminal_close_finished(
        card,
        terminal,
        proof,
        generation,
        CloseOutcome::Active(Vec::new()),
    );
    assert!(app.modal_is_open());
    assert!(app.dialog().is_some());
    let _cancel = app.cancel_terminal_close();
    assert!(
        !app.core.keyboard_nav(),
        "dismissal keeps the reader's newer choice"
    );
}

#[test]
fn queued_login_cancellation_keeps_its_unasked_intent() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let first = app.workspace.focused().unwrap();
    let CardKind::Terminal(session) = &mut app.card_state_mut(first).unwrap().kind else {
        unreachable!();
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    app.settings.confirm_terminal_close = true;
    let _ = app.close_card_unasked(first);
    assert!(app.terminal_close_pending(first));

    let mut login_state = super::super::tests::terminal_card_state();
    let login = login_state.id;
    let CardKind::Terminal(session) = &mut login_state.kind else {
        unreachable!();
    };
    session.continuity = terminal_source(&app, first).continuity;
    let login_terminal = session.id;
    Arc::make_mut(&mut app.durable).cards.push(login_state);
    let _ = app.begin_card_close(login);
    let _ = app.close_card_unasked(login);

    assert_eq!(
        app.terminal_close_state.queued.front().copied(),
        Some(QueuedCardClose {
            card: login,
            unasked: true,
            preserve_source: false,
        }),
        "a later explicit cancellation upgrades a queued ordinary close"
    );
    app.terminal_close_state.intent = None;
    // Its pane comes back, and the queue moves on.
    drop(app.settle_close_queue());
    assert!(app.terminal_close_state.queued.is_empty());
    let next = app.terminal_close_state.intent.as_ref().unwrap();
    assert_eq!((next.card, next.terminal), (login, login_terminal));
    assert_eq!(
        next.proof,
        terminal_source(&app, login)
            .continuity
            .live_proof()
            .unwrap()
    );
    assert!(next.pending);
    assert!(!next.active);
}

fn settings_beside(app: &mut Cagents) -> CardId {
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    app.utility_card(&CardKind::Settings).unwrap()
}

fn waiting_notice(app: &Cagents, card: CardId) -> Option<String> {
    let key = Some(NoticeKey::CloseWaiting(card));
    app.status
        .iter()
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .find(|notice| notice.key == key)
        .map(|notice| notice.message.clone())
}

/// A Close that has to wait for another pane's says what it waits for,
/// and the notice goes once the close starts.
#[test]
fn a_close_queued_behind_another_says_what_it_waits_for() {
    let (mut app, first) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.terminal_close_state.completed_release = Some(first);
    drop(app.update(Message::CloseCard(settings)));
    assert!(app.card_state(settings).unwrap().existence.is_open());
    let title = app.card_state(first).unwrap().title.clone();
    let notice = waiting_notice(&app, settings).expect("the wait is reported");
    assert!(notice.contains(&title), "{notice}");
    assert!(notice.contains("terminal to stop"), "{notice}");

    app.terminal_close_state.completed_release = None;
    drop(app.next_queued_card_close());
    assert!(app.terminal_close_state.queued.is_empty());
    assert!(!app.close_waiting_its_turn(settings));
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(settings)
    );
    assert_eq!(waiting_notice(&app, settings), None);
    assert!(
        !app.notices
            .recent()
            .any(|entry| entry.notice.key == Some(NoticeKey::CloseWaiting(settings)))
    );
}

/// Two terminals titled alike are told apart in a notice by the number on
/// their tabs, and an untitled one is still named.
#[test]
fn a_notice_names_a_terminal_by_its_tab() {
    let (mut app, card) = retry_close_fixture();
    app.card_state_mut(card).unwrap().title = "zsh".into();
    app.chrome_ui.terminal_ordinals.insert(card, 2);
    app.chrome_ui.ambiguous_terminals.insert(card);
    let name = app.pane_name(card);
    assert!(name.starts_with("“zsh") && name.ends_with("(2)”"), "{name}");

    app.card_state_mut(card).unwrap().title.clear();
    let name = app.pane_name(card);
    assert!(name != "another pane" && !name.starts_with("“”"), "{name}");
}

/// A removal reserved for a pane whose commit never arrives would hold
/// every later close in the window. The pane waiting behind it says so,
/// and closing it again gives the stranded reservation up: that pane
/// stays open, and its late commit, if it ever comes, changes nothing.
#[test]
fn closing_again_stops_waiting_for_a_stranded_removal() {
    let (mut app, first) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.workspace.request_close(first).unwrap();
    drop(app.update(Message::CloseCard(settings)));
    assert!(app.card_state(settings).unwrap().existence.is_open());
    let notice = waiting_notice(&app, settings).expect("the wait is reported");
    assert!(notice.contains("again to close it now"), "{notice}");
    // Every Close control the pane shows stays pressable, its tab's and an
    // unavailable pane's own button alike, so the advice can be followed.
    assert!(app.close_waiting_its_turn(settings));
    assert!(app.terminal_close_in_progress(settings));
    assert!(app.close_control_enabled(settings));
    assert!(!app.close_waiting_its_turn(first));

    drop(app.update(Message::CloseCard(settings)));
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(settings)
    );
    assert!(app.terminal_close_state.queued.is_empty());
    // The given-up pane's late commit starts nothing of its own: no
    // terminal close, and no place in the queue.
    drop(app.update(Message::CommitClose(first)));
    assert!(app.card_state(first).unwrap().existence.is_open());
    assert!(app.terminal_close_state.intent.is_none());
    assert!(app.terminal_close_state.queued.is_empty());
    drop(app.update(Message::CommitClose(settings)));
    assert!(!app.card_state(settings).unwrap().existence.is_open());
    assert!(app.card_state(first).unwrap().existence.is_open());
    assert!(app.workspace.order().any(|card| card == first));
    assert!(app.terminal_close_state.intent.is_none());
    assert!(app.terminal_close_state.queued.is_empty());
    assert_eq!(waiting_notice(&app, settings), None);
}

/// A pane mid-close for a reason of its own is waited for however often
/// Close is pressed: only a stranded reservation is given up.
#[test]
fn closing_again_still_waits_for_a_close_that_is_running() {
    let (mut app, first) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.workspace.request_close(first).unwrap();
    app.terminal_close_state.completed_release = Some(first);
    for _ in 0..2 {
        drop(app.update(Message::CloseCard(settings)));
        assert_eq!(
            app.workspace
                .pending_close()
                .map(|pending| pending.unmounting),
            Some(first)
        );
        let notice = waiting_notice(&app, settings).expect("the wait is reported");
        assert!(!notice.contains("again to close it now"), "{notice}");
        assert!(app.close_waiting_its_turn(settings));
    }
    assert_eq!(app.terminal_close_state.queued.len(), 1);
}

/// A Close turned away by an update being prepared says why.
#[test]
fn a_close_during_update_preparation_says_why_it_waits() {
    let (mut app, _) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.window_exit.update_prepared = true;
    drop(app.update(Message::CloseCard(settings)));
    assert!(app.card_state(settings).unwrap().existence.is_open());
    let notice = &app.notices.recent().next().expect("it is said").notice;
    assert!(
        notice.message.contains("update is being prepared"),
        "{notice:?}"
    );
}

/// A Close behind a dialog says the dialog comes first.
#[test]
fn a_close_behind_a_dialog_says_the_dialog_comes_first() {
    let (mut app, _) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.settings_ui.reset_confirm = true;
    drop(app.update(Message::CloseCard(settings)));
    assert!(app.card_state(settings).unwrap().existence.is_open());
    assert!(app.workspace.pending_close().is_none());
    let notice = &app.notices.recent().next().expect("it is said").notice;
    assert!(notice.message.contains("open dialog first"), "{notice:?}");
}

/// A pane's Close pressed while a menu is open closes the menu and the
/// pane, rather than being swallowed by the menu.
#[test]
fn a_close_under_an_open_menu_closes_the_menu_and_the_pane() {
    let (mut app, _) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.notices
        .record(TransientNotice::warning(Raised::Background, "first"));
    drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
    assert!(app.chrome_ui.is_open());
    drop(app.update(Message::CloseCard(settings)));
    assert!(!app.chrome_ui.is_open());
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(settings)
    );
    drop(app.update(Message::CommitClose(settings)));
    assert!(!app.card_state(settings).unwrap().existence.is_open());
}
/// Closing the pane being renamed drops the rename and closes it.
#[test]
fn closing_the_pane_being_renamed_closes_it() {
    let (mut app, _) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    drop(app.update(Message::ChromeUi(chrome_ui::Action::Rename(settings))));
    assert!(app.chrome_ui.is_open());
    drop(app.update(Message::CloseCard(settings)));
    assert!(!app.chrome_ui.is_open());
    assert_eq!(
        app.workspace
            .pending_close()
            .map(|pending| pending.unmounting),
        Some(settings)
    );
}

/// Closing a pane while another is being renamed keeps that rename and
/// says, naming the pane, why it stays.
#[test]
fn a_close_during_another_rename_says_to_finish_it() {
    let (mut app, first) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    drop(app.update(Message::ChromeUi(chrome_ui::Action::Rename(first))));
    drop(app.update(Message::CloseCard(settings)));
    assert!(app.chrome_ui.is_open());
    assert!(app.workspace.pending_close().is_none());
    let notice = &app.notices.recent().next().expect("it is said").notice;
    assert!(notice.message.contains("rename first"), "{notice:?}");
    assert!(notice.message.contains("“Settings”"), "{notice:?}");
}

/// Given up while Settings was asked for again, the close's pending
/// reopen goes too: the next close that lands does not bring it back.
#[test]
fn a_given_up_close_forgets_its_reopen_request() {
    let (mut app, _) = retry_close_fixture();
    let settings = settings_beside(&mut app);
    app.workspace.request_close(settings).unwrap();
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert_eq!(app.reopen_utility, Some(CardKind::Settings));
    app.abandon_removal(settings);
    assert_eq!(app.reopen_utility, None);
}

#[test]
fn close_refusals_name_their_pane_and_fall_back_when_unnamed() {
    let named = super::super::shared_views::pane_kept(Some("“zsh · repo”"));
    assert_eq!(
        named,
        "“zsh · repo” couldn't be removed right now, so it was kept. Close it again."
    );
    let unnamed = super::super::shared_views::pane_kept(None);
    assert_eq!(
        unnamed,
        "This pane couldn't be removed right now, so it was kept. Close it again."
    );

    let (mut app, card) = retry_close_fixture();
    let expected_name = app
        .notice_pane_name(card)
        .expect("named terminal card has a notice pane name");
    app.shared_removal_refused(card);
    let notice = app.status.as_ref().expect("refusal sets status notice");
    assert_eq!(notice.key, Some(NoticeKey::CloseKept(card)));
    assert!(
        notice.message.contains(&expected_name),
        "expected pane name {expected_name} in {:?}",
        notice.message
    );

    // Empty and whitespace-only non-terminal titles must return None rather than empty quotes.
    for blank in ["", "   "] {
        let unnamed_card = CardId::new();
        std::sync::Arc::make_mut(&mut app.durable)
            .cards
            .push(CardState {
                id: unnamed_card,
                generation: 0,
                title: blank.to_owned(),
                width_fraction: 0.5,
                existence: crate::model::Existence::Open,
                kind: CardKind::Settings,
            });
        assert_eq!(
            app.notice_pane_name(unnamed_card),
            None,
            "blank title {blank:?} must map to None"
        );
        assert_eq!(app.notice_pane_subject(unnamed_card), "This pane");
    }
}

#[test]
fn close_kept_notices_retire_when_transfer_or_terminal_start_settles() {
    // 1. Transferring: CloseKept stands while transfer is pending and retires
    // on both acknowledgement and rejection.
    for acknowledged in [true, false] {
        let (mut app, card) = retry_close_fixture();
        let op = uuid::Uuid::new_v4();
        let scope = crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new());
        app.shared_views.requested_transfers.insert(
            op,
            super::super::shared_views::RequestedTransfer {
                card,
                created_channel: None,
            },
        );
        drop(app.update(Message::CloseCard(card)));
        assert!(
            app.notice_stands(NoticeKey::CloseKept(card)),
            "transferring close refusal must stand"
        );
        let expected_name = app.notice_pane_name(card).unwrap();
        let message = app
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::CloseKept(card)))
            .map(|entry| entry.notice.message.clone())
            .expect("CloseKept recorded in notice log");
        assert!(message.contains(&expected_name), "{message}");
        assert!(message.contains("is moving to a channel"), "{message}");

        if acknowledged {
            app.acknowledge_view_edit(scope, Some(op));
        } else {
            app.reject_pane_transfer(op, "conflict".into());
        }
        assert!(
            !app.notice_stands(NoticeKey::CloseKept(card)),
            "acknowledged={acknowledged}: CloseKept must retire once transfer settles"
        );
        if !acknowledged {
            assert!(
                app.notices
                    .recent()
                    .any(|entry| entry.notice.message == "Could not move pane"),
                "rejection notice must remain after CloseKept retires"
            );
        }
    }

    let (mut app, card) = retry_close_fixture();
    // 2. Negative check: replacing a conditioned CloseKept with an unconditioned
    // CloseKept (e.g. pane_kept) keeps the unconditioned notice intact even
    // when condition resolution runs, and retiring a conditioned CloseKept
    // while still undrained in `self.status` clears it too.
    app.report_close_kept_while(
        card,
        super::super::notices::CloseKeptCondition::UpdatePrepared,
        TransientNotice::warning(Raised::Background, "undrained update refusal"),
    );
    app.window_exit.update_prepared = false;
    app.resolve_card_notices();
    assert!(
        !app.notice_stands(NoticeKey::CloseKept(card)),
        "undrained status CloseKept must retire once UpdatePrepared clears"
    );

    app.shared_views.registry_unavailable = true;
    app.shared_views.held_ended.insert(card);
    app.report_close_kept_while(
        card,
        super::super::notices::CloseKeptCondition::ViewsConnecting,
        TransientNotice::warning(Raised::Background, "still connecting"),
    );
    app.report_status_notice();
    assert!(app.notice_stands(NoticeKey::CloseKept(card)));
    app.shared_views.held_ended.remove(&card);
    assert!(!app.shared_views_unanswered());
    app.resolve_card_notices();
    assert!(
        !app.notice_stands(NoticeKey::CloseKept(card)),
        "CloseKept(ViewsConnecting) must retire once views finish connecting"
    );

    app.shared_removal_refused(card);
    app.report_status_notice();
    assert!(app.notice_stands(NoticeKey::CloseKept(card)));
    app.resolve_terminal_notices(card);
    app.resolve_card_notices();
    assert!(
        app.notice_stands(NoticeKey::CloseKept(card)),
        "unconditioned CloseKept must stay while the pane remains open"
    );

    // 3. Refused close for a pane not currently shown locally names the pane
    // from the kept view entry (falling past whitespace user_title to agent_title)
    // and survives resolve_card_notices().
    let mut app = super::super::tests::context_inspector_test_app(false);
    let offscreen_state = super::super::tests::terminal_card_state();
    let offscreen_card = offscreen_state.id;
    let scope = crate::workspace_model::views::Scope::Channel(crate::model::ChannelId::new());
    app.workspace_model
        .views
        .push(crate::workspace_model::views::View {
            scope: scope.clone(),
            revision: 1,
            panes: vec![crate::workspace_model::views::Pane {
                id: offscreen_card,
                title: "Fallback title".to_owned(),
                user_title: Some("   ".to_owned()),
                agent_title: Some("Build shell".to_owned()),
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: offscreen_state.kind,
                scope: None,
            }],
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        });
    app.report_refused_close(&scope, uuid::Uuid::new_v4(), offscreen_card, None, "busy");
    app.resolve_card_notices();
    let kept_elsewhere = app
        .notices
        .recent()
        .find(|entry| {
            entry
                .notice
                .message
                .contains("couldn't be removed everywhere")
        })
        .map(|entry| entry.notice.message.clone())
        .expect("unshown pane_kept_elsewhere notice must survive resolve_card_notices");
    assert!(
        kept_elsewhere.contains("“Build shell”"),
        "expected pane title in {kept_elsewhere}"
    );
}

#[test]
fn a_close_that_another_users_process_outlives_says_it_cannot_be_stopped() {
    use crate::terminal::ipc::{LostProcess, ProcessStart};

    let process = |proved| LostProcess {
        process: ProcessStart {
            pid: 4242,
            start: 100,
        },
        name: "sudo".into(),
        command: "sudo journalctl -f".into(),
        proved,
    };
    let detail = format_unconfirmed_exited_detail("", &[process(true)]);
    assert!(detail.contains("run as another user"), "{detail}");
    assert!(detail.contains("- sudo (PID 4242)\n"), "{detail}");
    let detail = format_unconfirmed_exited_detail("", &[process(false)]);
    assert!(!detail.contains("another user"), "{detail}");
}

#[test]
fn a_process_left_running_is_named_without_its_whole_command() {
    use crate::terminal::ipc::{LostProcess, ProcessStart};

    for (name, command, said) in [
        ("MainThread", "node server.js s3cret", "node server.js"),
        ("node", "/usr/bin/node server.js s3cret", "node server.js"),
        ("MainThread", "/opt/my tools/app s3cret", "MainThread"),
        ("app", "/opt/my tools/app s3cret", "app"),
    ] {
        let process = LostProcess {
            process: ProcessStart {
                pid: 4242,
                start: 100,
            },
            name: name.into(),
            command: command.into(),
            proved: false,
        };
        assert_eq!(lost_process_name(&process).as_deref(), Some(said));
    }
}

#[test]
fn unconfirmed_exited_terminal_brings_pane_back_names_processes_and_offers_leave_running() {
    use crate::terminal::ipc::{LostProcess, ProcessStart};

    let lingering = vec![
        LostProcess {
            process: ProcessStart {
                pid: 4242,
                start: 100,
            },
            name: "sleep".into(),
            command: "sleep 60".into(),
            proved: false,
        },
        LostProcess {
            process: ProcessStart {
                pid: 4243,
                start: 101,
            },
            name: "worker".into(),
            command: "python3 worker.py".into(),
            proved: false,
        },
    ];
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };

    // 1. Ended pane path: CompletedCloseOutcome::Unconfirmed brings the pane
    // back (does NOT silently close into releasing_terminals) and opens
    // LeaveTerminalProcessesRunning naming the lingering processes.
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut ended_state = super::super::tests::terminal_card_state();
    let ended_card = ended_state.id;
    let ended_session = match &mut ended_state.kind {
        CardKind::Terminal(session) => {
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 0,
                },
            };
            session.clone()
        }
        _ => unreachable!(),
    };
    Arc::make_mut(&mut app.durable).cards.push(ended_state);
    app.terminal_close_state.hidden.insert(ended_card);
    drop(app.completed_terminal_closed(
        ended_card,
        ended_session,
        false,
        Ok(CompletedCloseOutcome::Unconfirmed {
            proof: proof.clone(),
            reason: "Terminal process cleanup remains unconfirmed".into(),
            processes: lingering.clone(),
        }),
    ));
    assert!(
        !app.terminal_close_state.hidden.contains(&ended_card),
        "ended pane with unconfirmed lingering processes must come back"
    );
    assert!(
        app.durable.releasing_terminals.is_empty(),
        "must not silently close into infinite background releasing_terminals"
    );
    let intent = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("close dialog must open");
    assert!(intent.offers_leaving());
    assert!(intent.abandon_exited);
    assert_eq!(
        intent.question(),
        dialog_ui::Question::LeaveTerminalProcessesRunning
    );
    assert_eq!(intent.title(), "Close pane and leave 2 processes running?");
    assert!(intent.body().contains("- sleep (PID 4242)\n"));
    assert!(intent.body().contains("- worker (PID 4243)\n"));
    assert!(
        !intent.body().contains("can't reach this terminal"),
        "daemon answered; must not misreport unreachable"
    );

    // Clicking "Close anyway" transitions to an abandon_exited close attempt.
    drop(app.confirm_terminal_close());
    let pending = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("intent stays active while abandoning");
    assert!(pending.pending);
    assert!(pending.abandon_exited);
    assert!(pending.detail.is_none());

    // 2. Live pane path: CloseOutcome::Unconfirmed (even when allow_active was
    // true) brings the pane back with LeaveTerminalProcessesRunning instead of
    // conflating with Unreachable or silently closing.
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut live_state = super::super::tests::terminal_card_state();
    let live_card = live_state.id;
    let live_session = match &mut live_state.kind {
        CardKind::Terminal(session) => {
            session.continuity = TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            };
            session.clone()
        }
        _ => unreachable!(),
    };
    Arc::make_mut(&mut app.durable).cards.push(live_state);
    app.terminal_close_state.intent = Some(CloseIntent {
        card: live_card,
        terminal: live_session.id,
        proof: proof.clone(),
        completed_source: None,
        saved_source: Some(live_session.clone()),
        probe_only: false,
        generation: 7,
        restore_card: None,
        pending: true,
        active: false,
        detail: None,
        running: Vec::new(),
        unreadable: Vec::new(),
        leave: Vec::new(),
        lingering: Vec::new(),
        abandon_exited: false,
        allow_active: true,
        unconfirmed: false,
        leaves_running: false,
        belongs_to_chat: false,
        restore_keyboard_nav: false,
    });
    app.terminal_close_state.hidden.insert(live_card);
    drop(app.terminal_close_finished(
        live_card,
        live_session.id,
        proof.clone(),
        7,
        CloseOutcome::Unconfirmed {
            reason: "Terminal process cleanup remains unconfirmed".into(),
            processes: vec![lingering[0].clone()],
        },
    ));
    assert!(!app.terminal_close_state.hidden.contains(&live_card));
    assert!(app.durable.releasing_terminals.is_empty());
    let intent = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("live unconfirmed close must open dialog");
    assert!(intent.offers_leaving());
    assert!(intent.abandon_exited);
    assert!(!intent.unconfirmed);
    assert_eq!(intent.title(), "Close pane and leave sleep running?");
    assert!(intent.body().contains("- sleep (PID 4242)\n"));

    // 3. Failure paths after clicking "Close anyway" (Active, refused, Stale)
    // must reset abandon_exited and keep the pane honestly instead of
    // looping or queuing releasing_terminals.
    let make_abandoning =
        |app: &mut Cagents, card: CardId, session: &TerminalSession, generation: u64| {
            app.terminal_close_state.intent = Some(CloseIntent {
                card,
                terminal: session.id,
                proof: proof.clone(),
                completed_source: Some(session.clone()),
                saved_source: None,
                probe_only: false,
                generation,
                restore_card: None,
                pending: true,
                active: false,
                detail: None,
                running: Vec::new(),
                unreadable: Vec::new(),
                leave: Vec::new(),
                lingering: lingering.clone(),
                abandon_exited: true,
                allow_active: true,
                unconfirmed: false,
                leaves_running: false,
                belongs_to_chat: false,
                restore_keyboard_nav: false,
            });
            app.terminal_close_state.hidden.insert(card);
        };

    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut state = super::super::tests::terminal_card_state();
    let card = state.id;
    let session = match &mut state.kind {
        CardKind::Terminal(s) => {
            s.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 0,
                },
            };
            s.clone()
        }
        _ => unreachable!(),
    };
    Arc::make_mut(&mut app.durable).cards.push(state);
    // 3a. Active resets abandon_exited so confirming "Close" won't loop back to AbandonExitedTerminal.
    make_abandoning(&mut app, card, &session, 1);
    drop(app.terminal_close_finished(
        card,
        session.id,
        proof.clone(),
        1,
        CloseOutcome::Active(Vec::new()),
    ));
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(!intent.abandon_exited);
    assert!(intent.lingering.is_empty());
    assert!(intent.active);
    assert_eq!(intent.question(), dialog_ui::Question::CloseActiveTerminal);

    // 3b. A daemon that answers and won't let it go keeps the pane, and says so.
    make_abandoning(&mut app, card, &session, 2);
    drop(app.terminal_close_finished(
        card,
        session.id,
        proof.clone(),
        2,
        not_abandoned("the root process still runs"),
    ));
    assert!(!app.terminal_close_state.hidden.contains(&card));
    assert!(app.durable.releasing_terminals.is_empty());
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(!intent.abandon_exited);
    assert!(!intent.unconfirmed);
    assert_eq!(intent.title(), "Pane kept");
    assert_eq!(intent.question(), dialog_ui::Question::TerminalPaneKept);

    // 3c. Stale on abandon_exited also keeps the pane cleanly (no releasing_terminals).
    make_abandoning(&mut app, card, &session, 3);
    drop(app.terminal_close_finished(card, session.id, proof.clone(), 3, CloseOutcome::Stale));
    assert!(!app.terminal_close_state.hidden.contains(&card));
    assert!(app.durable.releasing_terminals.is_empty());
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(!intent.abandon_exited);
    assert_eq!(intent.title(), "Pane kept");

    // 3d. "Keep pane" (CancelTerminalClose) clears intent and allows re-closing,
    // and dont_ask_again for CloseActiveTerminal still asks LeaveTerminalProcessesRunning.
    drop(app.apply_setting_input(SettingsField::Confirm(QUESTION), "false".into()));
    assert!(!app.asks(QUESTION));
    drop(app.completed_terminal_closed(
        card,
        session.clone(),
        true,
        Ok(CompletedCloseOutcome::Unconfirmed {
            proof: proof.clone(),
            reason: "unconfirmed".into(),
            processes: Vec::new(),
        }),
    ));
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(intent.offers_leaving());
    assert!(intent.abandon_exited);
    assert!(!intent.body().contains("(unconfirmed)"));
    drop(app.cancel_terminal_close());
    assert!(app.terminal_close_state.intent.is_none());
    assert!(!app.terminal_close_state.attempts.contains(&session.id));
}

#[test]
fn rejected_abandon_exited_clears_attempt_fence_for_subsequent_close() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let mut state = super::super::tests::terminal_card_state();
    let card = state.id;
    let session = match &mut state.kind {
        CardKind::Terminal(session) => {
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            };
            session.clone()
        }
        _ => unreachable!(),
    };
    Arc::make_mut(&mut app.durable).cards.push(state);
    drop(app.completed_terminal_closed(
        card,
        session.clone(),
        false,
        Ok(CompletedCloseOutcome::Unconfirmed {
            proof: proof.clone(),
            reason: "Terminal process cleanup remains unconfirmed".into(),
            processes: Vec::new(),
        }),
    ));
    drop(app.confirm_terminal_close());
    let generation = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("abandon_exited close should be pending")
        .generation;
    assert!(app.terminal_close_state.attempts.contains(&session.id));

    drop(app.terminal_close_finished(
        card,
        session.id,
        proof,
        generation,
        not_abandoned("Only a terminal whose root process has already exited"),
    ));
    assert!(
        !app.terminal_close_state.attempts.contains(&session.id),
        "rejected abandon_exited must clear the attempt fence immediately"
    );
    let intent = app.terminal_close_state.intent.as_ref().unwrap();
    assert!(!intent.pending);
    assert!(!intent.abandon_exited);
    assert!(intent.detail.is_some());
}

#[test]
fn kept_terminal_report_right_aligns_dismiss_at_dialog_edge() {
    let (mut app, card) = retry_close_fixture();
    drop(app.begin_card_close(card));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("close intent");
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Kept("The terminal is still starting.".to_owned().into()),
    ));
    let dialog = super::super::dialog_ui::overlay(
        app.terminal_close_dialog()
            .expect("kept-terminal report dialog"),
        None,
        1.0,
    );
    let window = cosmic::iced::Size::new(1200.0, 900.0);
    let (_, _, _, dismiss) =
        super::super::dialog_ui::tests::action_geometry(dialog, window, &cancel_id());
    let edge = (window.width + 560.0) / 2.0 - space::L;
    assert!(
        (dismiss.x + dismiss.width - edge).abs() < 1.0,
        "Dismiss must sit at the dialog's right edge ({edge}), got {}",
        dismiss.x + dismiss.width
    );
}

/// The question names what closing stops, and says no less than before when
/// that isn't known.
#[test]
fn closing_a_terminal_names_what_runs_in_it() {
    for (running, says) in [
        (
            &["npm run dev"][..],
            "npm run dev is still running in this terminal. Closing stops it.",
        ),
        (
            &["npm run dev", "vim"],
            "npm run dev and vim are still running in this terminal. Closing stops them.",
        ),
        (
            &["sleep", "sleep"],
            "2 × sleep are still running in this terminal. Closing stops them.",
        ),
        (&[], "Closing stops what is still running in this terminal."),
    ] {
        let (mut app, card) = retry_close_fixture();
        drop(app.begin_card_close(card));
        let intent = app.terminal_close_state.intent.clone().unwrap();
        drop(app.terminal_close_finished(
            card,
            intent.terminal,
            intent.proof,
            intent.generation,
            CloseOutcome::Active(running.iter().map(|name| (*name).to_owned()).collect()),
        ));
        let texts = crate::app::chat_ui::tests::texts(
            app.terminal_close_dialog().unwrap(),
            iced::Size::new(900.0, 980.0),
        );
        assert!(texts.iter().any(|text| text == says), "{texts:?}");
    }
    assert_eq!(
        super::stops_running(&["claude".into()], true).unwrap(),
        "claude is still running in this terminal. Closing stops it, and anything the chat it belongs to still runs."
    );
}

#[test]
fn active_terminal_close_copy_branches_for_standalone_shell_vs_chat_terminal() {
    let (mut app, card) = retry_close_fixture();
    drop(app.begin_card_close(card));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("close intent");
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Active(Vec::new()),
    ));
    let standalone = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("active close intent");
    assert!(!standalone.belongs_to_chat);
    assert_eq!(
        standalone.body(),
        "Closing stops what is still running in this terminal."
    );
    assert!(!standalone.body().contains("chat it belongs to"));

    let (mut app, card) = retry_close_fixture();
    if let Some(CardKind::Terminal(session)) = app.card_state_mut(card).map(|c| &mut c.kind) {
        session.launch.program = "claude".into();
    }
    drop(app.begin_card_close(card));
    let intent = app
        .terminal_close_state
        .intent
        .clone()
        .expect("close intent");
    drop(app.terminal_close_finished(
        card,
        intent.terminal,
        intent.proof,
        intent.generation,
        CloseOutcome::Active(Vec::new()),
    ));
    let agent = app
        .terminal_close_state
        .intent
        .as_ref()
        .expect("active agent close intent");
    assert!(agent.belongs_to_chat);
    assert_eq!(
        agent.body(),
        "Closing stops what this terminal, or the chat it belongs to, is still running."
    );

    // Ending an agent held up until the person answers, whose work another
    // chat may wait for, says both.
    let lines = |app: &Cagents| {
        crate::app::chat_ui::tests::texts(
            app.terminal_close_dialog().unwrap(),
            iced::Size::new(900.0, 980.0),
        )
        .join("\n")
    };
    const WAITS: &str = "Its agent is waiting for your answer.";
    let asked = lines(&app);
    assert!(!asked.contains(WAITS) && !asked.contains(crate::app::chat_close::HANDED_OUT));
    app.sidebar_state.set_card_activity(
        card,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Approval,
        ),
    );
    let mut child =
        crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
    child.id = crate::model::AgentId::from_uuid(card.as_uuid());
    child.origin = crate::agent_execution::Origin::Child {
        parent: crate::agent_execution::Lineage(TerminalId::new()),
    };
    app.workspace_model.agents.push(child);
    let asked = lines(&app);
    assert!(asked.contains(WAITS) && asked.contains(crate::app::chat_close::HANDED_OUT));
}

#[test]
fn lingering_process_copy_states_plain_user_impact() {
    use crate::terminal::ipc::{LostProcess, ProcessStart};

    let empty = format_unconfirmed_exited_detail("unconfirmed", &[]);
    assert!(!empty.contains("prove"), "{empty}");
    assert!(empty.contains("background processes"), "{empty}");

    let process = LostProcess {
        process: ProcessStart {
            pid: 4242,
            start: 100,
        },
        name: "worker".into(),
        command: "python3 worker.py".into(),
        proved: false,
    };
    let listed = format_unconfirmed_exited_detail("unconfirmed", &[process]);
    assert!(!listed.contains("prove"), "{listed}");
    assert!(listed.contains("won't be stopped"), "{listed}");
}

/// A terminal whose start is under way.
fn starting_terminal() -> (Cagents, CardId) {
    let (mut app, card) = retry_close_fixture();
    app.cards.insert(card, CardRuntime::Loading);
    if let Some(CardState {
        kind: CardKind::Terminal(session),
        ..
    }) = app.card_state_mut(card)
    {
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
    }
    app.terminal_adoption.begin_start(card);
    assert!(app.pending_terminal_spawn(card));
    (app, card)
}

/// The notice of the one press that waits.
fn held_notice(app: &Cagents) -> Option<&TransientNotice> {
    app.status
        .iter()
        .chain(app.notices.recent().map(|entry| &entry.notice))
        .find(|notice| matches!(notice.key, Some(NoticeKey::HeldPress(_))))
}

/// Carries out the presses that wait no longer, as the app does after every
/// update. How many it did.
pub(in crate::app) async fn carry_held_presses(app: &mut Cagents) -> usize {
    use cosmic::iced::futures::StreamExt;
    let task = app.settle_held_presses();
    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return 0;
    };
    let mut carried = 0;
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(cosmic::Action::App(message @ Message::HeldPress(_))) =
            action
        {
            drop(app.update(message));
            carried += 1;
        }
    }
    carried
}

#[tokio::test]
async fn closing_a_starting_terminal_waits_for_its_start() {
    let (mut app, card) = starting_terminal();
    drop(app.update(Message::CloseCard(card)));
    assert!(app.close_held(card));
    assert!(app.terminal_close_in_progress(card), "its tab says so");
    assert!(app.presses_held(), "an update waits for it");
    let message = &held_notice(&app).unwrap().message;
    assert!(
        message.ends_with("will close once it has started."),
        "{message}"
    );

    // Its notice is where it is called off, so it isn't put away.
    drop(app.update(Message::DismissAllNotices));
    assert!(held_notice(&app).is_some());

    // Pressed again it waits still, once.
    drop(app.update(Message::CloseCard(card)));
    assert_eq!(carry_held_presses(&mut app).await, 0);
    assert!(app.close_held(card));

    // A question or an open menu keeps it until it is gone.
    drop(app.finish_terminal_start(card));
    app.window_exit.update_prepared = true;
    assert_eq!(carry_held_presses(&mut app).await, 0);
    assert!(app.close_held(card));
    app.window_exit.update_prepared = false;

    // It goes through Close itself, which finds the terminal running and
    // looks for what it runs.
    retry_close_proof(&mut app, card);
    assert_eq!(carry_held_presses(&mut app).await, 1);
    assert!(!app.close_held(card));
    assert!(held_notice(&app).is_none());
    assert!(
        app.terminal_close_state
            .intent
            .as_ref()
            .is_some_and(|intent| intent.card == card)
    );
    assert_eq!(carry_held_presses(&mut app).await, 0, "once");
}

#[tokio::test]
async fn a_held_close_ends_with_its_terminal_or_when_called_off() {
    let (mut app, card) = starting_terminal();
    drop(app.update(Message::CloseCard(card)));
    let Some(NoticeKey::HeldPress(id)) = held_notice(&app).unwrap().key else {
        unreachable!();
    };
    drop(app.update(Message::HeldPress(
        super::super::held_press::Action::CallOff(id),
    )));
    assert!(!app.close_held(card));
    assert!(held_notice(&app).is_none());
    drop(app.finish_terminal_start(card));
    retry_close_proof(&mut app, card);
    assert_eq!(carry_held_presses(&mut app).await, 0);
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.terminal_close_state.intent.is_none());

    // Another terminal in the same pane isn't the one that was closed.
    let (mut app, card) = starting_terminal();
    drop(app.update(Message::CloseCard(card)));
    assert!(app.close_held(card));
    if let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind {
        session.id = TerminalId::new();
    }
    drop(app.finish_terminal_start(card));
    assert_eq!(carry_held_presses(&mut app).await, 0);
    assert!(!app.close_held(card));
    assert!(held_notice(&app).is_none());
    assert!(app.card_state(card).unwrap().existence.is_open());
}

/// Close anyway, which a daemon that can't be reached doesn't refuse: the pane
/// closes, and the daemon is asked to let the terminal go once it answers,
/// stopping nothing.
#[test]
fn close_anyway_closes_while_the_service_cant_be_reached() {
    let (mut app, card) = retry_close_fixture();
    let intent = {
        let mut intent = routing_intent(false, Some(terminal_source(&app, card)));
        intent.card = card;
        intent.terminal = terminal_source(&app, card).id;
        intent.proof = terminal_continuity(app.card_state(card))
            .unwrap()
            .live_proof()
            .unwrap();
        intent.pending = true;
        intent.generation = 1;
        intent.allow_active = true;
        intent.abandon_exited = true;
        intent
    };
    let (terminal, proof) = (intent.terminal, intent.proof.clone());
    app.terminal_close_state.attempts.insert(terminal);
    app.terminal_close_state.intent = Some(intent);
    drop(app.terminal_close_finished(
        card,
        terminal,
        proof.clone(),
        1,
        abandon_failed(crate::control::ControlError::Connect(
            std::io::ErrorKind::ConnectionRefused.into(),
        )),
    ));
    assert!(app.terminal_close_state.intent.is_none(), "nothing to say");
    assert!(!app.terminal_close_state.attempts.contains(&terminal));
    drop(app.update(Message::CommitClose(card)));
    let [release] = app.durable.releasing_terminals.as_slice() else {
        panic!("{:?}", app.durable.releasing_terminals);
    };
    assert_eq!((release.card, release.source.id), (card, terminal));
    assert_eq!(release.proof, Some(proof));
    assert!(release.abandon);
    assert!(!release.allow_active, "a version before this stops nothing");

    // A daemon that answered it won't is another matter.
    assert!(matches!(
        abandon_failed(crate::control::ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            message: "its root process still runs".into(),
            retryable: false,
        }),
        CloseOutcome::Kept(_)
    ));
}
