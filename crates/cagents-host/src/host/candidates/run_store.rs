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
        items::{GivenComment, ItemRef},
        runs::{ItemState, Part, PartItem, PartState, Run, Start},
    },
    chat::Attachment,
    model::{AgentId, RunId},
};

use super::{
    item_store::give,
    store::{Store, commit_change, database, decode, encode},
};

/// An error is a fault of the store. What a request got wrong is told by the
/// value.
type Result<T> = std::result::Result<T, String>;

/// How many runs a list has at most, and about how many bytes of them. It
/// always has the newest.
pub(super) const MAX_RUNS: usize = 50;
const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;

/// How much of a run's prompt is shown, in characters.
const MAX_SHOWN_PROMPT: usize = 4 * 1024;

pub(super) const TAKEN_BACK: &str = "Stopped before it started";

/// Nobody has the part, and nobody is being started for it.
const UNSTARTED: &str =
    "agent_run IS NULL AND json_extract(state, '$.kind') IN ('waiting', 'out_of_usage')";
const UNFINISHED: &str =
    "json_extract(state, '$.kind') NOT IN ('done', 'failed', 'stopped', 'not_started')";
/// The index on these serves only a query that says it in the same words.
const FOLLOWED: &str = "(guarded=1
    OR json_extract(state, '$.kind') NOT IN ('done', 'failed', 'stopped', 'not_started'))";

/// A comment that counts as given because the part `?1` took it. One that was
/// changed and given again since is no longer that part's.
const TAKEN: &str = "EXISTS (SELECT 1 FROM item_run_comments t
    WHERE t.comment = item_comments.sequence AND t.part=?1
      AND t.revision = item_comments.given_revision)";

/// Where the conversation of a part starts, and what it is called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Opening {
    pub(super) repository: PathBuf,
    pub(super) directory: PathBuf,
    /// Absent to call it by what it is told.
    pub(super) title: Option<String>,
    /// For each of the part's items, in their order.
    pub(super) items: Vec<AtStart>,
}

/// Where the work of an item was when its run was saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AtStart {
    /// The folder it is checked out in, where there is one.
    pub(super) folder: Option<PathBuf>,
    /// That folder is a worktree of its own, not the project's main checkout.
    pub(super) linked: bool,
    /// Its newest commit.
    pub(super) head: Option<String>,
}

pub(super) struct NewPart {
    /// The items, with the comments that go with each.
    pub(super) items: Vec<(ItemRef, Vec<GivenComment>)>,
    /// How the conversation opens, and what follows the person's words there.
    /// Or why nobody gets the items.
    pub(super) opening: std::result::Result<(Opening, String), String>,
}

