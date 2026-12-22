//! Runs of the person's prompt on items of the Work board, and where each of
//! their conversations stands. Older daemons leave these tables alone.

use std::path::PathBuf;

use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, params,
    types::{Type, ValueRef},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    candidates::{
        items::ItemRef,
        runs::{Conversation, Part, PartState, Run, Start},
    },
    chat::Attachment,
    model::RunId,
};

use super::store::{Store, commit_change, database, decode, encode};

/// An error is a fault of the store. What a request got wrong is told by the
/// value.
type Result<T> = std::result::Result<T, String>;

/// How many runs a list has at most, and about how many bytes of them. It
/// always has the newest.
const MAX_RUNS: usize = 50;
const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;

/// How much of a run's prompt is shown, in characters.
const MAX_SHOWN_PROMPT: usize = 4 * 1024;

const TAKEN_BACK: &str = "Taken back before it started";

const WAITING: &str = "json_extract(state, '$.kind') = 'waiting'";
/// The index on these serves only a query that says it in the same words.
const UNFINISHED: &str = "json_extract(state, '$.kind') NOT IN ('back', 'not_started')";

/// Where the conversation of a part starts, and what it is called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Opening {
    pub(super) repository: PathBuf,
    pub(super) directory: PathBuf,
    /// Absent to call it by what it is told.
    pub(super) title: Option<String>,
    /// The linked worktrees its items are in, where nobody else may be at
    /// work.
    pub(super) worktrees: Vec<PathBuf>,
}

pub(super) struct NewPart {
    pub(super) items: Vec<ItemRef>,
    /// How its conversation opens, and what follows the person's words there:
    /// the items, with the comments given. Or why nobody will get them.
    pub(super) opening: std::result::Result<(Opening, String), String>,
    /// The comments that go with the items.
    pub(super) comments: Vec<Uuid>,
}

/// A part whose state can still change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OpenPart {
    pub(super) id: PartId,
    pub(super) run: Uuid,
    pub(super) part: Part,
    pub(super) opening: Opening,
    /// What its agent was asked to do, once that was accepted.
    pub(super) agent_run: Option<RunId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PartId(i64);

impl std::fmt::Display for PartId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    // What can be long comes last in its row, so that the rest is read
    // without it. A comment is in `item_run_comments` from when its run is
    // saved for as long as an agent has it or may still get it.
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS item_runs (
             sequence INTEGER PRIMARY KEY,
             id TEXT NOT NULL UNIQUE,
             at_ms INTEGER NOT NULL,
             taken_back INTEGER NOT NULL DEFAULT 0,
             put_away INTEGER NOT NULL DEFAULT 0,
             request TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS item_run_parts (
             sequence INTEGER PRIMARY KEY,
             run INTEGER NOT NULL REFERENCES item_runs(sequence),
             state TEXT NOT NULL,
             conversation TEXT,
             agent_run TEXT,
             items TEXT NOT NULL,
             opening TEXT,
             list TEXT
         );
         CREATE INDEX IF NOT EXISTS item_run_parts_run ON item_run_parts(run, sequence);
         CREATE INDEX IF NOT EXISTS item_run_parts_unfinished
             ON item_run_parts(sequence) WHERE {UNFINISHED};
         CREATE TABLE IF NOT EXISTS item_run_comments (
             comment INTEGER PRIMARY KEY REFERENCES item_comments(sequence),
             part INTEGER NOT NULL REFERENCES item_run_parts(sequence)
         );
         CREATE INDEX IF NOT EXISTS item_run_comments_part ON item_run_comments(part);"
    ))
    .map_err(database)
}

impl Store {
    pub(super) fn save_run(
        &mut self,
        start: &Start,
        at_unix_ms: u64,
        parts: &[NewPart],
    ) -> Result<Run> {
        let (tx, revision) = self.begin_tx()?;
        tx.execute(
            "INSERT INTO item_runs(id, at_ms, request) VALUES (?1, ?2, ?3)",
            params![start.id.to_string(), at_unix_ms, encode(start)?],
        )
        .map_err(database)?;
        let run = tx.last_insert_rowid();
        for part in parts {
            let (state, opening, list) = match &part.opening {
                Ok((opening, list)) => (
                    PartState::Waiting { reason: None },
                    Some(encode(opening)?),
                    Some(list),
                ),
                Err(reason) => {
                    let reason = reason.clone();
                    (PartState::NotStarted { reason }, None, None)
                }
            };
            tx.execute(
                "INSERT INTO item_run_parts(run, state, items, opening, list)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![run, encode(&state)?, encode(&part.items)?, opening, list],
            )
            .map_err(database)?;
            let part_id = tx.last_insert_rowid();
            for comment in &part.comments {
                // One that shows on two items goes with both, and counts as
                // given with the first.
                tx.execute(
                    "INSERT OR IGNORE INTO item_run_comments(comment, part)
                     SELECT sequence, ?2 FROM item_comments WHERE id=?1",
                    params![comment.to_string(), part_id],
                )
                .map_err(database)?;
            }
        }
        let saved = read_run(&tx, run)?;
        commit_change(tx, revision)?;
        Ok(saved)
    }

