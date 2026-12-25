//! What an agent with Full approvals gave another agent's child beyond what
//! that child's owner may have. Such a child takes no more work from its owner,
//! which would otherwise do through it what its own approvals don't allow.

use super::Registry;
use crate::model::AgentId;
use rusqlite::{OptionalExtension, Transaction, params};

/// What of an agent is wider than its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::host) enum Widening {
    /// Its permission mode, until it has one its owner may give it.
    Mode,
    /// What its conversation allows whatever its mode.
    Rules,
}

impl Widening {
    fn stored(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::Rules => "rules",
        }
    }
}

pub(in crate::host::model) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("ALTER TABLE agent_policies ADD COLUMN widened TEXT;")
        .map_err(|error| error.to_string())
}

pub(in crate::host::model) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("ALTER TABLE agent_policies DROP COLUMN widened;")
        .map_err(|error| error.to_string())
}

impl Registry {
    pub(in crate::host) fn agent_widening(
        &self,
        agent: AgentId,
    ) -> Result<Option<Widening>, String> {
        let stored: Option<String> = self
            .db
            .query_row(
                "SELECT widened FROM agent_policies WHERE agent = ?1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| error.to_string())?;
        match stored.as_deref() {
            None => Ok(None),
            Some("mode") => Ok(Some(Widening::Mode)),
            Some("rules") => Ok(Some(Widening::Rules)),
            Some(_) => Err("Invalid stored agent widening".into()),
        }
    }

    pub(in crate::host) fn set_agent_widening(
        &mut self,
        agent: AgentId,
        widening: Option<Widening>,
    ) -> Result<(), String> {
        self.db
            .execute(
                "INSERT INTO agent_policies(agent, widened) VALUES (?1, ?2)
                 ON CONFLICT(agent) DO UPDATE SET widened = excluded.widened",
                params![agent.to_string(), widening.map(Widening::stored)],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }
}
