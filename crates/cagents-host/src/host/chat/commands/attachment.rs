//! A client's attachment to a chat: what it sees, acknowledges and holds.

use super::*;

pub(super) fn attach(
    host: &SharedHost,
    client: ClientId,
    session: crate::chat::Session,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(response) = upgrade_resolution::attach(host, client, &session)? {
        return Ok(response);
    }
    // Until a client's change of account has ended, the conversation's new
    // process is closed again if it doesn't open it, and may lack the settings
    // it had. Moves the service makes itself stay attachable so a window can
    // line up input while the new process initializes.
    let moving = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.account_moves.iter().any(|(original, moved)| {
            *moved == session.id && state.account_move_deadlines.contains_key(original)
        })
    };
    if moving {
        return Err(retryable_unavailable(
            "Native chat ownership is changing; retry its normal attach after the transition finishes",
        ));
    }
    native_recovery::reconnect_held_agent(host, session.id)?;
    validate_proof(session.proof.as_ref(), host.proof())?;
    if host.chat_presentation().is_close_only(session.id) {
        retained_actor::recover_cleanup_attachment_for_start(host, &session)
            .map_err(setup_error)?;
    }
    let missing = !host.chat_presentation().contains(session.id) && {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        !state.chats.contains_key(&session.id) && !state.chat_handoffs.contains_key(&session.id)
    };
    // Its start has reserved it and not published it yet. To say that it isn't
    // here would tell a window to stop asking for it.
    if missing
        && host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .chat_spawning
            .contains_key(&session.id)
    {
        return Err(retryable_unavailable(crate::chat::OWNERSHIP_CHANGING));
    }
    if missing && !floor_history::recover_attachment(host, &session).map_err(unavailable)? {
        if let Some(response) = capacity::restore_automation_history(host, client, &session)? {
            return Ok(response);
        }
        return capacity::restore_saved_history(host, client, session);
    }
    // A live actor remains attachable after account removal. A stopped
    // actor cannot resume with that home, so expose the same recovery
    // choice without creating a replacement process.
    let stopped_launch = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        validate_proof(session.proof.as_ref(), state.proof())?;
        if state.chat_spawning.contains_key(&session.id) {
            return Err(retryable_unavailable(crate::chat::OWNERSHIP_CHANGING));
        }
        state
            .chats
            .get(&session.id)
            .filter(|record| record.handle().is_completed())
            .map(|record| record.session().launch.clone())
    };
    if let Some(launch) = stopped_launch {
        check_launch_account(&launch)?;
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    validate_proof(session.proof.as_ref(), state.proof())?;
    if state.chat_spawning.contains_key(&session.id) {
        return Err(retryable_unavailable(crate::chat::OWNERSHIP_CHANGING));
    }
    if let Some(receipt) = state.chat_handoffs.get_mut(&session.id) {
        receipt.validate_source(&session)?;
        receipt.subscribers.entry(client).or_insert(false);
        return Ok(ServerResponse::ChatAttached {
            session: receipt.source.clone(),
            snapshot: receipt.snapshot(),
        });
    }
    let record = state.chats.get_mut(&session.id).ok_or_else(|| {
        unavailable("Exact native chat not found; no replacement process was spawned")
    })?;
    let actual_id = record.handle().session_id();
    if record.session().launch.provider != session.launch.provider
        || record.session().launch.recipe != session.launch.recipe
        || (session.launch.session_id.is_some() && session.launch.session_id != actual_id)
    {
        return Err(error(
            "Native chat recovery identity does not match the hosted conversation",
        ));
    }
    let attachment = record.subscribe(client);
    state.sync_claude_settings_watch(session.id);
    drop(state);
    let response = current_session_snapshot(host, attachment.0, attachment.1, attachment.2)?;
    if let ServerResponse::ChatAttached {
        session: attached, ..
    } = &response
    {
        announce_exited_queues_after_attach(host, client, &session, attached, attachment.2);
    }
    Ok(response)
}

