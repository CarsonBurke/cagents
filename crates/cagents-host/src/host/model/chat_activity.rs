//! What a conversation started and what will bring it back: the agents its
//! lineage spawned and the automations related to it. Both are keyed by
//! lineage, so a relaunched conversation keeps what its predecessors began.
use rusqlite::params;

use super::{Registry, execution::decode};
use crate::{
    agent_execution::{Agent, Lineage, Origin, Run, Submit},
    automations::{MAX_RELATED, RelatedAutomation, Relation, Summary},
    model::{ChannelId, TerminalId},
};

/// An agent a lineage started, the prompt of its first run and its standing
/// run.
pub(crate) struct ChildRecord {
    pub agent: Agent,
    pub task: Option<String>,
    pub run: Run,
}

/// A value as the JSON of a saved record spells it, for `json_extract`.
fn json_text(value: &impl serde::Serialize) -> Result<String, String> {
    match serde_json::to_value(value).map_err(|error| error.to_string())? {
        serde_json::Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

impl Registry {
    /// The lineage `chat` belongs to; a session never registered is its own.
    pub(crate) fn chat_lineage(&self, chat: TerminalId) -> Result<Lineage, String> {
        Ok(self.session_lineage(chat)?.unwrap_or(Lineage(chat)))
    }

    /// The agents `lineage` started, open or closed, newest first.
    pub(crate) fn chat_children(
        &self,
        lineage: Lineage,
        limit: usize,
    ) -> Result<Vec<ChildRecord>, String> {
        let origin = super::execution::encode(&Origin::Child { parent: lineage })?;
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT a.record,
                    (SELECT r.request FROM agent_runs r WHERE r.agent = a.id ORDER BY r.rowid LIMIT 1)
                 FROM agents a WHERE a.origin = ?1 ORDER BY a.rowid DESC LIMIT ?2",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![origin, limit], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(agent, request)| {
                let agent: Agent = decode(&agent)?;
                let task = request
                    .as_deref()
                    .map(decode::<Submit>)
                    .transpose()?
                    .map(|request| request.prompt);
                let run = self.standing_agent_run(agent.id)?;
                Ok(ChildRecord { agent, task, run })
            })
            .collect()
    }

    /// The automations related to the conversation `chat` of `lineage`: those
    /// it requested, those whose runs take place in it, and those whose runs
    /// start in its channel; the soonest to run first.
    pub(crate) fn chat_automations(
        &self,
        lineage: Lineage,
        chat: TerminalId,
    ) -> Result<Vec<RelatedAutomation>, String> {
        let mut members = self.lineage_succession(lineage)?;
        if !members.contains(&chat) {
            members.insert(0, chat);
        }
        // The agents this conversation hosts, open or closed: an automation
        // that reuses one, or that started one, runs here.
        let mut agents = Vec::new();
        let mut started_by = Vec::new();
        {
            let mut statement = self
                .db
                .prepare_cached("SELECT record FROM agents WHERE session_id = ?1")
                .map_err(|error| error.to_string())?;
            for member in &members {
                let records = statement
                    .query_map([member.to_string()], |row| row.get::<_, String>(0))
                    .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
                    .map_err(|error| error.to_string())?;
                for record in records {
                    let agent: Agent = decode(&record)?;
                    agents.push(json_text(&agent.id)?);
                    if let Origin::Automation { id } = agent.origin {
                        started_by.push(id.to_string());
                    }
                }
            }
        }
        // The channel the conversation is in now, or was last placed in.
        let channels = self.session_channels(&members)?;
        let channel: Option<ChannelId> = members
            .iter()
            .find_map(|member| channels.get(member))
            .map(|home| home.id);
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT summary, requested, runs_here, in_channel FROM (
                    SELECT summary, next_due_ms, id,
                        coalesce(json_extract(record, '$.requested_by') = ?1, 0) AS requested,
                        coalesce(json_extract(record, '$.reuse_agent') IN (SELECT value FROM json_each(?2)), 0)
                            OR id IN (SELECT value FROM json_each(?3)) AS runs_here,
                        coalesce(?4 IS NOT NULL AND json_extract(record, '$.channel') = ?4, 0) AS in_channel
                    FROM automations WHERE deleted_ms IS NULL)
                 WHERE requested OR runs_here OR in_channel
                 ORDER BY next_due_ms IS NULL, next_due_ms, id LIMIT ?5",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(
                params![
                    json_text(&lineage)?,
                    serde_json::to_string(&agents).map_err(|error| error.to_string())?,
                    serde_json::to_string(&started_by).map_err(|error| error.to_string())?,
                    channel.map(|channel| json_text(&channel)).transpose()?,
                    MAX_RELATED,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|(summary, requested, runs_here)| {
                let summary: Summary = serde_json::from_str(&summary)
                    .map_err(|error| format!("Stored automation record is invalid: {error}"))?;
                let relation = if requested {
                    Relation::Requested
                } else if runs_here {
                    Relation::RunsHere
                } else {
                    Relation::Channel
                };
                Ok(RelatedAutomation::new(summary, relation))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "chat_activity/tests.rs"]
mod tests;
