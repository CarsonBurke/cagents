//! Adopts plain shared chat panes whose resumed successor started or survived
//! a daemon restart before any window could publish a view update.

use std::collections::BTreeSet;

use super::*;

static IN_FLIGHT_SETTLERS: Mutex<BTreeSet<(TerminalId, uuid::Uuid)>> = Mutex::new(BTreeSet::new());

struct SettlingGuard {
    key: (TerminalId, uuid::Uuid),
}

impl SettlingGuard {
    fn acquire(id: TerminalId, instance: uuid::Uuid) -> Option<Self> {
        let key = (id, instance);
        let inserted = IN_FLIGHT_SETTLERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key);
        inserted.then(|| Self { key })
    }
}

impl Drop for SettlingGuard {
    fn drop(&mut self) {
        IN_FLIGHT_SETTLERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.key);
    }
}

enum SettleAction {
    Adopt(Session),
    Close(CloseTarget),
}

fn stopping(host: &SharedHost) -> bool {
    host.shutting_down() || host.is_shutting_down() || crate::daemon::termination_requested()
}

fn state_stopping(state: &HostState) -> bool {
    state.shutting_down() || state.is_shutting_down() || crate::daemon::termination_requested()
}

fn try_adopt(
    registry: &crate::host::agent_execution::SharedRegistry,
    id: TerminalId,
    adopted: &Session,
    context: &str,
) -> bool {
    match registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .adopt_resumed_plain_chat_pane(adopted)
    {
        Ok(changed) => changed,
        Err(error) => {
            tracing::warn!(chat = %id, %error, "{context}");
            false
        }
    }
}

/// Saves a started plain chat successor onto its predecessor pane immediately
/// so losing the window before `ChangeView` cannot leave the pane stranded on
/// its stopped source. Managed agents stay under `follow_restart`.
pub(super) fn adopt_resumed_plain_chat_pane(host: &SharedHost, started: &Session) {
    if started.proof.is_none() {
        return;
    }
    let eligible = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.chats.get(&started.id).is_some_and(|record| {
            let handle = record.handle();
            !handle.is_read_only_history() && !handle.is_close_only()
        })
    };
    if !eligible {
        return;
    }
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return;
    };
    if try_adopt(
        &registry,
        started.id,
        started,
        "could not adopt resumed plain chat pane",
    ) {
        crate::host::agent_execution::announce(host, &registry);
    }
}

