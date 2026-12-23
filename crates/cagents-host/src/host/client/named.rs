//! Named requests are decoded and authorized one operation at a time.

use super::*;
use crate::terminal_ipc::named::{
    AccountsHistory, AgentSchedule, AgentSettings, ArtifactShow, AttachCheckedTerminal,
    AttachCheckedTerminalReply, AutomationJson, AutomationOpenPane, AutomationRunDetail,
    AutomationRunDetailReply, AutomationRunLookup, AutomationWithVisibility,
    AutomationWithVisibilityReply, CandidateItems, CandidateItemsReply, CandidateList,
    CandidateRevision, CandidateSteward, CandidateStewardReply, ChatAccountRoute,
    ChatAnswerPending, ChatAnswerPendingReply, ChatAutomations, ChatChildren, ChatOpenHistory,
    ChatOpenHistoryReply, ChatPendingRequests, ChatPendingRequestsReply, MobileSessions,
    NamedEnvelope, Operation, PendingRequestLine, PhoneWatching, PhoneWatchingReply,
    PrepareTerminalTranscript, PresentNotices, PresentNoticesReply, RecoverTerminal,
    RemoveAgentName, ReopenObservedProject, ReopenObservedProjectReply, ResolveExistingChat,
    RoutingUsage, SessionListing, ShowDeviceNotices, ShowDeviceNoticesReply, TerminalHookActivity,
    UpdateInterruptionImpact, WorkspaceSequence, WorkspaceSequenceReply,
};

/// One exact reservation may ask this connection’s daemon to choose its path.
pub(super) struct PendingTranscript {
    pane: crate::model::CardId,
    terminal: crate::model::TerminalId,
    path: std::path::PathBuf,
}

impl PendingTranscript {
    pub(super) fn for_request(&self, request: &ClientRequest) -> Option<&std::path::Path> {
        match request {
            ClientRequest::CompletePendingTerminal {
                pane, terminal_id, ..
            } if *pane == self.pane && *terminal_id == self.terminal => Some(&self.path),
            _ => None,
        }
    }
}

pub(super) fn serve(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    delivery: &Arc<DeliveryQueue>,
    frame: NamedEnvelope,
    negotiated: Capabilities,
    pending_transcript: &mut Option<PendingTranscript>,
) -> bool {
    let proof = current_proof(host);
    if let Err(error) = validate_proof(Some(&frame.proof), &proof) {
        let _ = push_error(delivery, host, frame.request_id, error);
        return false;
    }
    if frame.version != PROTOCOL_VERSION {
        let _ = push_error(
            delivery,
            host,
            frame.request_id,
            ProtocolError::new(
                ProtocolErrorCode::UnsupportedVersion,
                format!(
                    "protocol version {} is unsupported; expected {PROTOCOL_VERSION}",
                    frame.version
                ),
                false,
            ),
        );
        return false;
    }
    let capability = frame.capability().filter(|&name| negotiated.contains(name));
    // A connection that relays a linked computer's mail may do nothing else.
    if capability != Some(crate::device_trust::Relay::CAPABILITY) && host.peers().relays(client_id)
    {
        return push_error(
            delivery,
            host,
            frame.request_id,
            ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "This connection relays a linked computer's mail and may do nothing else",
                false,
            ),
        )
        .is_ok();
    }
    let replay =
        (capability == Some(AttachCheckedTerminal::CAPABILITY)).then(|| delivery.replay_hold());
    let _custody_reply = if capability == Some(ChatOpenHistory::CAPABILITY)
        || capability == Some(crate::device_service::worktree_removal::Request::CAPABILITY)
        || capability == Some(crate::worktree_deletion::Request::CAPABILITY)
    {
        match CustodyReply::new(host, client_id) {
            Ok(reply) => Some(reply),
            Err(error) => return push_error(delivery, host, frame.request_id, error).is_ok(),
        }
    } else {
        None
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(
            host,
            client_id,
            stream,
            &frame,
            &proof,
            capability,
            pending_transcript,
        )
    }))
    .unwrap_or_else(|_| {
        Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the daemon failed while handling this request",
            false,
        ))
    });
    match result {
        Ok((reply, extras)) => {
            #[cfg(feature = "development")]
            if capability == Some(AutomationOpenPane::CAPABILITY) {
                // Delay only delivery on this connection. Dispatch has
                // released the control and agent gates and published the edit.
                reply_fixture::delay_open_pane_reply(|| host.client_standing().peer_pid(client_id));
            }
            let reply = super::super::delivery::Outbound::named(reply);
            if let Some(replay) = replay {
                replay.push(reply).is_ok()
                    && extras.into_iter().all(|message| {
                        replay
                            .push(ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: None,
                                proof: proof.clone(),
                                message,
                            })
                            .is_ok()
                    })
            } else {
                debug_assert!(extras.is_empty());
                delivery.push(reply).is_ok()
            }
        }
        Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
    }
}

