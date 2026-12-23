use super::*;

/// What a new subscriber of a chat is sent besides the reply that attached it.
pub(super) fn chat_attachment_extras(
    host: &SharedHost,
    response: &ServerResponse,
) -> Vec<ServerMessage> {
    let ServerResponse::ChatAttached { session, .. } = response else {
        return Vec::new();
    };
    // The courier tells a new subscriber the conversation's usage limit.
    super::super::agent_execution::mailbox::wake(host);
    // A subscriber hears of addresses only as they are learned, so it is told
    // those known already. They only accumulate, so this and a concurrent
    // change may arrive in either order.
    super::super::chat::agent_addresses(host, session.id)
        .into_iter()
        .chain(super::super::chat::active_model(host, session.id))
        .collect()
}

/// A conversation changing accounts is between two processes for some seconds,
/// in part outside the control gate, so an update would find it neither
/// running nor stopped. Nothing is prepared yet: busy asks the update to try
/// again, as it does for any busy source.
fn ensure_no_account_move(host: &SharedHost) -> Result<(), ProtocolError> {
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .account_moves
        .is_empty()
    {
        Ok(())
    } else {
        tracing::info!("update preparation waits for a conversation changing accounts");
        Err(ProtocolError::daemon_busy())
    }
}

pub(super) fn process_admitted_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
    mut shared: Option<Shared<'_>>,
    inventory_close: bool,
    stream: Option<&UnixStream>,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome, ProtocolError> {
    // Adapt the additive request to the established close paths. Its original
    // source is checked under the same lock that selects the resident handle;
    // the existing close reservation then retains that exact handle.
    let mut cleanup_capture = None;
    let (request, cleanup_source) = match request {
        ClientRequest::CloseTerminalSource {
            session,
            basis,
            completed_only,
            allow_active,
            capture,
        } => {
            cleanup_capture = capture;
            let request = if completed_only {
                ClientRequest::ReleaseCompletedTerminal {
                    session: session.clone(),
                    allow_active,
                }
            } else {
                ClientRequest::CloseTerminalChecked {
                    terminal_id: session.id,
                    allow_active,
                }
            };
            (request, Some((session, basis)))
        }
        request => (request, None),
    };
    let notification_watch = matches!(&request, ClientRequest::WatchNotifications { .. });
    match request {
        ClientRequest::DeviceOperation {
            operation:
                crate::device_service::Operation::Git {
                    root,
                    operation:
                        operation @ (crate::device_service::GitOperation::RemoveWorktree { .. }
                        | crate::device_service::GitOperation::CloseAndRemoveWorktree {
                            ..
                        }),
                },
        } => {
            use crate::device_service::GitOperation;
            drop(shared);
            let (name, close_sessions) = match operation {
                GitOperation::RemoveWorktree { name } => (name, false),
                GitOperation::CloseAndRemoveWorktree { name } => (name, true),
                _ => unreachable!("only device worktree removal was matched"),
            };
            let reply = project_sessions::remove_worktree(
                host,
                client_id,
                root,
                &name,
                close_sessions,
                None,
            )?;
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::CloseSessions(scope),
        } => {
            drop(shared);
            let reply = project_sessions::close(
                host,
                client_id,
                scope,
                crate::instance::local_window_database_paths,
            )?;
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::Write { .. },
        } => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Update the window's cagents installation before saving files on this device.",
            false,
        )),
        ClientRequest::DeviceOperation { operation } => {
            if let crate::device_service::Operation::AccountReset { request } = operation {
                let actor = super::super::agent_execution::terminals::reset_actor(host, client_id)?;
                let outcome =
                    super::super::agent_execution::account_info::consume(host, request, actor)
                        .map_err(|message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        })?;
                let value = serde_json::to_value(outcome).map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        "The reset result could not be encoded; refresh usage before retrying",
                        false,
                    )
                })?;
                return Ok((
                    ServerResponse::DeviceOperation {
                        reply: crate::device_service::Reply::AccountReset(value),
                    },
                    Vec::new(),
                    false,
                ));
            }
            match &operation {
                crate::device_service::Operation::AccountLifecycle { .. } => {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "Account operations require daemon admission",
                        false,
                    ));
                }
                crate::device_service::Operation::Skills { launch } => {
                    super::super::account_lifecycle::ensure_launch(
                        host,
                        &launch.recipe.working_directory,
                        &launch.recipe.environment,
                        &Default::default(),
                        true,
                    )?;
                    super::super::account_lifecycle::ensure_launch(
                        host,
                        &launch.recipe.working_directory,
                        &launch.recipe.environment,
                        &crate::account::launch_credential_overrides(&launch.recipe),
                        true,
                    )?;
                }
                crate::device_service::Operation::AccountsUpdate { registry, .. } => {
                    let proposed = serde_json::from_value(registry.clone()).map_err(|error| {
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            format!("Invalid account preferences: {error}"),
                            false,
                        )
                    })?;
                    super::super::account_lifecycle::ensure_update(host, &proposed)?;
                }
                crate::device_service::Operation::AccountLogin { account }
                | crate::device_service::Operation::AccountProbe { account, .. }
                | crate::device_service::Operation::AccountProbeAfterLogin { account } => {
                    super::super::account_lifecycle::ensure_paths(host, account.resolved_home())?;
                }
                _ => {}
            }
            let reply = match operation {
                crate::device_service::Operation::AccountDefault {
                    expected_revision,
                    provider,
                    selection,
                } => {
                    crate::device_service::account_default(expected_revision, provider, &selection)
                        .map_err(lifecycle_refusal)?
                }
                crate::device_service::Operation::AccountsUpdate {
                    expected_revision,
                    registry,
                } => crate::device_service::update_accounts(expected_revision, registry)
                    .map_err(lifecycle_refusal)?,
                crate::device_service::Operation::StageImagePart(part) => {
                    crate::device_service::image_upload::receive(client_id, part).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                crate::device_service::Operation::StageFilePart(part) => {
                    crate::device_service::file_upload::receive(client_id, part).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                // The first part hashes the file and each part streams a chunk,
                // touching nothing of the host's, so it doesn't hold back
                // shutdown or an upgrade.
                crate::device_service::Operation::ReadFilePart(request) => {
                    drop(shared);
                    crate::device_service::file_download::serve(client_id, request).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                operation => {
                    use crate::device_service::{self, Operation};
                    let reply = match operation {
                        Operation::AccountsRead | Operation::AccountsRefresh => {
                            device_service::accounts(|| drop(shared))
                        }
                        Operation::Repository(request) => {
                            cagents_source_control::device::execute_for_peer(
                                request,
                                stream.map(AsFd::as_fd),
                            )
                        }
                        Operation::RepositorySave(part) => {
                            device_service::editor_save::receive(client_id, part, |write| {
                                cagents_source_control::device::execute_request_for_peer(
                                    crate::repository::RepositoryRequest::WriteFile(write),
                                    stream.map(AsFd::as_fd),
                                )
                            })
                            .map(|reply| {
                                reply.unwrap_or(device_service::Reply::RepositorySavePending)
                            })
                        }
                        // A page reads up to hundreds of transcripts, which
                        // must not hold back shutdown or an upgrade, so
                        // reading lets the gate go. Asking an agent starts
                        // it in its account home, so that keeps the gate an
                        // account operation waits for, as a probe does.
                        Operation::ConversationHistory(request) => {
                            // A test keeps nothing beside the instance's caches.
                            let store = (!cfg!(test))
                                .then(cagents_conversation_history::device::store_path)
                                .flatten();
                            cagents_conversation_history::device::execute(
                                &request,
                                store,
                                |account| {
                                    let Some(account) = account else {
                                        return Ok(None);
                                    };
                                    super::super::account_lifecycle::ensure_paths(
                                        host,
                                        account.resolved_home(),
                                    )
                                    .map_err(|error| error.message)?;
                                    Ok(Some(shared))
                                },
                            )
                            .map(device_service::Reply::ConversationHistory)
                        }
                        operation => device_service::execute(operation),
                    };
                    reply.map_err(|message| {
                        ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                    })?
                }
            };
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::Authenticate { authority } => {
            super::super::agent_execution::terminals::authenticate(host, client_id, &authority)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::DeviceTrust { request } => {
            drop(shared);
            let reply = super::super::device_trust::process(host, request)?;
            Ok((ServerResponse::DeviceTrust(reply), Vec::new(), false))
        }
        ClientRequest::PeerChallenge => {
            let nonce = super::super::device_trust::challenge(host, client_id)?;
            Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
        }
        ClientRequest::PeerAuthenticate { peer, claim, proof } => {
            drop(shared);
            let authority =
                super::super::device_trust::authenticate(host, client_id, peer, &claim, &proof)?;
            Ok((
                ServerResponse::PeerAuthenticated { authority },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::SignDeviceChallenge {
            authority,
            device,
            nonce,
        } => {
            drop(shared);
            let (peer, claim, proof) =
                super::super::device_trust::sign(host, &authority, &device, &nonce)?;
            Ok((
                ServerResponse::DeviceProof { peer, claim, proof },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::RetiredChannelWork => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_CHANNEL_WORK,
            false,
        )),
        ClientRequest::ProviderStatus => {
            drop(shared);
            let providers = super::super::provider_status::snapshot()?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::ProviderUpdate { provider } => {
            drop(shared);
            let providers = super::super::provider_update::request(
                host,
                provider,
                super::super::provider_update::Operation::Update,
            )?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::ProviderManage { provider } => {
            drop(shared);
            let providers = super::super::provider_update::request(
                host,
                provider,
                super::super::provider_update::Operation::Manage,
            )?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::Candidates { authority, request } => {
            let candidates = host
                .services()
                .candidates()
                .ok_or_else(|| super::super::candidates::invalid("Candidates are unavailable"))?;
            // Git discovery runs outside shared control admission. The service
            // reacquires admission before any durable candidate or agent write.
            drop(shared);
            let response = candidates.process(host, authority, request)?;
            Ok((
                ServerResponse::Candidates(Box::new(response)),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Work(request) => {
            // Admission was checked above. A board may wait on scans and
            // GitHub for its bound, which must not hold the fence that
            // shutdown and upgrades take.
            drop(shared);
            let work = host.services().work().ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "The Work board is unavailable",
                    false,
                )
            })?;
            let response = work.process(host, request).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
            Ok((ServerResponse::Work(response), Vec::new(), false))
        }
        ClientRequest::WatchDeviceStats => {
            drop(shared);
            let delivery = host
                .watchers()
                .delivery(client_id)
                .map(|delivery| Arc::downgrade(&delivery));
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, stats) = host
                .device_stats()
                .watch(client_id, delivery, host.proof_arc())
                .map_err(|message| unavailable(&message))?;
            Ok((
                ServerResponse::DeviceStats { revision, stats },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchWork => {
            // Like a board read, the first answer may wait on scans.
            drop(shared);
            let work = host.services().work();
            let delivery = host
                .watchers()
                .delivery(client_id)
                .map(|delivery| Arc::downgrade(&delivery));
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let work = work.ok_or_else(|| unavailable("The Work board is unavailable"))?;
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, board) = work
                .watch(host, client_id, delivery)
                .map_err(|message| unavailable(&message))?;
            Ok((
                ServerResponse::Work(crate::work::Response::Watching {
                    revision,
                    board: Box::new(board),
                }),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchConversationPullRequests { conversation } => {
            drop(shared);
            let work = host.services().work();
            let delivery = host
                .watchers()
                .delivery(client_id)
                .map(|delivery| Arc::downgrade(&delivery));
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let work = work.ok_or_else(|| unavailable("The Work board is unavailable"))?;
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, pull_requests) =
                work.watch_conversation(host, client_id, conversation, delivery)?;
            Ok((
                ServerResponse::Work(crate::work::Response::WatchingConversation {
                    revision,
                    pull_requests: Box::new(pull_requests),
                }),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Automation {
            authority,
            operation,
        } => {
            let reply = super::super::automations::service::process_under_control(
                host, authority, operation,
            )
            .map_err(super::super::automations::service::Error::into_protocol)?;
            Ok((ServerResponse::Automation(reply), Vec::new(), false))
        }
        ClientRequest::Command {
            authority,
            operation,
        } => {
            let response = super::super::commands::manage(host, &authority, operation)
                .unwrap_or_else(crate::commands::Response::Refused);
            Ok((ServerResponse::Command(response), Vec::new(), false))
        }
        ClientRequest::RetiredPermissionReviewer => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_PERMISSION_REVIEWER,
            false,
        )),
        ClientRequest::Agent {
            authority,
            operation,
        } => {
            if matches!(
                &operation,
                crate::agent_execution::Operation::Context {
                    scope: crate::agent_execution::directory::Scope::All,
                    standing: false,
                }
            ) {
                host.watchers()
                    .mobile_snapshot_started(client_id, crate::terminal_ipc::MobileWatch::Sessions);
            }
            let peer = matches!(operation, crate::agent_execution::Operation::Hook(_))
                .then(|| host.client_standing().peer_pid(client_id))
                .flatten();
            let reply = super::super::agent_execution::process_request_from_peer(
                host, authority, operation, peer,
            )
            .map_err(agent_acceptance_refusal)?;
            Ok((ServerResponse::Agent(reply), Vec::new(), false))
        }
        ClientRequest::ObserveReviewMonitor { update } => {
            update.validate().map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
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
        ClientRequest::ObserveReviewRequests { observed } => {
            observed.validate().map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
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
        ClientRequest::WatchNotifications { presence }
        | ClientRequest::NotificationPresence { presence } => {
            crate::instance::validate_window_slot(&presence.window).map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            if let Some(crate::notifications::Target::PullRequest(request)) =
                &presence.focused_target
            {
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
            if presence.sessions.len() > super::super::state::MAX_TERMINALS * 2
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
                let (mut claims, held) = host.watchers().partition_notification_sessions(&presence);
                // The shared control reader spans selection and publication;
                // automatic cleanup takes its writer before reserving an ID.
                // Disconnect is not card closure, so these pins outlive it.
                if let Some(registry) = registry {
                    let internal =
                        |message| ProtocolError::new(ProtocolErrorCode::Internal, message, true);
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
            // Watch and subsequent focus reports share the same live window
            // identity, even though short control requests use another stream.
            let notifications = host.services().notifications();
            if notification_watch {
                let (previous, activation) = host.watchers().watch_notifications(
                    client_id,
                    presence,
                    notifications.as_ref(),
                );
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
            } else {
                let dropped = host
                    .watchers()
                    .update_notification_presence(presence, notifications.as_ref());
                if !dropped.is_empty() {
                    host.recheck_dropped_session_ids(&dropped);
                }
                Ok((ServerResponse::Accepted, Vec::new(), false))
            }
        }
        ClientRequest::ReadNotifications => {
            host.watchers().mobile_snapshot_started(
                client_id,
                crate::terminal_ipc::MobileWatch::Notifications,
            );
            let published = host.notification_snapshot();
            let service_available = host.services().notifications().is_some();
            Ok((
                ServerResponse::Notifications {
                    snapshot: if service_available {
                        super::super::notifications::committed_snapshot(published)
                    } else {
                        published
                    },
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::NotificationPreferencesChanged { preferences } => {
            if let Some(notifications) = host.services().notifications() {
                notifications.reload(preferences);
            }
            super::super::work::merged_notices::settings_changed(host);
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SendTestNotification => {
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
        ClientRequest::SendTestMobileNotification => {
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
        ClientRequest::AcknowledgeNotification { id } => {
            if let Some(notifications) = host.services().notifications() {
                notifications.acknowledge(id);
            }
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::BuildInfo => Ok((
            ServerResponse::BuildInfo {
                version: crate::version().into(),
            },
            Vec::new(),
            false,
        )),
        ClientRequest::StartupState => Ok((
            ServerResponse::StartupState(host.startup_state()),
            Vec::new(),
            false,
        )),
        ClientRequest::DaemonStatus => {
            let status = crate::terminal_ipc::DaemonStatus {
                version: crate::version().into(),
                startup: host.startup_state(),
                shutdown: Some(host.shutdown_state()),
            };
            Ok((ServerResponse::DaemonStatus(status), Vec::new(), false))
        }
        ClientRequest::PrepareUpgrade {
            capability,
            relaunch_agents,
        } => {
            ensure_no_account_move(host)?;
            let (terminals, chats) =
                super::super::state::prepare_upgrade(host, capability, relaunch_agents)?;
            Ok((
                ServerResponse::UpgradePrepared { terminals, chats },
                Vec::new(),
                true,
            ))
        }
        ClientRequest::UpgradeImpact { policy } => {
            let impact = super::super::state::update::inspect(host, policy, false)?;
            Ok((ServerResponse::UpgradeImpact(impact), Vec::new(), false))
        }
        ClientRequest::PrepareConfirmedUpgrade {
            impact,
            relaunch_agents,
        } => {
            ensure_no_account_move(host)?;
            let (current, unsettled) =
                super::super::state::update::inspect_fenced(host, impact.policy, true)?;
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
                return Err(super::super::state::terminal_input_busy(format!(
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
            let carried = super::super::state::update::mark_carried_agent_runs(host, &current)?;
            let (terminals, chats) = super::super::state::prepare_preserving_upgrade(
                host,
                current.capability,
                relaunch_agents,
            )
            .map_err(super::super::state::confirmed_preparation_refusal)
            .inspect_err(|_| {
                super::super::state::update::clear_carried_agent_runs(host, &carried)
            })?;
            Ok((
                ServerResponse::UpgradePrepared { terminals, chats },
                Vec::new(),
                true,
            ))
        }
        ClientRequest::ResolveUpgradeChat { source } => {
            let session =
                super::super::chat::upgrade_resolution::resolve(host, client_id, &source)?;
            Ok((
                ServerResponse::UpgradeChatResolved { session },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::RefreshAgentActivity { terminal_id } => {
            // Retained on the wire for existing clients; observation is owned
            // by the daemon and this request only reads its current snapshot.
            let activity = host
                .presentation()
                .surface_handle(client_id, terminal_id)?
                .agent_activity();
            Ok((
                ServerResponse::AgentActivity {
                    terminal_id,
                    activity,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::BeginChatClose { receipt, session } => {
            let journal = super::super::chat::background_close::journal(host)?;
            let admission = shared
                .as_ref()
                .expect("chat close has shared admission")
                .retain(control_gate(host));
            journal.begin(host, receipt, session, admission, || {
                stream.is_some_and(|stream| request_abandoned(stream, true))
            })?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReadChatClose { receipt } => {
            drop(shared);
            let journal = super::super::chat::background_close::journal(host)?;
            Ok((
                ServerResponse::ChatCloseOutcome(journal.read(receipt)?),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::AcknowledgeChatClose { receipt } => {
            let journal = super::super::chat::background_close::journal(host)?;
            journal.acknowledge(receipt)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ChatCloseRetained { session } => {
            super::super::chat::close_retained_from_pane(host, &session).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
            })?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ChatLostProcesses { session, end } => {
            let processes =
                super::super::chat::lost_processes(host, &session, &end).map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
                })?;
            Ok((
                ServerResponse::ChatLostProcesses { processes },
                Vec::new(),
                false,
            ))
        }
        request @ (ClientRequest::ChatStart { .. }
        | ClientRequest::ChatStartInPane { .. }
        | ClientRequest::ChatResumeDirect { .. }
        | ClientRequest::ChatPrepareResume { .. }
        | ClientRequest::ChatPrepareResumeWithQueue { .. }
        | ClientRequest::ChatPreparePaneResume { .. }
        | ClientRequest::ChatReplaceLocalDraft { .. }
        | ClientRequest::ChatQueueRecipientScope { .. }
        | ClientRequest::ChatReadExitedQueuePage { .. }
        | ClientRequest::ChatReadExitedQueue { .. }
        | ClientRequest::ChatReadRetiredQueueAttestation { .. }
        | ClientRequest::ChatCommitExitedQueue { .. }
        | ClientRequest::ChatRecoverAccount { .. }
        | ClientRequest::ChatPreview { .. }
        | ClientRequest::ChatCandidates { .. }
        | ClientRequest::ChatStartSelected { .. }
        | ClientRequest::ChatAttach { .. }
        | ClientRequest::ChatDetach { .. }
        | ClientRequest::ChatCommand { .. }
        | ClientRequest::ChatDeliver { .. }
        | ClientRequest::ChatVisibility { .. }
        | ClientRequest::ChatHoldsFollowups { .. }
        | ClientRequest::ChatAcknowledge { .. }
        | ClientRequest::ChatRead { .. }
        | ClientRequest::ChatClose { .. }
        | ClientRequest::ChatReturnTerminal { .. }
        | ClientRequest::ChatCommitTerminal { .. }
        | ClientRequest::VerifyChatTerminalHandoff { .. }
        | ClientRequest::ChatList
        | ClientRequest::ChatListPage { .. }
        | ClientRequest::ChatCapacityInspect
        | ClientRequest::ChatCapacitySet { .. }
        | ClientRequest::ChatReleaseInspect { .. }
        | ClientRequest::ChatRelease { .. }) => {
            let response =
                super::super::chat::process_admitted(host, client_id, request, &mut shared)?;
            let extras = chat_attachment_extras(host, &response);
            Ok((response, extras, false))
        }
        ClientRequest::Connect { .. } => Err(ProtocolError::new(
            ProtocolErrorCode::AlreadyConnected,
            "this client stream already completed its handshake",
            false,
        )),
        ClientRequest::List => {
            let terminals = super::super::state::inventory::list(host, client_id);
            Ok((
                listed_in_one_reply(terminals, LIST_REPLY_LIMIT)?,
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ListPage { after } => {
            let (terminals, complete) =
                super::super::state::inventory::next_page(host, client_id, after, LIST_PAGE_BYTES)?;
            Ok((
                ServerResponse::ListedPage {
                    terminals,
                    complete,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadTerminalLineage { lineage, source } => {
            let evidence = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .terminal_lineage(lineage, &source)?;
            Ok((ServerResponse::TerminalLineage(evidence), Vec::new(), false))
        }
        ClientRequest::ListResidentTerminals => {
            let (terminals, transcripts) = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resident_terminals();
            Ok((
                resident_in_one_reply(
                    ServerResponse::ResidentTerminals {
                        terminals,
                        transcripts,
                    },
                    LIST_REPLY_LIMIT,
                )?,
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchMobile { topic } => {
            host.watch_mobile(client_id, topic)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::RegisterMobileBridge(endpoints) => {
            host.watchers().register_mobile_bridge(client_id, endpoints);
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReadMobileBridges { include_endpoints } => {
            let (count, endpoints) = host.watchers().mobile_bridges(client_id, include_endpoints);
            Ok((
                ServerResponse::MobileBridges { count, endpoints },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchTerminals => {
            host.watchers().watch_terminals(client_id);
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::WatchWorkspaceModel => {
            let (model, closed) =
                super::super::workspace::subscriber_snapshot(host, Some(client_id))?;
            Ok((
                ServerResponse::WorkspaceSnapshot { model, closed },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceModel => {
            let model = super::super::workspace::snapshot(host, None)?;
            Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
        }
        ClientRequest::ReadCapturedTerminalRemovalBasis { capture } => {
            let writer = super::super::workspace::writer(host)?;
            let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
            let admission = registry
                .source_admission()
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
            admission
                .validate(&capture)
                .map_err(|_| source_cleanup_conflict())?;
            let crate::model::CardKind::Terminal(source) = &capture.before.kind else {
                return Err(source_cleanup_conflict());
            };
            let basis = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_removal_basis_for(source, source_cleanup_conflict)?;
            Ok((
                ServerResponse::TerminalRemovalBasis(basis),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadTerminalRemovalBasis { source } => {
            let basis = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_removal_basis(&source)?;
            Ok((
                ServerResponse::TerminalRemovalBasis(basis),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceMetadata { query } => {
            let metadata = super::super::workspace::metadata(host, Some(client_id), query)?;
            Ok((
                ServerResponse::WorkspaceMetadata(metadata),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceSnapshot => {
            let (model, closed) = super::super::workspace::subscriber_snapshot(host, None)?;
            Ok((
                ServerResponse::WorkspaceSnapshot { model, closed },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceView { scope } => {
            let (view, sequence) = super::super::workspace::view(host, &scope)?;
            Ok((
                ServerResponse::WorkspaceView { view, sequence },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ApplyWorkspaceEdit { edit } => {
            #[cfg(debug_assertions)]
            if matches!(
                edit,
                crate::workspace_model::ModelEdit::OpenProject { .. }
                    | crate::workspace_model::ModelEdit::ReopenProject { .. }
            ) {
                super::super::fixture_hold::hold_project_open();
            }
            let receipt = match edit {
                edit @ (crate::workspace_model::ModelEdit::OpenProject { .. }
                | crate::workspace_model::ModelEdit::ReopenProject { .. }) => {
                    super::super::workspace::open_project(host, client_id, edit, || {
                        stream.is_some_and(|stream| request_abandoned(stream, false))
                    })?
                }
                edit => super::super::workspace::edit_delta(host, client_id, edit)?,
            };
            crate::daemon::wake();
            Ok((ServerResponse::WorkspaceEdit(receipt), Vec::new(), false))
        }
        ClientRequest::MovePane {
            pane,
            destination,
            operation,
        } => {
            let moved =
                super::super::workspace::move_pane(host, client_id, pane, destination, operation)?;
            crate::daemon::wake();
            Ok((ServerResponse::PaneMoved(moved), Vec::new(), false))
        }
        ClientRequest::Rename { target, name } => {
            let renamed = super::super::workspace::rename(host, client_id, target, &name)?;
            crate::daemon::wake();
            Ok((ServerResponse::Renamed(renamed), Vec::new(), false))
        }
        ClientRequest::OpenFile(request) => {
            let opened = super::super::workspace::open_file(host, client_id, request)?;
            crate::daemon::wake();
            Ok((
                ServerResponse::FileOpened(Box::new(opened)),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Browser(crate::browser_agent::Request::Relay) => {
            let socket = take_relay_socket(stream)?;
            super::super::browser_cdp::relay(host, socket)
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
            Ok((
                ServerResponse::Browser(crate::browser_agent::Reply::Relaying),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Browser(request) => {
            let reply = super::super::workspace::browser(host, client_id, request)?;
            crate::daemon::wake();
            Ok((ServerResponse::Browser(reply), Vec::new(), false))
        }
        ClientRequest::EditWorkspaceModel { edit } => {
            let model = super::super::workspace::edit(host, client_id, edit)?;
            crate::daemon::wake();
            Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
        }
        ClientRequest::ReserveTerminalIds => {
            let internal = |error| ProtocolError::new(ProtocolErrorCode::Internal, error, true);
            let registry = super::super::agent_execution::registry(host).map_err(internal)?;
            let ids = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserve_terminal_ids()
                .map_err(internal)?;
            Ok((ServerResponse::TerminalIdsReserved(ids), Vec::new(), false))
        }
        request @ (ClientRequest::Spawn { .. } | ClientRequest::SpawnTerminalRetry { .. }) => {
            let (session, options, retry) = match request {
                ClientRequest::Spawn { session, options } => (session, options, None),
                ClientRequest::SpawnTerminalRetry {
                    capture,
                    session,
                    options,
                } => (session, options, Some(capture)),
                _ => unreachable!(),
            };
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %session.id);
            let terminal = if let Some(capture) = retry {
                super::super::state::spawn_terminal_retry(
                    host, client_id, session, options, &capture,
                )?
            } else {
                spawn_terminal(host, client_id, session, options)?
            };
            HostState::announce_created(host, client_id, terminal.session.id);
            let snapshot =
                super::super::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
            let mut extras = snapshot
                .map(|snapshot| ServerMessage::Snapshot {
                    terminal_id: terminal.session.id,
                    snapshot,
                })
                .into_iter()
                .collect::<Vec<_>>();
            extras.push(ServerMessage::Synchronized {
                terminal_id: terminal.session.id,
                generation: terminal.generation,
                event_sequence: terminal.event_sequence,
            });
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_reply_ready", terminal = %terminal.session.id);
            Ok((ServerResponse::Spawned { terminal }, extras, false))
        }
        ClientRequest::RetryPendingTerminalSave { pane, terminal_id } => {
            super::super::state::retry_pending_terminal_save(host, pane, terminal_id)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::CompletePendingTerminal {
            pane,
            terminal_id,
            options,
        } => {
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %terminal_id);
            let terminal = super::super::state::spawn_pending_terminal(
                host,
                client_id,
                pane,
                terminal_id,
                options,
                transcript,
            )?;
            HostState::announce_created(host, client_id, terminal.session.id);
            let snapshot =
                super::super::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
            let mut extras = snapshot
                .map(|snapshot| ServerMessage::Snapshot {
                    terminal_id: terminal.session.id,
                    snapshot,
                })
                .into_iter()
                .collect::<Vec<_>>();
            extras.push(ServerMessage::Synchronized {
                terminal_id: terminal.session.id,
                generation: terminal.generation,
                event_sequence: terminal.event_sequence,
            });
            Ok((ServerResponse::Spawned { terminal }, extras, false))
        }
        ClientRequest::Attach {
            terminal_id,
            after_generation,
            after_event_sequence,
        } => {
            // A held agent has no console to attach until it reconnects.
            super::super::chat::reconnect_held_agent(host, terminal_id)?;
            attach_terminal_for_replay(
                host,
                client_id,
                terminal_id,
                after_generation,
                after_event_sequence,
                None,
            )
        }
        ClientRequest::Detach { terminal_id } => {
            host.presentation().detach(client_id, terminal_id)?;
            Ok((ServerResponse::Detached, Vec::new(), false))
        }
        ClientRequest::Input { terminal_id, bytes } => {
            if bytes.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal input exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host.presentation().surface_handle(client_id, terminal_id)?;
            handle.input(bytes).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Paste {
            terminal_id,
            text,
            origin,
        } => {
            if text.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal paste exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host.presentation().surface_handle(client_id, terminal_id)?;
            handle.paste(text, origin).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Key { terminal_id, input } => {
            if input
                .text
                .as_ref()
                .is_some_and(|text| text.len() > MAX_INPUT_BYTES)
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal key text exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host.presentation().surface_handle(client_id, terminal_id)?;
            handle.key(input).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Mouse { terminal_id, input } => {
            if !input.x.is_finite()
                || !input.y.is_finite()
                || input.x < 0.0
                || input.y < 0.0
                || input.screen_width == 0
                || input.screen_height == 0
                || input.cell_width == 0
                || input.cell_height == 0
                || input.screen_width > 65_536
                || input.screen_height > 65_536
                || input.cell_width > 4096
                || input.cell_height > 4096
                || input.x > input.screen_width as f32
                || input.y > input.screen_height as f32
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal mouse coordinates or dimensions are outside supported bounds",
                    false,
                ));
            }
            let handle = host.presentation().surface_handle(client_id, terminal_id)?;
            handle.mouse(input).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Focus {
            terminal_id,
            focused,
        } => {
            host.presentation()
                .focus_client(client_id, terminal_id, focused)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SetTheme {
            terminal_id,
            theme,
            minimum_contrast,
        } => {
            let handle = host.presentation().history_handle(client_id, terminal_id)?;
            handle
                .set_theme(theme, minimum_contrast)
                .map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SearchTerminal {
            terminal_id,
            request,
            query,
            case_sensitive,
        } => {
            if query.len() > 4096 {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Terminal search query is too long",
                    false,
                ));
            }
            let handle = host.presentation().history_handle(client_id, terminal_id)?;
            handle
                .search_for(Some(client_id), request, query, case_sensitive)
                .map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ClearTerminalScrollback { terminal_id } => {
            let handle = host.presentation().history_handle(client_id, terminal_id)?;
            #[cfg(feature = "development")]
            if reply_fixture::refuse_clear_scrollback() {
                return Err(send_error(crate::terminal::TerminalSendError::Full));
            }
            handle.clear_scrollback().map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::CopyTerminalSelection {
            terminal_id,
            request,
            selection,
        } => {
            let handle = host.presentation().history_handle(client_id, terminal_id)?;
            handle
                .copy_selection(request, selection)
                .map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Scroll {
            terminal_id,
            scroll,
        } => {
            if matches!(
                scroll,
                TerminalScroll::Lines(delta) if !(-1_000_000..=1_000_000).contains(&delta)
            ) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal scroll delta is outside supported bounds",
                    false,
                ));
            }
            host.presentation()
                .scroll_client(client_id, terminal_id, scroll)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Resize { terminal_id, size } => {
            if size.columns == 0
                || size.rows == 0
                || size.columns > 1000
                || size.rows > 500
                || size.cell_width_px == 0
                || size.cell_height_px == 0
                || size.cell_width_px > 4096
                || size.cell_height_px > 4096
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal dimensions are outside supported bounds",
                    false,
                ));
            }
            host.presentation()
                .resize_client(client_id, terminal_id, size.into())?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SetVisibility {
            terminal_id,
            visibility,
        } => {
            host.presentation()
                .set_visibility(client_id, terminal_id, visibility)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Hibernate { terminal_id } => {
            host.presentation().set_visibility(
                client_id,
                terminal_id,
                TerminalVisibility::Hibernated,
            )?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Resume {
            terminal_id,
            visible,
        } => {
            let visibility = if visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            };
            host.presentation()
                .set_visibility(client_id, terminal_id, visibility)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Snapshot {
            terminal_id,
            after_generation,
        } => {
            let snapshot = super::super::state::client_snapshot(
                host,
                client_id,
                terminal_id,
                after_generation,
            )?;
            Ok((
                ServerResponse::Snapshot {
                    terminal_id,
                    snapshot,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::TerminalAcknowledge { terminal_id, epoch } => {
            host.presentation()
                .acknowledge_output(client_id, terminal_id, epoch)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::AcknowledgeRedraw {
            terminal_id,
            generation,
        } => {
            super::super::state::acknowledge_redraw(host, client_id, terminal_id, generation)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ShutdownTerminal { terminal_id } => {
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
                None,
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
                | crate::terminal_ipc::TerminalCloseResult::Unconfirmed {
                    reason: detail, ..
                } => {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        detail,
                        true,
                    ));
                }
            }
            host.close_terminal_attention(terminal_id, Some(&handle));
            if let Some(paired) = paired {
                super::super::chat::close_terminal_actor(host, terminal_id, &paired)?;
            }
            finish_terminal_close(host, close)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReleaseCompletedTerminal {
            session,
            allow_active,
        } => {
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
            let captured_recheck =
                !allow_active && cleanup_source.is_some() && cleanup_capture.is_some();
            if !reported_end && !captured_recheck {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Only an ended terminal result may be retired",
                    false,
                ));
            }
            let (handle, paired, source, running) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_cleanup_source(&state, cleanup_source.as_ref())?;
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
                                record.handle.awaiting_natural_cleanup()
                                    || record.handle.is_completed()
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
                let paired = state.chats.get(&session.id).map(|record| {
                    if !record.paired_terminal.as_ref().is_some_and(|expected| {
                        handle.same_worker(expected)
                    }) || (record.session().launch.provider != crate::agent::Provider::Codex
                        && !record.owns_execution_console())
                        || !record.session().terminal.as_ref().is_some_and(|terminal| {
                            terminal.id == session.id && terminal.launch == session.launch
                        })
                    {
                        return Err(ProtocolError::new(ProtocolErrorCode::InvalidRequest,
                            "The completed terminal no longer identifies its native conversation", false));
                    }
                    Ok(record.handle())
                }).transpose()?;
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
                cleanup_capture.as_ref(),
            )?;
            if running {
                let outcome = handle.close_checked(allow_active);
                match &outcome {
                    crate::terminal_ipc::TerminalCloseResult::Closed => {
                        host.close_terminal_attention(session.id, Some(&handle));
                        if let Some(paired) = paired {
                            super::super::chat::close_terminal_actor(host, session.id, &paired)?;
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
                        super::super::chat::close_terminal_actor(host, session.id, &paired)?;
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
        ClientRequest::AbandonExitedTerminal {
            session,
            basis,
            capture,
        } => {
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
                capture.as_ref(),
            )?;
            let outcome = handle.abandon_exited_terminal(close.deadline);
            match &outcome {
                crate::terminal_ipc::TerminalCloseResult::Closed => {
                    host.close_terminal_attention(session.id, Some(&handle));
                    if let Some(paired) = paired {
                        super::super::chat::close_terminal_actor(host, session.id, &paired)?;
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
        ClientRequest::CloseTerminalChecked {
            terminal_id,
            allow_active,
        } => {
            let (handle, source) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_cleanup_source(&state, cleanup_source.as_ref())?;
                state.ensure_retention_available(&[terminal_id])?;
                (
                    if inventory_close && cleanup_source.is_some() {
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
                cleanup_capture.as_ref(),
            )?;
            let outcome = if cleanup_source.is_some()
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
                    super::super::chat::close_terminal_actor(host, terminal_id, &paired)?;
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
        ClientRequest::CloseTerminalSource { .. } => unreachable!("source close normalized above"),
        ClientRequest::Shutdown => {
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
        ClientRequest::ShutdownV1 { version, operation } => {
            if version != SHUTDOWN_VERSION {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::UnsupportedVersion,
                    format!(
                        "shutdown version {version} is unsupported; expected {SHUTDOWN_VERSION}"
                    ),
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
    }
}
