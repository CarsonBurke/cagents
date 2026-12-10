//! Reads of what a conversation started and what will bring it back, for its
//! activity in the inspector. The person's window may read any conversation's;
//! an agent session reads only its own lineage's, as `cagents agent list`
//! lists only the agents that lineage started.
use crate::{
    agent_execution::{Authority, Lineage, Origin, children::Child},
    automations::RelatedAutomation,
    model::TerminalId,
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

use super::{agent_execution, model::AuthorityError, state::SharedHost};

fn denied(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::PermissionDenied, message, false)
}

fn failed(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// The lineage of `chat` once `authority`'s caller may read its activity.
fn readable_lineage(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
) -> Result<(agent_execution::SharedRegistry, Lineage), ProtocolError> {
    let (origin, _) =
        agent_execution::checked_caller(host, authority).map_err(|error| match error {
            AuthorityError::Denied(message) => denied(message),
            AuthorityError::Failed(message) => failed(message),
        })?;
    let registry = agent_execution::registry(host).map_err(failed)?;
    let lineage = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_lineage(chat)
        .map_err(failed)?;
    readable(&origin, lineage)?;
    Ok((registry, lineage))
}

/// Whether a caller of `origin` may read the activity of `lineage`'s
/// conversation: the person any, an agent session only its own.
fn readable(origin: &Origin, lineage: Lineage) -> Result<(), ProtocolError> {
    match origin {
        Origin::User => Ok(()),
        Origin::Child { parent } if *parent == lineage => Ok(()),
        Origin::Child { .. } | Origin::Automation { .. } | Origin::Browser => Err(denied(
            "An agent session can read the activity of its own conversation only",
        )),
    }
}

/// The agents the conversation of `chat` started, newest first.
pub(super) fn children(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
    limit: u16,
) -> Result<Vec<Child>, ProtocolError> {
    let (registry, lineage) = readable_lineage(host, authority, chat)?;
    let limit = limit.clamp(1, crate::agent_execution::children::MAX_LISTED);
    let records = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_children(lineage, usize::from(limit))
        .map_err(failed)?;
    // The live state comes from each provider, outside the registry lock.
    Ok(records
        .into_iter()
        .map(|record| {
            let state = agent_execution::agent_state(host, &record.agent, record.run.state);
            Child::new(record.agent, record.task.as_deref(), record.run, state)
        })
        .collect())
}

/// The automations related to the conversation of `chat`.
pub(super) fn automations(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
) -> Result<Vec<RelatedAutomation>, ProtocolError> {
    let (registry, lineage) = readable_lineage(host, authority, chat)?;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_automations(lineage, chat)
        .map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_person_reads_any_conversation_and_an_agent_only_its_own() {
        let own = Lineage(TerminalId::new());
        let other = Lineage(TerminalId::new());
        assert!(readable(&Origin::User, own).is_ok());
        assert!(readable(&Origin::User, other).is_ok());
        assert!(readable(&Origin::Child { parent: own }, own).is_ok());
        for origin in [
            Origin::Child { parent: other },
            Origin::Automation {
                id: uuid::Uuid::new_v4(),
            },
            Origin::Browser,
        ] {
            let refusal = readable(&origin, own).unwrap_err();
            assert_eq!(
                refusal.code,
                ProtocolErrorCode::PermissionDenied,
                "{origin:?}"
            );
        }
    }
}