fn dispatch(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    capability: Option<crate::terminal_ipc::capabilities::Capability>,
    pending_transcript: &mut Option<PendingTranscript>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{device_service, workspace_model::metadata};

    match capability {
        Some(crate::device_trust::RelayStatuses::CAPABILITY) => {
            payload::<crate::device_trust::RelayStatuses>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::DeviceTrust {
                    request: crate::device_trust::Request::Links,
                },
            )?;
            let statuses = super::super::agent_execution::mailbox::relay_statuses(host);
            reply::<crate::device_trust::RelayStatuses>(frame, proof, statuses, Vec::new())
        }
        Some(UpdateInterruptionImpact::CAPABILITY) => {
            let request = payload::<UpdateInterruptionImpact>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::UpgradeImpact {
                    policy: crate::update::impact::Policy::Interrupt,
                },
            )?;
            ensure_upgrade_cleanup(host, true)?;
            let impact = super::super::state::update::inspect_interruption(
                host,
                request.chat,
                request.inventory_generation,
            )?;
            reply::<UpdateInterruptionImpact>(frame, proof, impact, Vec::new())
        }
        Some(AccountsHistory::CAPABILITY) => {
            payload::<AccountsHistory>(frame)?;
            {
                let gate = control_gate(host);
                let _shared = gate.shared();
                admit_shared_request(
                    host,
                    client_id,
                    &ClientRequest::DeviceOperation {
                        operation: device_service::Operation::AccountsRead,
                    },
                )?;
            }
            // The connection already runs on a blocking thread. The cache
            // replaces history atomically, so reading needs no admission lock.
            let cache = crate::account::cache::Cache::installation().ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "The device account cache is unavailable",
                    false,
                )
            })?;
            let history = cache.history(crate::chat::now_ms().unwrap_or_default());
            reply::<AccountsHistory>(frame, proof, history, Vec::new())
        }
        Some(RoutingUsage::CAPABILITY) => {
            use crate::account::{cache::Cache, home::Homes, probe, registry::Store};

            let request = payload::<RoutingUsage>(frame)?;
            let gate = control_gate(host);
            let shared = gate.try_shared().ok_or_else(control_gate::busy)?;
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::DeviceOperation {
                    operation: device_service::Operation::AccountsRead,
                },
            )?;
            let invalid =
                |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
            let registry = Store::installation()
                .ok_or_else(|| invalid("The account registry is unavailable".into()))?
                .load()
                .map_err(|error| invalid(error.to_string()))?;
            if registry.is_newer() {
                return Err(invalid(
                    "The account registry needs a newer cagents version".into(),
                ));
            }
            let account = registry
                .accounts(Homes::installation().as_ref())
                .into_iter()
                .find(|account| !account.is_brokered() && account.id() == request.id)
                .ok_or_else(|| invalid("The alternate account is no longer available".into()))?;
            let home = account.resolved_home();
            if (request.home.is_some() || !account.is_system()) && request.home != home {
                return Err(invalid(
                    "The alternate account's home changed. Refresh Accounts and try again.".into(),
                ));
            }
            super::super::account_lifecycle::ensure_paths(host, home)?;
            // The probe has its own account-home lock and launch admission.
            // After validating the request, let shutdown and other control
            // operations proceed while the provider reads usage.
            drop(shared);
            let cache = Cache::installation()
                .ok_or_else(|| invalid("The account cache is unavailable".into()))?;
            let outcome = super::super::account_refresh::run_foreground(
                host,
                probe::run_for_routing(account, cache),
            )?;
            let encoded =
                serde_json::to_string(&outcome).map_err(|error| invalid(error.to_string()))?;
            reply::<RoutingUsage>(frame, proof, encoded, Vec::new())
        }
        Some(crate::workspace_model::arrange::Arrangement::CAPABILITY) => {
            let arrangement = payload::<crate::workspace_model::arrange::Arrangement>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as placing a pane is, which any session may ask: the
            // handler decides what the caller may arrange.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Rename {
                    target: crate::workspace_model::RenameTarget::Pane(None),
                    name: String::new(),
                },
            )?;
            let arranged = super::super::workspace::arrange(host, client_id, arrangement)?;
            crate::daemon::wake();
            reply::<crate::workspace_model::arrange::Arrangement>(
                frame,
                proof,
                arranged,
                Vec::new(),
            )
        }
        Some(RemoveAgentName::CAPABILITY) => {
            let target = payload::<RemoveAgentName>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the person's own rename of the same pane or channel.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Rename {
                    target: match target {
                        RemoveAgentName::Pane(id) => {
                            crate::workspace_model::RenameTarget::Pane(Some(id))
                        }
                        RemoveAgentName::Channel(id) => {
                            crate::workspace_model::RenameTarget::Channel(Some(id))
                        }
                    },
                    name: String::new(),
                },
            )?;
            let removed = super::super::workspace::remove_agent_name(host, client_id, target)?;
            crate::daemon::wake();
            reply::<RemoveAgentName>(frame, proof, removed, Vec::new())
        }
        Some(ChatAccountRoute::CAPABILITY) => {
            let request = payload::<ChatAccountRoute>(frame)?;
            let gate = control_gate(host);
            let accounts_read = ClientRequest::DeviceOperation {
                operation: device_service::Operation::AccountsRead,
            };
            // A Send waits on this answer; while the gate is held for a
            // change, the chat starts on its draft's account instead.
            let mut shared = Some(gate.try_shared().ok_or_else(control_gate::busy)?);
            // Admitted as reading the accounts is: routing reads their usage
            // and reserves one for a chat this connection is about to start.
            admit_shared_request(host, client_id, &accounts_read)?;
            let routed = super::super::agent_execution::account_selection::route_chat(
                host,
                &request,
                || request_abandoned(stream, true),
                |refresh| {
                    // Account probes hold their own account-home lock and
                    // launch admission. Release control admission while a
                    // provider answers so shutdown and updates don't wait,
                    // then wait for shared admission again before reserving.
                    drop(shared.take());
                    refresh.run(host)?;
                    shared = Some(gate.shared());
                    if request_abandoned(stream, true) {
                        return Err(WireFailure::Abandoned.reply());
                    }
                    admit_shared_request(host, client_id, &accounts_read)?;
                    Ok(())
                },
            )?;
            reply::<ChatAccountRoute>(frame, proof, routed, Vec::new())
        }
        Some(ChatChildren::CAPABILITY) => {
            let request = payload::<ChatChildren>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the baseline listing of the caller's own agents is.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Agent {
                    authority: request.authority.clone(),
                    operation: crate::agent_execution::Operation::List,
                },
            )?;
            let children = super::super::chat_activity::children(
                host,
                &request.authority,
                request.chat,
                request.limit,
            )?;
            reply::<ChatChildren>(frame, proof, children, Vec::new())
        }
        Some(crate::device_trust::Relay::CAPABILITY) => {
            let request = payload::<crate::device_trust::Relay>(frame)?;
            // The relay proves its own standing; it is no person's request.
            // What changes mail is admitted as any request is, while a watch,
            // which only waits for it, holds back no shutdown or update.
            let gate = control_gate(host);
            let _shared = (!matches!(request, crate::device_trust::Relay::Watch { .. }))
                .then(|| gate.shared());
            if _shared.is_some() {
                super::ensure_control_open(host)?;
            }
            super::super::recovery_admission::admit_relay(host, &request)?;
            let relayed =
                super::super::agent_execution::mailbox::relay::serve(host, client_id, request)?;
            reply::<crate::device_trust::Relay>(frame, proof, relayed, Vec::new())
        }
        Some(AgentSchedule::CAPABILITY) => {
            let AgentSchedule { authority, request } = payload::<AgentSchedule>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the baseline listing of the caller's own agents is;
            // the service then requires the caller's own live native chat.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Agent {
                    authority: authority.clone(),
                    operation: crate::agent_execution::Operation::List,
                },
            )?;
            let outcome =
                super::super::schedules::request(host, &authority, request).map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                })?;
            reply::<AgentSchedule>(frame, proof, outcome, Vec::new())
        }
        Some(AgentSettings::CAPABILITY) => {
            let AgentSettings {
                authority,
                agent,
                settings,
            } = payload::<AgentSettings>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the baseline control of an owned agent is: like an
            // interrupt it reaches the agent's conversation, which may be a
            // retained one.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Agent {
                    authority: authority.clone(),
                    operation: crate::agent_execution::Operation::Control {
                        agent,
                        command: crate::agent_execution::Control::Interrupt {
                            including_subagents: false,
                        },
                    },
                },
            )?;
            let applied =
                super::super::agent_execution::settings::change(host, &authority, agent, settings)?;
            reply::<AgentSettings>(frame, proof, applied, Vec::new())
        }
        Some(ChatAutomations::CAPABILITY) => {
            let request = payload::<ChatAutomations>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the baseline automation listing is.
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Automation {
                    authority: request.authority.clone(),
                    operation: crate::automations::Request::List {
                        after: None,
                        limit: 1,
                    },
                },
            )?;
            let related =
                super::super::chat_activity::automations(host, &request.authority, request.chat)?;
            reply::<ChatAutomations>(frame, proof, related, Vec::new())
        }
        Some(SessionListing::CAPABILITY) => {
            use crate::agent_execution::{Operation, directory::Listed};
            let SessionListing {
                authority,
                listed,
                answerers,
            } = payload::<SessionListing>(frame)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            // Admitted as the baseline read of the same sessions is.
            let operation = match &listed {
                Listed::Scope(scope) => Operation::SessionsWithPlacement(scope.clone()),
                Listed::Channel(channel) => Operation::Members(*channel),
            };
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::Agent {
                    authority: authority.clone(),
                    operation,
                },
            )?;
            let listing =
                super::super::agent_execution::session_listing(host, &authority, listed, answerers)
                    // Refused as the baseline read's sentence is.
                    .map_err(|error| super::agent_acceptance_refusal(error.into()))?;
            reply::<SessionListing>(frame, proof, listing, Vec::new())
        }
        Some(CandidateRevision::CAPABILITY) => {
            payload::<CandidateRevision>(frame)?;
            let candidates = candidate_reader(host, client_id)?;
            reply::<CandidateRevision>(frame, proof, candidates.revision(host), Vec::new())
        }
        Some(CandidateList::CAPABILITY) => {
            let request = payload::<CandidateList>(frame)?;
            let candidates = candidate_reader(host, client_id)?;
            let page =
                candidates.list_filtered(host, request.filter, request.before, request.limit)?;
            reply::<CandidateList>(frame, proof, page, Vec::new())
        }
        Some(CandidateSteward::CAPABILITY) => {
            let mut request = payload::<CandidateSteward>(frame)?;
            if request.authority.presenter().is_none()
                && let Some(presenter) = host.client_standing().presenter(client_id)
            {
                request.authority.presented_by(presenter);
            }
            let candidates = match &request.request {
                crate::candidates::StewardRequest::Status { .. }
                | crate::candidates::StewardRequest::History { .. } => {
                    candidate_reader(host, client_id)?
                }
                crate::candidates::StewardRequest::Queue { .. }
                | crate::candidates::StewardRequest::Cancel { .. }
                | crate::candidates::StewardRequest::Retry { .. }
                | crate::candidates::StewardRequest::ApplyToBacklog { .. } => {
                    candidate_writer(host, client_id, &request.authority)?
                }
            };
            let response = candidates.process_steward(host, request.authority, request.request)?;
            reply::<CandidateSteward>(frame, proof, CandidateStewardReply(response), Vec::new())
        }
        Some(CandidateItems::CAPABILITY) => {
            use crate::candidates::items::ItemRequest;
            let mut request = payload::<CandidateItems>(frame)?;
            if request.authority.presenter().is_none()
                && let Some(presenter) = host.client_standing().presenter(client_id)
            {
                request.authority.presented_by(presenter);
            }
            let candidates = match &request.request {
                ItemRequest::Read { .. } | ItemRequest::Waiting { .. } => {
                    candidate_reader(host, client_id)?
                }
                ItemRequest::Comment { .. }
                | ItemRequest::Reword { .. }
                | ItemRequest::Remove { .. }
                | ItemRequest::Give { .. }
                | ItemRequest::Seen { .. } => {
                    candidate_writer(host, client_id, &request.authority)?
                }
            };
            let records = candidates.process_items(host, request.authority, request.request)?;
            reply::<CandidateItems>(frame, proof, CandidateItemsReply(records), Vec::new())
        }
        Some(TerminalHookActivity::CAPABILITY) => {
            use crate::agent_execution::{Operation, mailbox::Hook};
            let request = payload::<TerminalHookActivity>(frame)?;
            let hook = Hook {
                provider: crate::agent::Provider::Antigravity,
                take_until_ms: request.take.then_some(request.deadline_ms),
            };
            let baseline = ClientRequest::Agent {
                authority: request.authority.clone(),
                operation: Operation::Hook(hook.clone()),
            };
            let gate = control_gate(host);
            let _shared = gate.try_shared().ok_or_else(control_gate::busy)?;
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            super::super::agent_execution::terminals::admit(host, client_id, &baseline)?;
            super::super::account_lifecycle::admit(host, &baseline)?;
            super::super::worktree_removal::admit(host, &baseline)?;
            let peer = host.client_standing().peer_pid(client_id);
            let text = super::super::agent_execution::mailbox::take_for_hook(
                host,
                &request.authority,
                hook,
                peer,
                Some((request.deadline_ms, request.working)),
            )
            .map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::NotAdmitted, error.to_string(), false)
            })?;
            reply::<TerminalHookActivity>(frame, proof, text, Vec::new())
        }
        Some(AutomationWithVisibility::CAPABILITY) => {
            let AutomationWithVisibility {
                authority,
                mut operation,
                visibility,
            } = frame.decode_payload().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid automation visibility request payload",
                    false,
                )
            })?;
            if !AutomationWithVisibility::applies_to(&operation) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "this automation operation does not carry visibility",
                    false,
                ));
            }
            if let Some(definition) = operation.definition_mut() {
                definition.visibility = visibility;
            }
            refuse_event_automation_to_older_peer(host, &operation)?;
            crate::host::automations::service::keep_saved_reuse_time(host, &mut operation);
            let (response, extras) =
                automation_response(host, client_id, stream, authority, operation)?;
            if carries_event_definition(&response) {
                return Err(needs_newer_peer());
            }
            reply::<AutomationWithVisibility>(
                frame,
                proof,
                AutomationWithVisibilityReply(response),
                extras,
            )
        }
        Some(AutomationJson::CAPABILITY) => {
            let AutomationJson {
                authority,
                operation,
            } = frame.decode_payload().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid automation request payload",
                    false,
                )
            })?;
            let (response, extras) =
                automation_response(host, client_id, stream, authority, operation)?;
            reply::<AutomationJson>(
                frame,
                proof,
                AutomationWithVisibilityReply(response),
                extras,
            )
        }
        Some(AutomationRunDetail::CAPABILITY) => {
            let AutomationRunDetail { authority, lookup } = payload(frame)?;
            let operation = match lookup {
                AutomationRunLookup::Firing(id) => crate::automations::Request::ShowFiring { id },
                AutomationRunLookup::Run(run) => crate::automations::Request::ShowRun { run },
            };
            let (response, extras) =
                automation_response(host, client_id, stream, authority, operation)?;
            let crate::automations::Response::Detail(detail) = response else {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "automation run detail request returned an unexpected reply",
                    false,
                ));
            };
            reply::<AutomationRunDetail>(frame, proof, AutomationRunDetailReply(detail), extras)
        }
        Some(AutomationOpenPane::CAPABILITY) => {
            let AutomationOpenPane {
                authority,
                agent,
                source,
            } = payload(frame)?;
            if authority.token().is_some() {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::PermissionDenied,
                    "An agent cannot open an automation pane on the user's behalf",
                    false,
                ));
            }
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(
                host,
                client_id,
                &ClientRequest::EditWorkspaceModel {
                    edit: crate::workspace_model::ModelEdit::AgentsChanged,
                },
            )?;
            let registry = super::super::agent_execution::registry(host)
                .map_err(super::super::automations::service::Error::from)
                .map_err(super::super::automations::service::Error::into_protocol)?;
            // Fresh-run settlement holds this gate while deciding whether
            // to keep the pane and proving provider teardown.
            let agent_gate = super::super::agent_execution::agent_gate(host, agent);
            let _agent = agent_gate.lock().unwrap_or_else(|p| p.into_inner());
            let pane = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .open_automation_pane(agent, &source)
                .map_err(super::super::automations::service::Error::from)
                .map_err(super::super::automations::service::Error::into_protocol)?;
            super::super::agent_execution::announce(host, &registry);
            reply::<AutomationOpenPane>(
                frame,
                proof,
                crate::terminal_ipc::named::OpenedPane(pane),
                Vec::new(),
            )
        }
        Some(WorkspaceSequence::CAPABILITY) => {
            frame.decode_payload::<WorkspaceSequence>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid workspace sequence request payload",
                    false,
                )
            })?;
            // Use the same startup, shutdown and authority checks as the
            // baseline request on older clients.
            let request = ClientRequest::ReadWorkspaceMetadata {
                query: metadata::Query::Sequence,
            };
            let (response, _, _) =
                process_wire_request(host, client_id, request, Some(stream), None)
                    .map_err(WireFailure::reply)?;
            match response {
                crate::terminal_ipc::PreparedResponse::Decoded(
                    ServerResponse::WorkspaceMetadata(metadata::Reply::Sequence {
                        identity,
                        sequence,
                    }),
                ) => reply::<WorkspaceSequence>(
                    frame,
                    proof,
                    WorkspaceSequenceReply { identity, sequence },
                    Vec::new(),
                ),
                _ => Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "workspace sequence request returned an unexpected reply",
                    false,
                )),
            }
        }
        Some(ChatOpenHistory::CAPABILITY) => {
            let request = frame.decode_payload::<ChatOpenHistory>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid saved-history request payload",
                    false,
                )
            })?;
            // Use ordinary chat-start admission to reserve the allocation and
            // check its scope. The request itself can only open a reader.
            let admission = ClientRequest::ChatStart {
                session: request.session.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            };
            ensure_request_open(host, &admission)?;
            ensure_startup_recovery_request(host, &admission)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &admission)?;
            ensure_startup_recovery_request(host, &admission)?;
            super::super::agent_execution::terminals::admit(host, client_id, &admission)?;
            super::super::account_lifecycle::ensure_idle(host)?;
            super::super::worktree_removal::admit(host, &admission)?;
            let response =
                super::super::chat::open_saved_history(host, client_id, request.session)?;
            let ServerResponse::ChatAttached { session, snapshot } = response else {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "saved-history request returned an unexpected reply",
                    false,
                ));
            };
            reply::<ChatOpenHistory>(
                frame,
                proof,
                ChatOpenHistoryReply { session, snapshot },
                Vec::new(),
            )
        }
        Some(ResolveExistingChat::CAPABILITY) => {
            let ResolveExistingChat { source } = payload::<ResolveExistingChat>(frame)?;
            let admission = ClientRequest::ResolveUpgradeChat {
                source: source.clone(),
            };
            ensure_request_open(host, &admission)?;
            ensure_startup_recovery_request(host, &admission)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            admit_shared_request(host, client_id, &admission)?;
            let session =
                super::super::chat::upgrade_resolution::resolve_existing(host, client_id, &source)?;
            reply::<ResolveExistingChat>(frame, proof, session, Vec::new())
        }
        Some(RecoverTerminal::CAPABILITY) => {
            let recovery = payload::<RecoverTerminal>(frame)?;
            let recovered = super::terminal_recovery::answer(host, client_id, &recovery, stream)
                .map_err(WireFailure::reply)?;
            reply::<RecoverTerminal>(frame, proof, recovered, Vec::new())
        }
        Some(AttachCheckedTerminal::CAPABILITY) => {
            let attach = payload::<AttachCheckedTerminal>(frame)?;
            let request = ClientRequest::Attach {
                terminal_id: attach.terminal_id,
                after_generation: attach.after_generation,
                after_event_sequence: attach.after_event_sequence,
            };
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &request)?;
            ensure_startup_recovery_request(host, &request)?;
            super::super::agent_execution::terminals::admit(host, client_id, &request)?;
            super::super::account_lifecycle::admit(host, &request)?;
            super::super::worktree_removal::admit(host, &request)?;
            if request_abandoned(stream, true) {
                return Err(WireFailure::Abandoned.reply());
            }
            let (response, extras, _) = attach_terminal_for_replay(
                host,
                client_id,
                attach.terminal_id,
                attach.after_generation,
                attach.after_event_sequence,
                Some(attach.worker),
            )?;
            let ServerResponse::Attached { terminal } = response else {
                unreachable!("checked attachment uses the standard terminal replay")
            };
            reply::<AttachCheckedTerminal>(
                frame,
                proof,
                AttachCheckedTerminalReply {
                    terminal,
                    worker: attach.worker,
                },
                extras,
            )
        }
        Some(ReopenObservedProject::CAPABILITY) => {
            let request = frame
                .decode_payload::<ReopenObservedProject>()
                .map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "invalid observed project reopen payload",
                        false,
                    )
                })?;
            let receipt = reopen_observed_project(host, client_id, stream, request)?;
            let opened = ReopenObservedProjectReply::from_receipt(receipt).ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    "project reopen did not return its project row",
                    false,
                )
            })?;
            reply::<ReopenObservedProject>(frame, proof, opened, Vec::new())
        }
        Some(device_service::editor::Request::CAPABILITY) => {
            use device_service::editor::Request;
            let request = frame.decode_payload::<Request>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid Device editor request",
                    false,
                )
            })?;
            let (root, path) = match &request {
                Request::Read { root, path } | Request::Write { root, path, .. } => (root, path),
            };
            // Both editor operations use the baseline Device file admission.
            // The versioned operation itself runs only under that admission.
            let baseline = ClientRequest::DeviceOperation {
                operation: device_service::Operation::Read {
                    root: root.clone(),
                    path: path.clone(),
                },
            };
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            super::super::agent_execution::terminals::admit(host, client_id, &baseline)?;
            super::super::account_lifecycle::admit(host, &baseline)?;
            super::super::worktree_removal::admit(host, &baseline)?;
            let saved = device_service::editor::execute(request).map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
            })?;
            reply::<Request>(frame, proof, saved, Vec::new())
        }
        Some(device_service::worktree_removal::Request::CAPABILITY) => {
            use device_service::worktree_removal::{Reply, Request};
            let request = payload::<Request>(frame)?;
            let baseline = match &request {
                Request::Check { root, name } => ClientRequest::DeviceOperation {
                    operation: device_service::Operation::Git {
                        root: root.clone(),
                        operation: device_service::GitOperation::CheckWorktreeRemoval {
                            name: name.clone(),
                        },
                    },
                },
                Request::Remove {
                    root,
                    name,
                    close_sessions,
                    ..
                } => ClientRequest::DeviceOperation {
                    operation: device_service::Operation::Git {
                        root: root.clone(),
                        operation: if *close_sessions {
                            device_service::GitOperation::CloseAndRemoveWorktree {
                                name: name.clone(),
                            }
                        } else {
                            device_service::GitOperation::RemoveWorktree { name: name.clone() }
                        },
                    },
                },
            };
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            let gate = control_gate(host);
            let shared = gate.shared();
            admit_shared_request(host, client_id, &baseline)?;
            match request {
                Request::Check { root, name } => {
                    // `check_worktree_removal` reads only the filesystem and
                    // Git; drop shared admission before blocking on Git or
                    // `mutation_lock` so exclusive control writers do not wait.
                    drop(shared);
                    let outcome =
                        device_service::check_worktree_removal(root, &name).map_err(|error| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
                        })?;
                    reply::<Request>(frame, proof, Reply::Checked(outcome), Vec::new())
                }
                Request::Remove {
                    root,
                    name,
                    expected,
                    close_sessions,
                } => {
                    // Release shared control admission before installing the
                    // worktree reservation, which takes the exclusive gate.
                    drop(shared);
                    let result = project_sessions::remove_worktree(
                        host,
                        client_id,
                        root,
                        &name,
                        close_sessions,
                        Some(&expected),
                    );
                    // Wake retention even on partial failure after sessions closed.
                    crate::daemon::wake();
                    result?;
                    reply::<Request>(frame, proof, Reply::Removed, Vec::new())
                }
            }
        }
        Some(crate::worktree_deletion::Request::CAPABILITY) => {
            use super::super::work::removal::deletion;
            use crate::worktree_deletion::{Reply, Request};
            let request = payload::<Request>(frame)?;
            // Admitted as the Work board's plan and removal: only a person
            // deletes a worktree.
            let baseline = ClientRequest::Work(match &request {
                Request::Review { .. } => crate::work::Request::RemovalPlan {
                    scope: crate::work::Scope::All,
                    item: String::new(),
                    fetch: false,
                },
                Request::Delete(confirmed) => {
                    crate::work::Request::Remove(Box::new(crate::work::Removal {
                        scope: crate::work::Scope::All,
                        item: String::new(),
                        token: confirmed.token.clone(),
                        keep: crate::work::Keep::Snapshot,
                        delete_branch: confirmed.delete_branch,
                    }))
                }
            });
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            let gate = control_gate(host);
            let shared = gate.shared();
            admit_shared_request(host, client_id, &baseline)?;
            // Reading the content can take minutes, and the reservation a
            // deletion installs takes the exclusive gate.
            drop(shared);
            let outcome = match request {
                Request::Review { repository, path } => {
                    deletion::review(host, client_id, &repository, &path)
                        .map(|review| Reply::Reviewed(Box::new(review)))
                }
                Request::Delete(confirmed) => {
                    let outcome = deletion::delete(host, client_id, &confirmed);
                    // Wake retention even on partial failure after sessions closed.
                    crate::daemon::wake();
                    outcome
                }
            };
            let outcome = outcome.map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false)
            })?;
            reply::<Request>(frame, proof, outcome, Vec::new())
        }
        Some(crate::work::PlanClearing::CAPABILITY) => {
            let request = payload::<crate::work::PlanClearing>(frame)?;
            {
                let gate = control_gate(host);
                let _shared = gate.shared();
                admit_shared_request(
                    host,
                    client_id,
                    &ClientRequest::Work(crate::work::Request::RemovalPlan {
                        scope: request.scope.clone(),
                        item: request.item.clone(),
                        fetch: false,
                    }),
                )?;
            }
            // Reading the content can take minutes, which must not hold the
            // fence that shutdown and upgrades take.
            let invalid = |message: String| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let plan = host
                .services()
                .work()
                .ok_or_else(|| invalid("The Work board is unavailable".into()))?
                .clearing_plan(host, &request)
                .map_err(invalid)?;
            reply::<crate::work::PlanClearing>(frame, proof, plan, Vec::new())
        }
        Some(device_service::file_upload::TerminalFilePart::CAPABILITY) => {
            use device_service::file_upload::TerminalFilePart;
            let part = payload::<TerminalFilePart>(frame)?;
            // Uploads use the same User and lifecycle admission as the
            // original file-staging request. Admission only needs its kind.
            let baseline = ClientRequest::DeviceOperation {
                operation: device_service::Operation::StageFilePart(
                    device_service::file_upload::FilePart {
                        upload: part.upload,
                        name: String::new(),
                        provider: crate::agent::Provider::Codex,
                        total: 0,
                        sha256: String::new(),
                        offset: 0,
                        bytes: Vec::new(),
                    },
                ),
            };
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            super::super::agent_execution::terminals::admit(host, client_id, &baseline)?;
            super::super::account_lifecycle::admit(host, &baseline)?;
            super::super::worktree_removal::admit(host, &baseline)?;
            let staged = device_service::file_upload::receive_terminal(client_id, part).map_err(
                |message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false),
            )?;
            reply::<TerminalFilePart>(frame, proof, staged, Vec::new())
        }
        Some(device_service::stored_image::Request::CAPABILITY) => {
            use device_service::stored_image::Request;
            let request = frame.decode_payload::<Request>().map_err(|_| {
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "invalid stored image request",
                    false,
                )
            })?;
            // Admitted as the baseline read it words differently.
            let baseline = ClientRequest::DeviceOperation {
                operation: device_service::Operation::ReadImageAsset {
                    reference: request.reference.clone(),
                },
            };
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            ensure_request_open(host, &baseline)?;
            ensure_startup_recovery_request(host, &baseline)?;
            super::super::agent_execution::terminals::admit(host, client_id, &baseline)?;
            super::super::account_lifecycle::admit(host, &baseline)?;
            super::super::worktree_removal::admit(host, &baseline)?;
            let read = device_service::stored_image::execute(&request);
            reply::<Request>(frame, proof, read, Vec::new())
        }
        Some(PrepareTerminalTranscript::CAPABILITY) => {
            let request = frame
                .decode_payload::<PrepareTerminalTranscript>()
                .map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "invalid terminal transcript request payload",
                        false,
                    )
                })?;
            let gate = control_gate(host);
            let _shared = gate.shared();
            let home = ClientRequest::DeviceOperation {
                operation: crate::device_service::Operation::Home,
            };
            ensure_request_open(host, &home)?;
            ensure_startup_recovery_request(host, &home)?;
            super::super::agent_execution::terminals::admit(host, client_id, &home)?;
            let path = crate::terminal::transcript_path(request.terminal)
                .filter(|path| path.is_absolute());
            if let Some(pane) = request.pending_pane {
                *pending_transcript = path.clone().map(|path| PendingTranscript {
                    pane,
                    terminal: request.terminal,
                    path,
                });
            }
            reply::<PrepareTerminalTranscript>(frame, proof, path, Vec::new())
        }
        Some(ChatAnswerPending::CAPABILITY) => {
            let answer = payload::<ChatAnswerPending>(frame)?;
            let answered = answer_pending(host, client_id, answer);
            // Taking an answer can let a conversation's retention go, as any
            // baseline chat request can.
            crate::daemon::wake();
            answered?;
            reply::<ChatAnswerPending>(frame, proof, ChatAnswerPendingReply, Vec::new())
        }
        Some(MobileSessions::CAPABILITY) => {
            payload::<MobileSessions>(frame)?;
            let members = mobile_members(host, client_id, stream, Default::default())?;
            let sessions = Some(members.into_iter().map(Into::into).collect());
            // Check the body before the named envelope allocates its encoded
            // payload. Check the full frame again to include its headers.
            if !postcard::experimental::serialized_size(&sessions)
                .is_ok_and(|size| size <= MAX_FRAME_BYTES)
            {
                return reply::<MobileSessions>(frame, proof, None, Vec::new());
            }
            let combined = reply::<MobileSessions>(frame, proof, sessions, Vec::new())?;
            if postcard::experimental::serialized_size(&combined.0.wire())
                .is_ok_and(|size| size <= MAX_FRAME_BYTES)
            {
                Ok(combined)
            } else {
                reply::<MobileSessions>(frame, proof, None, Vec::new())
            }
        }
        Some(ChatPendingRequests::CAPABILITY) => {
            let request = payload::<ChatPendingRequests>(frame)?;
            let requests = mobile_members(host, client_id, stream, request.authority)?
                .into_iter()
                .filter_map(|member| {
                    let id = member.session.id;
                    member
                        .request
                        .map(|request| PendingRequestLine::new(id, request))
                })
                .collect();
            reply::<ChatPendingRequests>(
                frame,
                proof,
                ChatPendingRequestsReply { requests },
                Vec::new(),
            )
        }
        Some(ArtifactShow::CAPABILITY) => {
            let request = payload::<ArtifactShow>(frame)?;
            let shown = show_artifact(host, request)?;
            reply::<ArtifactShow>(frame, proof, shown, Vec::new())
        }
        Some(crate::mobile::access::Request::CAPABILITY) => {
            let request = payload::<crate::mobile::access::Request>(frame)?;
            let answer = super::super::phone_access::process(host, client_id, request)?;
            reply::<crate::mobile::access::Request>(frame, proof, answer, Vec::new())
        }
        Some(PhoneWatching::CAPABILITY) => {
            let report = payload::<PhoneWatching>(frame)?;
            report_phone_watching(host, client_id, report)?;
            reply::<PhoneWatching>(frame, proof, PhoneWatchingReply, Vec::new())
        }
        Some(PresentNotices::CAPABILITY) => {
            let offer = payload::<PresentNotices>(frame)?;
            let notices = present_notices(host, client_id, offer)?;
            reply::<PresentNotices>(frame, proof, PresentNoticesReply { notices }, Vec::new())
        }
        Some(ShowDeviceNotices::CAPABILITY) => {
            let request = payload::<ShowDeviceNotices>(frame)?;
            let shown = show_device_notices(host, client_id, request)?;
            reply::<ShowDeviceNotices>(frame, proof, shown, Vec::new())
        }
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "this connection did not negotiate the requested named operation",
            false,
        )),
    }
}

