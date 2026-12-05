use super::*;
use crate::permission_review::{Request, Response};

impl ControlClient {
    /// Reads or changes the built-in Permission reviewer.
    pub fn permission_reviewer(
        &mut self,
        authority: crate::agent_execution::Authority,
        operation: Request,
    ) -> Result<Response, ControlError> {
        let response = self.request_with_deadline(
            ClientRequest::PermissionReviewer {
                authority,
                operation,
            },
            Instant::now() + Duration::from_secs(10),
        )?;
        match response {
            ServerResponse::PermissionReviewer(response) => Ok(response),
            response => Err(unexpected_response("the Permission reviewer", &response)),
        }
    }
}