/// Reconciles resumed plain chat successors recovered at startup against their
/// predecessor panes: confirmed or truly unnamed successors adopt the pane,
/// failed or mismatched unconfirmed named successors are retired so the
/// predecessor stays usable, and still-initializing named successors settle in
/// a bounded deduplicated thread.
pub(in crate::host) fn adopt_resumed_panes(host: &SharedHost) {
    if stopping(host) {
        return;
    }
    let candidates: Vec<(TerminalId, uuid::Uuid, Session, Option<String>, Handle)> = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state_stopping(&state) {
            return;
        }
        let serving = state.proof().clone();
        state
            .chats
            .iter()
            .filter_map(|(&id, record)| {
                let handle = record.handle();
                if handle.is_read_only_history() || handle.is_close_only() {
                    return None;
                }
                let current = record.current_session();
                if current.proof.as_ref() != Some(&serving) {
                    return None;
                }
                let launched_session_id = record.session().launch.session_id;
                Some((
                    id,
                    record.execution_instance(),
                    current,
                    launched_session_id,
                    handle,
                ))
            })
            .collect()
    };
    if candidates.is_empty() {
        return;
    }
    let Ok(registry) = crate::host::agent_execution::registry(host) else {
        return;
    };
    let mut any_adopted = false;
    for (id, instance, session, launched_session_id, handle) in candidates {
        if stopping(host) {
            break;
        }
        let predecessor = match registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resumed_plain_chat_predecessor(id)
        {
            Ok(Some(predecessor)) => predecessor,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    chat = %id,
                    %error,
                    "could not inspect resumed plain chat predecessor at startup"
                );
                continue;
            }
        };
        let confirmed = handle.confirmed_session_id();
        let expected = predecessor
            .launch
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| launched_session_id.as_deref().filter(|id| !id.is_empty()));
        match expected {
            None => {
                let mut adopted = session;
                adopted.launch.session_id = confirmed;
                adopted.native_continuity = handle.native_continuity();
                any_adopted |= try_adopt(
                    &registry,
                    id,
                    &adopted,
                    "could not adopt resumed plain chat pane at startup",
                );
            }
            Some(expected) if confirmed.as_deref() == Some(expected) => {
                let mut adopted = session;
                adopted.launch.session_id = Some(expected.to_owned());
                adopted.native_continuity = handle.native_continuity();
                any_adopted |= try_adopt(
                    &registry,
                    id,
                    &adopted,
                    "could not adopt resumed plain chat pane at startup",
                );
            }
            Some(expected)
                if handle.is_completed()
                    || handle.failure().is_some()
                    || confirmed
                        .as_deref()
                        .is_some_and(|actual| actual != expected) =>
            {
                let Some(_shared) = host.control_gate().shared_or_exit() else {
                    break;
                };
                let action = {
                    let state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if state_stopping(&state) {
                        None
                    } else {
                        state.chats.get(&id).and_then(|record| {
                            let current_handle = record.handle();
                            if record.execution_instance() != instance
                                || !current_handle.same_attachment(&handle)
                                || current_handle.is_read_only_history()
                                || current_handle.is_close_only()
                            {
                                return None;
                            }
                            if current_handle.confirmed_session_id().as_deref() == Some(expected) {
                                let mut adopted = record.current_session();
                                adopted.launch.session_id = Some(expected.to_owned());
                                adopted.native_continuity = current_handle.native_continuity();
                                Some(SettleAction::Adopt(adopted))
                            } else {
                                Some(SettleAction::Close(CloseTarget::from_record(record)))
                            }
                        })
                    }
                };
                match action {
                    Some(SettleAction::Adopt(adopted)) => {
                        any_adopted |= try_adopt(
                            &registry,
                            id,
                            &adopted,
                            "could not adopt resumed plain chat pane at startup",
                        );
                    }
                    Some(SettleAction::Close(target)) => {
                        retire_if_still_pending(
                            host,
                            id,
                            target,
                            "could not retire unconfirmed resumed plain chat at startup",
                        );
                    }
                    None => {}
                }
            }
            Some(expected) => {
                let Some(settling) = SettlingGuard::acquire(id, instance) else {
                    continue;
                };
                let expected = expected.to_owned();
                let weak = Arc::downgrade(host);
                if let Err(error) = thread::Builder::new()
                    .name("cagents-settle-resumed-pane".into())
                    .spawn(move || {
                        let _settling = settling;
                        settle_resumed_pane(weak, id, instance, handle, expected);
                    })
                {
                    tracing::warn!(
                        chat = %id,
                        %error,
                        "could not spawn thread to settle resumed plain chat pane"
                    );
                }
            }
        }
    }
    if any_adopted {
        crate::host::agent_execution::announce(host, &registry);
    }
}

fn settle_resumed_pane(
    host: Weak<HostLock>,
    id: TerminalId,
    instance: uuid::Uuid,
    handle: Handle,
    expected: String,
) {
    let deadline = Instant::now() + OPENING_SAVED;
    let _ = confirm_saved_conversation(&handle, &expected, false, deadline, || {
        crate::daemon::termination_requested() || host.upgrade().is_none_or(|host| stopping(&host))
    });
    let Some(host) = host.upgrade() else {
        return;
    };
    if stopping(&host) {
        return;
    }
    let Some(_shared) = host.control_gate().shared_or_exit() else {
        return;
    };
    let action = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state_stopping(&state) {
            None
        } else {
            state.chats.get(&id).and_then(|record| {
                let current_handle = record.handle();
                if record.execution_instance() != instance
                    || !current_handle.same_attachment(&handle)
                    || current_handle.is_read_only_history()
                    || current_handle.is_close_only()
                {
                    return None;
                }
                if current_handle.confirmed_session_id().as_deref() == Some(expected.as_str()) {
                    let mut adopted = record.current_session();
                    adopted.launch.session_id = Some(expected);
                    adopted.native_continuity = current_handle.native_continuity();
                    Some(SettleAction::Adopt(adopted))
                } else {
                    Some(SettleAction::Close(CloseTarget::from_record(record)))
                }
            })
        }
    };
    match action {
        Some(SettleAction::Adopt(adopted)) => {
            adopt_resumed_plain_chat_pane(&host, &adopted);
        }
        Some(SettleAction::Close(target)) => {
            retire_if_still_pending(
                &host,
                id,
                target,
                "could not retire unconfirmed resumed plain chat",
            );
        }
        None => {}
    }
}

fn retire_if_still_pending(host: &SharedHost, id: TerminalId, target: CloseTarget, context: &str) {
    let still_pending = match crate::host::agent_execution::registry(host) {
        Ok(registry) => match registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resumed_plain_chat_predecessor(id)
        {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(
                    chat = %id,
                    %error,
                    "could not re-check resumed plain chat predecessor before retiring"
                );
                false
            }
        },
        Err(_) => false,
    };
    if !still_pending {
        return;
    }
    if let Err(error) = close_captured(host, target) {
        tracing::warn!(chat = %id, ?error, "{context}");
    }
}