/// A peer on [`AutomationWithVisibility`] predates automations an event
/// starts and reads every definition as a schedule. It is refused anything
/// about one, before it changes it, rather than sent a definition it can't
/// read; [`AutomationJson`] carries them to newer peers.
fn refuse_event_automation_to_older_peer(
    host: &SharedHost,
    operation: &crate::automations::Request,
) -> Result<(), ProtocolError> {
    use crate::automations::Request;
    let (Request::Show { id } | Request::Edit { id, .. } | Request::SetEnabled { id, .. }) =
        operation
    else {
        return Ok(());
    };
    let registry = super::super::agent_execution::registry(host)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    // A missing automation is the request's own refusal to give.
    let event = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .automation(*id)
        .is_ok_and(|automation| automation.definition.when.is_event());
    if event {
        return Err(needs_newer_peer());
    }
    Ok(())
}

fn carries_event_definition(response: &crate::automations::Response) -> bool {
    use crate::automations::Response;
    match response {
        Response::Automation(automation) => automation.definition.when.is_event(),
        Response::Proposal(proposal) => {
            proposal.definition.when.is_event() || proposal.requested.when.is_event()
        }
        _ => false,
    }
}

fn needs_newer_peer() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        crate::automations::NEEDS_NEWER_PEER,
        false,
    )
}

