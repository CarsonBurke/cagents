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
        let budget = if matches!(&operation, Request::Run(_)) {
            AGENT_RESUME_TIMEOUT
        } else {
            io_timeout()
        };
        let until = Instant::now() + budget;
        let response = self.request_with_deadline(
            ClientRequest::Command {
                authority,
                operation,
            },
            deadline.map_or(until, |deadline| deadline.min(until)),
        )?;
        match response {
            ServerResponse::Command(response) => Ok(response),
            response => Err(unexpected_response("a saved command reply", &response)),
        }
    }
}
