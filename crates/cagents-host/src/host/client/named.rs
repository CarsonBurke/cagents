//! Named requests are decoded and authorized one operation at a time.

use super::*;
use crate::daemon::holder_registry::Kind;
use crate::terminal::typing::Typing;
use crate::terminal_ipc::named::{
    AccountCheck, AccountCheckReply, AccountChecked, AccountModels, AccountOwnSettings,
    AccountReport, AccountReportReply, AccountsHistory, AgentSchedule, AgentSettings, AgentSlots,
    AgentSlotsReply, AgentStanding, AgentStandings, AgentStandingsReply, AgentsLost,
    AgentsLostReply, ArtifactShow, AttachCheckedTerminal, AttachCheckedTerminalReply, AttendedSide,
    AttendedSideReply, AutomationDiscardFound, AutomationJson, AutomationOpenPane,
    AutomationRunDetail, AutomationRunDetailReply, AutomationRunLookup, AutomationWithVisibility,
    AutomationWithVisibilityReply, BranchAsk, CandidateItems, CandidateItemsReply, CandidateList,
    CandidateRevision, ChatAccountRoute, ChatAnswerPending, ChatAnswerPendingReply,
    ChatAutomations, ChatBranchBefore, ChatBranchBeforeReply, ChatChildren, ChatContinueOn,
    ChatFind, ChatFindReply, ChatLatest, ChatLatestReply, ChatOpenHistory, ChatOpenHistoryReply,
    ChatOwnWindow, ChatPendingRequests, ChatPendingRequestsReply, ChatReattach, ChatReattachReply,
    ChatReopens, ChatRequestTime, ChatRequestTimes, ChatRequestTimesReply, ChatResumesAfterStop,
    ChatResumesAfterStopReply, ChatRunningCommands, ChatRunningCommandsReply, ChatSent,
    ChatSentReply, ChatSettle, ChatStop, ChatStopReply, ChatTaskStop, ChatTaskStopReply,
    ChatUnfinished, ChatUnfinishedReply, ChatWaitingWork, ChatWaitingWorkReply, CheckoutChannel,
    CommandJson, CommandJsonReply, DaemonShutdownWaiting, DaemonShutdownWaitingReply,
    DeviceAnswerers, DeviceAnswerersReply, DevicePrompts, DevicePromptsReply, FindInTranscript,
    HostedChat, InterruptAgent, LimitWaitChange, LimitWaits, MergePullRequest,
    MergePullRequestReply, MobileSession, MobileSessions, MobileSessionsV2, ModelCatalog,
    ModelCatalogReply, NamedEnvelope, Operation, PendingRequestLine, PhoneWatching,
    PhoneWatchingReply, PrepareTerminalTranscript, PresentNotices, PresentNoticesReply,
    PromptDevices, PromptDevicesReply, Recorded, RecoverTerminal, RemoveAgentName, RenameProject,
    ReopenObservedProject, ReopenObservedProjectReply, ResolveExistingChat, RestartHostedChat,
    RestartHostedChatReply, RoutingUsage, SearchFiles, SendAsking, SendOnce, SessionListing,
    SessionListingV2, ShowDeviceNotices, ShowDeviceNoticesReply, StartAgent, StartAgentReply,
    StartAttached, StartAttachedReply, StartUpdate, StartUpdateReply, StewardQueue,
    StewardQueueReply, TerminalHookActivity, TerminalsRunning, UpdateInterruptionImpact,
    UpdateStatus, UpdateStatusReply, UsageReport, UsageReportReply, WatchFiles, WorkFetch,
    WorkHolders, WorkHoldersReply, WorkSentBack, WorkSentBackReply, WorkShow, WorkShowReply,
    WorkspaceSequence, WorkspaceSequenceReply, WorktreeCreation,
};

