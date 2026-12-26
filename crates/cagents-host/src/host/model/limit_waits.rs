//! Conversations a usage limit stopped and how each goes on, so that the
//! daemon can carry one on even after it, or the computer, restarts.
//!
//! A conversation has one row at most, found by its lineage. Each change
//! names the revision it was made from, so that of the daemon, about to ask a
//! conversation to go on, and the person, who ends its work, only one wins.

use super::{
    Cause, Registry,
    records::{over_stored, readable},
};
use crate::{
    account::AccountId,
    agent_execution::Lineage,
    chat::Session,
    model::{RunId, TerminalId},
    update::in_flight::ResumePoint,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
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
    .map_err(|error| error.to_string())?;
    // A chat never registered as a session is its own lineage.
    tx.execute(
        "INSERT INTO chat_owed_modes(conversation, mode)
         SELECT ?1 || lineage, '' FROM (
             SELECT lineage FROM session_lineages
             UNION SELECT resource FROM panes
                 WHERE kind = 'chat' AND resource IS NOT NULL
                   AND resource NOT IN (SELECT session_id FROM session_lineages)
             UNION SELECT session_id FROM agents
                 WHERE session_id IS NOT NULL
                   AND session_id NOT IN (SELECT session_id FROM session_lineages)
         )",
        [EARLIER],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Rows of `chat_owed_modes` that name no mode are no conversation's. Each
/// names, after this, the lineage of a chat from an earlier version, which
/// kept no permission mode, until it is known which one it has.
const EARLIER: &str = "earlier:";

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
/// room. All times here are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct WaitsFor {
    /// Whether it waits for its own account alone: someone chose that one, or
    /// there is no other.
    pub own: bool,
    /// The account that is back first, or its own where it waits for that.
    pub account: Option<AccountId>,
    /// When that one is back, where that is known.
    pub until_ms: Option<u64>,
    /// When the accounts were last known to be out.
    pub seen_ms: u64,
    /// The accounts its saved history can't go to, whatever room they have.
    #[serde(default)]
    pub closed: Vec<AccountId>,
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
    /// The account it ran out on, where cagents knows that one.
    pub on: Option<AccountId>,
    /// The turn the limit stopped, as the provider's history names it.
    /// Without it, nothing tells in another process whether someone went on.
    pub point: Option<ResumePoint>,
    pub kept: KeptSettings,
    /// Whether the person chose that permission mode since the limit stopped
    /// it, so it holds whatever the process shows.
    #[serde(default)]
    pub mode_chosen: bool,
    /// The agent's run that goes on with it.
    pub run: Option<RunId>,
    /// Whether its project chose that account, while the account was last
    /// listed. Removing the account clears that choice, and work held to it
    /// goes to no other by itself. An older daemon didn't save this.
    #[serde(default)]
    pub project_chose: bool,
    /// None until a look found no account with room. Until then the
    /// conversation is about to go on, and nobody is told that it waits.
    pub waits_for: Option<WaitsFor>,
    /// Set for an automation's run, which waits as long as it takes.
    #[serde(default)]
    pub automation: Option<AutomationWait>,
    /// What it is still to be told of its last move. An older daemon ignores
    /// this, and asks it to go on without.
    #[serde(default)]
    pub unsaid: Option<Unsaid>,
    /// The surviving `takes_once` helper being asked to carry this
    /// conversation on while `phase == WaitPhase::Asking`. Omitted when absent
    /// so older daemons ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking_actor: Option<uuid::Uuid>,
    /// The row revision at which `asking_actor` was recorded. If an older
    /// daemon edits the row (bumping `revision` while preserving unknown JSON
    /// fields via `over_stored`), `asking_revision != Some(revision)` fails
    /// closed instead of acting on a stale `asking_actor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking_revision: Option<u64>,
}

/// What the prompt says of where a conversation went on and why, until it is
/// sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct Unsaid {
    /// The account it moved to. Under any other, the prompt isn't true.
    pub account: AccountId,
    pub moved: Moved,
    /// What it is asked, for the reason it moved.
    pub why: String,
    /// How many commands in the background the move ended.
    pub ended: usize,
}

/// A move, as its reader is told of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct Moved {
    /// The reader's names for the account it moved to and the one it left.
    pub to: Option<String>,
    pub from: Option<String>,
    /// Why it left that one.
    pub left: Cause,
    /// When that one is back, where that is known.
    pub back_ms: Option<u64>,
    /// Whether it left that one because the person archived it.
    #[serde(default)]
    pub archived: bool,
}

/// What an automation's run waits for, which can be more than usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::host) struct AutomationWait {
    pub cause: Cause,
    /// When a provider without capacity, or out of reach, is asked again.
    pub again_ms: Option<u64>,
    /// Whether each use of its account might be billed when the run went
    /// there. `None` where nothing said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billed: Option<bool>,
}

