//! Reads of what a conversation started and what will bring it back, for its
//! activity in the inspector. The person's window may read any conversation's;
//! an agent session reads only its own lineage's, as `cagents agent list`
//! lists only the agents that lineage started, and only the automations of its
//! own project, as its other automation reads are.
use crate::{
    agent_execution::{
        Authority, Lineage, Origin,
        children::{Child, Children},
    },
    automations::RelatedAutomations,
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

/// A caller allowed to read the activity of a conversation.
struct Reader {
    registry: agent_execution::SharedRegistry,
    lineage: Lineage,
    /// The caller's own live session here; `None` for the person, or an
    /// agent session on a linked computer.
    source: Option<TerminalId>,
    person: bool,
}

/// The lineage of `chat` once `authority`'s caller may read its activity.
fn reader(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
) -> Result<Reader, ProtocolError> {
    let (origin, source) =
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
    Ok(Reader {
        registry,
        lineage,
        source,
        person: matches!(origin, Origin::User),
    })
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
) -> Result<Children, ProtocolError> {
    let Reader {
        registry, lineage, ..
    } = reader(host, authority, chat)?;
    let limit = limit.clamp(1, crate::agent_execution::children::MAX_LISTED);
    let (records, truncated) = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_children(lineage, usize::from(limit))
        .map_err(failed)?;
    // The live state comes from each provider, outside the registry lock.
    let children = records
        .into_iter()
        .map(|record| {
            let state = agent_execution::agent_state(host, &record.agent, record.run.state);
            Child::new(record.agent, record.task.as_deref(), record.run, state)
        })
        .collect();
    Ok(Children {
        children,
        truncated,
    })
}

/// The automations related to the conversation of `chat`. An agent session
/// reads them as it reads its project's automations: from a live session
/// here, and only those of its own project.
pub(super) fn automations(
    host: &SharedHost,
    authority: &Authority,
    chat: TerminalId,
) -> Result<RelatedAutomations, ProtocolError> {
    let reader = reader(host, authority, chat)?;
    let project = if reader.person {
        None
    } else {
        let source = reader
            .source
            .ok_or_else(|| denied("A live hosted conversation is required"))?;
        let (_, repository) =
            super::automations::service::hosted_project(host, &reader.registry, source)
                .map_err(super::automations::service::Error::into_protocol)?;
        Some(repository)
    };
    reader
        .registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_automations(reader.lineage, chat, project.as_deref())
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
