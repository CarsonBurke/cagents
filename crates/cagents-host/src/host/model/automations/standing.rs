//! The instructions the chat of an automation that answers permission prompts
//! was started with. They go in the chat's launch, so its provider has them at
//! every start and after every compaction, and its runs carry only prompts.
//!
//! What is kept here is only for that launch. Once the chat is open, its own
//! launch says what it was given: a run goes without the instructions only
//! where that has exactly the current ones.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, params};

use super::{Automation, Registry};
use crate::{
    agent_execution::{Agent, HostedSession, Spec, Surface},
    chat::instructions,
    model::AgentId,
};

/// Kept in the agent's record under a name of its own, which a version that
/// doesn't know it leaves alone.
const STANDING: &str = "$.standing_instructions";

/// Whether an agent of `spec` can be started with `text`.
pub(super) fn can_have(spec: &Spec, text: &str) -> bool {
    spec.surface == Surface::Chat && instructions::launch_arguments(spec.provider, text).is_some()
}

/// Has the first launch of `agent` give it `text`.
pub(super) fn keep(db: &Connection, agent: AgentId, text: &str) -> Result<(), String> {
    db.execute(
        &format!("UPDATE agents SET record=json_set(record,'{STANDING}',?2) WHERE id=?1"),
        params![agent.to_string(), text],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

fn kept(db: &Connection, agent: AgentId) -> Result<Option<String>, String> {
    db.query_row(
        &format!("SELECT json_extract(record,'{STANDING}') FROM agents WHERE id=?1"),
        [agent.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
    .map_err(|error| error.to_string())
}

/// What `agent` goes by in all of its conversation, or `None` where its launch
/// gives it nothing of the sort, as an earlier version's didn't.
fn stated(db: &Connection, agent: &Agent) -> Result<Option<String>, String> {
    match &agent.session {
        Some(HostedSession::Chat(session)) => {
            Ok(instructions::of(&session.launch).map(Cow::into_owned))
        }
        Some(HostedSession::Terminal(_)) => Ok(None),
        None => kept(db, agent.id),
    }
}

/// Whether `agent` goes by exactly `text` in all of its conversation.
pub(super) fn in_force(db: &Connection, agent: &Agent, text: &str) -> Result<bool, String> {
    Ok(stated(db, agent)?.as_deref() == Some(text))
}

/// `instructions` as a launch gives them.
pub(super) fn text(instructions: &str) -> &str {
    instructions.trim_end()
}

/// What a chat of `automation` is to go by now, if all it does is answer
/// prompts. A chat that other runs go on in too is told in each prompt instead.
fn wanted(automation: &Automation) -> Option<String> {
    let definition = &automation.definition;
    definition
        .only_answers_prompts()
        .then(|| text(&definition.prompt).to_owned())
}

/// Whether the launch of `agent` states instructions other than those of
/// `automation` now. No message can replace them, since they outrank it. So no
/// run goes on in such a chat.
pub(super) fn contradicts(
    db: &Connection,
    automation: &Automation,
    agent: &Agent,
) -> Result<bool, String> {
    Ok(stated(db, agent)?.is_some_and(|stated| wanted(automation) != Some(stated)))
}

/// Whether `automation` is better off with a new chat than with that of
/// `agent`: it states other instructions, or none where a new one would have
/// them.
pub(super) fn outdated(
    db: &Connection,
    automation: &Automation,
    agent: &Agent,
) -> Result<bool, String> {
    let (stated, wanted) = (stated(db, agent)?, wanted(automation));
    Ok(match &wanted {
        Some(text) if stated.is_none() => can_have(&automation.definition.agent, text),
        _ => stated.is_some() && stated != wanted,
    })
}

impl Registry {
    /// What the launch of `agent` gives it as standing instructions.
    pub(in crate::host) fn agent_standing_instructions(
        &self,
        agent: AgentId,
    ) -> Result<Option<String>, String> {
        kept(&self.db, agent)
    }
}
