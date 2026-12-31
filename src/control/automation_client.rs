use super::*;
use crate::automations::{Request, Response, Visibility};

impl ControlClient {
    /// Open an automation pane explicitly so later reuse can keep it visible.
    /// Older daemons leave pane publication to the window.
    pub fn open_automation_pane(
        &mut self,
        authority: crate::agent_execution::Authority,
        agent: crate::model::AgentId,
        source: crate::agent_execution::HostedSession,
    ) -> Result<Option<crate::workspace_model::views::Pane>, ControlError> {
        use crate::terminal_ipc::{capabilities::Capability, named::AutomationOpenPane};

        if !self.supports(Capability::AutomationOpenPane) {
            return Ok(None);
        }
        let request = self.for_device_with(
            ClientRequest::Agent {
                authority,
                operation: crate::agent_execution::Operation::Status(agent),
            },
            sign_here,
            None,
        );
        let ClientRequest::Agent { authority, .. } = self.restore_request_timeouts(request)? else {
            unreachable!("device authority must preserve the agent operation");
        };
        Ok(self
            .request_named(AutomationOpenPane {
                authority,
                agent,
                source,
            })?
            .map(|opened| opened.0))
    }

    /// Gives up what a trigger command of bot `id` found and no run took up,
    /// by its [`crate::automations::TriggerNote::holds`].
    pub fn discard_found(
        &mut self,
        authority: crate::agent_execution::Authority,
        id: uuid::Uuid,
        found: String,
    ) -> Result<(), ControlError> {
        use crate::terminal_ipc::{capabilities::Capability, named::AutomationDiscardFound};

        let too_old = || service_too_old("discard what a trigger found");
        if !self.supports(Capability::AutomationDiscardFound) {
            return Err(too_old());
        }
        let authority = self.device_authority(authority)?;
        self.request_named(AutomationDiscardFound {
            authority,
            id,
            found,
        })?
        .ok_or_else(too_old)
    }

    pub fn automation(
        &mut self,
        authority: crate::agent_execution::Authority,
        operation: Request,
    ) -> Result<Response, ControlError> {
        // Editing launch settings and removal can await an exact idle close.
        self.automation_until(
            authority,
            operation,
            Instant::now() + CHAT_CLOSE_TIMEOUT + Duration::from_secs(35),
        )
    }

    pub fn automation_with_visibility(
        &mut self,
        authority: crate::agent_execution::Authority,
        operation: Request,
    ) -> Result<Response, ControlError> {
        self.automation_with_visibility_until(
            authority,
            operation,
            Instant::now() + CHAT_CLOSE_TIMEOUT + Duration::from_secs(35),
        )
    }

