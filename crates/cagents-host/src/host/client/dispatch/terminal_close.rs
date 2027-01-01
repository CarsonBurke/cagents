//! Closing a terminal once its processes are proved to have stopped.

use super::*;

/// What a pane saw of the terminal it asks to close, checked under the lock
/// that selects the terminal's handle.
#[derive(Default)]
pub(super) struct Cleanup {
    pub(super) source: Option<(
        crate::model::TerminalSession,
        crate::workspace_model::views::TerminalRemovalBasis,
    )>,
    pub(super) capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
}

pub(super) fn shutdown(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    terminal_id: TerminalId,
) -> Result<RequestOutcome, ProtocolError> {
    let (handle, source) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.ensure_retention_available(&[terminal_id])?;
        (
            state.presentation.history_handle(client_id, terminal_id)?,
            state.terminals[&terminal_id].session.clone(),
        )
    };
    let paired = terminal_close_pair(host, terminal_id, &handle)?;
    let pin = retention_pin_generation(host, terminal_id);
    drop(shared);
    let close = reserve_terminal_close(
        host,
        terminal_id,
        &handle,
        &source,
        paired.as_ref(),
        pin,
        CloseBasis::Attached,
    )?;
    // Explicit shutdown permits active work, but still needs the same
    // inspected family cleanup proof as a checked close. A plain worker
    // hangup/join cannot certify release of its original holder.
    match handle.close_checked(true) {
        crate::terminal_ipc::TerminalCloseResult::Closed => {}
        crate::terminal_ipc::TerminalCloseResult::Active => {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Terminal process cleanup remains unconfirmed; its original owner is retained",
                true,
            ));
        }
        crate::terminal_ipc::TerminalCloseResult::Unknown(detail)
        | crate::terminal_ipc::TerminalCloseResult::Unconfirmed { reason: detail, .. } => {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                detail,
                true,
            ));
        }
    }
    host.close_terminal_attention(terminal_id, Some(&handle));
    if let Some(paired) = paired {
        crate::host::chat::close_terminal_actor(host, terminal_id, &paired)?;
    }
    finish_terminal_close(host, close)?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn release_completed(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    session: crate::model::TerminalSession,
    allow_active: bool,
    cleanup: &Cleanup,
) -> Result<RequestOutcome, ProtocolError> {
    let reported_end = matches!(
        session.continuity,
        crate::model::TerminalContinuity::Exited { .. }
            | crate::model::TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_),
                ..
            }
    );
    // A failed shared pane can still name its previously observed
    // worker even though it never received an exit status. Allow
    // that exact source to recheck a status-less cleanup.
    let captured_recheck = !allow_active && cleanup.source.is_some() && cleanup.capture.is_some();
    if !reported_end && !captured_recheck {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Only an ended terminal result may be retired",
            false,
        ));
    }
    let (handle, paired, source, running) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_cleanup_source(&state, cleanup.source.as_ref())?;
        state.ensure_retention_available(&[session.id])?;
        let (handle, running) = match state.terminals.get(&session.id) {
            None => {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The completed terminal is no longer available; absence does not confirm cleanup",
                    true,
                ));
            }
            Some(record)
                if record.session.launch == session.launch
                    && if reported_end {
                        record.handle.awaiting_natural_cleanup() || record.handle.is_completed()
                    } else {
                        session.continuity.can_resume_live(state.proof())
                            && record.handle.observed_exit_without_status()
                    } =>
            {
                (record.handle.clone(), false)
            }
            // Its root ended, but jobs it started still hold the
            // terminal open (#7761): it closes as a running one,
            // asking first while they run. The worker's own sight of
            // that exit, not the pane's report, admits it, so a stale
            // release never reaches a relaunched root.
            Some(record)
                if reported_end
                    && record.handle.root_exited()
                    && record.session.same_terminal(&session) =>
            {
                (record.handle.clone(), true)
            }
            Some(_) => {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "The terminal changed or still owns work; nothing was closed",
                    false,
                ));
            }
        };
        let paired = state
            .chats
            .get(&session.id)
            .map(|record| {
                if !record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|expected| handle.same_worker(expected))
                    || (record.session().launch.provider != crate::agent::Provider::Codex
                        && !record.owns_execution_console())
                    || !record.session().terminal.as_ref().is_some_and(|terminal| {
                        terminal.id == session.id && terminal.launch == session.launch
                    })
                {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "The completed terminal no longer identifies its native conversation",
                        false,
                    ));
                }
                Ok(record.handle())
            })
            .transpose()?;
        (
            handle,
            paired,
            state.terminals[&session.id].session.clone(),
            running,
        )
    };
    let pin = retention_pin_generation(host, session.id);
    if paired.as_ref().is_some_and(|handle| handle.owns_work()) && !allow_active {
        return Ok((
            ServerResponse::TerminalCloseChecked {
                terminal_id: session.id,
                outcome: crate::terminal_ipc::TerminalCloseResult::Active,
            },
            Vec::new(),
            false,
        ));
    }
    drop(shared);
    let close = reserve_terminal_close(
        host,
        session.id,
        &handle,
        &source,
        paired.as_ref(),
        pin,
        CloseBasis::Saved(cleanup.capture.as_ref()),
    )?;
    if running {
        let outcome = handle.close_checked(allow_active);
        match &outcome {
            crate::terminal_ipc::TerminalCloseResult::Closed => {
                host.close_terminal_attention(session.id, Some(&handle));
                if let Some(paired) = paired {
                    crate::host::chat::close_terminal_actor(host, session.id, &paired)?;
                }
                finish_terminal_close(host, close)?;
            }
            crate::terminal_ipc::TerminalCloseResult::Active => {
                withdraw_terminal_close(host, close);
            }
            crate::terminal_ipc::TerminalCloseResult::Unknown(_)
            | crate::terminal_ipc::TerminalCloseResult::Unconfirmed { .. } => {}
        }
        return Ok((
            ServerResponse::TerminalCloseChecked {
                terminal_id: session.id,
                outcome,
            },
            Vec::new(),
            false,
        ));
    }
    // A pane can record its root's exit before terminal cleanup is
    // confirmed (for example, redirected-I/O jobs outliving PTY EOF).
    // Recheck or actively stop proved lingering jobs before touching
    // its paired actor; a status-less exit (`!reported_end`) stays
    // strictly read-only per `observed_exit_without_status`.
    let outcome = if reported_end {
        handle.close_retained_cleanup(allow_active, close.deadline)
    } else {
        match handle.confirm_retained_cleanup(close.deadline) {
            Ok(()) => crate::terminal_ipc::TerminalCloseResult::Closed,
            Err(detail) => crate::terminal_ipc::TerminalCloseResult::Unknown(detail),
        }
    };
    match &outcome {
        crate::terminal_ipc::TerminalCloseResult::Closed => {
            if let Some(paired) = paired {
                crate::host::chat::close_terminal_actor(host, session.id, &paired)?;
            }
            handle.shutdown().map_err(send_error)?;
            host.close_terminal_attention(session.id, Some(&handle));
            finish_terminal_close(host, close)?;
        }
        crate::terminal_ipc::TerminalCloseResult::Active => {
            withdraw_terminal_close(host, close);
        }
        crate::terminal_ipc::TerminalCloseResult::Unknown(_)
        | crate::terminal_ipc::TerminalCloseResult::Unconfirmed { .. } => {}
    }
    Ok((
        ServerResponse::TerminalCloseChecked {
            terminal_id: session.id,
            outcome,
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn abandon_exited(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
    session: crate::model::TerminalSession,
    basis: Option<crate::workspace_model::views::TerminalRemovalBasis>,
    capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
) -> Result<RequestOutcome, ProtocolError> {
    let cleanup_source = basis.map(|basis| (session.clone(), basis));
    let (handle, paired, source) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_cleanup_source(&state, cleanup_source.as_ref())?;
        state.ensure_retention_available(&[session.id])?;
        let handle = match state.terminals.get(&session.id) {
            None => {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The exited terminal is no longer hosted",
                    true,
                ));
            }
            Some(record)
                if record.session.same_terminal(&session)
                    && (record.handle.root_exited()
                        || record.handle.awaiting_natural_cleanup()
                        || record.handle.is_completed()) =>
            {
                record.handle.clone()
            }
            Some(_) => {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Only a terminal whose root process has already exited may be closed leaving lingering processes running",
                    false,
                ));
            }
        };
        let paired = state
            .chats
            .get(&session.id)
            .map(|record| {
                if !record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|expected| handle.same_worker(expected))
                    || (record.session().launch.provider != crate::agent::Provider::Codex
                        && !record.owns_execution_console())
                    || !record.session().terminal.as_ref().is_some_and(|terminal| {
                        terminal.id == session.id && terminal.launch == session.launch
                    })
                {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "The exited terminal no longer identifies its native conversation",
                        false,
                    ));
                }
                Ok(record.handle())
            })
            .transpose()?;
        (handle, paired, state.terminals[&session.id].session.clone())
    };
    let pin = retention_pin_generation(host, session.id);
    if paired.as_ref().is_some_and(|handle| handle.owns_work()) {
        return Ok((
            ServerResponse::TerminalCloseChecked {
                terminal_id: session.id,
                outcome: crate::terminal_ipc::TerminalCloseResult::Active,
            },
            Vec::new(),
            false,
        ));
    }
    drop(shared);
    let close = reserve_terminal_close(
        host,
        session.id,
        &handle,
        &source,
        paired.as_ref(),
        pin,
        CloseBasis::Saved(capture.as_ref()),
    )?;
    let outcome = handle.abandon_exited_terminal(close.deadline);
    match &outcome {
        crate::terminal_ipc::TerminalCloseResult::Closed => {
            host.close_terminal_attention(session.id, Some(&handle));
            if let Some(paired) = paired {
                crate::host::chat::close_terminal_actor(host, session.id, &paired)?;
            }
            finish_terminal_close(host, close)?;
        }
        crate::terminal_ipc::TerminalCloseResult::Active => {
            withdraw_terminal_close(host, close);
        }
        crate::terminal_ipc::TerminalCloseResult::Unknown(_)
        | crate::terminal_ipc::TerminalCloseResult::Unconfirmed { .. } => {}
    }
    Ok((
        ServerResponse::TerminalCloseChecked {
            terminal_id: session.id,
            outcome,
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn close_checked(
    host: &SharedHost,
    client_id: ClientId,
    shared: Option<Shared<'_>>,
    terminal_id: TerminalId,
    allow_active: bool,
    inventory_close: bool,
    cleanup: &Cleanup,
) -> Result<RequestOutcome, ProtocolError> {
    let (handle, source) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_cleanup_source(&state, cleanup.source.as_ref())?;
        state.ensure_retention_available(&[terminal_id])?;
        (
            if inventory_close && cleanup.source.is_some() {
                // The exact source was verified under this lock. A
                // bulk close has no presentation subscription.
                state.terminals[&terminal_id].handle.clone()
            } else {
                state.presentation.history_handle(client_id, terminal_id)?
            },
            state.terminals[&terminal_id].session.clone(),
        )
    };
    let paired = terminal_close_pair(host, terminal_id, &handle)?;
    let pin = retention_pin_generation(host, terminal_id);
    drop(shared);
    let close = reserve_terminal_close(
        host,
        terminal_id,
        &handle,
        &source,
        paired.as_ref(),
        pin,
        if cleanup.source.is_none() && !inventory_close {
            CloseBasis::Attached
        } else {
            CloseBasis::Saved(cleanup.capture.as_ref())
        },
    )?;
    let outcome = if cleanup.source.is_some()
        && !allow_active
        && paired.as_ref().is_some_and(|actor| actor.owns_work())
    {
        crate::terminal_ipc::TerminalCloseResult::Active
    } else {
        handle.close_checked(allow_active)
    };
    if outcome == crate::terminal_ipc::TerminalCloseResult::Closed {
        host.close_terminal_attention(terminal_id, Some(&handle));
        if let Some(paired) = paired {
            crate::host::chat::close_terminal_actor(host, terminal_id, &paired)?;
        }
        finish_terminal_close(host, close)?;
    } else if outcome == crate::terminal_ipc::TerminalCloseResult::Active {
        withdraw_terminal_close(host, close);
    }
    Ok((
        ServerResponse::TerminalCloseChecked {
            terminal_id,
            outcome,
        },
        Vec::new(),
        false,
    ))
}
