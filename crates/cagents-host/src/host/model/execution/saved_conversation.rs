//! What keeps a conversation from being opened twice when an agent goes on
//! with it from its provider's history ([`Destination::Saved`]): read inside
//! the transactions that accept the agent and that commit its launch, so two
//! devices that ask at once, or a window that opened it meanwhile, can't both
//! get it.

use super::super::views;
use super::{channel_open, decode};
use crate::{
    agent::Provider,
    agent_execution::{Agent, Destination, HostedSession, Placement, Saved, Spec, Submit},
    model::{AgentId, CardKind, ChannelId},
};
use rusqlite::{Connection, OptionalExtension};

/// The conversation `agent` was started to go on with, which every launch of
/// it resumes until it has a session: one that failed to start is still about
/// that conversation when the person prompts it again.
pub(super) fn of(db: &Connection, agent: AgentId) -> Result<Option<Saved>, String> {
    let request: Option<String> = db
        .query_row(
            "SELECT request FROM agent_runs WHERE agent = ?1 ORDER BY rowid LIMIT 1",
            [agent.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(
        match request.as_deref().map(decode::<Submit>).transpose()? {
            Some(Submit {
                destination: Destination::Saved(_, saved),
                ..
            }) => Some(saved),
            _ => None,
        },
    )
}

/// Refuses a conversation that a pane or an agent other than `except` has
/// open, stopped or not, or that another agent is starting on.
pub(super) fn require_unopened(
    db: &Connection,
    provider: Provider,
    conversation: &str,
    except: Option<AgentId>,
) -> Result<(), String> {
    const OPEN: &str = "This conversation is already open; go on with it there";
    let is_it = |(of, id): (Provider, String)| of == provider && id == conversation;
    let shown = views::occupied_for_start(db)
        .map_err(|error| error.to_string())?
        .iter()
        .flat_map(|view| &view.panes)
        .any(|pane| {
            // An agent's own pane shares its ID.
            except.is_none_or(|agent| pane.id.as_uuid() != agent.as_uuid())
                && pane.kind.conversation().is_some_and(is_it)
        });
    if shown {
        return Err(OPEN.into());
    }
    let mut query = db
        .prepare_cached("SELECT record FROM live_agents ORDER BY rowid")
        .map_err(|error| error.to_string())?;
    let agents = query
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    for record in &agents {
        let agent: Agent = decode(record)?;
        if Some(agent.id) == except {
            continue;
        }
        let held = match agent.session {
            Some(HostedSession::Chat(session)) => CardKind::Chat(session).conversation(),
            Some(HostedSession::Terminal(session)) => CardKind::Terminal(session).conversation(),
            None if agent.spec.provider == provider && starting(db, agent.id)? => {
                of(db, agent.id)?.map(|saved| (provider, saved.conversation))
            }
            None => None,
        };
        if held.is_some_and(is_it) {
            return Err(OPEN.into());
        }
    }
    Ok(())
}

/// The channel made for an earlier agent of the same caller that was to go on
/// with `conversation` but never started: trying again goes there, rather
/// than leaving it empty beside another. The caller has checked that nothing
/// has the conversation open ([`require_unopened`]), so none of these is
/// still starting.
pub(super) fn channel_of_failed_start(
    db: &Connection,
    origin_json: &str,
    spec: &Spec,
    conversation: &str,
) -> Result<Option<ChannelId>, String> {
    if spec.target.placement.is_some() {
        return Ok(None);
    }
    let mut query = db
        .prepare_cached(
            "SELECT record FROM live_agents WHERE origin = ?1 AND session_id IS NULL
             ORDER BY rowid DESC",
        )
        .map_err(|error| error.to_string())?;
    let agents = query
        .query_map([origin_json], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(|error| error.to_string())?;
    for record in &agents {
        let agent: Agent = decode(record)?;
        let Placement::Channel(channel) = agent.placement else {
            continue;
        };
        if agent.session.is_none()
            && agent.spec.provider == spec.provider
            && agent.spec.target.repository == spec.target.repository
            && agent.spec.target.placement.is_none()
            && channel_open(db, channel)?
            && of(db, agent.id)?.is_some_and(|saved| saved.conversation == conversation)
        {
            return Ok(Some(channel));
        }
    }
    Ok(None)
}

/// Whether `agent`, which has no session yet, may still get one from work it
/// accepted.
fn starting(db: &Connection, agent: AgentId) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_launches WHERE agent = ?1)
             OR EXISTS(SELECT 1 FROM agent_runs WHERE agent = ?1
                       AND state IN ('accepted', 'running', 'waiting'))",
        [agent.to_string()],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}