fn automation_response(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    mut authority: crate::agent_execution::Authority,
    operation: crate::automations::Request,
) -> Result<(crate::automations::Response, Vec<ServerMessage>), ProtocolError> {
    if authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        authority.presented_by(presenter);
    }
    let outcome = process_wire_request(
        host,
        client_id,
        ClientRequest::Automation {
            authority,
            operation,
        },
        Some(stream),
        None,
    );
    // Match baseline automation requests that can release retained work.
    crate::daemon::wake();
    let (response, extras, _) = outcome.map_err(WireFailure::reply)?;
    match response {
        crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Automation(response)) => {
            Ok((response, extras))
        }
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "automation request returned an unexpected reply",
            false,
        )),
    }
}

fn candidate_reader(
    host: &SharedHost,
    client: ClientId,
) -> Result<super::super::candidates::Handle, ProtocolError> {
    let gate = control_gate(host);
    let _shared = gate.shared();
    // These reads get exactly the same admission as the baseline candidate list.
    admit_shared_request(
        host,
        client,
        &ClientRequest::Candidates {
            authority: Default::default(),
            request: crate::candidates::Request::List {
                project: None,
                before: None,
                limit: crate::candidates::DEFAULT_LIMIT,
            },
        },
    )?;
    host.services()
        .candidates()
        .ok_or_else(|| super::super::candidates::invalid("Candidates are unavailable"))
}

