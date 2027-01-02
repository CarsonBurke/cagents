//! Reads of what a conversation started and what will bring it back, for its
//! activity in the inspector. The person's window may read any conversation's;
//! an agent session reads only its own lineage's, as `cagents agent list`
//! lists only the agents that lineage started, and only the automations of its
//! own project, as its other automation reads are.
use crate::{
    agent_execution::{
        Authority, Lineage, MESSAGE_RUN_KEY, Origin,
        children::{Child, Children},
        mailbox::Party,
        owner_run_session,
    },
    automations::RelatedAutomations,
    chat::waiting_work::{Entry, Sender, TEXT_BYTES},
    model::{RunId, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};

use super::{
    agent_execution,
    model::AuthorityError,
    state::{ClientId, SharedHost},
};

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
            .ok_or_else(|| denied(super::automations::service::no_session(host, authority)))?;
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

/// Refuses a connection that acts for a session, here or on a linked
/// computer.
fn persons_own(host: &SharedHost, client: ClientId) -> Result<(), ProtocolError> {
    if agent_execution::terminals::acting_for(host, client).is_some() {
        return Err(denied(
            "Only the person can read or change what waits for a conversation",
        ));
    }
    Ok(())
}

/// Drops the entry `id` of [`waiting_work`] for the person, and says what
/// waits then.
pub(super) fn remove_waiting_work(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
    id: uuid::Uuid,
) -> Result<Vec<Entry>, ProtocolError> {
    persons_own(host, client)?;
    let agent = agent_execution::registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_for_session(chat)
        })
        .map_err(failed)?
        .ok_or_else(|| failed(agent_execution::LEFT_THE_QUEUE))?;
    agent_execution::remove_waiting(host, &agent, RunId::from_uuid(id)).map_err(failed)?;
    waiting_work(host, client, chat)
}

/// What others gave the agent of `chat` that its provider has yet to be
/// given, in the order it goes. For the person alone: it quotes what other
/// sessions wrote.
pub(super) fn waiting_work(
    host: &SharedHost,
    client: ClientId,
    chat: TerminalId,
) -> Result<Vec<Entry>, ProtocolError> {
    persons_own(host, client)?;
    let registry = agent_execution::registry(host).map_err(failed)?;
    let (agent, runs) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let Some(agent) = store.agent_for_session(chat).map_err(failed)? else {
            return Ok(Vec::new());
        };
        let runs = store.waiting_agent_runs(agent.id).map_err(failed)?;
        (agent, runs)
    };
    if runs.is_empty() {
        return Ok(Vec::new());
    }
    // Listing them reads the host's own state, so not under this lock.
    let live = agent_execution::live_sessions(host);
    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let slot_occupancy = runs
        .iter()
        .any(|run| run.waits == crate::chat::waiting_work::For::Slot)
        .then(|| store.slot_occupancy(&Origin::User).ok())
        .flatten();
    let mut entries = Vec::with_capacity(runs.len());
    // The courier lets what the person wrote go before any message, which
    // whatever is behind the message then waits for too.
    let mut after_person = false;
    for run in runs {
        let message = run.key.strip_prefix(MESSAGE_RUN_KEY);
        after_person |= message.is_some();
        let (from, mut text) = if let Some(id) = message {
            let id = id
                .parse()
                .map_err(|_| failed("A stored message ID is invalid"))?;
            // Without its message only the sealed frame is left, which no
            // window shows.
            let Some(message) = store.message(id).map_err(failed)? else {
                continue;
            };
            (Some(sender(message.from)), message.body)
        } else if let Some(session) = owner_run_session(&run.key) {
            let title = agent_execution::mailbox::session_title(&live, &store, session);
            (Some(Sender::Chat { title }), run.prompt)
        } else {
            let person = matches!(agent.origin, Origin::User);
            (person.then_some(Sender::Person), run.prompt)
        };
        text.truncate(text.floor_char_boundary(TEXT_BYTES));
        let slots = slot_occupancy.filter(|_| run.waits == crate::chat::waiting_work::For::Slot);
        entries.push(Entry {
            id: run.id.as_uuid(),
            from,
            text,
            files: run.files,
            waits: run.waits,
            after_person,
            slots,
        });
    }
    Ok(entries)
}

fn sender(party: Party) -> Sender {
    if party.is_cagents() {
        Sender::Cagents
    } else if party.lineage.is_none() && party.session.is_none() {
        Sender::Person
    } else {
        Sender::Chat { title: party.title }
    }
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