mod accounts;
mod agents;
mod automations;
mod candidates;
mod chats;
mod daemon_settings;
mod device;
mod project_trust;
mod terminals;
mod update;
mod usage;
mod work;
mod workspace;
mod worktree_cleanup;
mod worktrees;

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
    let proof = host.proof_arc();
    if let Err(error) = validate_proof(Some(&frame.proof), &proof) {
        let _ = push_error(delivery, host, frame.request_id, error);
        return false;
    }
    let capability = frame.capability().filter(|&name| negotiated.contains(name));
    if let Err(error) = admit_relay(host, client_id, &frame, capability) {
        return push_error(delivery, host, frame.request_id, error).is_ok();
    }
    let entered = Instant::now();
    let taking_up = host.lifecycle().taking_up();
    if !taking_up.has_everything()
        && let Err(error) = taking_up.wait_for(host, needs(&frame, capability))
    {
        return push_error(delivery, host, frame.request_id, error).is_ok();
    }
    if capability == Some(ChatTaskStop::CAPABILITY) {
        return match chats::stop_task(host, client_id, delivery, &frame, &proof) {
            Ok(()) => true,
            Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
        };
    }
    if capability == Some(ChatResumesAfterStop::CAPABILITY) {
        return match chats::resumes_after_stop(host, client_id, delivery, &frame, &proof) {
            Ok(()) => true,
            Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
        };
    }
    if capability == Some(ChatBranchBefore::CAPABILITY) {
        return match chats::branch_before(host, client_id, delivery, &frame, &proof) {
            Ok(()) => true,
            Err(error) => push_error(delivery, host, frame.request_id, error).is_ok(),
        };
    }
    let replay = match capability {
        Some(AttachCheckedTerminal::CAPABILITY) => Some(delivery.replay_hold()),
        Some(ChatReattach::CAPABILITY) => Some(delivery.chat_attach_hold()),
        _ => None,
    };
    let _custody_reply = if capability == Some(ChatOpenHistory::CAPABILITY)
        || capability == Some(crate::device_service::worktree_removal::Request::CAPABILITY)
        || capability == Some(crate::worktree_deletion::Request::CAPABILITY)
        || capability == Some(crate::work::Restore::CAPABILITY)
    {
        match CustodyReply::new(host, client_id) {
            Ok(reply) => Some(reply),
            Err(error) => return push_error(delivery, host, frame.request_id, error).is_ok(),
        }
    } else {
        None
    };
    let peer_request = super::super::device_trust::begin_request(host, client_id, delivery);
    let mut hook_claim = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(
            host,
            client_id,
            stream,
            &frame,
            &proof,
            RequestMeta {
                negotiated,
                entered,
            },
            pending_transcript,
            &mut hook_claim,
        )
    }))
    .unwrap_or_else(|_| {
        Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "the daemon failed while handling this request",
            false,
        ))
    });
    let (keep_open, flushed) = match result {
        Ok((reply, extras)) => {
            #[cfg(feature = "development")]
            if capability == Some(AutomationOpenPane::CAPABILITY) {
                // Delay only delivery on this connection. Dispatch has
                // released the control and agent gates and published the edit.
                reply_fixture::delay_open_pane_reply(|| host.client_standing().peer_pid(client_id));
            }
            let mut reply = super::super::delivery::Outbound::named(&proof, reply);
            let flushed = if hook_claim.is_some() {
                let (tx, rx) = crossbeam_channel::bounded(1);
                reply = reply.with_flush_notify(tx);
                Some(rx)
            } else {
                None
            };
            let pushed = if let Some(replay) = &replay {
                replay.push(reply).is_ok()
                    && extras.into_iter().all(|message| {
                        // An answer that follows the reply is to the same request.
                        let envelope = match message {
                            ServerMessage::Response { response } => {
                                super::super::delivery::Outbound::response(
                                    &proof,
                                    frame.request_id,
                                    crate::terminal_ipc::PreparedResponse::Decoded(response),
                                )
                            }
                            other => super::super::delivery::Outbound::broadcast(&proof, other),
                        };
                        replay.push(envelope).is_ok()
                    })
            } else {
                debug_assert!(extras.is_empty());
                delivery.push(reply).is_ok()
            };
            (pushed, flushed)
        }
        Err(error) => {
            if let Some(claim) = hook_claim.take() {
                crate::host::agent_execution::mailbox::settle_hook_claim(
                    host,
                    claim,
                    crate::host::model::ClaimOutcome::ReturnPending,
                );
            }
            (
                push_error(delivery, host, frame.request_id, error).is_ok(),
                None,
            )
        }
    };
    drop(replay);
    if let Some(claim) = hook_claim.take() {
        let delivered = keep_open && flushed.and_then(|rx| rx.recv().ok()).unwrap_or(false);
        let outcome = if delivered {
            crate::host::model::ClaimOutcome::KeepDelivered
        } else {
            crate::host::model::ClaimOutcome::ReturnPending
        };
        crate::host::agent_execution::mailbox::settle_hook_claim(host, claim, outcome);
    }
    let lapsed = peer_request.is_some_and(super::super::device_trust::InFlightRequest::finish);
    keep_open && !lapsed
}