impl LimitWait {
    pub(in crate::host) fn new(
        lineage: Lineage,
        session: Session,
        on: Option<AccountId>,
        stopped_ms: u64,
        point: Option<ResumePoint>,
        kept: KeptSettings,
        run: Option<RunId>,
    ) -> Self {
        Self {
            lineage,
            revision: 0,
            phase: WaitPhase::Waiting,
            stopped_ms,
            session,
            on,
            point,
            kept,
            mode_chosen: false,
            run,
            project_chose: false,
            waits_for: None,
            automation: None,
            unsaid: None,
            asking_actor: None,
            asking_revision: None,
        }
    }

    /// Marks the wait as `WaitPhase::Asking` for `actor` on the next
    /// [`Registry::change_limit_wait`] save, pinning `asking_actor` to the
    /// revision that save will write.
    pub(in crate::host) fn begin_asking(&mut self, actor: Option<uuid::Uuid>) {
        self.phase = WaitPhase::Asking;
        self.asking_actor = actor;
        self.asking_revision = actor.map(|_| self.revision.saturating_add(1));
    }

    /// Clears any surviving-helper metadata when leaving `WaitPhase::Asking`
    /// or entering `Asking` without a surviving `takes_once` helper.
    pub(in crate::host) fn clear_asking(&mut self) {
        self.asking_actor = None;
        self.asking_revision = None;
    }

    /// The surviving `takes_once` helper recorded at this exact row revision,
    /// or `None` if absent or if another writer (such as an older daemon
    /// preserving unknown fields) modified the row since.
    pub(in crate::host) fn current_asking_actor(&self) -> Option<uuid::Uuid> {
        self.asking_actor.filter(|_| {
            self.phase == WaitPhase::Asking && self.asking_revision == Some(self.revision)
        })
    }

    /// What it is still to be told of its move to `account`, if it just moved
    /// there.
    pub(in crate::host) fn unsaid_on(&self, account: Option<&AccountId>) -> Option<&Unsaid> {
        self.unsaid
            .as_ref()
            .filter(|unsaid| Some(&unsaid.account) == account)
    }

    /// Whether it is to go on and no window says that it will.
    pub(in crate::host) fn unannounced(&self) -> bool {
        self.phase == WaitPhase::Waiting && self.waits_for.is_none() && self.automation.is_none()
    }

    /// Whether usage is what it waits for.
    pub(in crate::host) fn waits_for_usage(&self) -> bool {
        self.automation
            .is_none_or(|automation| automation.cause == Cause::Usage)
    }

    /// Whether it goes on under its own account whatever the others have left,
    /// as what stopped it would stop it under any.
    pub(in crate::host) fn stays_on_account(&self) -> bool {
        self.automation
            .is_some_and(|automation| automation.cause == Cause::Connection)
    }

    /// When the conversation can go on, as far as that is known.
    pub(in crate::host) fn until_ms(&self) -> Option<u64> {
        self.waits_for.as_ref()?.until_ms
    }

