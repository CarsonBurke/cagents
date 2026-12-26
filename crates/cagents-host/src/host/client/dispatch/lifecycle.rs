//! The daemon's startup, upgrade and shutdown.

use super::*;

pub(super) fn startup_state(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    Ok((
        ServerResponse::StartupState(host.lifecycle().startup_state_for_clients()),
        Vec::new(),
        false,
    ))
}

pub(super) fn daemon_status(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let status = crate::terminal_ipc::DaemonStatus {
        version: crate::version().into(),
        startup: host.lifecycle().startup_state_for_clients(),
        shutdown: Some(host.shutdown_state()),
    };
    Ok((ServerResponse::DaemonStatus(status), Vec::new(), false))
}

pub(super) fn prepare_upgrade(
    host: &SharedHost,
    capability: crate::terminal_ipc::ShutdownCapability,
    relaunch_agents: bool,
) -> Result<RequestOutcome, ProtocolError> {
    ensure_no_account_move(host)?;
    let (terminals, chats) =
        crate::host::state::prepare_upgrade(host, capability, relaunch_agents)?;
    Ok((
        ServerResponse::UpgradePrepared { terminals, chats },
        Vec::new(),
        true,
    ))
}

pub(super) fn upgrade_impact(
    host: &SharedHost,
    policy: crate::update::impact::Policy,
) -> Result<RequestOutcome, ProtocolError> {
    let impact = crate::host::state::update::inspect(host, policy, false)?;
    Ok((ServerResponse::UpgradeImpact(impact), Vec::new(), false))
}

pub(super) fn prepare_confirmed_upgrade(
    host: &SharedHost,
    impact: crate::update::impact::DaemonImpact,
    relaunch_agents: bool,
) -> Result<RequestOutcome, ProtocolError> {
    ensure_no_account_move(host)?;
    let (current, unsettled) =
        crate::host::state::update::inspect_fenced(host, impact.policy, true)?;
    // A provider still taking in work it accepted, as the last output
    // of a turn the update just interrupted, settles in moments.
    // Nothing is prepared yet: busy asks the update to try again, as
    // it does for any busy source, rather than refuse after it
    // interrupted that turn. Whatever else changed is still refused.
    if !unsettled.is_empty() && impact.preserves_consent(&current) {
        tracing::info!(
            ?unsettled,
            "update preparation waits for providers to settle"
        );
        return Err(ProtocolError::daemon_busy());
    }
    let mut current = current;
    current.blockers.extend(unsettled);
    // A carried terminal given input since the update last looked
    // settles it in moments, or when the person lets its program
    // read it. Nothing is prepared yet: busy asks the update to try
    // again, as it does for any busy source, rather than refuse.
    if impact.preserves_consent(&current) && current.settling_terminal_input() {
        tracing::info!("update preparation waits for terminal input to settle");
        let terminals = current
            .sessions
            .iter()
            .filter(|session| session.settles_terminal_input())
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>();
        let programs = if terminals.len() == 1 {
            "its program"
        } else {
            "their programs"
        };
        return Err(crate::host::state::terminal_input_busy(format!(
            "Input sent to {} has not reached {programs} yet",
            terminals.join(", ")
        )));
    }
    if !impact.preserves_consent(&current) || !current.ready() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Update impact changed or sessions are not ready; review the current update preview",
            false,
        ));
    }
    let carried = crate::host::state::update::mark_carried_agent_runs(host, &current)?;
    let (terminals, chats) =
        crate::host::state::prepare_preserving_upgrade(host, current.capability, relaunch_agents)
            .map_err(crate::host::state::confirmed_preparation_refusal)
            .inspect_err(|_| {
                crate::host::state::update::clear_carried_agent_runs(host, &carried)
            })?;
    Ok((
        ServerResponse::UpgradePrepared { terminals, chats },
        Vec::new(),
        true,
    ))
}

pub(super) fn resolve_upgrade_chat(
    host: &SharedHost,
    client_id: ClientId,
    source: crate::chat::Session,
) -> Result<RequestOutcome, ProtocolError> {
    let session = crate::host::chat::upgrade_resolution::resolve(host, client_id, &source)?;
    Ok((
        ServerResponse::UpgradeChatResolved { session },
        Vec::new(),
        false,
    ))
}

pub(super) fn shutdown(host: &SharedHost) -> Result<RequestOutcome, ProtocolError> {
    let outcome = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .shutdown(
            ShutdownOperation::Stop {
                require_empty: false,
                expected_generation: None,
            },
            Instant::now(),
        );
    if matches!(outcome, ShutdownOutcome::Accepted { .. }) {
        Ok((ServerResponse::ShutdownAccepted, Vec::new(), true))
    } else {
        Ok((ServerResponse::ShutdownOutcome(outcome), Vec::new(), false))
    }
}

pub(super) fn shutdown_v1(
    host: &SharedHost,
    version: u16,
    operation: ShutdownOperation,
) -> Result<RequestOutcome, ProtocolError> {
    if version != SHUTDOWN_VERSION {
        return Err(ProtocolError::new(
            ProtocolErrorCode::UnsupportedVersion,
            format!("shutdown version {version} is unsupported; expected {SHUTDOWN_VERSION}"),
            false,
        ));
    }
    let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let outcome = if matches!(operation, ShutdownOperation::Preflight) {
        match state.shutdown_preflight(Instant::now()) {
            Ok(preflight) => {
                return Ok((
                    ServerResponse::ShutdownPreflight(preflight),
                    Vec::new(),
                    false,
                ));
            }
            Err(outcome) => outcome,
        }
    } else {
        state.shutdown(operation, Instant::now())
    };
    let shutdown = matches!(outcome, ShutdownOutcome::Accepted { .. });
    Ok((
        ServerResponse::ShutdownOutcome(outcome),
        Vec::new(),
        shutdown,
    ))
}