pub(super) fn detach(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(result) = host.chat_presentation().detach_attached(client, chat_id) {
        let outcome = result?;
        host.services()
            .sandbox_approvals()
            .detach_client(client, chat_id);
        if outcome.recheck_history_readers {
            host.recheck_history_readers();
        }
        if !outcome.has_subscribers {
            host.claude_settings().unwatch(chat_id);
        }
        #[cfg(target_os = "macos")]
        if client != crate::host::agent_execution::EXECUTION_CLIENT {
            super::super::capacity::provider_retirement::wake();
        }
        // A message waiting behind what this window held may go now.
        if host.held_followups().set_held(chat_id, client, false) {
            crate::host::agent_execution::mailbox::wake(host);
        }
        return Ok(ServerResponse::Detached);
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
        receipt.require_attached(client)?;
        receipt.detach(client);
        return Ok(ServerResponse::Detached);
    }
    let record = attached_mut(&mut state, client, chat_id)?;
    if record.detach(client) {
        state.recheck_history_readers();
    }
    state
        .services
        .sandbox_approvals()
        .detach_client(client, chat_id);
    state.sync_claude_settings_watch(chat_id);
    let released = state.held_followups.set_held(chat_id, client, false);
    drop(state);
    // A message waiting behind what this window held may go now.
    if released {
        crate::host::agent_execution::mailbox::wake(host);
    }
    #[cfg(target_os = "macos")]
    if client != crate::host::agent_execution::EXECUTION_CLIENT {
        super::super::capacity::provider_retirement::wake();
    }
    Ok(ServerResponse::Detached)
}

pub(super) fn acknowledge(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    epoch: u64,
) -> Result<ServerResponse, ProtocolError> {
    // An attached terminal can explicitly acknowledge its conversation.
    // Output rearm during reconnect uses a separate request.
    if host
        .presentation()
        .attached_terminal_exists(client, chat_id)
    {
        crate::host::notifications::acknowledge_predecessors(host, chat_id);
        return Ok(ServerResponse::Accepted);
    }
    if let Some(result) = host.chat_presentation().acknowledge(client, chat_id, epoch) {
        if result? {
            crate::host::notifications::acknowledge_predecessors(host, chat_id);
        }
        return Ok(ServerResponse::Accepted);
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
        receipt.require_attached(client)?;
        return Ok(ServerResponse::Accepted);
    }
    let record = attached_mut(&mut state, client, chat_id)?;
    let acknowledged = record.stream().acknowledge(client, epoch)?;
    drop(state);
    if acknowledged {
        crate::host::notifications::acknowledge_predecessors(host, chat_id);
    }
    Ok(ServerResponse::Accepted)
}

pub(super) fn set_visibility(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    visible: bool,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(result) = host
        .chat_presentation()
        .set_visibility(client, chat_id, visible)
    {
        result?;
        if visible {
            changed(&Arc::downgrade(host), chat_id, Update::Presentation);
        }
        return Ok(ServerResponse::Accepted);
    }
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = state.chat_handoffs.get_mut(&chat_id) {
        receipt.require_attached(client)?;
        receipt.subscribers.insert(client, visible);
        return Ok(ServerResponse::Accepted);
    }
    let record = attached_mut(&mut state, client, chat_id)?;
    record.stream().set_visibility(client, visible)?;
    drop(state);
    if visible {
        changed(&Arc::downgrade(host), chat_id, Update::Presentation);
    }
    Ok(ServerResponse::Accepted)
}

pub(super) fn hold_followups(
    host: &SharedHost,
    client: ClientId,
    chat_id: TerminalId,
    held: bool,
) -> Result<ServerResponse, ProtocolError> {
    if let Some(result) = host.chat_presentation().require_attached(client, chat_id) {
        result?;
    } else {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(receipt) = state.chat_handoffs.get(&chat_id) {
            receipt.require_attached(client)?;
            return Ok(ServerResponse::Accepted);
        }
        attached_mut(&mut state, client, chat_id)?;
    }
    let changed = host.held_followups().set_held(chat_id, client, held);
    if held {
        // A window says so again for every message, also while it holds an
        // earlier one.
        crate::host::agent_execution::continuation::lined_up(host, chat_id, changed);
    }
    // A message waiting behind them may go now.
    if changed && !held {
        crate::host::agent_execution::mailbox::wake(host);
    }
    Ok(ServerResponse::Accepted)
}
