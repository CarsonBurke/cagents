//! Automation firings that wait for the reader to do something, and what the
//! reader was told of: an account to sign in to, or what keeps an automation
//! from starting a run at all. Every automation of a signed-out account waits
//! for the same one thing, so they make one notice between them, and the next
//! only after none waits for it. A refused start is one automation's own, and
//! makes a notice for each thing that stops it.
//!
//! A run its schedule skipped, or that failed before it had an agent, waits
//! for nothing, but the reader is told of it the same way, at most once a day
//! for each automation.
//!
//! The tables are named for the sign-ins they first held. Their `account` is
//! the account to sign in to, or for a refused start, a key of what stops it
//! that opens with [`START`], or for a missed run, its automation after
//! [`MISSED`].
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::Registry;
use crate::{
    account::AccountId,
    automations::{
        AWAITING_RETRY, AWAITING_SIGN_IN, Firing, SkipReason, WAITED_FOR_ANSWER, WAITED_TO_START,
    },
};

/// What opens the key of a refused start. No account's identity does.
const START: &str = "start:";

/// What opens the key of an automation's missed runs. No account's identity
/// does either.
const MISSED: &str = "skipped:";

/// How long after the reader is told of an automation's missed run they
/// aren't told of its next. Short of a day, so that a nightly one that fails
/// a little sooner than the night before is told of, also as clocks change.
const MISSED_AGAIN_MS: u64 = 20 * 60 * 60 * 1_000;

/// How long a start is refused before the reader is told: what passes by
/// itself, as a chat finishing other work does, needs nobody.
const START_GRACE_MS: u64 = 60_000;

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
    waits_on(tx, firing, &account.to_string(), now_ms)
}

/// The saved `firing` was refused its run for `why`, and is tried again.
pub(super) fn start_refused(
    tx: &Transaction<'_>,
    firing: &Firing,
    why: &str,
    now_ms: u64,
) -> Result<(), String> {
    let key = format!("{START}{}:{why}", firing.automation);
    waits_on(tx, firing.id, &key, now_ms)
}

