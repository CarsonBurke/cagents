//! Which agents the person handed work to, and which problems with their
//! pull requests were sent back to them. A send is written down before its
//! message is, under the ID the message will have, so a daemon that stopped
//! in between posts that message again rather than another.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, params, params_from_iter};

use super::{Store, failed, millis, placeholders, stored};
use crate::{
    agent_execution::Lineage,
    model::{AgentId, MessageId, TerminalId},
};

pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS handed_over (
         agent TEXT PRIMARY KEY, at_unix_ms INTEGER NOT NULL) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS sent_back (
         message TEXT PRIMARY KEY, pull_request TEXT NOT NULL, repository TEXT NOT NULL,
         recipient TEXT NOT NULL, head TEXT NOT NULL, body TEXT NOT NULL,
         at_unix_ms INTEGER NOT NULL, posted INTEGER NOT NULL) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS sent_back_causes (
         pull_request TEXT NOT NULL, cause TEXT NOT NULL, head TEXT NOT NULL,
         message TEXT NOT NULL, settled INTEGER NOT NULL,
         PRIMARY KEY (pull_request, cause, head)) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS sent_back_causes_by_message ON sent_back_causes (message);";

/// The cause of a send that tells an agent of a conflict, whose sends are
/// spread out.
pub(in crate::host::work) const CONFLICT: &str = "conflict";

/// A message that tells the agent of a pull request what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Sending {
    pub message: MessageId,
    pub pull_request: String,
    pub repository: String,
    pub recipient: Lineage,
    /// The commit it is about.
    pub head: String,
    pub causes: BTreeSet<String>,
    pub body: String,
    pub at_unix_ms: u64,
}

/// Once that a pull request's agent was told of one cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Told {
    pub message: String,
    pub cause: String,
    pub head: String,
    /// The problem was gone since, so another like it is a new one.
    pub settled: bool,
    pub at_unix_ms: u64,
}

impl Store {
    /// The person gave `agent` its task.
    pub(in crate::host::work) fn hand_over(
        &mut self,
        agent: AgentId,
        at_unix_ms: u64,
    ) -> Result<(), String> {
        self.0
            .execute(
                "INSERT OR IGNORE INTO handed_over (agent, at_unix_ms) VALUES (?1, ?2)",
                params![agent.to_string(), stored(at_unix_ms)],
            )
            .map(drop)
            .map_err(failed)
    }