    /// The run of this ID, and the request that started it.
    pub(super) fn saved_run(&self, id: Uuid) -> Result<Option<(Start, Run)>> {
        let db = self.connection();
        db.query_row(
            "SELECT request, sequence FROM item_runs WHERE id=?1",
            [id.to_string()],
            |row| Ok((decode(row, 0)?, row.get(1)?)),
        )
        .optional()
        .map_err(database)?
        .map(|(start, sequence)| Ok((start, read_run(db, sequence)?)))
        .transpose()
    }

    /// The runs that were not put away, newest first.
    pub(super) fn runs(&self) -> Result<Vec<Run>> {
        let db = self.connection();
        let newest = db
            .prepare_cached(
                "SELECT sequence FROM item_runs WHERE put_away=0 ORDER BY sequence DESC LIMIT ?1",
            )
            .map_err(database)?
            .query_map([MAX_RUNS], |row| row.get(0))
            .map_err(database)?
            .collect::<rusqlite::Result<Vec<i64>>>()
            .map_err(database)?;
        let mut runs = Vec::new();
        let mut bytes = 0;
        for sequence in newest {
            let run = read_run(db, sequence)?;
            bytes += encode(&run)?.len();
            if bytes > MAX_LIST_BYTES && !runs.is_empty() {
                break;
            }
            runs.push(run);
        }
        Ok(runs)
    }