    pub fn automation_with_visibility_until(
        &mut self,
        authority: crate::agent_execution::Authority,
        mut operation: Request,
        deadline: Instant,
    ) -> Result<Response, ControlError> {
        use crate::terminal_ipc::{
            capabilities::Capability,
            named::{
                AutomationJson, AutomationRunDetail, AutomationRunLookup, AutomationWithVisibility,
            },
        };

        if self.supports(Capability::AutomationJson) {
            if !self.supports(Capability::BotAutomations)
                && let Some(what) = bot_feature_lacks(&operation)
            {
                return Err(service_too_old(&format!("use {what}")));
            }
            if !self.supports(Capability::BotTriggers)
                && let Request::Create { definition, .. } | Request::Edit { definition, .. } =
                    &operation
                && definition.combines_triggers()
            {
                return Err(service_too_old("combine these triggers on one bot"));
            }
            if !self.supports(Capability::NewCandidates)
                && let Request::Create { definition, .. }
                | Request::Edit { definition, .. }
                | Request::Propose { definition, .. } = &operation
                && definition.has_new_candidates()
            {
                return Err(service_too_old("start a bot when there are new candidates"));
            }
            // It would add a bot instead.
            if operation.proposed_change().is_some() && !self.supports(Capability::BotChanges) {
                return Err(service_too_old(CHANGING_A_BOT));
            }
            let request = self.for_device_with(
                ClientRequest::Automation {
                    authority,
                    operation,
                },
                sign_here,
                Some(deadline),
            );
            let ClientRequest::Automation {
                authority,
                operation,
            } = self.restore_request_timeouts(request)?
            else {
                unreachable!("device authority must preserve the automation operation");
            };
            return self
                .request_named_until(
                    AutomationJson {
                        authority,
                        operation,
                    },
                    deadline,
                )?
                .map(|reply| reply.0)
                .ok_or(ControlError::UnexpectedMessage {
                    expected: "named automation reply",
                    actual: "no negotiated capability",
                });
        }
        if operation.proposed_change().is_some() {
            return Err(service_too_old(CHANGING_A_BOT));
        }
        if let Some(feature) = baseline_lacks(&operation) {
            return Err(service_too_old(&format!("use {feature}")));
        }
        let visibility = operation
            .definition_mut()
            .and_then(|definition| definition.visibility);
        let lookup = match operation {
            Request::ShowFiring { id } => Some(AutomationRunLookup::Firing(id)),
            Request::ShowRun { run } => Some(AutomationRunLookup::Run(run)),
            _ => None,
        }
        .filter(|_| self.supports(Capability::AutomationRunDetail));
        if lookup.is_some()
            || (AutomationWithVisibility::applies_to(&operation)
                && self.supports(Capability::AutomationVisibility))
        {
            let request = self.for_device_with(
                ClientRequest::Automation {
                    authority,
                    operation,
                },
                sign_here,
                Some(deadline),
            );
            let ClientRequest::Automation {
                authority,
                operation,
            } = self.restore_request_timeouts(request)?
            else {
                unreachable!("device authority must preserve the automation operation");
            };
            let reply = if let Some(lookup) = lookup {
                self.request_named_until(AutomationRunDetail { authority, lookup }, deadline)?
                    .map(|reply| Response::Detail(reply.0))
            } else {
                self.request_named_until(
                    AutomationWithVisibility {
                        authority,
                        operation,
                        visibility,
                    },
                    deadline,
                )?
                .map(|reply| reply.0)
            };
            return reply.ok_or(ControlError::UnexpectedMessage {
                expected: "named automation reply",
                actual: "no negotiated capability",
            });
        }
        if visibility == Some(Visibility::Headfull) {
            return Err(service_too_old("save headfull automations"));
        }
        let resolved = match &operation {
            Request::ResolveProposal { id, approved, .. }
                if self.supports(Capability::AutomationVisibility) =>
            {
                Some((*id, *approved))
            }
            _ => None,
        };
        let mut reply = self.automation_until(authority.clone(), operation, deadline)?;
        if let Some((id, approved)) = resolved {
            // A request answered before keeps its first answer.
            let saved = matches!(
                &reply,
                Response::Proposal(receipt) if !receipt.state.is_pending()
                    && receipt.state.approved().is_some() == approved
            );
            // Its receipt leaves out the visibility a read of it carries.
            return self
                .automation_with_visibility_until(authority, Request::Proposal { id }, deadline)
                .map_err(|error| {
                    if saved {
                        ControlError::ReceiptUnread(Box::new(error))
                    } else {
                        error
                    }
                });
        }
        // A daemon that did not negotiate visibility only supports the
        // historical background behavior.
        match &mut reply {
            Response::Automation(automation) => {
                automation.definition.visibility = Some(Visibility::Headless);
            }
            Response::Proposal(proposal) => {
                proposal.requested.visibility = Some(Visibility::Headless);
                proposal.definition.visibility = Some(Visibility::Headless);
            }
            _ => {}
        }
        Ok(reply)
    }