    /// Every agent the person gave a task. A damaged row is none.
    pub(in crate::host::work) fn handed_over(&mut self) -> Result<BTreeSet<AgentId>, String> {
        let mut statement = self
            .0
            .prepare_cached("SELECT agent FROM handed_over")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                Ok(row
                    .get_ref(0)?
                    .as_str()
                    .ok()
                    .and_then(|id| id.parse::<AgentId>().ok()))
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// What the agents of each of `pull_requests` were told, oldest first.
    pub(in crate::host::work) fn told(
        &mut self,
        pull_requests: &[String],
    ) -> Result<BTreeMap<String, Vec<Told>>, String> {
        // SQLite binds at most 32,766 values in one statement.
        const BOUND: usize = 1_000;
        let mut found = BTreeMap::<String, Vec<Told>>::new();
        for pull_requests in pull_requests.chunks(BOUND) {
            let mut statement = self
                .0
                .prepare(&format!(
                    "SELECT causes.pull_request, causes.message, cause, causes.head, settled,
                         at_unix_ms
                     FROM sent_back_causes AS causes JOIN sent_back USING (message)
                     WHERE causes.pull_request IN ({}) ORDER BY at_unix_ms, cause",
                    placeholders(pull_requests.len())
                ))
                .map_err(failed)?;
            let rows = statement
                .query_map(params_from_iter(pull_requests), |row| {
                    Ok((
                        row.get(0)?,
                        Told {
                            message: row.get(1)?,
                            cause: row.get(2)?,
                            head: row.get(3)?,
                            settled: row.get(4)?,
                            at_unix_ms: millis(row.get(5)?),
                        },
                    ))
                })
                .map_err(failed)?;
            for row in rows {
                let (pull_request, told) = row.map_err(failed)?;
                found.entry(pull_request).or_default().push(told);
            }
        }
        Ok(found)
    }

    /// When an agent was last told of a conflict in `repository`.
    pub(in crate::host::work) fn last_conflict_sent(
        &mut self,
        repository: &str,
    ) -> Result<Option<u64>, String> {
        self.0
            .query_row(
                "SELECT max(at_unix_ms) FROM sent_back WHERE repository = ?1 AND EXISTS
                     (SELECT 1 FROM sent_back_causes AS causes
                      WHERE causes.message = sent_back.message AND cause = ?2)",
                params![repository, CONFLICT],
                |row| row.get::<_, Option<i64>>(0),
            )
            .map(|at| at.map(millis))
            .map_err(failed)
    }

    /// Writes down that `send` is about to be posted. `false`, and nothing
    /// written, when the pull request's agent was told of any of its causes
    /// at that commit already.
    pub(in crate::host::work) fn begin_send(&mut self, send: &Sending) -> Result<bool, String> {
        let tx = self.0.transaction().map_err(failed)?;
        let written = tx
            .execute(
                "INSERT OR IGNORE INTO sent_back (message, pull_request, repository, recipient,
                     head, body, at_unix_ms, posted)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                params![
                    send.message.to_string(),
                    send.pull_request,
                    send.repository,
                    send.recipient.to_string(),
                    send.head,
                    send.body,
                    stored(send.at_unix_ms),
                ],
            )
            .map_err(failed)?;
        if written == 0 {
            return Ok(false);
        }
        for cause in &send.causes {
            let written = tx
                .execute(
                    "INSERT OR IGNORE INTO sent_back_causes
                         (pull_request, cause, head, message, settled)
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![
                        send.pull_request,
                        cause,
                        send.head,
                        send.message.to_string()
                    ],
                )
                .map_err(failed)?;
            if written == 0 {
                return Ok(false);
            }
        }
        tx.commit().map_err(failed)?;
        Ok(true)
    }