/// A part whose state can still change, or whose agent is kept from going on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OpenPart {
    pub(super) id: PartId,
    pub(super) run: Uuid,
    /// The person stopped the run.
    pub(super) stopped: bool,
    /// The person told its agent something else since.
    pub(super) theirs: bool,
    /// It was stopped, but its agent left something running or scheduled that
    /// can start it again.
    pub(super) guarded: bool,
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
    // without it. A comment is in `item_run_comments` with what it said when a
    // part took it, and the position of its item there, so that it can wait
    // again when nobody is done with that item. That it was given at all is
    // kept with the comment.
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS item_runs (
             sequence INTEGER PRIMARY KEY,
             id TEXT NOT NULL UNIQUE,
             at_ms INTEGER NOT NULL,
             stopped INTEGER NOT NULL DEFAULT 0,
             put_away INTEGER NOT NULL DEFAULT 0,
             request TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS item_run_parts (
             sequence INTEGER PRIMARY KEY,
             run INTEGER NOT NULL REFERENCES item_runs(sequence),
             state TEXT NOT NULL,
             conversation TEXT,
             agent_run TEXT,
             theirs INTEGER NOT NULL DEFAULT 0,
             guarded INTEGER NOT NULL DEFAULT 0,
             items TEXT NOT NULL,
             opening TEXT,
             list TEXT,
             last_message TEXT
         );
         CREATE INDEX IF NOT EXISTS item_run_parts_run ON item_run_parts(run, sequence);
         CREATE INDEX IF NOT EXISTS item_run_parts_followed
             ON item_run_parts(sequence) WHERE {FOLLOWED};
         CREATE TABLE IF NOT EXISTS item_run_comments (
             comment INTEGER PRIMARY KEY REFERENCES item_comments(sequence),
             part INTEGER NOT NULL REFERENCES item_run_parts(sequence),
             item INTEGER NOT NULL,
             revision INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS item_run_comments_part ON item_run_comments(part, item);"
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
        for new in parts {
            let items = new.items.iter().map(|(item, _)| PartItem {
                item: item.clone(),
                state: ItemState::Waiting,
            });
            let mut part = Part {
                items: items.collect(),
                state: PartState::Waiting { reason: None },
                conversation: None,
            };
            let (opening, list) = match &new.opening {
                Ok((opening, list)) => (Some(encode(opening)?), Some(list)),
                Err(reason) => {
                    part.set_state(PartState::NotStarted {
                        reason: reason.clone(),
                    });
                    (None, None)
                }
            };
            tx.execute(
                "INSERT INTO item_run_parts(run, state, items, opening, list)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    run,
                    encode(&part.state)?,
                    encode(&part.items)?,
                    opening,
                    list
                ],
            )
            .map_err(database)?;
            if new.opening.is_ok() {
                take_comments(&tx, tx.last_insert_rowid(), &new.items, at_unix_ms)?;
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

    /// The runs that were not put away, newest first. Those that are not over
    /// come before others when there are too many for one list.
    pub(super) fn runs(&self) -> Result<Vec<Run>> {
        let db = self.connection();
        let newest = db
            .prepare_cached(&format!(
                "SELECT sequence, EXISTS(SELECT 1 FROM item_run_parts
                     WHERE run=item_runs.sequence AND {UNFINISHED}) AS unfinished
                 FROM item_runs WHERE put_away=0
                 ORDER BY unfinished DESC, sequence DESC LIMIT ?1"
            ))
            .map_err(database)?
            .query_map([MAX_RUNS], |row| row.get(0))
            .map_err(database)?
            .collect::<rusqlite::Result<Vec<i64>>>()
            .map_err(database)?;
        let mut runs: Vec<(i64, Run)> = Vec::new();
        let mut bytes = 0;
        for sequence in newest {
            let run = read_run(db, sequence)?;
            bytes += encode(&run)?.len();
            if bytes > MAX_LIST_BYTES && !runs.is_empty() {
                break;
            }
            runs.push((sequence, run));
        }
        runs.sort_unstable_by_key(|(sequence, _)| std::cmp::Reverse(*sequence));
        Ok(runs.into_iter().map(|(_, run)| run).collect())
    }

    /// Records that the person stopped a run, and takes back what has not
    /// started of it. `None` when there is no such run.
    pub(super) fn stop_run(&mut self, id: Uuid) -> Result<Option<Run>> {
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
            &format!(
                "UPDATE item_runs SET stopped=1 WHERE sequence=?1 AND stopped=0
                     AND EXISTS (SELECT 1 FROM item_run_parts WHERE run=?1 AND {UNFINISHED})"
            ),
            [run],
        )
        .map_err(database)?;
        let unstarted = tx
            .prepare(&format!(
                "SELECT items, state, conversation, sequence FROM item_run_parts
                 WHERE run=?1 AND {UNSTARTED}"
            ))
            .map_err(database)?
            .query_map([run], |row| Ok((PartId(row.get(3)?), read_part(row)?)))
            .map_err(database)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(database)?;
        for (id, mut part) in unstarted {
            part.set_state(taken_back());
            write_part(&tx, id, &part, None, false, None)?;
        }
        let run = read_run(&tx, run)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(Some(run))
    }

    /// Leaves a run out of the list from now on.
    pub(super) fn put_away_run(&mut self, id: Uuid) -> Result<()> {
        let (tx, revision) = self.begin_tx()?;
        let changed = tx
            .execute(
                "UPDATE item_runs SET put_away=1 WHERE id=?1 AND put_away=0",
                [id.to_string()],
            )
            .map_err(database)?;
        if changed > 0 {
            commit_change(tx, revision)?;
        }
        Ok(())
    }

    /// The parts there is still something to see to for, oldest first.
    pub(super) fn open_parts(&self) -> Result<Vec<OpenPart>> {
        self.connection()
            .prepare_cached(&format!(
                "SELECT items, state, conversation, p.sequence, r.id, r.stopped, opening,
                     agent_run, theirs, guarded
                 FROM item_run_parts p JOIN item_runs r ON r.sequence = p.run
                 WHERE {FOLLOWED} ORDER BY p.sequence"
            ))
            .map_err(database)?
            .query_map([], |row| {
                Ok(OpenPart {
                    part: read_part(row)?,
                    id: PartId(row.get(3)?),
                    run: read_id(row, 4)?,
                    stopped: row.get(5)?,
                    opening: decode(row, 6)?,
                    agent_run: optional(row, 7, read_id)?.map(RunId::from_uuid),
                    theirs: row.get(8)?,
                    guarded: row.get(9)?,
                })
            })
            .map_err(database)?
            // One that can't be read must not keep the others waiting.
            .filter(|part| match part {
                Err(rusqlite::Error::FromSqlConversionFailure(_, _, error)) => {
                    tracing::warn!(%error, "a part of a run on candidates can't be read");
                    false
                }
                _ => true,
            })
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

    /// Records that the person told `agent` something else than what a part is
    /// about.
    pub(super) fn take_over(&mut self, agent: AgentId) -> Result<()> {
        self.connection()
            .execute(
                &format!(
                    "UPDATE item_run_parts SET theirs=1 WHERE {FOLLOWED}
                         AND theirs=0 AND json_extract(conversation, '$.agent')=?1"
                ),
                [agent.to_string()],
            )
            .map_err(database)?;
        Ok(())
    }

    /// Whether the person told the agent of `run` something else since.
    pub(super) fn is_taken_over(&self, run: RunId) -> Result<bool> {
        self.connection()
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM item_run_parts WHERE {FOLLOWED}
                         AND theirs=1 AND agent_run=?1)"
                ),
                [run.to_string()],
                |row| row.get(0),
            )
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

    /// Marks a part nobody has yet as starting. False when it was taken back.
    pub(super) fn claim_part(&mut self, part: PartId) -> Result<bool> {
        let (tx, revision) = self.begin_tx()?;
        let claimed = tx
            .execute(
                &format!("UPDATE item_run_parts SET state=?2 WHERE sequence=?1 AND {UNSTARTED}"),
                params![part.0, encode(&PartState::Starting)?],
            )
            .map_err(database)?;
        if claimed > 0 {
            commit_change(tx, revision)?;
        }
        Ok(claimed > 0)
    }

    /// Records where a part stands, and what its agent said last once it is
    /// done. A part nobody has yet waits no longer when its run was stopped
    /// while it was being started.
    pub(super) fn update_part(
        &mut self,
        open: &OpenPart,
        last_message: Option<&str>,
    ) -> Result<()> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        let mut part = open.part.clone();
        let is_unstarted = open.agent_run.is_none()
            && matches!(
                part.state,
                PartState::Waiting { .. } | PartState::OutOfUsage { .. }
            );
        if is_unstarted && is_stopped(&tx, open.id)? {
            part.set_state(taken_back());
        }
        write_part(
            &tx,
            open.id,
            &part,
            open.agent_run,
            open.guarded,
            last_message,
        )?;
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

