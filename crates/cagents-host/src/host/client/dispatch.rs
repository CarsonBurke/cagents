use super::*;
use crate::terminal::typing::TypedInput;

pub(super) mod agents;
mod chats;
mod device;
mod inventory;
mod lifecycle;
mod notifications;
mod terminal_close;
pub(super) mod terminals;
mod work;
mod workspace;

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
        .chain(super::super::chat::retained_attachment_reports(
            host, session.id,
        ))
        .collect()
}

/// A conversation changing accounts is between two processes for some seconds,
/// in part outside the control gate, so an update would find it neither
/// running nor stopped. Nothing is prepared yet: busy asks the update to try
/// again, as it does for any busy source.
fn ensure_no_account_move(host: &SharedHost) -> Result<(), ProtocolError> {
    let moving = super::super::agent_execution::continuation::moving(host);
    if !moving
        && host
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
    let mut cleanup = terminal_close::Cleanup::default();
    let request = match request {
        ClientRequest::CloseTerminalSource {
            session,
            basis,
            completed_only,
            allow_active,
            capture,
        } => {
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
            cleanup = terminal_close::Cleanup {
                source: Some((session, basis)),
                capture,
            };
            request
        }
        request => request,
    };
    match request {
        ClientRequest::DeviceOperation { operation } => {
            device::operate(host, client_id, shared, operation, stream)
        }
        ClientRequest::Authenticate { authority } => {
            agents::authenticate(host, client_id, authority)
        }
        ClientRequest::DeviceTrust { request } => device::trust(host, client_id, shared, request),
        ClientRequest::PeerChallenge => device::peer_challenge(host, client_id),
        ClientRequest::PeerAuthenticate { peer, claim, proof } => {
            device::peer_authenticate(host, client_id, shared, peer, claim, proof)
        }
        ClientRequest::SignDeviceChallenge {
            authority,
            device,
            nonce,
        } => device::sign_challenge(host, shared, authority, device, nonce),
        ClientRequest::RetiredChannelWork => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_CHANNEL_WORK,
            false,
        )),
        ClientRequest::ProviderStatus => device::provider_status(shared),
        ClientRequest::ProviderUpdate { provider } => {
            device::provider_update(host, shared, provider)
        }
        ClientRequest::ProviderManage { provider } => {
            device::provider_manage(host, shared, provider)
        }
        ClientRequest::Candidates { authority, request } => {
            work::candidates(host, shared, authority, request)
        }
        ClientRequest::Work(request) => work::process(host, client_id, shared, request),
        ClientRequest::WatchDeviceStats => device::watch_stats(host, client_id, shared),
        ClientRequest::WatchWork => work::watch(host, client_id, shared),
        ClientRequest::WatchConversationPullRequests { conversation } => {
            work::watch_conversation_pull_requests(host, client_id, shared, conversation)
        }
        ClientRequest::Automation {
            authority,
            operation,
        } => agents::automation(host, authority, operation),
        ClientRequest::Command {
            authority,
            operation,
        } => agents::command(host, authority, operation),
        ClientRequest::RetiredPermissionReviewer => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_PERMISSION_REVIEWER,
            false,
        )),
        ClientRequest::Agent {
            authority,
            operation,
        } => agents::process(host, client_id, authority, operation),
        ClientRequest::ObserveReviewMonitor { update } => {
            notifications::observe_review_monitor(host, update)
        }
        ClientRequest::ObserveReviewRequests { observed } => {
            notifications::observe_review_requests(host, observed)
        }
        ClientRequest::WatchNotifications { presence } => {
            notifications::watch(host, client_id, presence)
        }
        ClientRequest::NotificationPresence { presence } => {
            notifications::report_presence(host, presence)
        }
        ClientRequest::ReadNotifications => notifications::read(host, client_id),
        ClientRequest::NotificationPreferencesChanged { preferences } => {
            notifications::preferences_changed(host, preferences)
        }
        ClientRequest::SendTestNotification => notifications::send_test(host, shared),
        ClientRequest::SendTestMobileNotification => notifications::send_mobile_test(host, shared),
        ClientRequest::AcknowledgeNotification { id } => notifications::acknowledge(host, id),
        ClientRequest::BuildInfo => Ok((
            ServerResponse::BuildInfo {
                version: crate::version().into(),
            },
            Vec::new(),
            false,
        )),
        ClientRequest::StartupState => lifecycle::startup_state(host),
        ClientRequest::DaemonStatus => lifecycle::daemon_status(host),
        ClientRequest::PrepareUpgrade {
            capability,
            relaunch_agents,
        } => lifecycle::prepare_upgrade(host, capability, relaunch_agents),
        ClientRequest::UpgradeImpact { policy } => lifecycle::upgrade_impact(host, policy),
        ClientRequest::PrepareConfirmedUpgrade {
            impact,
            relaunch_agents,
        } => lifecycle::prepare_confirmed_upgrade(host, impact, relaunch_agents),
        ClientRequest::ResolveUpgradeChat { source } => {
            lifecycle::resolve_upgrade_chat(host, client_id, source)
        }
        ClientRequest::RefreshAgentActivity { terminal_id } => {
            terminals::agent_activity(host, client_id, terminal_id)
        }
        ClientRequest::BeginChatClose { receipt, session } => {
            chats::begin_close(host, &shared, receipt, session, stream)
        }
        ClientRequest::ReadChatClose { receipt } => chats::read_close(host, shared, receipt),
        ClientRequest::AcknowledgeChatClose { receipt } => chats::acknowledge_close(host, receipt),
        ClientRequest::ChatCloseRetained { session } => chats::close_retained(host, session),
        ClientRequest::ChatLostProcesses { session, end } => {
            chats::lost_processes(host, session, end)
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
            chats::process(host, client_id, &mut shared, request)
        }
        ClientRequest::Connect { .. } => Err(ProtocolError::new(
            ProtocolErrorCode::AlreadyConnected,
            "this client stream already completed its handshake",
            false,
        )),
        ClientRequest::List => inventory::list(host, client_id),
        ClientRequest::ListPage { after } => inventory::list_page(host, client_id, after),
        ClientRequest::ReadTerminalLineage { lineage, source } => {
            inventory::terminal_lineage(host, lineage, source)
        }
        ClientRequest::ListResidentTerminals => inventory::resident_terminals(host),
        ClientRequest::WatchMobile { topic } => inventory::watch_mobile(host, client_id, topic),
        ClientRequest::RegisterMobileBridge(endpoints) => {
            inventory::register_mobile_bridge(host, client_id, endpoints)
        }
        ClientRequest::ReadMobileBridges { include_endpoints } => {
            inventory::mobile_bridges(host, client_id, include_endpoints)
        }
        ClientRequest::WatchTerminals => inventory::watch_terminals(host, client_id),
        ClientRequest::WatchWorkspaceModel => workspace::watch_model(host, client_id),
        ClientRequest::ReadWorkspaceModel => workspace::read_model(host),
        ClientRequest::ReadCapturedTerminalRemovalBasis { capture } => {
            inventory::captured_removal_basis(host, capture)
        }
        ClientRequest::ReadTerminalRemovalBasis { source } => {
            inventory::removal_basis(host, source)
        }
        ClientRequest::ReadWorkspaceMetadata { query } => {
            workspace::read_metadata(host, client_id, query)
        }
        ClientRequest::ReadWorkspaceSnapshot => workspace::read_snapshot(host),
        ClientRequest::ReadWorkspaceView { scope } => workspace::read_view(host, scope),
        ClientRequest::ApplyWorkspaceEdit { edit } => {
            workspace::apply_edit(host, client_id, edit, stream)
        }
        ClientRequest::MovePane {
            pane,
            destination,
            operation,
        } => workspace::move_pane(host, client_id, pane, destination, operation),
        ClientRequest::Rename { target, name } => workspace::rename(host, client_id, target, name),
        ClientRequest::OpenFile(request) => workspace::open_file(host, client_id, request),
        ClientRequest::Browser(crate::browser_agent::Request::Relay) => {
            workspace::relay_browser(host, stream)
        }
        ClientRequest::Browser(request) => workspace::browser(host, client_id, request),
        ClientRequest::EditWorkspaceModel { edit } => workspace::edit_model(host, client_id, edit),
        ClientRequest::ReserveTerminalIds => inventory::reserve_terminal_ids(host),
        request @ (ClientRequest::Spawn { .. } | ClientRequest::SpawnTerminalRetry { .. }) => {
            terminals::spawn(host, client_id, request)
        }
        ClientRequest::RetryPendingTerminalSave { pane, terminal_id } => {
            terminals::retry_pending_save(host, pane, terminal_id)
        }
        ClientRequest::CompletePendingTerminal {
            pane,
            terminal_id,
            options,
        } => terminals::complete_pending(host, client_id, pane, terminal_id, options, transcript),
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
        ClientRequest::Detach { terminal_id } => terminals::detach(host, client_id, terminal_id),
        ClientRequest::Input { terminal_id, bytes } => {
            terminals::type_unnumbered(host, client_id, terminal_id, TypedInput::Bytes(bytes))
        }
        ClientRequest::Paste {
            terminal_id,
            text,
            origin,
        } => {
            let paste = TypedInput::Paste { text, origin };
            terminals::type_unnumbered(host, client_id, terminal_id, paste)
        }
        ClientRequest::Key { terminal_id, input } => {
            terminals::type_unnumbered(host, client_id, terminal_id, TypedInput::Key(input))
        }
        ClientRequest::Mouse { terminal_id, input } => {
            terminals::type_unnumbered(host, client_id, terminal_id, TypedInput::Mouse(input))
        }
        ClientRequest::Focus {
            terminal_id,
            focused,
        } => terminals::focus(host, client_id, terminal_id, focused),
        ClientRequest::SetTheme {
            terminal_id,
            theme,
            minimum_contrast,
        } => terminals::set_theme(host, client_id, terminal_id, theme, minimum_contrast),
        ClientRequest::SearchTerminal {
            terminal_id,
            request,
            query,
            case_sensitive,
        } => terminals::search(host, client_id, terminal_id, request, query, case_sensitive),
        ClientRequest::ClearTerminalScrollback { terminal_id } => {
            terminals::clear_scrollback(host, client_id, terminal_id)
        }
        ClientRequest::CopyTerminalSelection {
            terminal_id,
            request,
            selection,
        } => terminals::copy_selection(host, client_id, terminal_id, request, selection),
        ClientRequest::Scroll {
            terminal_id,
            scroll,
        } => terminals::scroll(host, client_id, terminal_id, scroll),
        ClientRequest::Resize { terminal_id, size } => {
            terminals::resize(host, client_id, terminal_id, size)
        }
        ClientRequest::SetVisibility {
            terminal_id,
            visibility,
        } => terminals::set_visibility(host, client_id, terminal_id, visibility),
        ClientRequest::Hibernate { terminal_id } => {
            terminals::hibernate(host, client_id, terminal_id)
        }
        ClientRequest::Resume {
            terminal_id,
            visible,
        } => terminals::resume(host, client_id, terminal_id, visible),
        ClientRequest::Snapshot {
            terminal_id,
            after_generation,
        } => terminals::snapshot(host, client_id, terminal_id, after_generation),
        ClientRequest::TerminalAcknowledge { terminal_id, epoch } => {
            terminals::acknowledge_output(host, client_id, terminal_id, epoch)
        }
        ClientRequest::AcknowledgeRedraw {
            terminal_id,
            generation,
        } => terminals::acknowledge_redraw(host, client_id, terminal_id, generation),
        ClientRequest::ShutdownTerminal { terminal_id } => {
            terminal_close::shutdown(host, client_id, shared, terminal_id)
        }
        ClientRequest::ReleaseCompletedTerminal {
            session,
            allow_active,
        } => terminal_close::release_completed(host, shared, session, allow_active, &cleanup),
        ClientRequest::AbandonExitedTerminal {
            session,
            basis,
            capture,
        } => terminal_close::abandon_exited(host, shared, session, basis, capture),
        ClientRequest::CloseTerminalChecked {
            terminal_id,
            allow_active,
        } => terminal_close::close_checked(
            host,
            client_id,
            shared,
            terminal_id,
            allow_active,
            inventory_close,
            &cleanup,
        ),
        ClientRequest::CloseTerminalSource { .. } => unreachable!("source close normalized above"),
        ClientRequest::Shutdown => lifecycle::shutdown(host),
        ClientRequest::ShutdownV1 { version, operation } => {
            lifecycle::shutdown_v1(host, version, operation)
        }
    }
}