    /// When the conversation goes on by itself, as far as that is known: the
    /// first of its accounts that is back can be another than the one that
    /// stopped it. None while nothing starts it.
    pub(in crate::host) fn goes_on_ms(&self) -> Option<u64> {
        self.until_ms()
            .filter(|_| self.phase == WaitPhase::Waiting && self.waits_for_usage())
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

fn read(db: &Connection, lineage: Lineage) -> Result<Option<LimitWait>, String> {
    db.prepare_cached("SELECT revision, record FROM chat_limit_waits WHERE lineage = ?1")
        .and_then(|mut statement| {
            statement
                .query_row([lineage.to_string()], columns)
                .optional()
        })
        .map_err(sql)?
        .map(decode)
        .transpose()
}

impl Registry {
    /// Every stopped conversation, the one that can go on first first.
    pub(in crate::host) fn limit_waits(&self) -> Result<Vec<LimitWait>, String> {
        let rows = self
            .db
            .prepare_cached("SELECT revision, record, lineage FROM chat_limit_waits")
            .map_err(sql)?
            .query_map([], |row| Ok((row.get::<_, String>(2)?, columns(row)?)))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(sql)?;
        // One this daemon can't read must not keep the others from going on.
        let mut waits: Vec<_> = rows
            .into_iter()
            .filter_map(|(lineage, row)| readable("chat_limit_waits", &lineage, decode(row)))
            .collect();
        waits.sort_by_key(|wait| (wait.until_ms().unwrap_or(0), wait.stopped_ms, wait.lineage));
        Ok(waits)
    }

    pub(in crate::host) fn limit_wait(
        &self,
        lineage: Lineage,
    ) -> Result<Option<LimitWait>, String> {
        read(&self.db, lineage)
    }

    /// The row of the conversation `chat` belongs to.
    pub(in crate::host) fn limit_wait_of(
        &self,
        chat: TerminalId,
    ) -> Result<Option<LimitWait>, String> {
        self.limit_wait(self.session_lineage(chat)?.unwrap_or(Lineage(chat)))
    }

    /// Follows a new stop, in place of whatever the conversation had. Fails
    /// where that can't be read, rather than lose what a later release saved.
    pub(in crate::host) fn follow_limit_stop(
        &mut self,
        mut wait: LimitWait,
    ) -> Result<LimitWait, String> {
        // Reading the returned row ends the statement before SQLite commits
        // what it wrote on its own, so the write is committed here.
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        read(&tx, wait.lineage)?;
        wait.revision = tx
            .query_row(
                "INSERT INTO chat_limit_waits(lineage, revision, record) VALUES (?1, 1, ?2)
                 ON CONFLICT(lineage) DO UPDATE
                 SET revision = revision + 1, record = excluded.record
                 RETURNING revision",
                params![wait.lineage.to_string(), encode(&wait)?],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(wait)
    }

    /// Whether nobody changed or ended `wait` since it was read.
    pub(in crate::host) fn limit_wait_is_current(&self, wait: &LimitWait) -> Result<bool, String> {
        let saved = self.limit_wait(wait.lineage)?;
        Ok(saved.is_some_and(|saved| saved.revision == wait.revision))
    }

    /// Saves `wait` as it was changed. False, saving nothing, where someone
    /// changed or ended it since it was read.
    pub(in crate::host) fn change_limit_wait(
        &mut self,
        wait: &mut LimitWait,
    ) -> Result<bool, String> {
        let next_revision = wait.revision.saturating_add(1);
        let saved_asking = (wait.asking_actor, wait.asking_revision);
        if wait.phase != WaitPhase::Asking || wait.asking_actor.is_none() {
            wait.clear_asking();
        } else if wait.asking_revision == Some(wait.revision) {
            // Preserve a valid `asking_actor` across metadata-only updates
            // made by this daemon (such as settings changes or `After::Unsure`).
            wait.asking_revision = Some(next_revision);
        } else if wait.asking_revision != Some(next_revision) {
            // Scrub stale or missing `asking_revision` (e.g. after an older
            // daemon edited the row while preserving unknown JSON fields).
            wait.clear_asking();
        }
        let record = match over_stored(
            &self.db,
            "SELECT record FROM chat_limit_waits WHERE lineage = ?1",
            wait.lineage,
            wait,
        ) {
            Ok(record) => record,
            Err(error) => {
                (wait.asking_actor, wait.asking_revision) = saved_asking;
                return Err(error);
            }
        };
        let changed = self
            .db
            .execute(
                "UPDATE chat_limit_waits SET revision = revision + 1, record = ?3
                 WHERE lineage = ?1 AND revision = ?2",
                params![wait.lineage.to_string(), wait.revision, record],
            )
            .map_err(sql);
        match changed {
            Ok(rows) if rows > 0 => {
                wait.revision = next_revision;
                Ok(true)
            }
            Ok(_) => {
                (wait.asking_actor, wait.asking_revision) = saved_asking;
                Ok(false)
            }
            Err(error) => {
                (wait.asking_actor, wait.asking_revision) = saved_asking;
                Err(error)
            }
        }
    }

    /// The permission mode each conversation is still to get back, by the ID it
    /// has with its provider.
    pub(in crate::host) fn owed_modes(&self) -> Result<BTreeMap<String, String>, String> {
        self.db
            .prepare_cached("SELECT conversation, mode FROM chat_owed_modes WHERE mode <> ''")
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
        tx.execute("DELETE FROM chat_owed_modes WHERE mode <> ''", [])
            .map_err(sql)?;
        for (conversation, mode) in modes {
            tx.execute(
                "INSERT INTO chat_owed_modes(conversation, mode) VALUES (?1, ?2)",
                [conversation, mode],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Whether `chat` is from an earlier version, and nothing was known of its
    /// permission mode since.
    pub(in crate::host) fn has_earlier_mode(&self, chat: TerminalId) -> Result<bool, String> {
        let row = self.earlier_mode_row(chat)?;
        self.db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_owed_modes WHERE conversation = ?1)")
            .and_then(|mut statement| statement.query_row([row], |row| row.get(0)))
            .map_err(sql)
    }

    /// It is known from here on which permission mode `chat` has.
    pub(in crate::host) fn settle_earlier_mode(&mut self, chat: TerminalId) -> Result<(), String> {
        // Nearly every chat was settled long ago, and a look writes nothing.
        if self.has_earlier_mode(chat)? {
            self.db
                .execute(
                    "DELETE FROM chat_owed_modes WHERE conversation = ?1",
                    [self.earlier_mode_row(chat)?],
                )
                .map_err(sql)?;
        }
        Ok(())
    }

    /// As the update finds `chat`.
    #[cfg(test)]
    pub(in crate::host) fn begin_as_earlier_mode(&mut self, chat: TerminalId) {
        let row = self.earlier_mode_row(chat).unwrap();
        let insert = "INSERT INTO chat_owed_modes(conversation, mode) VALUES (?1, '')";
        self.db.execute(insert, [row]).unwrap();
    }

    fn earlier_mode_row(&self, chat: TerminalId) -> Result<String, String> {
        let lineage = self.session_lineage(chat)?.unwrap_or(Lineage(chat));
        Ok(format!("{EARLIER}{lineage}"))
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
