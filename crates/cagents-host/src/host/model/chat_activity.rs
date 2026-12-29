//! What a conversation started and what will bring it back: the agents its
//! lineage spawned and the automations related to it. Both are keyed by
//! lineage, so a relaunched conversation keeps what its predecessors began.
use std::collections::{BTreeSet, VecDeque};

use rusqlite::params;

use super::{
    Registry,
    execution::decode,
    records::{read_list, readable},
};
use crate::{
    agent_execution::{Agent, Lineage, Origin, Run, Submit},
    automations::{MAX_RELATED, RelatedAutomation, RelatedAutomations, Relation},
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

    /// The newest `limit` agents `lineage` started, open or closed, and
    /// whether it started more.
    pub(crate) fn chat_children(
        &self,
        lineage: Lineage,
        limit: usize,
    ) -> Result<(Vec<ChildRecord>, bool), String> {
        let origin = super::execution::encode(&Origin::Child { parent: lineage })?;
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT a.id, a.record, r.id, r.request FROM agents a LEFT JOIN agent_runs r
                    ON r.rowid = (SELECT min(first.rowid) FROM agent_runs first WHERE first.agent = a.id)
                 WHERE a.origin = ?1 ORDER BY a.rowid DESC LIMIT ?2",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = statement
            .query_map(params![origin, limit.saturating_add(1)], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        let children = rows
            .into_iter()
            .filter_map(|(id, agent, first, request)| {
                let agent: Agent = readable("agents", &id, decode(&agent))?;
                let task = first
                    .zip(request)
                    .and_then(|(run, request)| {
                        readable("agent_runs", &run, decode::<Submit>(&request))
                    })
                    .map(|request| request.prompt);
                let run = readable("agents", &id, self.standing_agent_run(agent.id))?;
                Some(ChildRecord { agent, task, run })
            })
            .collect();
        Ok((children, truncated))
    }

    /// The lineages of the agents `lineage` started, of the ones those started
    /// and so on: the nearest first, of those the open ones, and then the
    /// newest. At most `limit` of them, and none of an agent that never had a
    /// session, as it did nothing.
    pub(crate) fn lineages_below(
        &self,
        lineage: Lineage,
        limit: usize,
    ) -> Result<Vec<Lineage>, String> {
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT coalesce(l.lineage, a.session_id) FROM agents a
                 LEFT JOIN session_lineages l ON l.session_id = a.session_id
                 WHERE a.origin = ?1 AND a.session_id IS NOT NULL
                 ORDER BY a.closed, a.rowid DESC LIMIT ?2",
            )
            .map_err(|error| error.to_string())?;
        let mut below = Vec::new();
        let mut seen = BTreeSet::from([lineage]);
        let mut parents = VecDeque::from([lineage]);
        while below.len() < limit
            && let Some(parent) = parents.pop_front()
        {
            let origin = super::execution::encode(&Origin::Child { parent })?;
            let started = statement
                .query_map(params![origin, limit - below.len()], |row| {
                    row.get::<_, String>(0)
                })
                .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
                .map_err(|error| error.to_string())?;
            for id in started {
                let Some(lineage) = readable("session_lineages", &id, id.parse().map(Lineage))
                else {
                    continue;
                };
                if seen.insert(lineage) {
                    below.push(lineage);
                    parents.push_back(lineage);
                }
            }
        }
        Ok(below)
    }

    /// The automations related to the conversation `chat` of `lineage`: those
    /// it requested, those whose runs take place in it, and those whose runs
    /// start in its channel, in that order and each the soonest to run first.
    /// With `project`, only that project's.
    pub(crate) fn chat_automations(
        &self,
        lineage: Lineage,
        chat: TerminalId,
        project: Option<&std::path::Path>,
    ) -> Result<RelatedAutomations, String> {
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
                .prepare_cached("SELECT id, record FROM agents WHERE session_id = ?1")
                .map_err(|error| error.to_string())?;
            for member in &members {
                for agent in read_list("agents", &mut statement, [member.to_string()])? {
                    let agent: Agent = agent?;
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
                "SELECT id, summary, requested, runs_here FROM (
                    SELECT summary, next_due_ms, id,
                        coalesce(json_extract(record, '$.requested_by') = ?1, 0) AS requested,
                        coalesce(json_extract(record, '$.reuse_agent') IN (SELECT value FROM json_each(?2)), 0)
                            OR id IN (SELECT value FROM json_each(?3)) AS runs_here,
                        coalesce(?4 IS NOT NULL AND json_extract(record, '$.channel') = ?4, 0) AS in_channel
                    FROM automations WHERE deleted_ms IS NULL AND (?6 IS NULL OR repository = ?6))
                 WHERE requested OR runs_here OR in_channel
                 ORDER BY requested DESC, runs_here DESC, next_due_ms IS NULL, next_due_ms, id
                 LIMIT ?5",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = statement
            .query_map(
                params![
                    json_text(&lineage)?,
                    serde_json::to_string(&agents).map_err(|error| error.to_string())?,
                    serde_json::to_string(&started_by).map_err(|error| error.to_string())?,
                    channel.map(|channel| json_text(&channel)).transpose()?,
                    MAX_RELATED + 1,
                    project.map(super::repository_key).transpose()?,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let truncated = rows.len() > MAX_RELATED;
        rows.truncate(MAX_RELATED);
        let automations = rows
            .into_iter()
            .filter_map(|(id, summary, requested, runs_here)| {
                let summary = readable("automations", &id, self.summary_now(&summary))?;
                let relation = if requested {
                    Relation::Requested
                } else if runs_here {
                    Relation::RunsHere
                } else {
                    Relation::Channel
                };
                Some(RelatedAutomation::new(summary, relation))
            })
            .collect();
        Ok(RelatedAutomations {
            automations,
            truncated,
        })
    }
}

#[cfg(test)]
#[path = "chat_activity/tests.rs"]
mod tests;