/// The schedule of an automation skipped the saved `firing`, or it failed with
/// no agent. An automation that waits for something else is told of for that,
/// which is why it skips.
pub(super) fn missed(tx: &Transaction<'_>, firing: &Firing, now_ms: u64) -> Result<(), String> {
    let automation = firing.automation.to_string();
    let key = format!("{MISSED}{automation}");
    tx.execute(
        "DELETE FROM automation_sign_in_waits WHERE account = ?1 AND since_ms <= ?2",
        params![key, now_ms.saturating_sub(MISSED_AGAIN_MS)],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO automation_sign_in_waits(firing, account, since_ms, told)
         SELECT ?1, ?2, ?3, 0 WHERE NOT EXISTS(
             SELECT 1 FROM automation_sign_in_waits w
             JOIN automation_firings f ON f.id = w.firing
             WHERE f.automation = ?4)",
        params![firing.id.to_string(), key, now_ms, automation],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

fn waits_on(tx: &Transaction<'_>, firing: Uuid, account: &str, now_ms: u64) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_sign_in_waits(firing, account, since_ms, told)
         VALUES (?1, ?2, ?3,
             EXISTS(SELECT 1 FROM automation_sign_in_waits WHERE account = ?2 AND told))
         ON CONFLICT(firing) DO UPDATE
             SET account = excluded.account, since_ms = excluded.since_ms, told = excluded.told
             WHERE account <> excluded.account",
        params![firing.to_string(), account, now_ms],
    )
    .map_err(|error| error.to_string())?;
    end_notices(tx)
}

/// Files the notice of `told` under its automation. Nothing ends the notice of
/// a missed run but the reader, or a change to its automation.
fn file_notice(db: &rusqlite::Connection, told: &Untold) -> Result<(), String> {
    if told.missed.is_some() {
        return Ok(());
    }
    db.execute(
        "INSERT OR REPLACE INTO automation_sign_in_notices(automation, account, sequence, over)
         VALUES (?1, ?2, ?3, 0)",
        params![told.automation.to_string(), told.account, told.sequence],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Ends each notice of something nothing waits for any more.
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

/// The notice of a signed-out account filed under `automation`, if there is
/// one, is withdrawn by a change to that automation. It spoke for every run
/// that waits for the account, so the reader is told again while any does.
pub(super) fn withdrawn(tx: &Transaction<'_>, automation: Uuid) -> Result<(), String> {
    let automation = automation.to_string();
    tx.execute(
        "UPDATE automation_sign_in_waits SET told = 0 WHERE account IN (
             SELECT account FROM automation_sign_in_notices
             WHERE automation = ?1 AND over = 0 AND substr(account, 1, length(?2)) <> ?2)",
        params![automation, START],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM automation_sign_in_notices
         WHERE automation = ?1 AND over = 0 AND substr(account, 1, length(?2)) <> ?2",
        params![automation, START],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Whether the notice sent of `automation` at `sequence` asked for something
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
    let waits = match firing.waits_for() {
        Some(AWAITING_SIGN_IN) => true,
        // One that has its run tells of that instead.
        Some(AWAITING_RETRY) => firing.awaits_start(),
        _ => false,
    };
    if waits {
        return Ok(());
    }
    let ended = tx
        .execute(
            "DELETE FROM automation_sign_in_waits
             WHERE firing = ?1 AND substr(account, 1, length(?2)) <> ?2",
            params![firing.id.to_string(), MISSED],
        )
        .map_err(|error| error.to_string())?;
    if ended == 0 {
        return Ok(());
    }
    end_notices(tx)
}

/// Why an automation has no run for a time its schedule set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) enum Missed {
    Skipped(SkipReason),
    /// It was skipped while the run before it waited for the reader's answer.
    AwaitingAnswer,
    /// It was skipped while the run before it, which does the same work, had yet
    /// to start.
    AwaitingStart,
    /// It failed before it had an agent.
    Failed,
}

/// A signed-out account, a refused start or a missed run the reader has yet
/// to be told of, and the first automation it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host) struct Untold {
    account: String,
    firing: String,
    since_ms: u64,
    pub automation: Uuid,
    /// The automation's newest lifecycle entry. A later edit or removal
    /// settles the notice.
    pub sequence: u64,
    /// How it missed the run, where that is what there is to tell.
    pub missed: Option<Missed>,
}

impl Untold {
    /// Whether a run can't start, rather than an account being signed out.
    pub fn is_refused_start(&self) -> bool {
        self.account.starts_with(START)
    }

    /// The same for each try at telling of one wait.
    pub fn evidence_key(&self) -> String {
        let what = if self.missed.is_some() {
            "skipped"
        } else if self.is_refused_start() {
            "start"
        } else {
            "sign-in"
        };
        let key = format!(
            "automation:{}:{what}:{}:{}",
            self.automation, self.firing, self.since_ms
        );
        if self.missed == Some(Missed::Failed) {
            key + crate::notifications::FAILED_RUN
        } else if self.missed.is_none() && !self.is_refused_start() {
            // A change to the automation withdraws the notice, and the same
            // wait is then told of again.
            format!("{key}:{}", self.sequence)
        } else {
            key
        }
    }
}

impl Registry {
    /// What to tell the reader of next, at `now_ms`.
    pub(in crate::host) fn untold_wait(&self, now_ms: u64) -> Result<Option<Untold>, String> {
        let opens_with = |diagnostic: &Option<String>, said: &str| {
            let diagnostic = diagnostic.as_deref();
            diagnostic.is_some_and(|diagnostic| diagnostic.starts_with(said))
        };
        self.db
            .prepare_cached(
                "SELECT w.account, w.firing, w.since_ms, f.automation,
                     (SELECT MAX(sequence) FROM automation_lifecycle
                      WHERE automation = f.automation) AS sequence,
                     CASE WHEN substr(w.account, 1, length(?3)) = ?3
                         THEN json_extract(f.record, '$.skip') END,
                     json_extract(f.record, '$.diagnostic')
                 FROM automation_sign_in_waits w
                 JOIN automation_firings f ON f.id = w.firing
                 JOIN automations a ON a.id = f.automation
                 WHERE sequence IS NOT NULL AND a.deleted_ms IS NULL AND NOT EXISTS(
                     SELECT 1 FROM automation_sign_in_waits t
                     WHERE t.account = w.account AND t.told)
                 AND (substr(w.account, 1, length(?1)) <> ?1 OR w.since_ms <= ?2)
                 ORDER BY w.rowid LIMIT 1",
            )
            .and_then(|mut query| {
                query
                    .query_row(
                        params![START, now_ms.saturating_sub(START_GRACE_MS), MISSED],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get::<_, String>(3)?,
                                row.get(4)?,
                                row.get::<_, Option<String>>(5)?,
                                row.get::<_, Option<String>>(6)?,
                            ))
                        },
                    )
                    .optional()
            })
            .map_err(|error| error.to_string())?
            .map(
                |(account, firing, since_ms, automation, sequence, skipped, diagnostic)| {
                    let missed = if account.starts_with(MISSED) {
                        Some(match skipped {
                            Some(_) if opens_with(&diagnostic, WAITED_FOR_ANSWER) => {
                                Missed::AwaitingAnswer
                            }
                            Some(_) if opens_with(&diagnostic, WAITED_TO_START) => {
                                Missed::AwaitingStart
                            }
                            Some(reason) => Missed::Skipped(
                                serde_json::from_value(reason.into())
                                    .map_err(|error| error.to_string())?,
                            ),
                            None => Missed::Failed,
                        })
                    } else {
                        None
                    };
                    Ok(Untold {
                        account,
                        firing,
                        since_ms,
                        automation: automation
                            .parse()
                            .map_err(|_| "Stored automation identity is invalid".to_owned())?,
                        sequence,
                        missed,
                    })
                },
            )
            .transpose()
    }

    /// The notice of `untold` is about to be sent. Filed before the journal has
    /// it, so that it is known to be over when the wait ends, even where the
    /// daemon ends before [`Self::told_of_wait`].
    pub(in crate::host) fn telling_of_wait(&mut self, untold: &Untold) -> Result<(), String> {
        file_notice(&self.db, untold)
    }

    /// The notice of `told` is in the notification journal. It is over
    /// already where the wait ended meanwhile, and nobody was told where the
    /// automation changed meanwhile, which settles the notice.
    pub(in crate::host) fn told_of_wait(&mut self, told: &Untold) -> Result<(), String> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let settled: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_attention_resolution
                     WHERE automation = ?1 AND sequence > ?2)",
                params![told.automation.to_string(), told.sequence],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if settled {
            return Ok(());
        }
        tx.execute(
            "UPDATE automation_sign_in_waits SET told = 1 WHERE account = ?1",
            [&told.account],
        )
        .map_err(|error| error.to_string())?;
        file_notice(&tx, told)?;
        end_notices(&tx)?;
        tx.commit().map_err(|error| error.to_string())
    }

    /// Forgets the notice of `automation` that is over, once it is withdrawn.
    /// Runs don't advance an automation's lifecycle, so its next notice can
    /// have the same sequence, and would be taken for over as well.
    pub(in crate::host) fn forget_wait_notice(&mut self, automation: Uuid) -> Result<(), String> {
        self.db
            .execute(
                "DELETE FROM automation_sign_in_notices WHERE automation = ?1 AND over",
                [automation.to_string()],
            )
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The notices of what nothing waits for any more, by automation.
    pub(in crate::host) fn wait_notices_over(&self) -> Result<Vec<(String, u64)>, String> {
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
