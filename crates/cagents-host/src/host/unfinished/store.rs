//! `chats.sqlite3`: what is remembered per chat across the daemon's own end.
use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use super::{Entry, Left, Pick, State, Who};
use crate::{chat::latest::Latest, model::TerminalId};

const SCHEMA_VERSION: i32 = 2;
/// How long a chat nobody settled or went back to keeps its fact.
const KEPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// How long a chat nobody asked anything of keeps its latest exchange.
const LATEST_KEPT_MS: u64 = 180 * 24 * 60 * 60 * 1000;
/// The most exchanges a daemon starts with, the latest ones: each client
/// reads them all once.
const LATEST_LOADED: i64 = 1_024;

pub(super) struct Store(Connection);

fn failed(error: impl std::fmt::Display) -> String {
    format!("Chat record: {error}")
}

fn stored(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

const UNDERWAY: &str = "underway";
/// At rest but for commands it left running, which are listed.
const SETTLED: &str = "settled";

impl Left {
    fn name(self) -> &'static str {
        match self {
            Self::CutOff => crate::chat::unfinished::CUT_OFF,
            Self::Crashed => crate::chat::unfinished::CRASHED,
        }
    }
}

impl Store {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        drop(crate::secure_file::open_private_append_file(path).map_err(failed)?);
        // A URI keeps non-UTF-8 names intact and quotes SQLite's URI syntax.
        let absolute = std::path::absolute(path).map_err(failed)?;
        let uri = url::Url::from_file_path(absolute)
            .map_err(|()| failed("the path cannot be represented as a file URI"))?;
        let mut connection = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(failed)?;
        // Each write is on disk before the next is taken, so a power cut takes
        // no more than what the writer was still gathering. A chat that came to
        // rest before that must not come back as cut off.
        connection
            .execute_batch(
                "PRAGMA busy_timeout=1000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=FULL;",
            )
            .map_err(failed)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let version: i32 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(failed)?;
        if version > SCHEMA_VERSION {
            return Err(failed("it was created by a newer cagents version"));
        }
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE unfinished (
                     session TEXT PRIMARY KEY NOT NULL,
                     provider TEXT NOT NULL,
                     conversation TEXT,
                     state TEXT NOT NULL,
                     commands TEXT NOT NULL,
                     changed_at_unix_ms INTEGER NOT NULL
                 ) WITHOUT ROWID;",
            )
            .map_err(failed)?;
        }
        if version < 2 {
            tx.execute_batch(
                "CREATE TABLE latest (
                     session TEXT PRIMARY KEY NOT NULL,
                     asked TEXT NOT NULL,
                     said TEXT NOT NULL,
                     started_at_unix_ms INTEGER,
                     finished_at_unix_ms INTEGER,
                     changed_at_unix_ms INTEGER NOT NULL
                 ) WITHOUT ROWID;",
            )
            .map_err(failed)?;
        }
        // Earlier versions leave a table they don't know alone, so this one
        // takes no version of its own. A row goes when whoever stopped its
        // chat writes to it, and never with time: that would set the chat to
        // work again.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS halted (session TEXT PRIMARY KEY NOT NULL) WITHOUT ROWID;",
        )
        .map_err(failed)?;
        // Nor does this column. Those versions leave it 0, for the person.
        let by_owner = "SELECT 1 FROM pragma_table_info('halted') WHERE name = 'by_owner'";
        if !tx
            .prepare(by_owner)
            .and_then(|mut statement| statement.exists([]))
            .map_err(failed)?
        {
            tx.execute_batch("ALTER TABLE halted ADD COLUMN by_owner INTEGER NOT NULL DEFAULT 0;")
                .map_err(failed)?;
        }
        // Nor does this table. It keeps the turn each chat was asked to stop
        // in so a daemon that starts while it winds down or right after still
        // treats that exact turn as stopped.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS stopped (
                 session TEXT PRIMARY KEY NOT NULL,
                 turn INTEGER NOT NULL
             ) WITHOUT ROWID;",
        )
        .map_err(failed)?;
        // Nor does this table. What those versions leave in it permits a chat a
        // mode, and never gives it one.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS picked_modes (
                 conversation TEXT PRIMARY KEY NOT NULL,
                 had TEXT,
                 asked TEXT
             ) WITHOUT ROWID;",
        )
        .map_err(failed)?;
        if version < SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                .map_err(failed)?;
        }
        tx.commit().map_err(failed)?;
        Ok(Self(connection))
    }

    /// Drops what [`load`](Self::load) and [`load_latest`](Self::load_latest)
    /// leave out as too old. That waits for the disk, so a start doesn't do it
    /// before it goes on.
    pub(super) fn forget_old(&self, now: u64) -> Result<(), String> {
        for (delete, kept) in [
            (
                "DELETE FROM unfinished WHERE changed_at_unix_ms < ?1",
                KEPT_MS,
            ),
            (
                "DELETE FROM latest WHERE changed_at_unix_ms < ?1",
                LATEST_KEPT_MS,
            ),
        ] {
            self.0
                .execute(delete, params![stored(now.saturating_sub(kept))])
                .map_err(failed)?;
        }
        Ok(())
    }

    /// Every chat remembered, without those stopped too long ago to matter
    /// and any this version cannot read.
    pub(super) fn load(&mut self, now: u64) -> Result<BTreeMap<TerminalId, Entry>, String> {
        let mut statement = self
            .0
            .prepare(
                "SELECT session, provider, conversation, state, commands, changed_at_unix_ms
                 FROM unfinished WHERE changed_at_unix_ms >= ?1",
            )
            .map_err(failed)?;
        let since = stored(now.saturating_sub(KEPT_MS));
        let rows = statement
            .query_map(params![since], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(failed)?;
        let mut entries = BTreeMap::new();
        for row in rows {
            let (session, provider, conversation, state, commands, at) = row.map_err(failed)?;
            let saw = |read| crate::host::try_out::saw("unfinished", &session, read);
            let failed = state == crate::chat::unfinished::FAILED;
            let settled = state == SETTLED;
            let state = match state.as_str() {
                // Whichever it was doing, it was not finished.
                UNDERWAY => State::Underway {
                    working: true,
                    stopping: false,
                },
                // Its turn was over. Commands it left running are listed.
                crate::chat::unfinished::FAILED | SETTLED => State::Underway {
                    working: false,
                    stopping: false,
                },
                crate::chat::unfinished::CUT_OFF => State::Left(Left::CutOff),
                crate::chat::unfinished::CRASHED => State::Left(Left::Crashed),
                _ => {
                    saw(false);
                    continue;
                }
            };
            let (Ok(id), Ok(provider), Ok(commands)) = (
                session.parse(),
                serde_json::from_str(&provider),
                serde_json::from_str(&commands),
            ) else {
                saw(false);
                continue;
            };
            saw(true);
            entries.insert(
                id,
                Entry {
                    provider,
                    conversation,
                    state,
                    failed,
                    settled,
                    commands,
                    changed_at: u64::try_from(at).unwrap_or_default(),
                },
            );
        }
        Ok(entries)
    }

    /// The chats that were interrupted and not written to since, by whom.
    pub(super) fn load_halted(&mut self) -> Result<BTreeMap<TerminalId, Who>, String> {
        let mut statement = self
            .0
            .prepare("SELECT session, by_owner FROM halted")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let who = if row.get(1)? { Who::Owner } else { Who::Person };
                let session: String = row.get(0)?;
                let id = session.parse().ok();
                crate::host::try_out::saw("halted", &session, id.is_some());
                Ok(id.map(|id| (id, who)))
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// The turn each chat was in when last asked to stop.
    pub(super) fn load_stopped(&mut self) -> Result<BTreeMap<TerminalId, u64>, String> {
        let mut statement = self
            .0
            .prepare("SELECT session, turn FROM stopped")
            .map_err(failed)?;
        let rows = statement
            .query_map([], |row| {
                let session: String = row.get(0)?;
                let turn = row
                    .get::<_, i64>(1)
                    .ok()
                    .and_then(|turn| u64::try_from(turn).ok());
                let stopped = session.parse().ok().zip(turn);
                crate::host::try_out::saw("stopped", &session, stopped.is_some());
                Ok(stopped)
            })
            .map_err(failed)?;
        rows.filter_map(Result::transpose)
            .collect::<rusqlite::Result<_>>()
            .map_err(failed)
    }

    /// The permission modes somebody picked, without any this version cannot
    /// read. Such a chat counts as one nobody picked a mode for, and the other
    /// chats keep theirs.
    pub(super) fn load_picks(&mut self) -> Result<BTreeMap<String, Pick>, String> {
        let mut statement = self
            .0
            .prepare("SELECT conversation, had, asked FROM picked_modes")
            .map_err(failed)?;
        let mut rows = statement.query([]).map_err(failed)?;
        let mut picks = BTreeMap::new();
        while let Some(row) = rows.next().map_err(failed)? {
            let conversation: String = row.get(0).map_err(failed)?;
            let pick = row.get(1).and_then(|had| Ok(Pick::saved(had, row.get(2)?)));
            crate::host::try_out::saw("picked_modes", &conversation, pick.is_ok());
            if let Ok(pick) = pick {
                picks.insert(conversation, pick);
            }
        }
        Ok(picks)
    }

    /// What each chat was last asked and last said.
    pub(super) fn load_latest(&mut self, now: u64) -> Result<Vec<(TerminalId, Latest)>, String> {
        let mut statement = self
            .0
            .prepare(
                "SELECT session, asked, said, started_at_unix_ms, finished_at_unix_ms
                 FROM latest WHERE changed_at_unix_ms >= ?1
                 ORDER BY changed_at_unix_ms DESC LIMIT ?2",
            )
            .map_err(failed)?;
        let since = stored(now.saturating_sub(LATEST_KEPT_MS));
        let time = |at: Option<i64>| at.and_then(|at| u64::try_from(at).ok());
        let rows = statement
            .query_map(params![since, LATEST_LOADED], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Latest {
                        asked: row.get(1)?,
                        said: row.get(2)?,
                        started_at: time(row.get(3)?),
                        finished_at: time(row.get(4)?),
                    },
                ))
            })
            .map_err(failed)?;
        let mut all = Vec::new();
        for row in rows {
            let (session, latest) = row.map_err(failed)?;
            let id = session.parse();
            crate::host::try_out::saw("latest", &session, id.is_ok());
            if let Ok(id) = id {
                all.push((id, latest));
            }
        }
        Ok(all)
    }

    /// Remembers each chat as given, or forgets it, who stopped each of
    /// `halts`, if anyone did, which turn each of `stopped` was asked to stop
    /// in, and what was picked for each of `picks`.
    pub(super) fn write(
        &mut self,
        changes: &[(TerminalId, Option<Entry>)],
        halts: &[(TerminalId, Option<Who>)],
        stopped: &[(TerminalId, Option<u64>)],
        latest: &[(TerminalId, Option<Latest>)],
        picks: &[(String, Option<Pick>)],
        now: u64,
    ) -> Result<(), String> {
        let tx = self.0.transaction().map_err(failed)?;
        for (session, halted) in halts {
            let session = session.to_string();
            match halted {
                Some(who) => tx.execute(
                    "INSERT OR REPLACE INTO halted (session, by_owner) VALUES (?1, ?2)",
                    params![session, *who == Who::Owner],
                ),
                None => tx.execute("DELETE FROM halted WHERE session = ?1", [session]),
            }
            .map_err(failed)?;
        }
        for (session, turn) in stopped {
            let session = session.to_string();
            match turn {
                Some(turn) => tx.execute(
                    "INSERT OR REPLACE INTO stopped (session, turn) VALUES (?1, ?2)",
                    params![session, stored(*turn)],
                ),
                None => tx.execute("DELETE FROM stopped WHERE session = ?1", [session]),
            }
            .map_err(failed)?;
        }
        for (conversation, pick) in picks {
            match pick.as_ref().map(Pick::to_save) {
                Some((had, asked)) => tx.execute(
                    "INSERT OR REPLACE INTO picked_modes (conversation, had, asked)
                     VALUES (?1, ?2, ?3)",
                    params![conversation, had, asked],
                ),
                None => tx.execute(
                    "DELETE FROM picked_modes WHERE conversation = ?1",
                    [conversation],
                ),
            }
            .map_err(failed)?;
        }
        for (session, latest) in latest {
            let Some(latest) = latest else {
                tx.prepare_cached("DELETE FROM latest WHERE session = ?1")
                    .and_then(|mut delete| delete.execute(params![session.to_string()]))
                    .map_err(failed)?;
                continue;
            };
            tx.prepare_cached(
                "INSERT OR REPLACE INTO latest
                     (session, asked, said, started_at_unix_ms, finished_at_unix_ms,
                      changed_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .and_then(|mut insert| {
                insert.execute(params![
                    session.to_string(),
                    latest.asked,
                    latest.said,
                    latest.started_at.map(stored),
                    latest.finished_at.map(stored),
                    stored(now),
                ])
            })
            .map_err(failed)?;
        }
        for (session, entry) in changes {
            let Some(entry) = entry else {
                tx.prepare_cached("DELETE FROM unfinished WHERE session = ?1")
                    .and_then(|mut delete| delete.execute(params![session.to_string()]))
                    .map_err(failed)?;
                continue;
            };
            let state = match entry.state {
                State::Underway { .. } if entry.failed => crate::chat::unfinished::FAILED,
                State::Underway { working: false, .. } if entry.settled => SETTLED,
                State::Underway { .. } => UNDERWAY,
                State::Left(left) => left.name(),
            };
            tx.prepare_cached(
                "INSERT OR REPLACE INTO unfinished
                     (session, provider, conversation, state, commands, changed_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .and_then(|mut insert| {
                insert.execute(params![
                    session.to_string(),
                    serde_json::to_string(&entry.provider).unwrap_or_default(),
                    entry.conversation,
                    state,
                    serde_json::to_string(&entry.commands).unwrap_or_default(),
                    stored(entry.changed_at),
                ])
            })
            .map_err(failed)?;
        }
        tx.commit().map_err(failed)
    }
}
