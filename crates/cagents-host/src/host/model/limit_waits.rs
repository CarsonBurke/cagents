//! Conversations a usage limit stopped and how each goes on, so that the
//! daemon can carry one on even after it, or the computer, restarts.
//!
//! A conversation has one row at most, found by its lineage. Each change
//! names the revision it was made from, so that of the daemon, about to ask a
//! conversation to go on, and the person, who ends its work, only one wins.

use super::Registry;
use crate::{
    account::AccountId, agent_execution::Lineage, chat::Session, model::TerminalId,
    terminal_ipc::named::LimitScope, update::in_flight::ResumePoint,
};
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE chat_limit_waits (
             lineage TEXT PRIMARY KEY,
             revision INTEGER NOT NULL,
             record TEXT NOT NULL
         ) STRICT;
         CREATE TABLE chat_owed_modes (
             conversation TEXT PRIMARY KEY,
             mode TEXT NOT NULL
         ) STRICT;
         CREATE TABLE chat_accounts_left (
             lineage TEXT NOT NULL,
             account TEXT NOT NULL,
             back_ms INTEGER NOT NULL,
             PRIMARY KEY(lineage, account)
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

/// An older daemon carries nothing on by itself, so the waits end.
pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "DROP TABLE chat_limit_waits;
         DROP TABLE chat_owed_modes;
         DROP TABLE chat_accounts_left;",
    )
        .map_err(|error| error.to_string())
}

/// How far a stopped conversation has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) enum WaitPhase {
    /// It goes on by itself once it can.
    Waiting,
    /// It is being asked to go on. One left like this may have been asked.
    Asking,
    /// It was asked, and works on it.
    Asked,
    /// It stays stopped until the person says otherwise.
    Ended,
}

/// The settings a conversation keeps, whichever process it goes on in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct KeptSettings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub permission_mode: Option<String>,
}

/// What a conversation waits for, once a look at the accounts found none with
/// room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct WaitsFor {
    pub scope: LimitScope,
    /// The account it is on.
    pub own: Option<AccountId>,
    /// The account that is back first, where a reset is known.
    pub first: Option<AccountId>,
    /// When that one is back, in Unix milliseconds, as are all times here.
    pub until_ms: Option<u64>,
    /// When the accounts were last known to be out.
    pub seen_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(in crate::host) struct LimitWait {
    pub lineage: Lineage,
    #[serde(skip)]
    revision: u64,
    pub phase: WaitPhase,
    /// When the limit stopped it.
    pub stopped_ms: u64,
    /// The conversation's last process, to open it again from.
    pub session: Session,
    /// The process that was about to take its place under another account.
    /// While this is set, that one may run it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_to: Option<Session>,
    /// The turn the limit stopped, as the provider's history names it.
    /// Without it, nothing tells in another process whether someone went on.
    pub point: Option<ResumePoint>,
    pub kept: KeptSettings,
    /// None until a look found no account with room. Until then the
    /// conversation is about to go on, and nobody is told that it waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<WaitsFor>,
    /// Where it moved without having been asked to go on, the account it is
    /// on now and what to ask it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved: Option<(AccountId, String)>,
    /// How many times in a row it was asked to go on and stopped at the limit
    /// again soon after.
    #[serde(default)]
    pub tries: u32,
    /// The person wants it to start now, whatever is known of its account.
    #[serde(default)]
    pub pressed: bool,
}

impl LimitWait {
    pub(in crate::host) fn new(
        lineage: Lineage,
        session: Session,
        stopped_ms: u64,
        point: Option<ResumePoint>,
        kept: KeptSettings,
    ) -> Self {
        Self {
            lineage,
            revision: 0,
            phase: WaitPhase::Waiting,
            stopped_ms,
            session,
            moving_to: None,
            point,
            kept,
            waits_for: None,
            moved: None,
            tries: 0,
            pressed: false,
        }
    }

    /// When the conversation can go on, as far as that is known.
    pub(in crate::host) fn until_ms(&self) -> Option<u64> {
        self.waits_for.as_ref()?.until_ms
    }
}

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

fn encode(wait: &LimitWait) -> Result<String, String> {
    serde_json::to_string(wait).map_err(|error| error.to_string())
}

fn columns(row: &Row<'_>) -> rusqlite::Result<(u64, String)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn decode((revision, record): (u64, String)) -> Result<LimitWait, String> {
    let wait = serde_json::from_str(&record).map_err(|error| error.to_string())?;
    Ok(LimitWait { revision, ..wait })
}

impl Registry {
    /// Every stopped conversation, the one that can go on first first.
    pub(in crate::host) fn limit_waits(&self) -> Result<Vec<LimitWait>, String> {
        let rows = self
            .db
            .prepare_cached("SELECT revision, record FROM chat_limit_waits")
            .map_err(sql)?
            .query_map([], columns)
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(sql)?;
        // One this daemon can't read must not keep the others from going on.
        let mut waits: Vec<_> = rows
            .into_iter()
            .filter_map(|row| match decode(row) {
                Ok(wait) => Some(wait),
                Err(error) => {
                    tracing::warn!(%error, "cannot read how a limited conversation goes on");
                    None
                }
            })
            .collect();
        waits.sort_by_key(|wait| (wait.until_ms().unwrap_or(0), wait.stopped_ms, wait.lineage));
        Ok(waits)
    }