/// Refuses a connection that relays a linked computer's mail all but what
/// [`relays`] lets it ask.
fn admit_relay(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    capability: Option<crate::terminal_ipc::capabilities::Capability>,
) -> Result<(), ProtocolError> {
    if host.peers().relays(client_id) && !relays(frame, capability) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "This connection relays a linked computer's mail and answers to prompts, and may do nothing else",
            false,
        ));
    }
    Ok(())
}

/// What the daemon answers `client_id` that asks for `operation`.
#[cfg(test)]
pub(in crate::host) fn ask_fixture<O: Operation>(
    host: &SharedHost,
    client_id: ClientId,
    operation: O,
) -> Result<O::Reply, ProtocolError> {
    let proof = current_proof(host);
    let frame = NamedEnvelope::new(PROTOCOL_VERSION, 1, proof.clone(), O::CAPABILITY, operation);
    let frame = frame.unwrap();
    let negotiated = Capabilities::supported();
    let capability = frame.capability().filter(|&name| negotiated.contains(name));
    admit_relay(host, client_id, &frame, capability)?;
    let (stream, _client) = UnixStream::pair().unwrap();
    let request = RequestMeta {
        negotiated,
        entered: Instant::now(),
    };
    let (reply, _) = dispatch(
        host, client_id, &stream, &frame, &proof, request, &mut None, &mut None,
    )?;
    Ok(reply.decode_payload().unwrap())
}

/// Whether a connection that relays a linked computer's mail may ask this: it
/// may do nothing else but wait for that mail and for changes to the sessions
/// here at once. The capability of that wait has a request for this computer's
/// own sessions too, so it is told by its kind.
fn relays(
    frame: &NamedEnvelope,
    capability: Option<crate::terminal_ipc::capabilities::Capability>,
) -> bool {
    use crate::{
        automations::prompts::remote,
        device_trust::{Relay, Sessions, SessionsV2},
    };
    match capability {
        Some(Relay::CAPABILITY) => true,
        // Whom the person allows is theirs to say.
        Some(DevicePrompts::CAPABILITY) => {
            frame.decode_payload().is_ok_and(|DevicePrompts(request)| {
                !matches!(request, remote::Request::SetAllowed { .. })
            })
        }
        Some(Sessions::CAPABILITY) => {
            matches!(frame.decode_payload(), Ok(Sessions::Watch(_)))
        }
        Some(SessionsV2::CAPABILITY) => {
            matches!(frame.decode_payload(), Ok(SessionsV2(Sessions::Watch(_))))
        }
        _ => false,
    }
}

struct RequestMeta {
    negotiated: Capabilities,
    entered: Instant,
}

