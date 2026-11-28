use super::*;
use crate::automations::{Request, Response};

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