fn candidate_writer(
    host: &SharedHost,
    client: ClientId,
    authority: &crate::agent_execution::Authority,
) -> Result<super::super::candidates::Handle, ProtocolError> {
    let gate = control_gate(host);
    let _shared = gate.shared();
    // These writes are admitted as the baseline's that are only the person's.
    admit_shared_request(
        host,
        client,
        &ClientRequest::Candidates {
            authority: authority.clone(),
            request: crate::candidates::Request::MarkViewed {
                id: uuid::Uuid::nil(),
                through_ms: 0,
            },
        },
    )?;
    host.services()
        .candidates()
        .ok_or_else(|| super::super::candidates::invalid("Candidates are unavailable"))
}

fn reopen_observed_project(
    host: &SharedHost,
    client: ClientId,
    stream: &UnixStream,
    request: ReopenObservedProject,
) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
    let ReopenObservedProject {
        repository,
        name,
        kind,
        observed,
    } = request;
    let ordinary = ClientRequest::ApplyWorkspaceEdit {
        edit: crate::workspace_model::ModelEdit::ReopenProject {
            repository: repository.clone(),
            name: name.clone(),
            kind,
        },
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    admission(&ordinary, || {
        ensure_request_open(host, &ordinary)?;
        ensure_startup_recovery_request(host, &ordinary)?;
        super::super::agent_execution::terminals::admit(host, client, &ordinary)?;
        super::super::account_lifecycle::admit(host, &ordinary)?;
        super::super::worktree_removal::admit(host, &ordinary)
    })?;
    #[cfg(debug_assertions)]
    super::super::fixture_hold::hold_project_open();
    if request_abandoned(stream, false) {
        return Err(WireFailure::Abandoned.reply());
    }
    let receipt = super::super::workspace::reopen_observed_project(
        host,
        client,
        repository,
        name,
        kind,
        observed,
        || request_abandoned(stream, false),
    )?;
    crate::daemon::wake();
    Ok(receipt)
}