    /// What the automations that run each saved command are called. Refused
    /// where only some of them could be read, which would read as nobody.
    pub fn automations_by_command(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<std::collections::BTreeMap<uuid::Uuid, Vec<String>>, ControlError> {
        use crate::automations::MAX_HISTORY_PAGE;
        use crate::terminal_ipc::{ProtocolErrorCode, capabilities::Capability};

        if authority.token().is_some() || !self.supports(Capability::AutomationJson) {
            return Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Not every automation that runs a saved command can be listed here".into(),
                retryable: false,
            });
        }
        let mut commands = std::collections::BTreeMap::<_, Vec<_>>::new();
        let mut after = None;
        loop {
            let response = self.automation_with_visibility(
                authority.clone(),
                Request::List {
                    after,
                    limit: MAX_HISTORY_PAGE,
                },
            )?;
            let Response::Listed(rows) = response else {
                return Err(ControlError::UnexpectedMessage {
                    expected: "automation list",
                    actual: "another automation reply",
                });
            };
            after = rows
                .last()
                .filter(|_| rows.len() >= MAX_HISTORY_PAGE)
                .map(|row| row.id);
            for row in rows {
                if let Some(command) = row.command {
                    commands.entry(command).or_default().push(row.name);
                }
            }
            if after.is_none() {
                return Ok(commands);
            }
        }
    }

    pub fn automation_until(
        &mut self,
        authority: crate::agent_execution::Authority,
        operation: Request,
        deadline: Instant,
    ) -> Result<Response, ControlError> {
        let response = self.request_with_deadline(
            ClientRequest::Automation {
                authority,
                operation,
            },
            deadline,
        )?;
        match response {
            ServerResponse::Automation(response) => Ok(response),
            response => Err(unexpected_response("automation management", &response)),
        }
    }
}

const CHANGING_A_BOT: &str = "let an agent ask for a change to a bot";

/// Refuses what the connected service was released before.
fn service_too_old(to: &str) -> ControlError {
    ControlError::Remote {
        code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
        message: format!(
            "The running background service is too old to {to}. Update cagents there first."
        ),
        retryable: false,
    }
}

