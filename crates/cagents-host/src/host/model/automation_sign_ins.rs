//! Automation firings that wait for a sign-in, and which accounts the reader
//! was told of. Every automation of a signed-out account waits for the same
//! one thing, so they make one notice between them, and the next only after
//! none waits for it.
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::Registry;
use crate::{
    account::AccountId,
    automations::{AWAITING_SIGN_IN, Firing},
};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "CREATE TABLE automation_sign_in_waits (
             firing TEXT PRIMARY KEY REFERENCES automation_firings(id) ON DELETE CASCADE,
             account TEXT NOT NULL,
             since_ms INTEGER NOT NULL,
             told INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE automation_sign_in_notices (
             automation TEXT PRIMARY KEY REFERENCES automations(id) ON DELETE CASCADE,
             account TEXT NOT NULL,
             sequence INTEGER NOT NULL,
             over INTEGER NOT NULL
         ) STRICT;",
    )
    .map_err(|error| error.to_string())
}

pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch("DROP TABLE automation_sign_in_notices; DROP TABLE automation_sign_in_waits;")
        .map_err(|error| error.to_string())
}

/// The saved `firing` waits for `account` to be signed in.
pub(super) fn waits(
    tx: &Transaction<'_>,
    firing: Uuid,
    account: &AccountId,
    now_ms: u64,
) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_sign_in_waits(firing, account, since_ms, told)
         VALUES (?1, ?2, ?3,
             EXISTS(SELECT 1 FROM automation_sign_in_waits WHERE account = ?2 AND told))
         ON CONFLICT(firing) DO UPDATE
             SET account = excluded.account, since_ms = excluded.since_ms, told = excluded.told
             WHERE account <> excluded.account",
        params![firing.to_string(), account.to_string(), now_ms],
    )
    .map_err(|error| error.to_string())?;
    end_notices(tx)
}

/// Ends each notice of an account nothing waits for any more.
fn end_notices(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "UPDATE automation_sign_in_notices AS n SET over = 1
         WHERE over = 0 AND NOT EXISTS(
             SELECT 1 FROM automation_sign_in_waits w WHERE w.account = n.account)",
        [],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Whether the notice sent of `automation` at `sequence` asked for a sign-in
/// that nothing waits for any more.
pub(super) fn notice_is_over(
    db: &rusqlite::Connection,
    automation: Uuid,
    sequence: u64,
) -> Result<bool, String> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM automation_sign_in_notices
             WHERE automation = ?1 AND sequence = ?2 AND over)",
        params![automation.to_string(), sequence],
        |row| row.get(0),
    )
    .map_err(|error| error.to_string())
}

/// Ends the wait of `firing`, as saved now, where it no longer has one.
pub(super) fn settle(tx: &Transaction<'_>, firing: &Firing) -> Result<(), String> {
    if firing.waits_for_account() == Some(AWAITING_SIGN_IN) {
        return Ok(());
    }
    let ended = tx
        .execute(
            "DELETE FROM automation_sign_in_waits WHERE firing = ?1",
            [firing.id.to_string()],
        )
        .map_err(|error| error.to_string())?;
    if ended == 0 {
        return Ok(());
    }
    end_notices(tx)
}

/// A signed-out account the reader has yet to be told of, and the first
/// automation that waits for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Untold {
    account: String,
    firing: String,
    since_ms: u64,
    pub automation: Uuid,
    /// The automation's newest lifecycle entry. A later edit or removal
    /// settles the notice.
    pub sequence: u64,
}

impl Untold {
    /// The same for each try at telling of one wait.
    pub fn evidence_key(&self) -> String {
        format!(
            "automation:{}:sign-in:{}:{}",
            self.automation, self.firing, self.since_ms
        )
    }
}

impl Registry {
    pub(in crate::host) fn untold_sign_in(&self) -> Result<Option<Untold>, String> {
        self.db
            .prepare_cached(
                "SELECT w.account, w.firing, w.since_ms, f.automation,
                     (SELECT MAX(sequence) FROM automation_lifecycle
                      WHERE automation = f.automation) AS sequence
                 FROM automation_sign_in_waits w
                 JOIN automation_firings f ON f.id = w.firing
                 WHERE sequence IS NOT NULL AND NOT EXISTS(
                     SELECT 1 FROM automation_sign_in_waits t
                     WHERE t.account = w.account AND t.told)
                 ORDER BY w.rowid LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get::<_, String>(3)?,
                            row.get(4)?,
                        ))
                    })
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(|(account, firing, since_ms, automation, sequence)| {
                Ok(Untold {
                    account,
                    firing,
                    since_ms,
                    automation: automation
                        .parse()
                        .map_err(|_| "Stored automation identity is invalid".to_owned())?,
                    sequence,
                })
            })
            .transpose()
    }

    /// The notice of `told` is in the notification journal. It is over
    /// already where the wait ended meanwhile.
    pub(in crate::host) fn told_of_sign_in(&mut self, told: &Untold) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        tx.execute(
            "UPDATE automation_sign_in_waits SET told = 1 WHERE account = ?1",
            [&told.account],
        )
        .map_err(|error| error.to_string())?;
        tx.execute(
            "INSERT OR REPLACE INTO automation_sign_in_notices(automation, account, sequence, over)
             VALUES (?1, ?2, ?3, 0)",
            params![told.automation.to_string(), told.account, told.sequence],
        )
        .map_err(|error| error.to_string())?;
        end_notices(&tx)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// The notices whose account nothing waits for any more, by automation.
    pub(in crate::host) fn sign_in_notices_over(&self) -> Result<Vec<(String, u64)>, String> {
        self.db
            .prepare_cached(
                "SELECT automation, sequence FROM automation_sign_in_notices
                 WHERE over ORDER BY automation",
            )
            .and_then(|mut query| {
                query
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(|error| error.to_string())
    }
}