fn payload<R: Operation>(frame: &NamedEnvelope) -> Result<R, ProtocolError> {
    frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid named request payload",
            false,
        )
    })
}

/// Use the baseline listing's admission and rearm the watch before reading.
fn mobile_members(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    authority: crate::agent_execution::Authority,
) -> Result<Vec<crate::agent_execution::directory::Member>, ProtocolError> {
    let listing = ClientRequest::Agent {
        authority,
        operation: crate::agent_execution::Operation::Context {
            scope: crate::agent_execution::directory::Scope::All,
            standing: false,
        },
    };
    let (listed, _, _) = process_wire_request(host, client_id, listing, Some(stream), None)
        .map_err(WireFailure::reply)?;
    match listed {
        crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Agent(
            crate::agent_execution::Reply::Context(context),
        )) => Ok(context.sessions.sessions),
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the session listing returned an unexpected reply",
            false,
        )),
    }
}

fn reply<R: Operation>(
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    payload: R::Reply,
    extras: Vec<ServerMessage>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    NamedEnvelope::new(
        frame.version,
        frame.request_id,
        proof.clone(),
        R::CAPABILITY,
        payload,
    )
    .map(|reply| (reply, extras))
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false))
}

/// Admitted as registering a mobile bridge is: the person's alone, since a
/// report that a phone is watching keeps it from being woken.
/// Keeps a page for the agent session the request's authority belongs to.
/// A person's connection, a linked computer's session and an authority no
/// live session holds are refused: a page belongs to a conversation.
fn show_artifact(
    host: &SharedHost,
    request: ArtifactShow,
) -> Result<crate::artifact::Shown, ProtocolError> {
    ensure_open(host, None)?;
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false);
    if request.authority.token().is_none() {
        return Err(refused(
            "A page is shown in the conversation of the agent session that runs this command; run it from one."
                .into(),
        ));
    }
    let (_, session) =
        super::super::agent_execution::caller(host, &request.authority).map_err(refused)?;
    let session = session.ok_or_else(|| {
        refused("Only a session on this computer can show a page in its conversation.".into())
    })?;
    let directory = crate::artifact::store_directory().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::Internal,
            "Artifact storage is unavailable: this account has no data directory.",
            false,
        )
    })?;
    crate::artifact::store::save(
        &directory,
        crate::artifact::store::Page {
            title: &request.title,
            source: &request.source,
            session: session.as_uuid(),
            bytes: &request.page,
        },
    )
    .map_err(|message| ProtocolError::new(ProtocolErrorCode::NotAdmitted, message, false))
}

