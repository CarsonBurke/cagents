//! What a conversation started and what will bring it back: the agents its
//! lineage spawned and the automations related to it. Both are keyed by
//! lineage, so a relaunched conversation keeps what its predecessors began.
use std::{collections::BTreeMap, ops::RangeInclusive};

use rusqlite::{OptionalExtension as _, params};

use super::{Registry, execution::decode};
use crate::{
    agent_execution::{Agent, Lineage, MESSAGE_RUN_KEY, Origin, Run, Submit},
    automations::{MAX_RELATED, RelatedAutomation, RelatedAutomations, Relation, Summary},
    model::{AgentId, ChannelId, RunId, TerminalId},
};

/// An agent a lineage started, the prompt of its first run and its standing
/// run.
pub(crate) struct ChildRecord {
    pub agent: Agent,
    pub task: Option<String>,
    pub run: Run,
}

/// An open agent `parent` started, and one of its runs.
pub(in crate::host) struct ChildRun {
    pub parent: Lineage,
    pub agent: Agent,
    pub run: Run,
}

/// Agents another session started, as their saved origin begins.
const STARTED_BY_SESSION: &str = "a.origin LIKE '{\"Child\":%'";
/// Run `r` was given to its agent `a` by the session that started it, or made of
/// a message that one sent it, rather than of anybody else's.
const GIVEN: &str = "(substr(r.idempotency_key, 1, length(:message)) <> :message
    OR EXISTS (SELECT 1 FROM messages m
               WHERE m.id = substr(r.idempotency_key, length(:message) + 1)
                 AND m.sender_lineage = json_extract(a.origin, '$.Child.parent')))";