    /// The mailbox has `message`.
    pub(in crate::host::work) fn posted(&mut self, message: MessageId) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE sent_back SET posted = 1 WHERE message = ?1",
                [message.to_string()],
            )
            .map(drop)
            .map_err(failed)
    }

    /// The sends the mailbox may not have, as when the daemon stopped while
    /// posting one. A damaged one is skipped.
    pub(in crate::host::work) fn unposted(&mut self) -> Result<Vec<Sending>, String> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT message, pull_request, repository, recipient, head, body, at_unix_ms
                 FROM sent_back WHERE posted = 0 ORDER BY at_unix_ms",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let (message, recipient): (String, String) = (row.get(0)?, row.get(3)?);
                let Some((message, recipient)) = message
                    .parse::<MessageId>()
                    .ok()
                    .zip(recipient.parse::<TerminalId>().ok())
                else {
                    return Ok(None);
                };
                Ok(Some(Sending {
                    message,
                    pull_request: row.get(1)?,
                    repository: row.get(2)?,
                    recipient: Lineage(recipient),
                    head: row.get(4)?,
                    causes: BTreeSet::new(),
                    body: row.get(5)?,
                    at_unix_ms: millis(row.get(6)?),
                }))
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// `message` was never posted and is out of date: its agent was told of
    /// nothing.
    pub(in crate::host::work) fn withdraw(&mut self, message: MessageId) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for table in ["sent_back", "sent_back_causes"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE message = ?1"),
                [message.to_string()],
            )
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// The `causes` of `pull_request` are gone: should one come back, it is
    /// another problem.
    pub(in crate::host::work) fn settle(
        &mut self,
        pull_request: &str,
        causes: &BTreeSet<String>,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for cause in causes {
            tx.execute(
                "UPDATE sent_back_causes SET settled = 1
                 WHERE pull_request = ?1 AND cause = ?2 AND settled = 0",
                params![pull_request, cause],
            )
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// Whether `cause` was ever told of for `pull_request`.
    #[cfg(test)]
    pub(in crate::host::work) fn was_told(
        &mut self,
        pull_request: &str,
        cause: &str,
    ) -> Result<bool, String> {
        self.0
            .query_row(
                "SELECT 1 FROM sent_back_causes WHERE pull_request = ?1 AND cause = ?2 LIMIT 1",
                params![pull_request, cause],
                |_| Ok(()),
            )
            .optional()
            .map(|row| row.is_some())
            .map_err(failed)
    }

    /// Forgets the sends made before `before_unix_ms`.
    pub(in crate::host::work) fn forget_sends(
        &mut self,
        before_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        let before = [stored(before_unix_ms)];
        tx.execute(
            "DELETE FROM sent_back_causes WHERE message IN
                 (SELECT message FROM sent_back WHERE at_unix_ms < ?1)",
            before,
        )
        .map_err(failed)?;
        tx.execute("DELETE FROM sent_back WHERE at_unix_ms < ?1", before)
            .map_err(failed)?;
        tx.commit().map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PULL_REQUEST: &str = "github.com/me/repo#7";

    fn send(head: &str, causes: &[&str], at_unix_ms: u64) -> Sending {
        Sending {
            message: MessageId::new(),
            pull_request: PULL_REQUEST.into(),
            repository: "github.com/me/repo".into(),
            recipient: Lineage(TerminalId::new()),
            head: head.into(),
            causes: causes.iter().map(|cause| (*cause).to_owned()).collect(),
            body: "Pull request #7 conflicts".into(),
            at_unix_ms,
        }
    }

    #[test]
    fn a_cause_is_sent_once_for_each_commit_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let first = send("a", &[CONFLICT], 10);
        assert!(Store::open(&file).unwrap().begin_send(&first).unwrap());

        let mut store = Store::open(&file).unwrap();
        assert!(!store.begin_send(&first).unwrap());
        assert!(!store.begin_send(&send("a", &[CONFLICT], 20)).unwrap());
        // One of its causes was sent, so none of it is.
        let both = send("a", &["check:CI/test", CONFLICT], 20);
        assert!(!store.begin_send(&both).unwrap());
        assert!(!store.was_told(PULL_REQUEST, "check:CI/test").unwrap());

        // Its message may not have been posted before the daemon stopped.
        let waiting = store.unposted().unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(
            (waiting[0].message, &waiting[0].body, waiting[0].recipient),
            (first.message, &first.body, first.recipient)
        );
        store.posted(first.message).unwrap();
        assert!(store.unposted().unwrap().is_empty());

        assert!(store.begin_send(&send("b", &[CONFLICT], 30)).unwrap());
        store
            .settle(PULL_REQUEST, &[CONFLICT.to_owned()].into())
            .unwrap();
        assert!(store.begin_send(&send("c", &[CONFLICT], 40)).unwrap());
        let told = store.told(&[PULL_REQUEST.to_owned()]).unwrap();
        assert_eq!(
            told[PULL_REQUEST]
                .iter()
                .map(|told| (told.head.as_str(), told.settled, told.at_unix_ms))
                .collect::<Vec<_>>(),
            [("a", true, 10), ("b", true, 30), ("c", false, 40)]
        );
        assert_eq!(
            store.last_conflict_sent("github.com/me/repo").unwrap(),
            Some(40)
        );
        assert_eq!(store.last_conflict_sent("github.com/me/x").unwrap(), None);

        store.forget_sends(40).unwrap();
        let told = store.told(&[PULL_REQUEST.to_owned()]).unwrap();
        assert_eq!(told[PULL_REQUEST].len(), 1);
    }

    #[test]
    fn work_handed_over_is_remembered_and_a_damaged_row_hides_none_of_it() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let agent = AgentId::new();
        let mut store = Store::open(&file).unwrap();
        store.hand_over(agent, 1).unwrap();
        store.hand_over(agent, 2).unwrap();
        store
            .0
            .execute("INSERT INTO handed_over VALUES ('nobody', 3)", [])
            .unwrap();
        drop(store);
        let mut store = Store::open(&file).unwrap();
        assert_eq!(store.handed_over().unwrap(), [agent].into());
    }
}
