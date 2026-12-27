//! What an agent was given to do unasked by an agent that isn't its owner,
//! which an owner with limited approvals couldn't have given it.

use super::Registry;
use crate::{agent::Provider, agent_execution::permission::Ceiling, model::AgentId};
use rusqlite::OptionalExtension;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) enum Widening {
    /// The permission mode a plan of its was approved into.
    Mode(String),
    /// An answer that lasts past what it asked, whatever its mode.
    Lasting,
}

impl Widening {
    /// Whether an agent under `ceiling` could have given an agent of
    /// `provider` this itself.
    pub(in crate::host) fn within(&self, provider: Provider, ceiling: &Ceiling) -> bool {
        match self {
            Self::Mode(mode) => ceiling.may_approve_plan(provider, mode),
            Self::Lasting => ceiling.may_approve(),
        }
    }
}

impl Registry {
    pub(in crate::host) fn agent_widening(
        &self,
        agent: AgentId,
    ) -> Result<Option<Widening>, String> {
        let mode: Option<Option<String>> = self
            .db
            .query_row(
                "SELECT mode FROM agent_widenings WHERE agent = ?1",
                [agent.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        Ok(mode.map(|mode| mode.map_or(Widening::Lasting, Widening::Mode)))
    }

    pub(in crate::host) fn set_agent_widening(
        &mut self,
        agent: AgentId,
        widening: Option<&Widening>,
    ) -> Result<(), String> {
        let agent = agent.to_string();
        let mode = match widening {
            None => {
                return self
                    .db
                    .execute("DELETE FROM agent_widenings WHERE agent = ?1", [agent])
                    .map(drop)
                    .map_err(|error| error.to_string());
            }
            Some(Widening::Mode(mode)) => Some(mode),
            Some(Widening::Lasting) => None,
        };
        self.db
            .execute(
                "INSERT INTO agent_widenings(agent, mode) VALUES (?1, ?2)
                 ON CONFLICT(agent) DO UPDATE SET mode = excluded.mode",
                (agent, mode),
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }
}
