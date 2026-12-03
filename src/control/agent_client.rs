use super::*;
use crate::agent_execution::{Operation, Reply};

impl ControlClient {
    pub fn agent(
        &mut self,
        authority: Authority,
        operation: Operation,
    ) -> Result<Reply, ControlError> {
        self.agent_before(authority, operation, None)
    }

    pub fn agent_before(
        &mut self,
        authority: Authority,
        operation: Operation,
        deadline: Option<Instant>,
    ) -> Result<Reply, ControlError> {
        let Operation::Inbox(query) = operation else {
            return self.agent_request_before(authority, operation, deadline);
        };
        let reply =
            self.agent_request_before(authority.clone(), Operation::PeekInbox(query), deadline)?;
        let Reply::Inbox(mut messages) = reply else {
            return Ok(reply);
        };
        use crate::agent_execution::mailbox::{MAX_PENDING, Receipt, State};
        // A message already handed to the conversation is acknowledged too:
        // the recipient has it now, so a refusal of that hand-over arriving
        // later must not give it again.
        let ids: Vec<_> = messages
            .iter()
            .filter(|message| matches!(message.state, State::Pending | State::Delivered))
            .map(|message| message.id)
            .collect();
        for chunk in ids.chunks(MAX_PENDING) {
            let receipt = self.agent_request_before(
                authority.clone(),
                Operation::AcknowledgeInbox(Receipt {
                    ids: chunk.to_vec(),
                }),
                deadline,
            );
            match receipt {
                Ok(Reply::InboxAcknowledged) => {
                    for message in &mut messages {
                        if chunk.contains(&message.id) {
                            message.state = State::Read;
                        }
                    }
                }
                result => {
                    // The bodies have arrived. A failed receipt must allow
                    // redelivery rather than discard them. Retire this socket
                    // so a late receipt cannot become a later request's reply.
                    match result {
                        Err(error) => {
                            tracing::debug!(%error, "mailbox receipt not confirmed; messages may be redelivered")
                        }
                        Ok(_) => tracing::debug!(
                            "unexpected mailbox receipt response; messages may be redelivered"
                        ),
                    }
                    let _ = self.stream.shutdown(std::net::Shutdown::Both);
                    break;
                }
            }
        }
        Ok(Reply::Inbox(messages))
    }

    fn agent_request_before(
        &mut self,
        authority: Authority,
        operation: Operation,
        deadline: Option<Instant>,
    ) -> Result<Reply, ControlError> {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(FrameError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "agent request deadline elapsed",
            ))
            .into());
        }
        // Requests that wait on teardown or a durable commit get a longer
        // budget than an ordinary reply; a caller's own deadline still bounds it.
        let budget = match &operation {
            Operation::Close(_) | Operation::CloseInterrupted { .. } => {
                Some(CHAT_CLOSE_TIMEOUT + Duration::from_secs(35))
            }
            Operation::SendMessage(_)
            | Operation::Send(_)
            | Operation::Compact(_)
            | Operation::CompactTracked(_)
            | Operation::Inbox(_)
            | Operation::PeekInbox(_)
            | Operation::AcknowledgeInbox(_)
            | Operation::Submit(_)
            | Operation::Console {
                command: crate::agent_execution::ConsoleCommand::Submit { .. },
                ..
            } => Some(AGENT_SUBMIT_TIMEOUT),
            Operation::Prompt { .. }
            | Operation::ContinueInterrupted { .. }
            | Operation::Deliver(_)
            | Operation::Resume(_) => Some(AGENT_RESUME_TIMEOUT),
            _ => None,
        }
        .map(|budget| Instant::now() + budget);
        let request = ClientRequest::Agent {
            authority,
            operation,
        };
        let response = match budget.into_iter().chain(deadline).min() {
            Some(deadline) => self.request_with_deadline(request, deadline)?,
            None => self.request_strict(request)?,
        };
        match response {
            ServerResponse::Agent(reply) => Ok(reply),
            response => Err(unexpected_response("agent execution", &response)),
        }
    }
}
