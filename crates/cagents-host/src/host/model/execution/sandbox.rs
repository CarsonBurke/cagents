//! Whether an agent always starts in its provider's sandbox: settled when the
//! agent is accepted, kept with it, and read by every launch of it.

use super::super::terminal_owners;
use super::{Registry, decode, saved_conversation};
use crate::{
    agent::Provider,
    agent_execution::{Agent, HostedSession, Lineage, MAX_PARENT_DEPTH, Origin},
    model::AgentId,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeSet;

/// Why a prompt ended whose agent an older daemon can't start as it is to.
const NOT_SENT_BY_OLDER: &str = "This wasn't sent: an earlier version of cagents was put back, \
    which doesn't keep all of this agent's settings. Update cagents before you send it again.";

/// An agent's sandbox setting, as `agent_policies.sandbox` holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Sandbox {
    /// Its provider's own settings decide.
    Unset = 0,
    /// It always starts in the sandbox, as the agent that started it runs.
    On = 1,
    /// The same, for an agent whose lead's setting can't be told. It says so in
    /// its chat.
    Assumed = 2,
}

impl Sandbox {
    fn stored(value: i64) -> Result<Self, String> {
        match value {
            0 => Ok(Self::Unset),
            1 => Ok(Self::On),
            2 => Ok(Self::Assumed),
            other => Err(format!("Stored sandbox setting {other} is invalid")),
        }
    }
}

/// What a caller settles of a new agent by what starts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::host) struct Led {
    /// Its sandbox setting, where that could be told.
    pub(in crate::host) sandbox: Option<Sandbox>,
    /// Whether an agent on this computer starts it, whose permission mode
    /// bounds its own, rather than a person in one's terminal.
    pub(in crate::host) within_lead: Option<bool>,
}

/// What is recorded of the agents and terminals that led to an agent, whose
/// setting it has.
pub(in crate::host) struct Leads {
    /// Whether an agent among them keeps to the sandbox. `sessions` stop there.
    pub(in crate::host) sandboxed: bool,
    pub(in crate::host) sessions: Vec<HostedSession>,
    /// Whether `sessions` are all of them.
    pub(in crate::host) complete: bool,
    /// Whether which agents a person started mattered and wasn't known.
    pub(in crate::host) unsure: bool,
}

/// Whether a person started `agent`, which an earlier version accepted from a
/// session; `None` while `handed_over`, the agents they gave their task,
/// can't be read. Every version gave the agents that another one started a
/// permission mode, so one without was the person's, as in their own shell.
pub(in crate::host) fn started_by_person(
    agent: &Agent,
    handed_over: Option<&BTreeSet<AgentId>>,
) -> Option<bool> {
    if agent.spec.permission_mode.is_none() {
        return Some(true);
    }
    handed_over.map(|agents| agents.contains(&agent.id))
}

/// Schema 72. `NULL` is an agent an earlier version accepted. Takes back what
/// [`downgrade`] left in the agents' first requests.
pub(in crate::host::model) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE agent_policies ADD COLUMN sandbox INTEGER CHECK(sandbox IN (0,1,2));
         ALTER TABLE agent_policies ADD COLUMN within_lead INTEGER CHECK(within_lead IN (0,1));
         INSERT INTO agent_policies(agent, sandbox)
             SELECT agent, json_extract(request, '$.sandbox') FROM agent_runs
             WHERE json_type(request, '$.sandbox') = 'integer'
             ON CONFLICT(agent) DO UPDATE SET sandbox = excluded.sandbox;
         UPDATE agent_runs SET request = json_remove(request, '$.sandbox')
             WHERE json_type(request, '$.sandbox') = 'integer';",
    )
    .map_err(|error| error.to_string())
}

/// An older daemon knows no such setting, and saves an agent's record without
/// the fields it doesn't know. It never saves a request again, so the setting
/// stays in the agent's first one, for [`migrate`]. A prompt still waiting for
/// the first session of an agent that is to start in the sandbox, or within
/// what its lead then has, ends unsent.
pub(in crate::host::model) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    saved_conversation::end_unsent(
        tx,
        "SELECT a.id FROM agents a JOIN agent_policies p ON p.agent = a.id
         WHERE a.session_id IS NULL AND (p.within_lead = 1 OR (p.sandbox IN (1,2)
           AND json_extract(a.record, '$.spec.provider') = 'Antigravity'))",
        NOT_SENT_BY_OLDER,
    )?;
    tx.execute_batch(
        "UPDATE agent_runs AS r SET request = json_set(request, '$.sandbox',
                 (SELECT p.sandbox FROM agent_policies p WHERE p.agent = r.agent))
             WHERE r.rowid = (SELECT min(f.rowid) FROM agent_runs f WHERE f.agent = r.agent)
               AND EXISTS(SELECT 1 FROM agent_policies p
                          WHERE p.agent = r.agent AND p.sandbox IS NOT NULL);
         ALTER TABLE agent_policies DROP COLUMN sandbox;
         ALTER TABLE agent_policies DROP COLUMN within_lead;",
    )
    .map_err(|error| error.to_string())
}

/// Keeps what its caller settled of `agent`, just accepted from `origin`. A
/// sandbox setting that couldn't be told is worked out by its first launch;
/// what no agent started has none.
pub(super) fn settle_in(
    tx: &Transaction<'_>,
    agent: AgentId,
    origin: &Origin,
    led: Led,
) -> Result<(), String> {
    if let (Some(within), Origin::Child { .. }) = (led.within_lead, origin) {
        tx.execute(
            "INSERT INTO agent_policies(agent, within_lead) VALUES (?1, ?2)
             ON CONFLICT(agent) DO UPDATE SET within_lead = excluded.within_lead",
            params![agent.to_string(), within],
        )
        .map_err(|error| error.to_string())?;
    }
    match (led.sandbox, origin) {
        (Some(sandbox), _) => write(tx, agent, sandbox),
        (None, Origin::Child { .. }) => Ok(()),
        (None, _) => write(tx, agent, Sandbox::Unset),
    }
}

