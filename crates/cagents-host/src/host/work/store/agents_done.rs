//! Which news of its agents each conversation has: what cagents told it, and
//! what it read itself. A message is written down before it is posted, under
//! the ID it will have, so after a daemon stopped in between the mailbox tells
//! whether it was sent.
use std::collections::BTreeSet;

use rusqlite::params;

use super::{Store, failed, millis, placeholders, stored};
use crate::{agent_execution::Lineage, model::MessageId};

pub(super) const TABLES: &str = "CREATE TABLE IF NOT EXISTS agent_news_since (
         id INTEGER PRIMARY KEY CHECK (id = 0), at_unix_ms INTEGER NOT NULL);
     CREATE TABLE IF NOT EXISTS agent_news_told (
         message TEXT PRIMARY KEY, parent TEXT NOT NULL,
         at_unix_ms INTEGER NOT NULL, posted INTEGER NOT NULL) WITHOUT ROWID;
     CREATE TABLE IF NOT EXISTS agent_news_known (
         news TEXT PRIMARY KEY, message TEXT, at_unix_ms INTEGER NOT NULL,
         read INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
     CREATE INDEX IF NOT EXISTS agent_news_known_by_message ON agent_news_known (message);";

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

    /// Forgets what conversations came to know before `before_unix_ms`.
    pub(in crate::host::work) fn forget_agent_news(
        &mut self,
        before_unix_ms: u64,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for table in ["agent_news_told", "agent_news_known"] {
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