fn dispatch(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    request: RequestMeta,
    pending_transcript: &mut Option<PendingTranscript>,
    hook_claim: &mut Option<crate::host::model::ConversationClaim>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::device_service;

    match frame
        .capability()
        .filter(|&name| request.negotiated.contains(name))
    {
        Some(crate::device_trust::RelayStatuses::CAPABILITY) => {
            device::relay_statuses(host, client_id, frame, proof)
        }
        Some(DaemonShutdownWaiting::CAPABILITY) => {
            let DaemonShutdownWaiting = payload::<DaemonShutdownWaiting>(frame)?;
            reply::<DaemonShutdownWaiting>(
                frame,
                proof,
                DaemonShutdownWaitingReply {
                    waiting: host.lifecycle().shutdown_waiting(),
                },
                Vec::new(),
            )
        }
        Some(crate::device_trust::Sessions::CAPABILITY) => {
            device::sessions(host, client_id, frame, proof)
        }
        Some(crate::device_trust::SessionsV2::CAPABILITY) => {
            device::sessions_v2(host, client_id, frame, proof)
        }
        Some(UpdateInterruptionImpact::CAPABILITY) => {
            device::update_interruption(host, client_id, frame, proof)
        }
        Some(AccountsHistory::CAPABILITY) => accounts::history(host, client_id, frame, proof),
        Some(AccountModels::CAPABILITY) => accounts::models(host, client_id, frame, proof),
        Some(AccountOwnSettings::CAPABILITY) => {
            accounts::own_settings(host, client_id, frame, proof)
        }
        Some(AccountCheck::CAPABILITY) => accounts::check(host, client_id, frame, proof),
        Some(AccountReport::CAPABILITY) => accounts::report(host, client_id, frame, proof),
        Some(ModelCatalog::CAPABILITY) => accounts::model_catalog(host, client_id, frame, proof),
        Some(RoutingUsage::CAPABILITY) => accounts::routing_usage(host, client_id, frame, proof),
        Some(crate::workspace_model::arrange::Arrangement::CAPABILITY) => {
            workspace::arrange(host, client_id, frame, proof)
        }
        Some(CheckoutChannel::CAPABILITY) => {
            workspace::checkout_channel(host, client_id, frame, proof)
        }
        Some(RenameProject::CAPABILITY) => workspace::rename_project(host, client_id, frame, proof),
        Some(RemoveAgentName::CAPABILITY) => agents::remove_name(host, client_id, frame, proof),
        Some(ChatUnfinished::CAPABILITY) => chats::unfinished(host, client_id, frame, proof),
        Some(ChatSettle::CAPABILITY) => chats::settle(host, client_id, frame, proof),
        Some(ChatReopens::CAPABILITY) => chats::reopens(host, client_id, frame, proof),
        Some(ChatLatest::CAPABILITY) => chats::latest(host, client_id, frame, proof),
        Some(ChatRunningCommands::CAPABILITY) => {
            chats::running_commands(host, client_id, frame, proof)
        }
        Some(ChatWaitingWork::CAPABILITY) => chats::waiting_work(host, client_id, frame, proof),
        Some(ChatSent::CAPABILITY) => chats::sent(host, client_id, frame, proof),
        Some(ChatFind::CAPABILITY) => chats::find(host, client_id, frame, proof),
        Some(ChatOwnWindow::CAPABILITY) => chats::own_window(host, client_id, frame, proof),
        Some(HostedChat::CAPABILITY) => chats::hosted(host, client_id, frame, proof),
        Some(RestartHostedChat::CAPABILITY) => chats::restart_hosted(host, client_id, frame, proof),
        Some(ChatReattach::CAPABILITY) => chats::reattach(host, client_id, stream, frame, proof),
        Some(terminals::EndCodexForChat::CAPABILITY) => {
            terminals::end_codex_for_chat(host, client_id, frame, proof)
        }
        Some(TerminalsRunning::CAPABILITY) => terminals::running(host, client_id, frame, proof),
        Some(ChatStop::CAPABILITY) => chats::stop(host, client_id, frame, proof),
        Some(ChatAccountRoute::CAPABILITY) => {
            accounts::route_chat(host, client_id, stream, frame, proof)
        }
        Some(LimitWaits::CAPABILITY) => {
            chats::limit_waits(host, client_id, frame, proof, request.entered)
        }
        Some(ChatContinueOn::CAPABILITY) => chats::continue_on(host, client_id, frame, proof),
        Some(ChatChildren::CAPABILITY) => agents::chat_children(host, client_id, frame, proof),
        Some(crate::device_trust::Relay::CAPABILITY) => {
            device::relay(host, client_id, frame, proof)
        }
        Some(DevicePrompts::CAPABILITY) => device::prompts(host, client_id, frame, proof),
        Some(DeviceAnswerers::CAPABILITY) => device::answerers(host, client_id, frame, proof),
        Some(PromptDevices::CAPABILITY) => device::prompt_devices(host, client_id, frame, proof),
        Some(AgentSchedule::CAPABILITY) => agents::schedule(host, client_id, frame, proof),
        Some(AgentSettings::CAPABILITY) => agents::settings(host, client_id, frame, proof),
        Some(InterruptAgent::CAPABILITY) => agents::interrupt(host, client_id, frame, proof),
        Some(SendOnce::CAPABILITY) => agents::send_once(host, client_id, stream, frame, proof),
        Some(SendAsking::CAPABILITY) => agents::send_asking(host, client_id, stream, frame, proof),
        Some(AgentStandings::CAPABILITY) => agents::standings(host, client_id, frame, proof),
        Some(AgentsLost::CAPABILITY) => agents::lost(host, client_id, frame, proof),
        Some(StartAgent::CAPABILITY) => agents::start(host, client_id, stream, frame, proof),
        Some(StartAttached::CAPABILITY) => {
            agents::start_attached(host, client_id, stream, frame, proof)
        }
        Some(AutomationDiscardFound::CAPABILITY) => {
            automations::discard_found(host, client_id, frame, proof)
        }
        Some(ChatAutomations::CAPABILITY) => automations::for_chat(host, client_id, frame, proof),
        Some(SessionListing::CAPABILITY) => agents::list_sessions(host, client_id, frame, proof),
        Some(SessionListingV2::CAPABILITY) => {
            agents::list_sessions_v2(host, client_id, frame, proof)
        }
        Some(FindInTranscript::CAPABILITY) => {
            agents::find_in_transcript(host, client_id, frame, proof)
        }
        Some(UsageReport::CAPABILITY) => usage::report(host, client_id, frame, proof),
        Some(CandidateRevision::CAPABILITY) => candidates::revision(host, client_id, frame, proof),
        Some(CandidateList::CAPABILITY) => candidates::list(host, client_id, frame, proof),
        Some(CandidateItems::CAPABILITY) => candidates::items(host, client_id, frame, proof),
        Some(StewardQueue::CAPABILITY) => candidates::steward(host, client_id, frame, proof),
        Some(WorkHolders::CAPABILITY) => work::holders(host, client_id, frame, proof),
        Some(WorkSentBack::CAPABILITY) => work::sent_back(host, client_id, frame, proof),
        Some(MergePullRequest::CAPABILITY) => work::merge(host, client_id, frame, proof),
        Some(StartUpdate::CAPABILITY) => update::start(host, client_id, stream, frame, proof),
        Some(UpdateStatus::CAPABILITY) => update::status(host, client_id, stream, frame, proof),
        Some(WorkShow::CAPABILITY) => work::show(host, client_id, frame, proof),
        Some(TerminalHookActivity::CAPABILITY) => {
            let (envelope, extras, claim) = agents::hook_activity(host, client_id, frame, proof)?;
            *hook_claim = claim;
            Ok((envelope, extras))
        }
        Some(AutomationWithVisibility::CAPABILITY) => {
            automations::with_visibility(host, client_id, stream, frame, proof)
        }
        Some(AutomationJson::CAPABILITY) => {
            automations::json(host, client_id, stream, frame, proof, request.negotiated)
        }
        Some(CommandJson::CAPABILITY) => {
            let CommandJson {
                authority,
                operation,
            } = payload::<CommandJson>(frame)?;
            let (response, extras) =
                command_response(host, client_id, stream, authority, operation)?;
            reply::<CommandJson>(frame, proof, CommandJsonReply(response), extras)
        }
        Some(AgentSlots::CAPABILITY) => agents::slots(host, client_id, frame, proof),
        Some(AutomationRunDetail::CAPABILITY) => {
            automations::run_detail(host, client_id, stream, frame, proof, request.negotiated)
        }
        Some(AutomationOpenPane::CAPABILITY) => {
            automations::open_pane(host, client_id, frame, proof)
        }
        Some(WorkspaceSequence::CAPABILITY) => {
            workspace::sequence(host, client_id, stream, frame, proof)
        }
        Some(ChatOpenHistory::CAPABILITY) => chats::open_history(host, client_id, frame, proof),
        Some(ResolveExistingChat::CAPABILITY) => {
            chats::resolve_existing(host, client_id, frame, proof)
        }
        Some(RecoverTerminal::CAPABILITY) => {
            terminals::recover(host, client_id, stream, frame, proof)
        }
        Some(AttachCheckedTerminal::CAPABILITY) => {
            terminals::attach_checked(host, client_id, stream, frame, proof)
        }
        Some(Typing::CAPABILITY) => terminals::typing(host, client_id, stream, frame, proof),
        Some(ReopenObservedProject::CAPABILITY) => {
            workspace::reopen_project(host, client_id, stream, frame, proof)
        }
        Some(device_service::editor::Request::CAPABILITY) => {
            device::edit_file(host, client_id, frame, proof)
        }
        Some(device_service::file_replace::Request::CAPABILITY) => {
            device::replace_file(host, client_id, frame, proof)
        }
        Some(device_service::worktree_removal::Request::CAPABILITY) => {
            worktrees::remove(host, client_id, frame, proof)
        }
        Some(crate::worktree_deletion::Request::CAPABILITY) => {
            worktrees::delete(host, client_id, frame, proof, request.negotiated)
        }
        Some(crate::work::Restore::CAPABILITY) => worktrees::restore(host, client_id, frame, proof),
        Some(WorktreeCreation::CAPABILITY) => {
            let WorktreeCreation(request) = payload::<WorktreeCreation>(frame)?;
            let answer = worktree_creation::answer(host, client_id, stream, &request)?;
            reply::<WorktreeCreation>(frame, proof, answer, Vec::new())
        }
        Some(WatchFiles::CAPABILITY) => {
            let WatchFiles(request) = payload::<WatchFiles>(frame)?;
            let answer = device_files::watch(host, client_id, stream, &request)?;
            reply::<WatchFiles>(frame, proof, answer, Vec::new())
        }
        Some(SearchFiles::CAPABILITY) => {
            let SearchFiles(request) = payload::<SearchFiles>(frame)?;
            let answer = device_files::search(host, client_id, stream, &request)?;
            reply::<SearchFiles>(frame, proof, answer, Vec::new())
        }
        Some(crate::work::PlanClearing::CAPABILITY) => {
            worktrees::plan_clearing(host, client_id, frame, proof)
        }
        Some(crate::work::RemovalBlocker::CAPABILITY) => {
            worktrees::removal_blocker(host, client_id, frame, proof)
        }
        Some(WorkFetch::CAPABILITY) => worktrees::fetch(host, client_id, frame, proof),
        Some(device_service::file_upload::TerminalFilePart::CAPABILITY) => {
            device::receive_terminal_file(host, client_id, frame, proof)
        }
        Some(device_service::stored_image::Request::CAPABILITY) => {
            device::read_stored_image(host, client_id, frame, proof)
        }
        Some(crate::chat::draft_commands::Request::CAPABILITY) => {
            device::draft_commands(host, client_id, frame, proof)
        }
        Some(PrepareTerminalTranscript::CAPABILITY) => {
            terminals::prepare_transcript(host, client_id, frame, proof, pending_transcript)
        }
        Some(ChatAnswerPending::CAPABILITY) => chats::answer(host, client_id, frame, proof),
        Some(MobileSessions::CAPABILITY) => {
            agents::mobile_sessions(host, client_id, stream, frame, proof)
        }
        Some(MobileSessionsV2::CAPABILITY) => {
            agents::mobile_sessions_v2(host, client_id, stream, frame, proof)
        }
        Some(ChatPendingRequests::CAPABILITY) => {
            chats::pending_requests(host, client_id, stream, frame, proof)
        }
        Some(ChatRequestTimes::CAPABILITY) => chats::request_times(host, client_id, frame, proof),
        Some(ArtifactShow::CAPABILITY) => agents::show_artifact_page(host, frame, proof),
        Some(crate::mobile::access::Request::CAPABILITY) => {
            device::phone_access(host, client_id, frame, proof)
        }
        Some(crate::device_service::project_trust::Request::CAPABILITY) => {
            project_trust::answer(host, client_id, frame, proof)
        }
        Some(crate::device_service::project_trust::v1::Request::CAPABILITY) => {
            project_trust::answer_v1(host, client_id, frame, proof)
        }
        Some(crate::device_service::worktree_cleanup::Request::CAPABILITY) => {
            worktree_cleanup::answer(host, client_id, frame, proof)
        }
        Some(crate::device_service::daemon_settings::Request::CAPABILITY) => {
            daemon_settings::answer(host, client_id, frame, proof)
        }
        Some(PhoneWatching::CAPABILITY) => device::phone_watching(host, client_id, frame, proof),
        Some(PresentNotices::CAPABILITY) => {
            let offer = payload::<PresentNotices>(frame)?;
            let notices = present_notices(host, client_id, offer)?;
            reply::<PresentNotices>(frame, proof, PresentNoticesReply { notices }, Vec::new())
        }
        Some(AttendedSide::CAPABILITY) => {
            let AttendedSide { used } = payload::<AttendedSide>(frame)?;
            super::super::agent_execution::terminals::admit_person_only(
                host,
                client_id,
                super::super::agent_execution::terminals::Guardrail::Attention,
            )?;
            let side = host.services().notifications().and_then(|notifications| {
                if let Some(used) = used {
                    let ago = std::time::Duration::from_millis(used.ms_ago);
                    notifications.window_used(&used.window, ago);
                }
                notifications.attended()
            });
            reply::<AttendedSide>(frame, proof, AttendedSideReply { side }, Vec::new())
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
/// starts and reads every definition as a schedule, and one on
/// [`AutomationJson`] may predate one of the events. It is refused anything
/// about an automation it doesn't know the start of, before it changes it,
/// rather than sent a definition it can't read.
fn refuse_unknown_automation(
    host: &SharedHost,
    operation: &crate::automations::Request,
    known: impl Fn(&crate::automations::Definition) -> bool,
) -> Result<(), ProtocolError> {
    if is_unknown_automation(host, operation, known)? {
        return Err(needs_newer_peer());
    }
    Ok(())
}

/// Whether `operation` is about a saved automation that isn't `known`.
fn is_unknown_automation(
    host: &SharedHost,
    operation: &crate::automations::Request,
    known: impl Fn(&crate::automations::Definition) -> bool,
) -> Result<bool, ProtocolError> {
    use crate::automations::Request;
    let (Request::Show { id } | Request::Edit { id, .. } | Request::SetEnabled { id, .. }) =
        operation
    else {
        return Ok(false);
    };
    let registry = super::super::agent_execution::registry(host)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    // A missing automation is the request's own refusal to give.
    Ok(registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .automation(*id)
        .is_ok_and(|automation| !known(&automation.definition)))
}

fn carries_event_definition(response: &crate::automations::Response) -> bool {
    use crate::automations::Response;
    let has_event = |definition: &crate::automations::Definition| {
        definition
            .all_triggers()
            .any(|when| when.schedule().is_none())
            || !definition.bot.extra_triggers.is_empty()
    };
    match response {
        Response::Automation(automation) => has_event(&automation.definition),
        Response::Proposal(proposal) => {
            has_event(&proposal.definition) || has_event(&proposal.requested)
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

fn command_response(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    mut authority: crate::agent_execution::Authority,
    operation: crate::commands::Request,
) -> Result<(crate::commands::Response, Vec<ServerMessage>), ProtocolError> {
    if authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        authority.presented_by(presenter);
    }
    let outcome = process_wire_request(
        host,
        client_id,
        ClientRequest::Command {
            authority,
            operation,
        },
        Some(stream),
        None,
    );
    crate::daemon::wake();
    let (response, extras, _) = outcome.map_err(WireFailure::reply)?;
    match response {
        crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Command(response)) => {
            Ok((response, extras))
        }
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "command request returned an unexpected reply",
            false,
        )),
    }
}

/// Admits a read of what the Work board of `scope` shows as the board's own
/// read is.
fn work_reader(
    host: &SharedHost,
    client: ClientId,
    scope: &crate::work::Scope,
) -> Result<super::super::work::Handle, ProtocolError> {
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client,
        &ClientRequest::Work(crate::work::Request::Board {
            scope: scope.clone(),
            fresh: false,
        }),
    )?;
    host.services().work().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The list of branches and pull requests is unavailable",
            false,
        )
    })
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
    request: crate::candidates::Request,
) -> Result<super::super::candidates::Handle, ProtocolError> {
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline's write of the same kind. Its handler then goes
    // by the authority the request carries.
    admit_shared_request(
        host,
        client,
        &ClientRequest::Candidates {
            authority: authority.clone(),
            request,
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

/// What has to be there before `frame` can be answered, as for a baseline
/// request.
fn needs(frame: &NamedEnvelope, capability: Option<Capability>) -> Needs {
    match capability {
        Some(DaemonShutdownWaiting::CAPABILITY) => Needs::Nothing,
        Some(AttachCheckedTerminal::CAPABILITY) => payload::<AttachCheckedTerminal>(frame)
            .map_or(Needs::Nothing, |attach| {
                Needs::Session(Kind::Terminal, attach.terminal_id)
            }),
        Some(Typing::CAPABILITY) => payload::<Typing>(frame).map_or(Needs::Nothing, |typing| {
            Needs::Session(Kind::Terminal, typing.terminal)
        }),
        Some(ChatStop::CAPABILITY) => payload::<ChatStop>(frame).map_or(Needs::Nothing, |stop| {
            Needs::Session(Kind::Native, stop.chat)
        }),
        Some(ChatReattach::CAPABILITY) => payload::<ChatReattach>(frame)
            .map_or(Needs::Nothing, |attach| {
                Needs::Session(Kind::Native, attach.session.id)
            }),
        Some(LimitWaits::CAPABILITY) => {
            payload::<LimitWaits>(frame).map_or(Needs::Nothing, limit_waits_needs)
        }
        _ => Needs::Everything,
    }
}

fn limit_waits_needs(request: LimitWaits) -> Needs {
    match request.chats.as_slice() {
        [chat] if request.change == Some(LimitWaitChange::Stop) => {
            Needs::Session(Kind::Native, *chat)
        }
        _ => Needs::Everything,
    }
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
        authority: authority.clone(),
        operation: crate::agent_execution::Operation::Context {
            scope: crate::agent_execution::directory::Scope::All,
            standing: false,
        },
    };
    let gate = control_gate(host);
    let mut shared = Some(gate.shared());
    admit_shared_request_or_ask(host, client_id, &gate, &mut shared, &listing, Some(stream))
        .map_err(WireFailure::reply)?;
    host.watchers()
        .mobile_snapshot_started(client_id, crate::terminal_ipc::MobileWatch::Sessions);
    crate::host::agent_execution::sessions_for_phone(host, &authority)
        .map_err(|message| agent_acceptance_refusal(message.into()))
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
            "The background service here can't show notifications".into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A linked computer's daemon asks for the prompts it was let answer over
    /// the connection it relays mail with, but never lets itself.
    #[test]
    fn a_relay_may_ask_for_prompts_but_not_to_be_allowed_them() {
        use crate::automations::prompts::remote::Request;
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("session"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        let capability = DevicePrompts::CAPABILITY;
        let id = uuid::Uuid::from_u128;
        let may = |request| {
            let request = DevicePrompts(request);
            let frame = NamedEnvelope::new(PROTOCOL_VERSION, 1, proof.clone(), capability, request);
            relays(&frame.unwrap(), Some(capability))
        };
        assert!(may(Request::Watch {
            by: id(3),
            seen: None
        }));
        assert!(!may(Request::SetAllowed {
            peer: id(1),
            deciders: Vec::new()
        }));
    }

    #[test]
    fn typing_waits_only_for_its_own_terminal() {
        let terminal = TerminalId::new();
        let typing = Typing {
            terminal,
            writer: uuid::Uuid::new_v4(),
            first: 1,
            input: None,
        };
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("session"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        let capability = Typing::CAPABILITY;
        let frame = NamedEnvelope::new(PROTOCOL_VERSION, 1, proof, capability, typing).unwrap();
        assert_eq!(
            needs(&frame, Some(capability)),
            Needs::Session(Kind::Terminal, terminal)
        );
        // One that wasn't agreed on is answered like any that isn't known.
        assert_eq!(needs(&frame, None), Needs::Everything);
    }

    #[test]
    fn chat_stop_and_single_limit_wait_stop_wait_only_for_their_own_chat() {
        let chat = TerminalId::new();
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("session"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        let stop = NamedEnvelope::new(
            PROTOCOL_VERSION,
            1,
            proof.clone(),
            ChatStop::CAPABILITY,
            ChatStop { chat, seen: 3 },
        )
        .unwrap();
        assert_eq!(
            needs(&stop, Some(ChatStop::CAPABILITY)),
            Needs::Session(Kind::Native, chat)
        );
        assert_eq!(needs(&stop, None), Needs::Everything);

        let limit_stop = NamedEnvelope::new(
            PROTOCOL_VERSION,
            2,
            proof.clone(),
            LimitWaits::CAPABILITY,
            LimitWaits {
                chats: vec![chat],
                change: Some(LimitWaitChange::Stop),
            },
        )
        .unwrap();
        assert_eq!(
            needs(&limit_stop, Some(LimitWaits::CAPABILITY)),
            Needs::Session(Kind::Native, chat)
        );
        assert_eq!(needs(&limit_stop, None), Needs::Everything);

        for other in [
            LimitWaits {
                chats: vec![chat],
                change: None,
            },
            LimitWaits {
                chats: vec![chat],
                change: Some(LimitWaitChange::Start),
            },
            LimitWaits {
                chats: vec![chat, TerminalId::new()],
                change: Some(LimitWaitChange::Stop),
            },
        ] {
            let frame = NamedEnvelope::new(
                PROTOCOL_VERSION,
                3,
                proof.clone(),
                LimitWaits::CAPABILITY,
                other,
            )
            .unwrap();
            assert_eq!(
                needs(&frame, Some(LimitWaits::CAPABILITY)),
                Needs::Everything
            );
        }
    }
}