/// The agent of a session of `lineage`, an open one before a closed one.
fn agent_in(db: &Connection, lineage: Lineage) -> Result<Option<Agent>, String> {
    db.prepare_cached(
        "SELECT record FROM agents WHERE session_id = ?1 OR session_id IN
         (SELECT session_id FROM session_lineages WHERE lineage = ?1)
         ORDER BY closed, rowid DESC LIMIT 1",
    )
    .and_then(|mut query| {
        query
            .query_row([lineage.to_string()], |row| row.get::<_, String>(0))
            .optional()
    })
    .map_err(|error| error.to_string())?
    .as_deref()
    .map(decode)
    .transpose()
}

/// The sessions of `lineage` that agents could be started from, as recorded.
fn sessions_in(db: &Connection, lineage: Lineage) -> Result<Vec<HostedSession>, String> {
    let sources = db
        .prepare_cached(
            "SELECT source FROM agent_authorities WHERE session_id = ?1 OR session_id IN
             (SELECT session_id FROM session_lineages WHERE lineage = ?1)",
        )
        .and_then(|mut query| {
            query
                .query_map([lineage.to_string()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    sources.iter().map(|source| decode(source)).collect()
}

fn read(db: &Connection, agent: AgentId) -> Result<Option<Sandbox>, String> {
    db.query_row(
        "SELECT sandbox FROM agent_policies WHERE agent = ?1",
        [agent.to_string()],
        |row| row.get::<_, Option<i64>>(0),
    )
    .optional()
    .map_err(|error| error.to_string())?
    .flatten()
    .map(Sandbox::stored)
    .transpose()
}

fn write(db: &Connection, agent: AgentId, sandbox: Sandbox) -> Result<(), String> {
    db.execute(
        "INSERT INTO agent_policies(agent, sandbox) VALUES (?1, ?2)
         ON CONFLICT(agent) DO UPDATE SET sandbox = excluded.sandbox",
        params![agent.to_string(), sandbox as i64],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

impl Registry {
    /// The sandbox setting kept for `agent`, if it has been settled.
    pub(in crate::host) fn agent_sandbox(&self, agent: AgentId) -> Result<Option<Sandbox>, String> {
        read(&self.db, agent)
    }

    /// Whether the permission mode of `agent` is held to that of what started
    /// it; `None` for one an earlier version accepted.
    pub(in crate::host) fn agent_within_lead(
        &self,
        agent: AgentId,
    ) -> Result<Option<bool>, String> {
        self.db
            .query_row(
                "SELECT within_lead FROM agent_policies WHERE agent = ?1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| error.to_string())
    }

    /// What led to an agent started from `lead`, up to the first that keeps
    /// to the sandbox. `known` says that the caller saw what runs in `lead`
    /// itself. A person started those of `by_person`, whichever session they
    /// did it from; `None` when that can't be read.
    pub(in crate::host) fn sandbox_leads(
        &self,
        lead: Lineage,
        known: bool,
        by_person: Option<&BTreeSet<AgentId>>,
    ) -> Result<Leads, String> {
        let mut leads = Leads {
            sandboxed: false,
            sessions: Vec::new(),
            complete: true,
            unsure: false,
        };
        let mut next = Some(lead);
        // Each agent can have been started from a terminal of the one before.
        for step in 0..2 * MAX_PARENT_DEPTH {
            let Some(lineage) = next else {
                return Ok(leads);
            };
            if let Some(agent) = agent_in(&self.db, lineage)? {
                next = match read(&self.db, agent.id)? {
                    Some(Sandbox::On | Sandbox::Assumed) => {
                        leads.sandboxed = true;
                        return Ok(leads);
                    }
                    // Nothing before it had one to pass on.
                    Some(Sandbox::Unset) => None,
                    None => match agent.origin {
                        Origin::Child { parent } => {
                            let by_person = started_by_person(&agent, by_person);
                            leads.unsure |= by_person.is_none();
                            (by_person != Some(true)).then_some(parent)
                        }
                        _ => None,
                    },
                };
                match agent.session {
                    Some(session) => leads.sessions.push(session),
                    None => leads.complete &= agent.spec.provider != Provider::Antigravity,
                }
            } else {
                let found = sessions_in(&self.db, lineage)?;
                // Which agent CLI ran in a shell isn't recorded.
                leads.complete &=
                    (known && step == 0) || found.iter().any(|session| provider(session).is_some());
                leads.sessions.extend(found);
                next = terminal_owners::terminal_owner_in(&self.db, lineage)?;
            }
        }
        leads.complete &= next.is_none();
        Ok(leads)
    }

    pub(in crate::host) fn keep_agent_sandbox(
        &mut self,
        agent: AgentId,
        sandbox: Sandbox,
    ) -> Result<(), String> {
        write(&self.db, agent, sandbox)
    }
}

fn provider(session: &HostedSession) -> Option<Provider> {
    match session {
        HostedSession::Chat(session) => Some(session.launch.provider),
        HostedSession::Terminal(session) => {
            Provider::launched(&session.launch).map(|(provider, _)| provider)
        }
    }
}

#[cfg(test)]
mod tests;
