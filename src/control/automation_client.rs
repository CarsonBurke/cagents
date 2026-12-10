use super::*;
use crate::automations::{Request, Response, Visibility};

impl ControlClient {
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
            ProtocolErrorCode, capabilities::Capability, named::AutomationWithVisibility,
        };

        let visibility = operation
            .definition_mut()
            .and_then(|definition| definition.visibility);
        if AutomationWithVisibility::applies_to(&operation)
            && self.supports(Capability::AutomationVisibility)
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
            return self
                .request_named_until(
                    AutomationWithVisibility {
                        authority,
                        operation,
                        visibility,
                    },
                    deadline,
                )?
                .map(|reply| reply.0)
                .ok_or(ControlError::UnexpectedMessage {
                    expected: "automation visibility reply",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_execution::Authority, automations::Summary};
    use std::thread;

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
                blocked: Some("example".into()),
                visibility: Visibility::Headless,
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