fn report_phone_watching(
    host: &SharedHost,
    client_id: ClientId,
    report: PhoneWatching,
) -> Result<(), ProtocolError> {
    // Whether the person's phone is watching decides where a request for
    // their decision goes.
    super::super::agent_execution::terminals::admit_person_only(
        host,
        client_id,
        super::super::agent_execution::terminals::Guardrail::Attention,
    )?;
    if report.phone.is_empty()
        || report.phone.len() > crate::terminal_ipc::named::MAX_PHONE_FINGERPRINT_BYTES
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "the phone's fingerprint is empty or too long",
            false,
        ));
    }
    host.phone_watch()
        .report(client_id, report.phone, report.watching);
    Ok(())
}

/// Admitted as a window's notification watch is: the person's alone, since
/// where a notice goes decides whether they see an agent's request.
fn present_notices(
    host: &SharedHost,
    client_id: ClientId,
    offer: PresentNotices,
) -> Result<Vec<crate::terminal_ipc::named::CarriedNotice>, ProtocolError> {
    super::super::agent_execution::terminals::admit_person_only(
        host,
        client_id,
        super::super::agent_execution::terminals::Guardrail::Attention,
    )?;
    let preferences = offer
        .preferences
        .as_deref()
        .map(serde_json::from_str::<crate::notifications::Preferences>)
        .transpose()
        .map_err(|error| {
            ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                format!("Invalid notification preferences: {error}"),
                false,
            )
        })?;
    let notifications = host.services().notifications().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            "this daemon has no notification service",
            true,
        )
    })?;
    let offered = super::super::notifications::presenters::Offered {
        window: offer.window,
        idle: std::time::Duration::from_millis(offer.idle_ms),
        preferences,
        posted: offer.posted,
        declined: offer.declined,
    };
    let notices = notifications.present(client_id, offered).ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            "this daemon is still reading its notifications",
            true,
        )
    })?;
    Ok(notices
        .iter()
        .filter_map(crate::terminal_ipc::named::CarriedNotice::new)
        .collect())
}