fn is_stopped(db: &Connection, part: PartId) -> Result<bool> {
    db.query_row(
        "SELECT r.stopped FROM item_run_parts p JOIN item_runs r ON r.sequence = p.run
         WHERE p.sequence=?1",
        [part.0],
        |row| row.get(0),
    )
    .map_err(database)
}

/// Counts the comments of `items` as given, to be taken back by whichever
/// part has them. One that shows on two items goes with both, and counts as
/// given with the first.
fn take_comments(
    tx: &Transaction<'_>,
    part: i64,
    items: &[(ItemRef, Vec<GivenComment>)],
    at_unix_ms: u64,
) -> Result<()> {
    let mut take = tx
        .prepare(
            "INSERT OR REPLACE INTO item_run_comments(comment, part, item, revision)
             SELECT sequence, ?3, ?4, revision FROM item_comments
             WHERE id=?1 AND revision=?2 AND text IS NOT NULL
               AND given_revision IS NOT revision",
        )
        .map_err(database)?;
    for (position, (_, comments)) in items.iter().enumerate() {
        for comment in comments {
            take.execute(params![
                comment.id.to_string(),
                comment.revision,
                part,
                position
            ])
            .map_err(database)?;
            give(tx, comment, None, at_unix_ms)?;
        }
    }
    Ok(())
}

/// Writes what changed of a part, and has the comments on items nobody is
/// done with wait again.
fn write_part(
    tx: &Transaction<'_>,
    id: PartId,
    part: &Part,
    agent_run: Option<RunId>,
    guarded: bool,
    last_message: Option<&str>,
) -> Result<()> {
    let changed = tx
        .execute(
            "UPDATE item_run_parts
             SET state=?2, items=?3, conversation=?4, agent_run=?5,
                 last_message=coalesce(?6, last_message), guarded=?7
             WHERE sequence=?1
                 AND (state IS NOT ?2 OR items IS NOT ?3 OR conversation IS NOT ?4
                     OR agent_run IS NOT ?5 OR guarded IS NOT ?7)",
            params![
                id.0,
                encode(&part.state)?,
                encode(&part.items)?,
                part.conversation.as_ref().map(encode).transpose()?,
                agent_run.map(|run| run.to_string()),
                last_message,
                guarded
            ],
        )
        .map_err(database)?;
    if changed == 0 {
        return Ok(());
    }
    if let Some(session) = part.conversation.as_ref().and_then(|it| it.session) {
        tx.execute(
            &format!(
                "UPDATE item_comments SET given_session=?2
                 WHERE {TAKEN} AND given_session IS NOT ?2"
            ),
            params![id.0, session.to_string()],
        )
        .map_err(database)?;
    }
    for (position, item) in part.items.iter().enumerate() {
        if item.state != ItemState::Unfinished {
            continue;
        }
        tx.execute(
            &format!(
                "UPDATE item_comments
                 SET given_revision=NULL, given_at_ms=NULL, given_session=NULL
                 WHERE {TAKEN}
                   AND sequence IN (SELECT comment FROM item_run_comments WHERE item=?2)"
            ),
            params![id.0, position],
        )
        .map_err(database)?;
        tx.execute(
            "DELETE FROM item_run_comments WHERE part=?1 AND item=?2",
            params![id.0, position],
        )
        .map_err(database)?;
    }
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
