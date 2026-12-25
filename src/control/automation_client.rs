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
            ProtocolErrorCode,
            capabilities::Capability,
            named::{
                AutomationJson, AutomationRunDetail, AutomationRunLookup, AutomationWithVisibility,
            },
        };

        if self.supports(Capability::AutomationJson) {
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
        if let Some(feature) = baseline_lacks(&operation) {
            return Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: format!("Update the daemon to use {feature}"),
                retryable: false,
            });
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
            return Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Update the daemon to save headfull automations".into(),
                retryable: false,
            });
        }
        let mut reply = self.automation_until(authority, operation, deadline)?;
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
        let mut commands = std::collections::BTreeMap::<_, Vec<_>>::new();
        for row in self.automations_with_commands(authority)? {
            if let Some(command) = row.command {
                commands.entry(command).or_default().push(row.name);
            }
        }
        Ok(commands)
    }

    /// Has the automations that run `command` go on with what it says at
    /// `revision`, which whoever changed it knows and was told they follow:
    /// those `told` names, or, told only that there may be some, all of them.
    /// One that isn't enabled stays so. Returns what those that didn't take it
    /// up are called: they won't start by themselves until someone reads the
    /// command and enables them again.
    pub fn follow_command(
        &mut self,
        authority: crate::agent_execution::Authority,
        command: uuid::Uuid,
        revision: u64,
        told: Option<&[String]>,
    ) -> Result<Vec<String>, ControlError> {
        let mut left = Vec::new();
        for row in self.automations_with_commands(authority.clone())? {
            if row.command != Some(command) || !row.enabled {
                continue;
            }
            if told.is_none_or(|told| told.contains(&row.name)) {
                let followed = self.automation_with_visibility(
                    authority.clone(),
                    Request::SetEnabled {
                        id: row.id,
                        revision: row.revision,
                        enabled: true,
                        confirmed: true,
                        shown_command: Some(revision),
                    },
                );
                match followed {
                    Ok(_) => continue,
                    Err(error @ ControlError::Remote { .. }) => {
                        tracing::warn!(automation = %row.id, %error, "an automation doesn't follow its changed command");
                    }
                    Err(error) => return Err(error),
                }
            }
            left.push(row.name);
        }
        Ok(left)
    }

    /// Every automation that runs a saved command.
    fn automations_with_commands(
        &mut self,
        authority: crate::agent_execution::Authority,
    ) -> Result<Vec<crate::automations::Summary>, ControlError> {
        use crate::automations::MAX_HISTORY_PAGE;
        use crate::terminal_ipc::{ProtocolErrorCode, capabilities::Capability};

        // A session is told only of its own project's, but for the person's
        // own shell.
        let scoped = authority.token().is_some() && !self.supports(Capability::PersonStanding);
        if scoped || !self.supports(Capability::AutomationJson) {
            return Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "Not every automation that runs a saved command can be listed here".into(),
                retryable: false,
            });
        }
        let mut running = Vec::new();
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
            running.extend(rows.into_iter().filter(|row| row.command.is_some()));
            if after.is_none() {
                return Ok(running);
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

/// What `operation` uses that a daemon without
/// [`crate::terminal_ipc::named::AutomationJson`] can't carry, as the
/// refusal names it; `None` when it carries all of it.
fn baseline_lacks(operation: &Request) -> Option<&'static str> {
    const ANSWERING: &str = "automations that answer permission prompts";
    match operation {
        Request::PromptAnswering
        | Request::SetSessionPrompts { .. }
        | Request::PromptDecisions { .. } => Some(ANSWERING),
        Request::Create { definition }
        | Request::Edit { definition, .. }
        | Request::Propose { definition, .. } => {
            if definition.when.answers_prompts() {
                Some(ANSWERING)
            } else if definition.when.stewards() {
                Some("automations that work through the steward queue")
            } else if definition.when.schedule().is_none() {
                Some("automations that run when a pull request merges")
            } else if definition.builtin.is_some() {
                Some("built-in automations")
            } else if definition.reuse_minutes.is_some() {
                Some("a reuse time")
            } else if definition.command.is_some() {
                Some("automations that run a saved command")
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
                visibility: Visibility::Headless,
                event: None,
                command: None,
                builtin: None,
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
}
