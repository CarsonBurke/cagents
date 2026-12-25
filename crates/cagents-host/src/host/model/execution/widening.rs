//! What an agent with Full approvals gave another agent's child beyond what
//! that child's owner may have. Such a child takes no more work from its owner,
//! which would otherwise do through it what its own approvals don't allow.

use super::{Registry, decode};
use crate::{
    agent::Provider,
    agent_execution::{
        MESSAGE_RUN_KEY, Origin, owner_run_session,
        permission::{Ceiling, allows_no_more},
    },
    model::{AgentId, RunId},
};
use rusqlite::{OptionalExtension, Transaction, params};

/// What an agent was given that its owner isn't known to be allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) enum Widening {
    /// This permission mode, until it has one its owner may give it.
    Mode(String),
    /// What its conversation allows whatever its mode.
    Rules,
}

const RULES: &str = "rules";
const MODE: &str = "mode:";

impl Widening {
    fn stored(&self) -> String {
        match self {
            Self::Mode(mode) => format!("{MODE}{mode}"),
            Self::Rules => RULES.into(),
        }
    }

    fn read(stored: &str) -> Result<Self, String> {
        match stored.strip_prefix(MODE) {
            Some(mode) => Ok(Self::Mode(mode.into())),
            None if stored == RULES => Ok(Self::Rules),
            None => Err("Invalid stored agent widening".into()),
        }
    }

    /// Whether an owner under `ceiling` may have an agent of `provider` that
    /// was given this.
    pub(in crate::host) fn within(&self, provider: Provider, ceiling: &Ceiling) -> bool {
        match self {
            Self::Mode(mode) => ceiling.covers(provider, mode),
            Self::Rules => ceiling.may_approve(),
        }
    }

    /// What an agent of `provider` may have been given where only one of
    /// `before` and `after` is so, and which isn't known.
    pub(in crate::host) fn either(
        provider: Provider,
        before: Option<Self>,
        after: Option<Self>,
    ) -> Option<Self> {
        match (before, after) {
            (None, given) | (given, None) => given,
            (Some(Self::Mode(before)), Some(Self::Mode(after))) => {
                Some(if allows_no_more(provider, &after, &before) {
                    Self::Mode(after)
                } else if allows_no_more(provider, &before, &after) {
                    Self::Mode(before)
                } else {
                    // Only an owner that may have both may have either.
                    Self::Rules
                })
            }
            (Some(Self::Rules), _) | (_, Some(Self::Rules)) => Some(Self::Rules),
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
        stored.as_deref().map(Widening::read).transpose()
    }

    pub(in crate::host) fn set_agent_widening(
        &mut self,
        agent: AgentId,
        widening: Option<&Widening>,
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

    /// Forgets that `agent` was given `seen`, unless it was given something
    /// else since that was read.
    pub(in crate::host) fn forget_agent_widening(
        &mut self,
        agent: AgentId,
        seen: &Widening,
    ) -> Result<(), String> {
        self.db
            .execute(
                "UPDATE agent_policies SET widened = NULL WHERE agent = ?1 AND widened = ?2",
                params![agent.to_string(), seen.stored()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Whether `run` is a prompt an agent session gave an agent it started,
    /// here or on a linked computer. A message the agent takes as a run is
    /// none, and neither is what the person typed in a shell of theirs.
    pub(in crate::host) fn agent_run_is_owners(&self, run: RunId) -> Result<bool, String> {
        let (key, origin): (String, String) = self
            .db
            .query_row(
                "SELECT idempotency_key, origin FROM agent_runs WHERE id = ?1",
                [run.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|error| error.to_string())?;
        if owner_run_session(&key).is_some() {
            return Ok(true);
        }
        if key.starts_with(MESSAGE_RUN_KEY) {
            return Ok(false);
        }
        // A linked computer's session has none here for the key to name.
        match decode::<Origin>(&origin)? {
            Origin::Child { parent } => Ok(self.peer_of(parent)?.is_some()),
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_may_have_been_given_is_the_wider_of_the_two() {
        let mode = |mode: &str| Some(Widening::Mode(mode.into()));
        let either = |before, after| Widening::either(Provider::Claude, before, after);
        let (edits, bypass) = (mode("acceptEdits"), mode("bypassPermissions"));
        assert_eq!(either(None, None), None);
        for (one, other) in [
            (edits.clone(), bypass.clone()),
            (None, bypass.clone()),
            (bypass.clone(), bypass.clone()),
        ] {
            assert_eq!(either(one.clone(), other.clone()), bypass);
            assert_eq!(either(other, one), bypass);
        }
        for other in [None, edits, bypass, Some(Widening::Rules)] {
            assert_eq!(
                either(Some(Widening::Rules), other.clone()),
                Some(Widening::Rules)
            );
            assert_eq!(either(other, Some(Widening::Rules)), Some(Widening::Rules));
        }
    }

    #[test]
    fn a_stored_widening_reads_back_and_an_unknown_one_is_refused() {
        for widening in [
            Widening::Mode("bypassPermissions".into()),
            Widening::Mode("a mode of its own: odd".into()),
            Widening::Rules,
        ] {
            assert_eq!(Widening::read(&widening.stored()), Ok(widening));
        }
        assert!(Widening::read("mode").is_err());
    }
}
