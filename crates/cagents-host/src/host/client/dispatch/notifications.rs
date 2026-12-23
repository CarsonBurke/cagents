//! Notifications, their preferences and the windows that show them.

use super::*;

pub(super) fn observe_review_monitor(
    host: &SharedHost,
    update: crate::notifications::review::MonitorUpdate,
) -> Result<RequestOutcome, ProtocolError> {
    update
        .validate()
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    let notifications = host.services().notifications().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "Notification delivery is unavailable",
            true,
        )
    })?;
    notifications
        .observe_review_monitor(update)
        .map_err(|reason| ProtocolError::new(ProtocolErrorCode::QueueFull, reason, true))?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn observe_review_requests(
    host: &SharedHost,
    observed: crate::notifications::review::ObservedRequests,
) -> Result<RequestOutcome, ProtocolError> {
    observed
        .validate()
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    let notifications = host.services().notifications().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "Notification delivery is unavailable",
            true,
        )
    })?;
    notifications
        .observe_review_requests(observed)
        .map_err(|reason| ProtocolError::new(ProtocolErrorCode::QueueFull, reason, true))?;
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn watch(
    host: &SharedHost,
    client_id: ClientId,
    presence: crate::notifications::Presence,
) -> Result<RequestOutcome, ProtocolError> {
    admit_window(host, &presence)?;
    // Watch and subsequent focus reports share the same live window
    // identity, even though short control requests use another stream.
    let notifications = host.services().notifications();
    let (previous, activation) =
        host.watchers()
            .watch_notifications(client_id, presence, notifications.as_ref());
    if let Some(previous) = previous
        && !previous.sessions.is_empty()
    {
        host.recheck_dropped_window_history(&previous);
    }
    Ok((
        ServerResponse::Notifications {
            snapshot: host.notification_snapshot(),
        },
        activation
            .into_iter()
            .map(|target| ServerMessage::NotificationActivated { target })
            .collect(),
        false,
    ))
}

pub(super) fn report_presence(
    host: &SharedHost,
    presence: crate::notifications::Presence,
) -> Result<RequestOutcome, ProtocolError> {
    admit_window(host, &presence)?;
    // Watch and subsequent focus reports share the same live window
    // identity, even though short control requests use another stream.
    let notifications = host.services().notifications();
    let dropped = host
        .watchers()
        .update_notification_presence(presence, notifications.as_ref());
    if !dropped.is_empty() {
        host.recheck_dropped_session_ids(&dropped);
    }
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

/// Checks what a window says it shows, and pins the terminals it claims.
fn admit_window(
    host: &SharedHost,
    presence: &crate::notifications::Presence,
) -> Result<(), ProtocolError> {
    crate::instance::validate_window_slot(&presence.window).map_err(|error| {
        ProtocolError::new(ProtocolErrorCode::InvalidRequest, error.to_string(), false)
    })?;
    if let Some(crate::notifications::Target::PullRequest(request)) = &presence.focused_target {
        request.validate().map_err(|message| {
            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
        })?;
    }
    if presence.application == crate::notifications::Application::Ceditor
        && (!presence.sessions.is_empty() || presence.focused.is_some())
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Editor notification windows cannot claim provider sessions",
            false,
        ));
    }
    if presence.sessions.len() > crate::host::state::MAX_TERMINALS * 2
        || presence
            .focused
            .is_some_and(|id| !presence.sessions.contains(&id))
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Invalid notification window ownership",
            false,
        ));
    }
    if presence.application == crate::notifications::Application::Cagents {
        host.ensure_retention_available(&presence.sessions)?;
        let registry = host.services().execution_registry();
        let (mut claims, held) = host.watchers().partition_notification_sessions(presence);
        // The shared control reader spans selection and publication;
        // automatic cleanup takes its writer before reserving an ID.
        // Disconnect is not card closure, so these pins outlive it.
        if let Some(registry) = registry {
            let internal = |message| ProtocolError::new(ProtocolErrorCode::Internal, message, true);
            let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            // Windows republish on any workspace change. Only a new
            // claim, or a pin that a close removed, needs a write, and
            // rotating any other would refuse its close in progress.
            claims.extend(registry.missing_retention_pins(&held).map_err(internal)?);
            if !claims.is_empty() {
                registry.pin_window_terminals(&claims).map_err(internal)?;
            }
        }
        // Missing Registry keeps the old UI delivery behavior. The
        // automatic census separately refuses unknown ownership.
    }
    Ok(())
}

pub(super) fn read(
    host: &SharedHost,
    client_id: ClientId,
) -> Result<RequestOutcome, ProtocolError> {
    host.watchers()
        .mobile_snapshot_started(client_id, crate::terminal_ipc::MobileWatch::Notifications);
    let published = host.notification_snapshot();
    let service_available = host.services().notifications().is_some();
    Ok((
        ServerResponse::Notifications {
            snapshot: if service_available {
                crate::host::notifications::committed_snapshot(published)
            } else {
                published
            },
        },
        Vec::new(),
        false,
    ))
}

pub(super) fn preferences_changed(
    host: &SharedHost,
    preferences: Option<crate::notifications::Preferences>,
) -> Result<RequestOutcome, ProtocolError> {
    if let Some(notifications) = host.services().notifications() {
        notifications.reload(preferences);
    }
    crate::host::work::merged_notices::settings_changed(host);
    Ok((ServerResponse::Accepted, Vec::new(), false))
}

pub(super) fn send_test(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
) -> Result<RequestOutcome, ProtocolError> {
    let answer = host
        .services()
        .notifications()
        .as_ref()
        .map(|notifications| notifications.test());
    // Admission covers enqueueing the test. Only this connection
    // waits for the desktop to report its outcome.
    drop(shared);
    let outcome = match answer {
        None => crate::notifications::TestOutcome::Unavailable(
            "this daemon has no notification service".into(),
        ),
        Some(answer) => match answer.recv_timeout(crate::notifications::TEST_TIMEOUT) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                crate::notifications::TestOutcome::TimedOut
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                crate::notifications::TestOutcome::Unavailable(
                    "the notification service stopped".into(),
                )
            }
        },
    };
    Ok((
        ServerResponse::NotificationTest { outcome },
        Vec::new(),
        false,
    ))
}

pub(super) fn send_mobile_test(
    host: &SharedHost,
    shared: Option<Shared<'_>>,
) -> Result<RequestOutcome, ProtocolError> {
    let relay = host.services().mobile_relay();
    let answer = relay
        .ok_or("The mobile notification worker is unavailable")
        .and_then(|relay| relay.test());
    // Only this caller waits for the test. A slow relay cannot hold
    // admission for shutdown, upgrades or exclusive workspace work.
    drop(shared);
    let outcome = match answer {
        Ok(answer) => match answer.recv_timeout(crate::notifications::TEST_TIMEOUT) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                crate::notifications::TestOutcome::TimedOut
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                crate::notifications::TestOutcome::Unavailable(
                    "The mobile notification worker stopped".into(),
                )
            }
        },
        Err(message) => crate::notifications::TestOutcome::Unavailable(message.into()),
    };
    Ok((
        ServerResponse::NotificationTest { outcome },
        Vec::new(),
        false,
    ))
}

pub(super) fn acknowledge(
    host: &SharedHost,
    id: uuid::Uuid,
) -> Result<RequestOutcome, ProtocolError> {
    if let Some(notifications) = host.services().notifications() {
        notifications.acknowledge(id);
    }
    Ok((ServerResponse::Accepted, Vec::new(), false))
}