/// Runs `r` of one agent, the last it was given first. An agent's runs lie in
/// the order it takes them, which a prompt that interrupted it goes ahead in,
/// so that order doesn't say which came last.
const LAST_GIVEN_FIRST: &str = "CASE WHEN json_valid(r.record)
    THEN json_extract(r.record, '$.accepted_ms') END DESC, r.rowid DESC";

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
                "SELECT a.record,
                    (SELECT r.request FROM agent_runs r WHERE r.agent = a.id ORDER BY r.rowid LIMIT 1)
                 FROM agents a WHERE a.origin = ?1 ORDER BY a.rowid DESC LIMIT ?2",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = statement
            .query_map(params![origin, limit.saturating_add(1)], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        let children = rows
            .into_iter()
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
            .collect::<Result<_, String>>()?;
        Ok((children, truncated))
    }

    /// The last run each open agent was given by the session that started it,
    /// of those agents that have no work left and that ended what it gave them
    /// since `since_ms`. A run made of anybody else's message is none: the
    /// session doesn't wait for it.
    pub(in crate::host) fn ended_child_runs(&self, since_ms: u64) -> Result<Vec<ChildRun>, String> {
        self.child_runs(
            &format!(
                "SELECT a.record, r.record FROM live_agents a JOIN agent_runs r
                     ON r.id = (SELECT r.id FROM agent_runs r
                                WHERE r.agent = a.id AND {GIVEN}
                                ORDER BY {LAST_GIVEN_FIRST} LIMIT 1)
                 WHERE {STARTED_BY_SESSION}
                   AND NOT EXISTS (SELECT 1 FROM agent_runs u WHERE u.agent = a.id
                       AND u.state IN ('accepted', 'running', 'waiting'))
                   AND (SELECT max(CASE WHEN json_valid(r.record)
                            THEN json_extract(r.record, '$.finished_ms') END)
                        FROM agent_runs r WHERE r.agent = a.id AND {GIVEN}) >= :since
                 ORDER BY r.rowid"
            ),
            rusqlite::named_params! {
                ":message": MESSAGE_RUN_KEY,
                ":since": i64::try_from(since_ms).unwrap_or(i64::MAX),
            },
        )
    }

    /// The runs of open agents a session started that wait for an answer.
    pub(in crate::host) fn waiting_child_runs(&self) -> Result<Vec<ChildRun>, String> {
        self.child_runs(
            &format!(
                "SELECT a.record, r.record FROM agent_runs r JOIN live_agents a ON a.id = r.agent
                 WHERE r.state = 'waiting' AND {STARTED_BY_SESSION} ORDER BY r.rowid"
            ),
            &[],
        )
    }

    fn child_runs(
        &self,
        query: &str,
        parameters: &[(&str, &dyn rusqlite::ToSql)],
    ) -> Result<Vec<ChildRun>, String> {
        let mut statement = self
            .db
            .prepare_cached(query)
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(parameters, |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut runs = Vec::with_capacity(rows.len());
        for (agent, run) in rows {
            let agent: Agent = decode(&agent)?;
            if let Origin::Child { parent } = agent.origin {
                runs.push(ChildRun {
                    parent,
                    agent,
                    run: decode(&run)?,
                });
            }
        }
        Ok(runs)
    }

    /// The lineages that started an open agent which has work left, and how
    /// many such agents each has.
    pub(in crate::host) fn unfinished_children(&self) -> Result<BTreeMap<Lineage, usize>, String> {
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT a.origin, count(DISTINCT a.id)
                 FROM agent_runs r JOIN live_agents a ON a.id = r.agent
                 WHERE r.state IN ('accepted', 'running', 'waiting') AND {STARTED_BY_SESSION}
                 GROUP BY a.origin"
            ))
            .map_err(|error| error.to_string())?;
        let origins = statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let mut parents = BTreeMap::new();
        for (origin, agents) in origins {
            if let Origin::Child { parent } = decode(&origin)? {
                parents.insert(parent, agents);
            }
        }
        Ok(parents)
    }

    /// Whether `agent` sent the session that started it a message in `when_ms`.
    pub(in crate::host) fn wrote_to_owner(
        &self,
        agent: &Agent,
        when_ms: RangeInclusive<u64>,
    ) -> Result<bool, String> {
        let (Origin::Child { parent }, Some(session)) = (&agent.origin, &agent.session) else {
            return Ok(false);
        };
        let sender = self.chat_lineage(session.id())?;
        self.db
            .prepare_cached(
                "SELECT 1 FROM messages WHERE recipient_lineage = ?1 AND sender_lineage = ?2
                     AND created_ms BETWEEN ?3 AND ?4 LIMIT 1",
            )
            .and_then(|mut statement| {
                statement.exists(params![
                    parent.to_string(),
                    sender.to_string(),
                    i64::try_from(*when_ms.start()).unwrap_or(i64::MAX),
                    i64::try_from(*when_ms.end()).unwrap_or(i64::MAX),
                ])
            })
            .map_err(|error| error.to_string())
    }

    /// The last run `agent` was given, rather than took as anybody else's
    /// message.
    pub(in crate::host) fn last_given_run(&self, agent: AgentId) -> Result<Option<RunId>, String> {
        self.agent_run_id(
            &format!(
                "SELECT r.id FROM agent_runs r JOIN agents a ON a.id = r.agent
                 WHERE r.agent = :agent AND {GIVEN}
                 ORDER BY {LAST_GIVEN_FIRST} LIMIT 1"
            ),
            rusqlite::named_params! {
                ":agent": agent.to_string(),
                ":message": MESSAGE_RUN_KEY,
            },
        )
    }

    /// The run of `agent` that waits for an answer.
    pub(in crate::host) fn waiting_run(&self, agent: AgentId) -> Result<Option<RunId>, String> {
        self.agent_run_id(
            "SELECT r.id FROM agent_runs r WHERE r.agent = :agent AND r.state = 'waiting'
             ORDER BY r.rowid LIMIT 1",
            rusqlite::named_params! { ":agent": agent.to_string() },
        )
    }

    fn agent_run_id(
        &self,
        query: &str,
        parameters: &[(&str, &dyn rusqlite::ToSql)],
    ) -> Result<Option<RunId>, String> {
        self.db
            .prepare_cached(query)
            .and_then(|mut statement| {
                statement
                    .query_row(parameters, |row| row.get::<_, String>(0))
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|id| {
                id.parse()
                    .map_err(|_| "Stored agent run ID is invalid".to_owned())
            })
            .transpose()
    }

    /// What `agent` was first asked to do.
    pub(in crate::host) fn agent_task(&self, agent: AgentId) -> Result<Option<String>, String> {
        let request: Option<String> = self
            .db
            .prepare_cached(
                "SELECT request FROM agent_runs WHERE agent = ?1 ORDER BY rowid LIMIT 1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row([agent.to_string()], |row| row.get(0))
                    .optional()
            })
            .map_err(|error| error.to_string())?;
        request
            .map(|request| Ok(decode::<Submit>(&request)?.subject().to_owned()))
            .transpose()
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
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|error| error.to_string())?;
        let truncated = rows.len() > MAX_RELATED;
        rows.truncate(MAX_RELATED);
        let automations = rows
            .into_iter()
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
            .collect::<Result<_, String>>()?;
        Ok(RelatedAutomations {
            automations,
            truncated,
        })
    }
}

#[cfg(test)]
#[path = "chat_activity/tests.rs"]
mod tests;