    pub(in crate::host) fn limit_wait(
        &self,
        lineage: Lineage,
    ) -> Result<Option<LimitWait>, String> {
        self.db
            .prepare_cached("SELECT revision, record FROM chat_limit_waits WHERE lineage = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row([lineage.to_string()], columns)
                    .optional()
            })
            .map_err(sql)?
            .map(decode)
            .transpose()
    }

    /// The row of the conversation `chat` belongs to.
    pub(in crate::host) fn limit_wait_of(
        &self,
        chat: TerminalId,
    ) -> Result<Option<LimitWait>, String> {
        self.limit_wait(self.session_lineage(chat)?.unwrap_or(Lineage(chat)))
    }

    /// Follows a new stop, in place of whatever the conversation had.
    pub(in crate::host) fn follow_limit_stop(
        &mut self,
        mut wait: LimitWait,
    ) -> Result<LimitWait, String> {
        wait.revision = self
            .db
            .query_row(
                "INSERT INTO chat_limit_waits(lineage, revision, record) VALUES (?1, 1, ?2)
                 ON CONFLICT(lineage) DO UPDATE
                 SET revision = revision + 1, record = excluded.record
                 RETURNING revision",
                params![wait.lineage.to_string(), encode(&wait)?],
                |row| row.get(0),
            )
            .map_err(sql)?;
        Ok(wait)
    }

    /// Saves `wait` as it was changed. False, saving nothing, where someone
    /// changed or ended it since it was read.
    pub(in crate::host) fn change_limit_wait(
        &mut self,
        wait: &mut LimitWait,
    ) -> Result<bool, String> {
        let changed = self
            .db
            .execute(
                "UPDATE chat_limit_waits SET revision = revision + 1, record = ?3
                 WHERE lineage = ?1 AND revision = ?2",
                params![wait.lineage.to_string(), wait.revision, encode(wait)?],
            )
            .map_err(sql)?
            > 0;
        if changed {
            wait.revision += 1;
        }
        Ok(changed)
    }

    /// The permission mode each conversation is still to get back, by the ID it
    /// has with its provider.
    pub(in crate::host) fn owed_modes(&self) -> Result<BTreeMap<String, String>, String> {
        self.db
            .prepare_cached("SELECT conversation, mode FROM chat_owed_modes")
            .map_err(sql)?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .and_then(Iterator::collect)
            .map_err(sql)
    }

    /// Saves `modes` in place of those that were owed before.
    pub(in crate::host) fn save_owed_modes(
        &mut self,
        modes: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        tx.execute("DELETE FROM chat_owed_modes", []).map_err(sql)?;
        for (conversation, mode) in modes {
            tx.execute(
                "INSERT INTO chat_owed_modes(conversation, mode) VALUES (?1, ?2)",
                [conversation, mode],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// The accounts the conversation left that are not back at `now_ms`.
    pub(in crate::host) fn accounts_left(
        &self,
        lineage: Lineage,
        now_ms: u64,
    ) -> Result<BTreeSet<AccountId>, String> {
        let accounts = self
            .db
            .prepare_cached(
                "SELECT account FROM chat_accounts_left WHERE lineage = ?1 AND back_ms > ?2",
            )
            .map_err(sql)?
            .query_map(params![lineage.to_string(), now_ms], |row| {
                row.get::<_, String>(0)
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(sql)?;
        accounts.iter().map(|account| account.parse()).collect()
    }

    /// The conversation leaves `account`, which is back at `back_ms`.
    pub(in crate::host) fn leave_account(
        &mut self,
        lineage: Lineage,
        account: &AccountId,
        back_ms: u64,
        now_ms: u64,
    ) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM chat_accounts_left WHERE back_ms <= ?1",
                [now_ms],
            )
            .and_then(|_| {
                self.db.execute(
                    "INSERT OR REPLACE INTO chat_accounts_left(lineage, account, back_ms)
                     VALUES (?1, ?2, ?3)",
                    params![lineage.to_string(), account.as_str(), back_ms],
                )
            })
            .map(drop)
            .map_err(sql)
    }

    /// Forgets `wait`, unless someone changed it since it was read.
    pub(in crate::host) fn forget_limit_wait(&mut self, wait: &LimitWait) -> Result<bool, String> {
        self.db
            .execute(
                "DELETE FROM chat_limit_waits WHERE lineage = ?1 AND revision = ?2",
                params![wait.lineage.to_string(), wait.revision],
            )
            .map(|forgotten| forgotten > 0)
            .map_err(sql)
    }
}

#[cfg(test)]
mod tests;
