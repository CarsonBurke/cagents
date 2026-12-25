//! What a run or an agent needs of the cagents that goes on with it.
//!
//! An earlier version that is put back leaves what it doesn't know alone, so it
//! would start a run without what a later version keeps about it. The later one
//! marks such a run, or its agent, with the name of the feature it needs. A
//! version that doesn't know that feature leaves the run in its agent's queue,
//! where it can be cancelled, until one that does is back. It still ends the
//! run where any version would: when the turn ahead of it was cut short, or the
//! message it was made of was taken back. It doesn't start the provider of a
//! marked agent either, whoever opens its chat.
//!
//! This version knows of none yet. The first feature to need it is left out of
//! [`WAITS_FOR_NEWER`] by its name.

use super::{AWAITS_CONTINUATION, ExecutionError, saved_conversation};
use crate::{
    host::model::Registry,
    model::{AgentId, RunId, TerminalId},
};
use rusqlite::{Connection, Transaction};

/// A run that needs a later version, itself or by its agent. Expects the run's
/// table alias `r`.
pub(super) const WAITS_FOR_NEWER: &str =
    "EXISTS(SELECT 1 FROM holds h WHERE h.subject IN (r.id, r.agent))";

/// An agent that needs a later version, as a condition on its row.
const AGENT_WAITS_FOR_NEWER: &str = "id IN (SELECT subject FROM holds)";

pub(super) fn waits_for_newer(db: &Connection, run: RunId) -> Result<bool, ExecutionError> {
    Ok(db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM agent_runs r WHERE r.id = ?1 AND {WAITS_FOR_NEWER})"),
        [run.to_string()],
        |row| row.get(0),
    )?)
}

impl Registry {
    /// Marks a run or an agent, by its ID, as a later version would.
    #[cfg(test)]
    pub(in crate::host) fn hold_for_newer(&self, subject: &str) {
        self.db
            .execute(
                "INSERT INTO holds(subject, feature) VALUES (?1, 'a later one')",
                [subject],
            )
            .unwrap();
    }

    /// Whether nothing of `agent` starts before a later version is back.
    pub(in crate::host) fn agent_waits_for_newer(&self, agent: AgentId) -> Result<bool, String> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM holds WHERE subject = ?1)",
                [agent.to_string()],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }

    /// [`Self::agent_waits_for_newer`] of the agent that the first of
    /// `sessions` with one belongs to, or else of any in the provider's
    /// `conversation`. Reopened from the provider's history, a conversation
    /// has a session no agent is in.
    pub(in crate::host) fn conversation_waits_for_newer(
        &self,
        sessions: impl IntoIterator<Item = TerminalId>,
        conversation: Option<&str>,
    ) -> Result<bool, String> {
        for session in sessions {
            if let Some(agent) = self.agent_of_session(session)? {
                return self.agent_waits_for_newer(agent.id);
            }
        }
        let Some(conversation) = conversation else {
            return Ok(false);
        };
        let agent = self.agent_in(conversation, AGENT_WAITS_FOR_NEWER, |_| true)?;
        Ok(agent.is_some())
    }

    /// Whether nothing of `run` starts before a later version is back.
    pub(in crate::host) fn agent_run_waits_for_newer(&self, run: RunId) -> Result<bool, String> {
        waits_for_newer(&self.db, run).map_err(Into::into)
    }
}

/// Why a prompt ended that an older daemon would send without what it needs.
const NOT_SENT_BY_OLDER: &str = "This wasn't sent: an earlier version of cagents was put back, \
    which doesn't have what this agent needs. Update cagents before you send it again.";
/// Why a run ended that an older daemon would go on with without it.
const STOPPED_BY_OLDER: &str = "This stopped: an earlier version of cagents was put back, \
    which doesn't have what this agent needs. Update cagents before you go on with it.";

/// A daemon from before schema 73 knows no holds, so what waits ends, and with
/// it everything else that the same agent has yet to begin.
pub(in crate::host::model) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    const AGENTS: &str =
        "SELECT w.agent FROM agent_runs w JOIN holds h ON h.subject IN (w.id, w.agent)";
    saved_conversation::end_unsent(tx, AGENTS, NOT_SENT_BY_OLDER)?;
    let ended = tx
        .execute(
            &format!(
                "UPDATE agent_runs AS r SET state = 'interrupted', revision = revision + 1,
                     record = json_set(record,
                         '$.state', 'Interrupted',
                         '$.revision', revision + 1,
                         '$.finished_ms', ?1,
                         '$.result.diagnostic', ?2)
                 WHERE {AWAITS_CONTINUATION} AND r.agent IN ({AGENTS})"
            ),
            (crate::chat::now_ms().unwrap_or(0), STOPPED_BY_OLDER),
        )
        .map_err(|error| error.to_string())?;
    if ended > 0 {
        tx.execute(
            "UPDATE metadata SET sequence = sequence + 1 WHERE key = 0",
            [],
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
