//! Which news of its agents each conversation has: what cagents told it, and
//! what it read itself. A message is written down before it is posted, under
//! the ID it will have, so after a daemon stopped in between the mailbox tells
//! whether it was sent.
//!
//! What a conversation left running itself and ended is kept here as well,
//! until a turn has read it: the process that reports it may not last.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::params;

use super::{Store, failed, millis, placeholders, stored};
use crate::{
    agent::background::End,
    agent_execution::Lineage,
    host::work::agents_done::own::{Kept, Report},
    model::MessageId,
};

pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS agent_news_since (
         id INTEGER PRIMARY KEY CHECK (id = 0), at_unix_ms INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS agent_news_told (
         message TEXT PRIMARY KEY, parent TEXT NOT NULL,
         at_unix_ms INTEGER NOT NULL, posted INTEGER NOT NULL) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS agent_news_known (
         news TEXT PRIMARY KEY, message TEXT, at_unix_ms INTEGER NOT NULL,
         read INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS agent_news_known_by_message ON agent_news_known (message);
     CREATE TABLE IF NOT EXISTS agent_own_ends (
         parent TEXT NOT NULL, id TEXT NOT NULL, execution TEXT NOT NULL,
         subagent INTEGER NOT NULL, label TEXT NOT NULL, failed INTEGER NOT NULL,
         at_unix_ms INTEGER NOT NULL, PRIMARY KEY (parent, id)) WITHOUT ROWID;";

/// A message that tells a conversation what became of its agents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Telling {
    pub message: MessageId,
    pub parent: Lineage,
    pub news: BTreeSet<String>,
    pub at_unix_ms: u64,
}

impl Store {
    /// Since when conversations are told of their agents: the first time this
    /// was asked, so an update brings up nothing that ended before it.
    pub(in crate::host::work) fn agent_news_since(
        &mut self,
        now_unix_ms: u64,
    ) -> Result<u64, String> {
        self.0
            .execute(
                "INSERT OR IGNORE INTO agent_news_since (id, at_unix_ms) VALUES (0, ?1)",
                [stored(now_unix_ms)],
            )
            .map_err(failed)?;
        self.0
            .query_row("SELECT at_unix_ms FROM agent_news_since", [], |row| {
                row.get(0)
            })
            .map(millis)
            .map_err(failed)
    }

    /// Those of `news` its conversation has.
    pub(in crate::host::work) fn agent_news_known(
        &mut self,
        news: &[String],
    ) -> Result<BTreeSet<String>, String> {
        // SQLite binds at most 32,766 values in one statement.
        const BOUND: usize = 1_000;
        let mut known = BTreeSet::new();
        for news in news.chunks(BOUND) {
            let mut statement = self
                .0
                .prepare(&format!(
                    "SELECT news FROM agent_news_known WHERE news IN ({})",
                    placeholders(news.len())
                ))
                .map_err(failed)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(news), |row| row.get(0))
                .map_err(failed)?;
            for row in rows {
                known.insert(row.map_err(failed)?);
            }
        }
        Ok(known)
    }

    /// Its conversation read `news` itself, which a message that tells it need
    /// not say any more.
    pub(in crate::host::work) fn agent_news_read(
        &mut self,
        news: &[String],
        at_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for news in news {
            tx.execute(
                "INSERT INTO agent_news_known (news, message, at_unix_ms, read)
                 VALUES (?1, NULL, ?2, 1) ON CONFLICT (news) DO UPDATE SET read = 1",
                params![news, stored(at_unix_ms)],
            )
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// Writes down that `telling` is about to be posted. `false`, and nothing
    /// written, when its conversation has any of its news already.
    pub(in crate::host::work) fn begin_telling(
        &mut self,
        telling: &Telling,
    ) -> Result<bool, String> {
        let tx = self.0.transaction().map_err(failed)?;
        let (message, at) = (telling.message.to_string(), stored(telling.at_unix_ms));
        let written = tx
            .execute(
                "INSERT OR IGNORE INTO agent_news_told (message, parent, at_unix_ms, posted)
                 VALUES (?1, ?2, ?3, 0)",
                params![message, telling.parent.to_string(), at],
            )
            .map_err(failed)?;
        if written == 0 {
            return Ok(false);
        }
        for news in &telling.news {
            let written = tx
                .execute(
                    "INSERT OR IGNORE INTO agent_news_known (news, message, at_unix_ms)
                     VALUES (?1, ?2, ?3)",
                    params![news, message, at],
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
    pub(in crate::host::work) fn telling_posted(
        &mut self,
        message: MessageId,
    ) -> Result<(), String> {
        self.0
            .execute(
                "UPDATE agent_news_told SET posted = 1 WHERE message = ?1",
                [message.to_string()],
            )
            .map(drop)
            .map_err(failed)
    }

    /// The messages the mailbox may not have, as when the daemon stopped while
    /// posting one, each with the conversation it is for. A damaged row is
    /// skipped.
    pub(in crate::host::work) fn unposted_tellings(
        &mut self,
    ) -> Result<Vec<(MessageId, Lineage)>, String> {
        let mut statement = self
            .0
            .prepare_cached("SELECT message, parent FROM agent_news_told WHERE posted = 0")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let message = row.get::<_, String>(0)?.parse().ok();
                let parent = row.get::<_, String>(1)?.parse().ok().map(Lineage);
                Ok(message.zip(parent))
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// Whether `message` tells its conversation only what that has read itself.
    pub(in crate::host::work) fn telling_is_read(
        &mut self,
        message: MessageId,
    ) -> Result<bool, String> {
        self.0
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM agent_news_told WHERE message = ?1)
                    AND NOT EXISTS (SELECT 1 FROM agent_news_known
                                    WHERE message = ?1 AND NOT read)",
                [message.to_string()],
                |row| row.get(0),
            )
            .map_err(failed)
    }

    /// `message` was never said: its conversation knows only what it read.
    pub(in crate::host::work) fn withdraw_telling(
        &mut self,
        message: MessageId,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for change in [
            "UPDATE agent_news_known SET message = NULL WHERE message = ?1 AND read",
            "DELETE FROM agent_news_known WHERE message = ?1",
            "DELETE FROM agent_news_told WHERE message = ?1",
        ] {
            tx.execute(change, [message.to_string()]).map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }

    /// Keeps the ends `reports` name, in that order. One that a process still
    /// at work named before and does not any more was read, so it goes. One a
    /// process took with it stays.
    pub(in crate::host::work) fn keep_own_ends(
        &mut self,
        reports: &[(Lineage, &Report)],
    ) -> Result<(), String> {
        let mut kept = BTreeMap::<String, BTreeMap<String, String>>::new();
        {
            let mut statement = self
                .0
                .prepare_cached("SELECT parent, id, execution FROM agent_own_ends")
                .map_err(failed)?;
            let mut rows = statement.query([]).map_err(failed)?;
            while let Some(row) = rows.next().map_err(failed)? {
                let parent = row.get(0).map_err(failed)?;
                kept.entry(parent)
                    .or_default()
                    .insert(row.get(1).map_err(failed)?, row.get(2).map_err(failed)?);
            }
        }
        // Nearly every look finds nothing new, and then writes nothing.
        if reports.iter().all(|(lineage, report)| {
            report.unheard.is_empty() && !kept.contains_key(&lineage.to_string())
        }) {
            return Ok(());
        }
        let tx = self.0.transaction().map_err(failed)?;
        for (lineage, report) in reports {
            let (parent, execution) = (lineage.to_string(), report.execution.to_string());
            let kept = kept.entry(parent.clone()).or_default();
            for end in &report.unheard {
                let before = kept.get(&end.id);
                if before.is_some_and(|before| !report.current || *before == execution) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO agent_own_ends
                         (parent, id, execution, subagent, label, failed, at_unix_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT (parent, id) DO UPDATE SET execution = excluded.execution",
                    params![
                        parent,
                        end.id,
                        execution,
                        end.subagent,
                        end.label,
                        end.failed,
                        stored(end.at)
                    ],
                )
                .map_err(failed)?;
                kept.insert(end.id.clone(), execution.clone());
            }
            if !report.current {
                continue;
            }
            let read: Vec<_> = kept
                .iter()
                .filter(|(id, by)| {
                    **by == execution && !report.unheard.iter().any(|end| end.id == **id)
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in read {
                tx.execute(
                    "DELETE FROM agent_own_ends WHERE parent = ?1 AND id = ?2",
                    params![parent, id],
                )
                .map_err(failed)?;
                kept.remove(&id);
            }
        }
        tx.commit().map_err(failed)
    }

    /// The ends since `since_unix_ms` that no turn is known to have read, the
    /// oldest first. A damaged row is skipped.
    pub(in crate::host::work) fn own_ends(
        &mut self,
        since_unix_ms: u64,
    ) -> Result<Vec<Kept>, String> {
        let mut statement = self
            .0
            .prepare_cached(
                "SELECT parent, execution, id, subagent, label, failed, at_unix_ms
                 FROM agent_own_ends WHERE at_unix_ms >= ?1 ORDER BY at_unix_ms, id",
            )
            .map_err(failed)?;
        let rows = statement
            .query_map([stored(since_unix_ms)], |row| {
                let parent = row.get::<_, String>(0)?.parse().ok().map(Lineage);
                let execution = row.get::<_, String>(1)?.parse().ok();
                let end = End {
                    id: row.get(2)?,
                    subagent: row.get(3)?,
                    label: row.get(4)?,
                    failed: row.get(5)?,
                    at: millis(row.get(6)?),
                };
                Ok(parent.zip(execution).map(|(lineage, execution)| Kept {
                    lineage,
                    execution,
                    end,
                }))
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// Forgets what conversations came to know before `before_unix_ms`.
    pub(in crate::host::work) fn forget_agent_news(
        &mut self,
        before_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for table in ["agent_news_told", "agent_news_known", "agent_own_ends"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE at_unix_ms < ?1"),
                [stored(before_unix_ms)],
            )
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TerminalId;

    fn telling(news: &[&str], at_unix_ms: u64) -> Telling {
        Telling {
            message: MessageId::new(),
            parent: Lineage(TerminalId::new()),
            news: news.iter().map(|news| (*news).to_owned()).collect(),
            at_unix_ms,
        }
    }

    fn known(store: &mut Store) -> Vec<String> {
        let asked = ["a", "b", "c"].map(str::to_owned);
        store
            .agent_news_known(&asked)
            .unwrap()
            .into_iter()
            .collect()
    }

    #[test]
    fn news_is_told_once_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let first = telling(&["a"], 10);
        assert!(Store::open(&file).unwrap().begin_telling(&first).unwrap());

        let mut store = Store::open(&file).unwrap();
        assert!(!store.begin_telling(&first).unwrap());
        // One of its news was told, so none of it is.
        assert!(!store.begin_telling(&telling(&["a", "b"], 20)).unwrap());
        assert_eq!(known(&mut store), ["a"]);

        assert_eq!(
            store.unposted_tellings().unwrap(),
            [(first.message, first.parent)]
        );
        store.telling_posted(first.message).unwrap();
        assert!(store.unposted_tellings().unwrap().is_empty());

        let second = telling(&["b"], 20);
        assert!(store.begin_telling(&second).unwrap());
        store.withdraw_telling(second.message).unwrap();
        assert!(store.unposted_tellings().unwrap().is_empty());
        assert_eq!(known(&mut store), ["a"]);

        assert!(!store.telling_is_read(first.message).unwrap());
        store
            .agent_news_read(&["a".into(), "c".into()], 30)
            .unwrap();
        assert!(store.telling_is_read(first.message).unwrap());
        assert!(!store.telling_is_read(second.message).unwrap());
        // It keeps what it read even if the message is never said.
        store.withdraw_telling(first.message).unwrap();
        assert_eq!(known(&mut store), ["a", "c"]);
        assert!(!store.begin_telling(&telling(&["c"], 40)).unwrap());
        store.forget_agent_news(30).unwrap();
        assert_eq!(known(&mut store), ["c"]);
    }

    fn end(id: &str, at: u64) -> End {
        End {
            id: id.into(),
            subagent: id == "review",
            label: format!("run {id}"),
            failed: id == "build",
            at,
        }
    }

    fn report(execution: uuid::Uuid, current: bool, unheard: &[End]) -> Report {
        Report {
            session: TerminalId::new(),
            execution,
            unheard: unheard.to_vec(),
            current,
        }
    }

    #[test]
    fn an_end_is_kept_until_the_process_that_reported_it_says_it_was_read() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        let lineage = Lineage(TerminalId::new());
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let (build, review) = (end("build", 10), end("review", 20));
        let kept = |store: &mut Store| {
            let ends = store.own_ends(0).unwrap();
            assert!(ends.iter().all(|kept| kept.lineage == lineage));
            ends.into_iter().map(|kept| kept.end).collect::<Vec<_>>()
        };

        let both = report(first, true, &[review.clone(), build.clone()]);
        store.keep_own_ends(&[(lineage, &both)]).unwrap();
        assert_eq!(kept(&mut store), [build.clone(), review.clone()]);
        assert_eq!(store.own_ends(15).unwrap().len(), 1);

        // Its agent read one.
        let one = report(first, true, std::slice::from_ref(&build));
        store.keep_own_ends(&[(lineage, &one)]).unwrap();
        assert_eq!(kept(&mut store), std::slice::from_ref(&build));

        // The process ends, and another carries the conversation on.
        let ending = report(first, false, &[]);
        let next = report(second, true, &[]);
        store
            .keep_own_ends(&[(lineage, &ending), (lineage, &next)])
            .unwrap();
        drop(store);
        let mut store = Store::open(&file).unwrap();
        assert_eq!(kept(&mut store), std::slice::from_ref(&build));

        // One report may follow another before either is written down.
        let read = report(first, true, &[]);
        store
            .keep_own_ends(&[(lineage, &one), (lineage, &read)])
            .unwrap();
        assert!(kept(&mut store).is_empty());

        store.keep_own_ends(&[(lineage, &both)]).unwrap();
        store.forget_agent_news(20).unwrap();
        assert_eq!(kept(&mut store), [review]);
    }

    #[test]
    fn what_ended_before_the_first_look_stays_behind_it() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("work.sqlite3");
        let mut store = Store::open(&file).unwrap();
        assert_eq!(store.agent_news_since(10).unwrap(), 10);
        drop(store);
        let mut store = Store::open(&file).unwrap();
        assert_eq!(store.agent_news_since(20).unwrap(), 10);
    }
}