    /// Takes back what has not started of a run, and with `put_away` leaves
    /// it out of the list from now on. `None` when there is no such run.
    pub(super) fn take_back_run(&mut self, id: Uuid, put_away: bool) -> Result<Option<Run>> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        let Some(run) = tx
            .query_row(
                "SELECT sequence FROM item_runs WHERE id=?1",
                [id.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(database)?
        else {
            return Ok(None);
        };
        tx.execute(
            "UPDATE item_runs SET taken_back=1, put_away=max(put_away, ?2)
             WHERE sequence=?1 AND (taken_back=0 OR put_away<?2)",
            params![run, put_away],
        )
        .map_err(database)?;
        tx.execute(
            &format!(
                "DELETE FROM item_run_comments WHERE part IN
                     (SELECT sequence FROM item_run_parts WHERE run=?1 AND {WAITING})"
            ),
            [run],
        )
        .map_err(database)?;
        tx.execute(
            &format!("UPDATE item_run_parts SET state=?2 WHERE run=?1 AND {WAITING}"),
            params![run, encode(&taken_back())?],
        )
        .map_err(database)?;
        let run = read_run(&tx, run)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(Some(run))
    }

    /// The parts whose state can still change, oldest first.
    pub(super) fn open_parts(&self) -> Result<Vec<OpenPart>> {
        self.connection()
            .prepare_cached(&format!(
                "SELECT items, state, conversation, p.sequence, r.id, opening, agent_run
                 FROM item_run_parts p JOIN item_runs r ON r.sequence = p.run
                 WHERE {UNFINISHED} ORDER BY p.sequence"
            ))
            .map_err(database)?
            .query_map([], |row| {
                Ok(OpenPart {
                    part: read_part(row)?,
                    id: PartId(row.get(3)?),
                    run: read_id(row, 4)?,
                    opening: decode(row, 5)?,
                    agent_run: optional(row, 6, read_id)?.map(RunId::from_uuid),
                })
            })
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    /// The request a part is of, and what follows its prompt in the part's
    /// conversation.
    pub(super) fn part_request(&self, part: PartId) -> Result<(Start, String)> {
        self.connection()
            .prepare_cached(
                "SELECT r.request, p.list
                 FROM item_run_parts p JOIN item_runs r ON r.sequence = p.run
                 WHERE p.sequence=?1",
            )
            .map_err(database)?
            .query_row([part.0], |row| Ok((decode(row, 0)?, row.get(1)?)))
            .map_err(database)
    }

    pub(super) fn run_attachments(&self, run: Uuid) -> Result<Vec<Attachment>> {
        self.connection()
            .query_row(
                "SELECT request FROM item_runs WHERE id=?1",
                [run.to_string()],
                |row| decode::<Start>(row, 0),
            )
            .map(|start| start.attachments)
            .map_err(database)
    }

    /// Marks a waiting part as starting. False when it was taken back.
    pub(super) fn claim_part(&mut self, part: PartId) -> Result<bool> {
        let (tx, revision) = self.begin_tx()?;
        let claimed = tx
            .execute(
                &format!("UPDATE item_run_parts SET state=?2 WHERE sequence=?1 AND {WAITING}"),
                params![part.0, encode(&PartState::Starting)?],
            )
            .map_err(database)?;
        if claimed > 0 {
            commit_change(tx, revision)?;
        }
        Ok(claimed > 0)
    }

    /// Records what a part nobody has yet waits for. It waits no longer when
    /// its run was taken back while it was being started.
    pub(super) fn part_waits(&mut self, part: PartId, reason: Option<String>) -> Result<()> {
        self.change_part(part, |tx| {
            let is_taken_back = tx
                .query_row(
                    "SELECT r.taken_back
                     FROM item_run_parts p JOIN item_runs r ON r.sequence = p.run
                     WHERE p.sequence=?1",
                    [part.0],
                    |row| row.get(0),
                )
                .map_err(database)?;
            let state = if is_taken_back {
                taken_back()
            } else {
                PartState::Waiting { reason }
            };
            write_part(tx, part, &state, None, None)
        })
    }

    /// Records where a part and its conversation stand.
    pub(super) fn update_part(
        &mut self,
        part: PartId,
        state: &PartState,
        conversation: Option<&Conversation>,
        agent_run: Option<RunId>,
    ) -> Result<()> {
        self.change_part(part, |tx| {
            write_part(tx, part, state, conversation, agent_run)
        })
    }

    /// Applies `change`, and lets go of the part's comments when it leaves it
    /// with nobody.
    fn change_part(
        &mut self,
        part: PartId,
        change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        change(&tx)?;
        tx.execute(
            "DELETE FROM item_run_comments WHERE part =
                 (SELECT sequence FROM item_run_parts
                  WHERE sequence=?1 AND json_extract(state, '$.kind') = 'not_started')",
            [part.0],
        )
        .map_err(database)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(())
    }
}

fn taken_back() -> PartState {
    PartState::NotStarted {
        reason: TAKEN_BACK.into(),
    }
}

fn write_part(
    tx: &Transaction<'_>,
    part: PartId,
    state: &PartState,
    conversation: Option<&Conversation>,
    agent_run: Option<RunId>,
) -> Result<()> {
    tx.execute(
        "UPDATE item_run_parts SET state=?2, conversation=?3, agent_run=?4
         WHERE sequence=?1
             AND (state IS NOT ?2 OR conversation IS NOT ?3 OR agent_run IS NOT ?4)",
        params![
            part.0,
            encode(state)?,
            conversation.map(encode).transpose()?,
            agent_run.map(|run| run.to_string())
        ],
    )
    .map_err(database)?;
    Ok(())
}

fn read_run(db: &Connection, sequence: i64) -> Result<Run> {
    let parts = db
        .prepare_cached(
            "SELECT items, state, conversation FROM item_run_parts WHERE run=?1 ORDER BY sequence",
        )
        .map_err(database)?
        .query_map([sequence], read_part)
        .map_err(database)?
        .collect::<rusqlite::Result<_>>()
        .map_err(database)?;
    db.prepare_cached(&format!(
        "SELECT id, at_ms, substr(json_extract(request, '$.prompt'), 1, {MAX_SHOWN_PROMPT}),
             json_extract(request, '$.each')
         FROM item_runs WHERE sequence=?1"
    ))
    .map_err(database)?
    .query_row([sequence], |row| {
        Ok(Run {
            id: read_id(row, 0)?,
            at_unix_ms: row.get(1)?,
            prompt: row.get(2)?,
            each: row.get(3)?,
            parts,
        })
    })
    .map_err(database)
}

/// Reads a part from a row that starts with its items, its state and its
/// conversation.
fn read_part(row: &Row<'_>) -> rusqlite::Result<Part> {
    Ok(Part {
        items: decode(row, 0)?,
        state: decode(row, 1)?,
        conversation: optional(row, 2, decode)?,
    })
}

fn read_id(row: &Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(row.get_ref(index)?.as_str()?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
    })
}

fn optional<T>(
    row: &Row<'_>,
    index: usize,
    read: impl FnOnce(&Row<'_>, usize) -> rusqlite::Result<T>,
) -> rusqlite::Result<Option<T>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        _ => read(row, index).map(Some),
    }
}
