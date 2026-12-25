use super::*;
use crate::agent_execution::mailbox::{Inbox, Message};
use crate::agent_execution::{Operation, Reply};
use crate::model::MessageId;

/// What an inbox read returned, and which of it the read newly received:
/// those no conversation or earlier read had been given.
pub struct Received {
    pub messages: Vec<Message>,
    pub new: Vec<MessageId>,
}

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
        Ok(match self.receive_before(authority, query, deadline)? {
            Ok(received) => Reply::Inbox(received.messages),
            Err(reply) => reply,
        })
    }

    /// Reads the caller's messages as [`Operation::Inbox`] does, and says
    /// which of them this read newly received. A reply other than messages
    /// is given back as it came.
    pub fn receive_before(
        &mut self,
        authority: Authority,
        query: Inbox,
        deadline: Option<Instant>,
    ) -> Result<Result<Received, Reply>, ControlError> {
        let reply =
            self.agent_request_before(authority.clone(), Operation::PeekInbox(query), deadline)?;
        let Reply::Inbox(mut messages) = reply else {
            return Ok(Err(reply));
        };
        use crate::agent_execution::mailbox::{MAX_PENDING, Receipt, State};
        let new = messages
            .iter()
            .filter(|message| message.state == State::Pending)
            .map(|message| message.id)
            .collect();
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
        Ok(Ok(Received { messages, new }))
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
        let budget =
            operation_budget(&operation, deadline.is_some()).map(|budget| Instant::now() + budget);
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

/// How long to wait for the reply to `operation`, where that is longer than
/// for an ordinary one, as when it waits on teardown or a durable commit. A
/// caller's own deadline still bounds it.
pub(super) fn operation_budget(operation: &Operation, has_deadline: bool) -> Option<Duration> {
    match operation {
        Operation::Close(_) | Operation::CloseInterrupted { .. } => {
            Some(CHAT_CLOSE_TIMEOUT + Duration::from_secs(35))
        }
        // One poll of a wait for messages. Were it to give up before the
        // wait's deadline, its caller would read that as the end of the wait.
        Operation::Inbox(_) | Operation::PeekInbox(_) if has_deadline => None,
        // An interrupt or an answer waits for the provider to confirm it, and
        // perhaps an earlier input first.
        Operation::Control { .. }
        | Operation::SendMessage(_)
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
        Operation::Transcript(_) => Some(TRANSCRIPT_TIMEOUT),
        _ => None,
    }
}