/// What `operation` uses that a daemon with [`Capability::AutomationJson`]
/// but without [`Capability::BotAutomations`] cannot understand.
fn bot_feature_lacks(operation: &Request) -> Option<&'static str> {
    match operation {
        Request::RunNow {
            external: Some(_), ..
        } => Some("external bot triggers"),
        Request::Create { definition, .. }
        | Request::Edit { definition, .. }
        | Request::Propose { definition, .. } => {
            if definition.when.is_external() || definition.when.is_shell_command() {
                Some("arbitrary bot triggers")
            } else if !definition.bot.is_default() {
                Some("bot settings and extra triggers")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// What `operation` uses that a daemon without
/// [`crate::terminal_ipc::named::AutomationJson`] can't carry, as the
/// refusal names it; `None` when it carries all of it.
fn baseline_lacks(operation: &Request) -> Option<&'static str> {
    const ANSWERING: &str = "automations that answer permission prompts";
    match operation {
        Request::PromptAnswering
        | Request::SetSessionPrompts { .. }
        | Request::PromptDecisions { .. } => Some(ANSWERING),
        Request::RunNow {
            external: Some(_), ..
        } => Some("bot triggers with event input"),
        Request::Create { definition, .. }
        | Request::Edit { definition, .. }
        | Request::Propose { definition, .. } => {
            if definition.when.answers_prompts() {
                Some(ANSWERING)
            } else if definition.when.stewards() {
                Some("automations that work through the steward queue")
            } else if definition.when.is_external() || definition.when.is_shell_command() {
                Some("bot triggers")
            } else if definition.when.is_new_candidates() {
                Some("bots that new candidates start")
            } else if definition.when.schedule().is_none() {
                Some("automations that run when a pull request merges")
            } else if definition.builtin.is_some() {
                Some("built-in automations")
            } else if definition.reuse_minutes.is_some() {
                Some("a reuse time")
            } else if definition.command.is_some() {
                Some("automations that run a saved command")
            } else if !definition.bot.is_default() {
                Some("bot settings")
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_execution::Authority, automations::Summary};
    use std::thread;

    #[test]
    fn automation_run_detail_preserves_visibility_on_the_negotiated_wire() {
        use crate::digest::hex;
        use crate::terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES,
            capabilities::{Capabilities, Capability},
            named::{
                AutomationRunDetail, AutomationRunDetailReply, AutomationRunLookup, Frame,
                NamedEnvelope, Operation, read_response,
            },
        };

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/wire-formats/capabilities/automation.run_detail.v1.json"
        ))
        .unwrap();
        let feature = AutomationRunDetail::CAPABILITY;
        assert_eq!(fixture["feature"], feature.name());
        let recorded_reply = fixture["response"].as_str().unwrap();
        let reply_bytes: Vec<u8> = (0..recorded_reply.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&recorded_reply[index..index + 2], 16).unwrap())
            .collect();
        let Frame::Named(recorded) = read_response(&mut reply_bytes.as_slice()).unwrap().unwrap()
        else {
            panic!("expected a named reply recording");
        };
        let mut detail = recorded
            .decode_payload::<AutomationRunDetailReply>()
            .unwrap()
            .0;
        assert_eq!(detail.definition.visibility, Some(Visibility::Headless));
        assert!(!detail.chat_detached);
        let id = uuid::Uuid::from_u128(1);
        assert_eq!(detail.firing.id, id);
        let proof = HostSessionProof {
            host_session_id: "session".into(),
            boot_id: "boot".into(),
            host_incarnation: "incarnation".into(),
        };
        let request = AutomationRunDetail {
            authority: Authority::default(),
            lookup: AutomationRunLookup::Firing(id),
        };
        let request_frame = NamedEnvelope::new(298, 41, proof.clone(), feature, request).unwrap();
        let reply_frame = NamedEnvelope::new(
            298,
            41,
            proof.clone(),
            feature,
            AutomationRunDetailReply(detail.clone()),
        )
        .unwrap();
        for (name, envelope) in [("request", request_frame), ("response", reply_frame)] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope.wire()).unwrap();
            assert_eq!(hex(&bytes), fixture[name].as_str().unwrap(), "{name}");
        }

        detail.chat_detached = true;
        for capability in [feature, Capability::AutomationVisibility] {
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            daemon
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = proof.clone();
            let reply_detail = detail.clone();
            let peer = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
                let reply = |request_id, response| ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response { response },
                };
                let welcome = reply(
                    connect.request_id,
                    ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                );
                write_frame(
                    &mut daemon,
                    &Capabilities::only(capability).with_frame(welcome),
                )
                .unwrap();

                let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
                let request = codec
                    .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                    .unwrap()
                    .unwrap();
                match request {
                    Frame::Named(request) if capability == feature => {
                        assert_eq!(request.capability(), Some(feature));
                        let payload: AutomationRunDetail = request.decode_payload().unwrap();
                        assert_eq!(payload.authority, Authority::default());
                        assert!(
                            matches!(payload.lookup, AutomationRunLookup::Firing(firing) if firing == id)
                        );
                        let reply = NamedEnvelope::new(
                            PROTOCOL_VERSION,
                            request.request_id,
                            proof.clone(),
                            feature,
                            AutomationRunDetailReply(reply_detail),
                        )
                        .unwrap();
                        write_frame(&mut daemon, &reply.wire()).unwrap();
                    }
                    Frame::Baseline(request) if capability != feature => {
                        assert!(matches!(request.request, ClientRequest::Automation {
                            operation: Request::ShowFiring { id: firing }, ..
                        } if firing == id));
                        write_frame(
                            &mut daemon,
                            &reply(
                                request.request_id,
                                ServerResponse::Automation(Response::Detail(reply_detail)),
                            ),
                        )
                        .unwrap();
                    }
                    _ => panic!("unexpected run detail request for {capability:?}"),
                }
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            let response = client
                .automation_with_visibility(Authority::default(), Request::ShowFiring { id })
                .unwrap();
            let Response::Detail(received) = response else {
                panic!("expected run detail, got {response:?}");
            };
            let mut expected = detail.clone();
            if capability != feature {
                expected.definition.visibility = None;
                expected.chat_detached = false;
            }
            assert_eq!(received, expected);
            peer.join().unwrap();
        }
    }

    /// Declines a request over a daemon that carries visibility only in some
    /// replies, and closes unless it `answers` the read of the receipt.
    /// Returns the receipt beside what the client made of it.
    fn decline_over_visibility_only(
        answers: bool,
    ) -> (crate::automations::Proposal, Result<Response, ControlError>) {
        use crate::{
            automations::{Proposal, ProposalState, builtin},
            terminal_ipc::{
                FrameCodec, MAX_FRAME_BYTES,
                capabilities::{Capabilities, Capability},
                named::{
                    AutomationWithVisibility, AutomationWithVisibilityReply, Frame, NamedEnvelope,
                },
            },
        };

        let mut definition = builtin::default_at(
            builtin::PERMISSION_REVIEWER,
            1,
            crate::agent_execution::Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
        )
        .unwrap();
        definition.builtin = None;
        definition.when = crate::automations::When::Schedule(crate::automations::Schedule {
            timezone: "UTC".into(),
            pattern: crate::automations::SchedulePattern::Daily { hour: 9, minute: 0 },
        });
        definition.visibility = Some(Visibility::Headfull);
        let id = uuid::Uuid::from_u128(1);
        let receipt = Proposal {
            id,
            revision: 1,
            owner: crate::agent_execution::Origin::User,
            requested: definition.clone(),
            definition,
            target_identity: crate::automations::DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            channel_title: None,
            changes: None,
            created_ms: 1,
            state: ProposalState::Declined,
        };
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let decided = receipt.clone();
        let peer = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let reply = |request_id, response| ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request_id),
                proof: proof.clone(),
                message: ServerMessage::Response { response },
            };
            let welcome = reply(
                connect.request_id,
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: Vec::new(),
                },
            );
            let feature = Capability::AutomationVisibility;
            write_frame(
                &mut daemon,
                &Capabilities::only(feature).with_frame(welcome),
            )
            .unwrap();
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            let Some(Frame::Baseline(request)) = codec
                .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a decision has no named form here");
            };
            assert!(matches!(
                request.request,
                ClientRequest::Automation {
                    operation: Request::ResolveProposal {
                        approved: false,
                        ..
                    },
                    ..
                }
            ));
            let response = Response::Proposal(Box::new(decided));
            write_frame(
                &mut daemon,
                &reply(
                    request.request_id,
                    ServerResponse::Automation(response.clone()),
                ),
            )
            .unwrap();
            let Some(Frame::Named(request)) = codec
                .read_decoding(&mut daemon, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("the receipt is read with its visibility");
            };
            let read: AutomationWithVisibility = request.decode_payload().unwrap();
            assert_eq!(read.operation, Request::Proposal { id });
            if !answers {
                return;
            }
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                proof.clone(),
                feature,
                AutomationWithVisibilityReply(response),
            )
            .unwrap();
            write_frame(&mut daemon, &reply.wire()).unwrap();
        });
        let result = ControlClient::from_stream(stream)
            .unwrap()
            .automation_with_visibility(
                Authority::default(),
                Request::ResolveProposal {
                    id,
                    revision: 1,
                    approved: false,
                },
            );
        peer.join().unwrap();
        (receipt, result)
    }

    #[test]
    fn a_decided_proposal_keeps_the_visibility_it_was_read_with() {
        let (receipt, result) = decline_over_visibility_only(true);
        assert_eq!(result.unwrap(), Response::Proposal(Box::new(receipt)));
    }

    #[test]
    fn a_decision_whose_receipt_is_unread_is_said_to_be_saved() {
        let (_, result) = decline_over_visibility_only(false);
        let error = result.unwrap_err();
        assert!(
            matches!(&error, ControlError::ReceiptUnread(cause) if cause.is_connection_closed()),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "Your decision was saved, but its receipt couldn't be read."
        );
    }

    #[test]
    fn automation_visibility_reads_fall_back_to_a_daemon_without_the_capability() {
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            let proof = HostSessionProof {
                host_session_id: "session".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            };
            let reply = |request_id, response| ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request_id),
                proof: proof.clone(),
                message: ServerMessage::Response { response },
            };
            write_frame(
                &mut daemon,
                &reply(
                    connect.request_id,
                    ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                ),
            )
            .unwrap();

            let request: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
            assert!(matches!(
                request.request,
                ClientRequest::Automation {
                    operation: Request::List {
                        after: None,
                        limit: 2
                    },
                    ..
                }
            ));
            let row = |id| Summary {
                id: uuid::Uuid::from_u128(id),
                revision: 1,
                name: format!("Review {id}"),
                provider: crate::agent::Provider::Omp,
                directory: "/repo".into(),
                enabled: false,
                next: None,
                active_firing: None,
                last_state: None,
                waiting: None,
                blocked: Some("example".into()),
                paused_because: None,
                failed_because: None,
                trigger_notes: Vec::new(),
                visibility: Visibility::Headless,
                event: None,
                command: None,
                builtin: None,
                pinned: false,
                project_agnostic: false,
                trigger_label: None,
                trigger_count: 0,
                other_triggers: Vec::new(),
                own_channel: false,
                runs_by_hand: None,
                channel: None,
                reuse_agent: None,
            };
            write_frame(
                &mut daemon,
                &reply(
                    request.request_id,
                    ServerResponse::Automation(Response::Listed(vec![row(1), row(2)])),
                ),
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream_with_deadline(
            stream,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        let response = client
            .automation_with_visibility(
                Authority::default(),
                Request::List {
                    after: None,
                    limit: 2,
                },
            )
            .unwrap();
        let Response::Listed(rows) = response else {
            panic!("expected baseline list response, got {response:?}");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "Review 2");
        assert!(
            rows.iter()
                .all(|row| row.visibility == Visibility::Headless)
        );
        peer.join().unwrap();
    }

    #[test]
    fn bot_features_are_refused_against_older_daemons_without_bot_capability() {
        use crate::automations::{
            BotOptions, ExternalTrigger, Schedule, SchedulePattern, When, builtin,
        };

        let target = crate::agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let mut plain = builtin::default(builtin::PERMISSION_REVIEWER, target).unwrap();
        plain.builtin = None;
        plain.when = When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        });

        let mut def = plain.clone();
        def.bot = BotOptions {
            pinned: true,
            ..Default::default()
        };
        assert_eq!(
            bot_feature_lacks(&Request::Create {
                id: Some(uuid::Uuid::from_u128(1)),
                definition: def,
            }),
            Some("bot settings and extra triggers")
        );

        let mut ext_def = plain.clone();
        ext_def.when = When::External {
            label: Some("wacli".into()),
        };
        assert_eq!(
            bot_feature_lacks(&Request::Create {
                id: Some(uuid::Uuid::from_u128(2)),
                definition: ext_def,
            }),
            Some("arbitrary bot triggers")
        );

        assert_eq!(
            bot_feature_lacks(&Request::RunNow {
                id: uuid::Uuid::from_u128(3),
                execution_revision: 1,
                request: uuid::Uuid::from_u128(4),
                confirmed: true,
                shown_command: None,
                external: Some(ExternalTrigger {
                    input: Some("hi".into()),
                    source: Some("cli".into()),
                }),
            }),
            Some("external bot triggers")
        );

        assert_eq!(
            bot_feature_lacks(&Request::Create {
                id: Some(uuid::Uuid::from_u128(5)),
                definition: plain,
            }),
            None
        );
    }
}
