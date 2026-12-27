use super::*;
use crate::commands::{Request, Response};

impl ControlClient {
    pub fn command(
        &mut self,
        authority: Authority,
        operation: Request,
    ) -> Result<Response, ControlError> {
        self.command_before(authority, operation, None)
    }

    pub fn command_before(
        &mut self,
        authority: Authority,
        operation: Request,
        deadline: Option<Instant>,
    ) -> Result<Response, ControlError> {
        use crate::terminal_ipc::{capabilities::Capability, named::CommandJson};

        let budget = if matches!(&operation, Request::Run(_)) {
            AGENT_RESUME_TIMEOUT
        } else {
            io_timeout()
        };
        let until = Instant::now() + budget;
        let deadline = deadline.map_or(until, |deadline| deadline.min(until));
        if self.supports(Capability::CommandJson) {
            let request = self.for_device_with(
                ClientRequest::Command {
                    authority,
                    operation,
                },
                sign_here,
                Some(deadline),
            );
            let ClientRequest::Command {
                authority,
                operation,
            } = self.restore_request_timeouts(request)?
            else {
                unreachable!("device authority must preserve the command operation");
            };
            return self
                .request_named_until(
                    CommandJson {
                        authority,
                        operation,
                    },
                    deadline,
                )?
                .map(|reply| reply.0)
                .ok_or(ControlError::UnexpectedMessage {
                    expected: "named command reply",
                    actual: "no negotiated capability",
                });
        }
        let response = self.request_with_deadline(
            ClientRequest::Command {
                authority,
                operation,
            },
            deadline,
        )?;
        match response {
            ServerResponse::Command(response) => Ok(response),
            response => Err(unexpected_response("a saved command reply", &response)),
        }
    }
}