/// Puts a device's notices on this desktop, or says why it can't. The
/// person's alone, as every notice that isn't an agent's own work is.
fn show_device_notices(
    host: &SharedHost,
    client_id: ClientId,
    request: ShowDeviceNotices,
) -> Result<ShowDeviceNoticesReply, ProtocolError> {
    super::super::agent_execution::terminals::admit_person_only(
        host,
        client_id,
        super::super::agent_execution::terminals::Guardrail::Attention,
    )?;
    let invalid =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    crate::device::validate_name(&request.device).map_err(|error| invalid(error.to_string()))?;
    crate::instance::validate_window_slot(&request.window)
        .map_err(|error| invalid(error.to_string()))?;
    let limit = crate::terminal_ipc::named::MAX_CARRIED_NOTICES;
    if request.notices.len() > limit || request.posted.len() > limit {
        return Err(invalid(format!(
            "a device may show at most {limit} notices at once"
        )));
    }
    let unavailable = |problem: String| ShowDeviceNoticesReply {
        problem: Some(problem),
        declined: Vec::new(),
    };
    let Some(notifications) = host.services().notifications() else {
        return Ok(unavailable(
            "This daemon has no notification service".into(),
        ));
    };
    let mut unreadable = Vec::new();
    let notices = request
        .notices
        .into_iter()
        .filter_map(|notice| {
            let event = notice.event();
            if event.is_none() {
                unreadable.push(notice.id);
            }
            Some((notice.id, event?))
        })
        .collect();
    let answer = notifications.show_device_notices(
        client_id,
        super::super::notifications::device_notices::Claim {
            device: request.device,
            window: request.window,
            notices,
        },
        &request.posted,
    );
    // Only this connection waits for the desktop.
    Ok(
        match answer.recv_timeout(crate::notifications::TEST_TIMEOUT) {
            Ok(Ok(mut declined)) => {
                declined.append(&mut unreadable);
                ShowDeviceNoticesReply {
                    problem: None,
                    declined,
                }
            }
            Ok(Err(problem)) => unavailable(problem),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                unavailable("This computer's desktop did not answer in time".into())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                unavailable("This computer's notification service stopped".into())
            }
        },
    )
}

/// Admitted as a baseline request that acts on one conversation and stays
/// the person's would be: refused while the daemon shuts down, while startup
/// recovery holds that conversation, and on any agent's connection, since
/// answering a conversation's requests is the person's consent.
fn answer_pending(
    host: &SharedHost,
    client_id: ClientId,
    answer: ChatAnswerPending,
) -> Result<(), ProtocolError> {
    let chat_id = TerminalId::from_uuid(answer.chat_id);
    let open = || {
        ensure_open(host, None)?;
        super::super::recovery_admission::admit_target(host, chat_id)
    };
    // Refused before waiting at the gate, and again once admitted.
    open()?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    open()?;
    super::super::agent_execution::terminals::admit_person_only(
        host,
        client_id,
        super::super::agent_execution::terminals::Guardrail::Permissions,
    )?;
    super::super::chat::answer_pending(
        host,
        &answer.authority,
        chat_id,
        &answer.token,
        answer.action,
        answer.answers.into_iter().map(Into::into).collect(),
        answer.expires_at_ms,
    )
}
