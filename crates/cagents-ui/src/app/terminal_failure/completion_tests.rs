use super::*;
#[test]
fn closed_retry_failure_settles_start_without_reinstalling_a_failed_card() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let terminal = session.id;
    app.card_state_mut(card).unwrap().existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: None,
        },
    };
    app.cards.remove(&card);
    drop(app.update_terminal_failure(Action::RetryFinished {
        card,
        operation,
        terminal,
        result: Err("late raw error".into()),
    }));
    assert!(!app.terminal_start_in_flight(card));
    assert!(!app.cards.contains_key(&card));
    assert!(!app.terminal_failure.attempts.contains_key(&card));
}
#[test]
fn retry_success_adopts_surface_and_retires_launching_phase() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.durable.cards[0].id;
    app.lifecycle.register(
        card,
        Exposure::Visible,
        Residency::Hydrating { epoch: 1 },
        Instant::now(),
    );
    drop(app.retry_card(card));
    let operation = app.terminal_failure.attempts[&card].operation;
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        unreachable!()
    };
    let mut session = session.clone();
    let terminal = session.id;
    // A successfully attached terminal may already have exited. The
    // accepted surface must preserve that final screen and real exit.
    session.continuity = TerminalContinuity::Exited {
        last_exit: crate::model::TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 42,
        },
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
            spawned: false,
            save_failure: None,
        })),
    }));
    assert!(!app.terminal_start_in_flight(card));
    assert!(!app.terminal_failure.attempts.contains_key(&card));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    assert!(app.ended_terminal(card).is_some());
}
