//! What the person did with items of the Work board, filed as candidates or
//! not. Older daemons leave these tables alone.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use crate::candidates::items::{Comment, Given, ItemRecord, Look, Place};

use super::{
    run_store::UNFINISHED,
    store::{Store, commit_change, database, encode},
};

type Result<T> = std::result::Result<T, String>;

/// How large a comment can make its item's record, which one reply has to
/// hold.
const MAX_RECORD_BYTES: usize = 1024 * 1024;

const COMMENT_ID_TAKEN: &str = "That comment ID already names another comment";

/// The names an item's comments and looks are kept under. It has at least one
/// of a place and a pull request.
#[derive(Debug)]
pub(super) struct Subject {
    /// The project, and the item's key in it.
    pub(super) place: Option<(String, String)>,
    /// The key it had in that project while its worktree was on no branch.
    pub(super) before_its_branch: Option<String>,
    /// The canonical form of the pull request its work is in.
    pub(super) pull_request: Option<String>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    // A comment names the item it was left on, and the pull request that
    // item's work was or came to be in. Its text is gone once it is removed;
    // the row stays, so that a late repeat does not bring it back.
    //
    // A look is kept for the item's key, and again for its pull request with
    // no project, as it counts in every project that shows that one.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS item_comments (
             sequence INTEGER PRIMARY KEY,
             id TEXT NOT NULL UNIQUE,
             project TEXT NOT NULL,
             key TEXT NOT NULL,
             pull_request TEXT,
             at_ms INTEGER NOT NULL,
             text TEXT,
             place TEXT,
             reworded INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS item_comments_item
             ON item_comments(project, key, sequence);
         CREATE INDEX IF NOT EXISTS item_comments_pull_request
             ON item_comments(pull_request, sequence) WHERE pull_request IS NOT NULL;
         CREATE TABLE IF NOT EXISTS item_looks (
             project TEXT NOT NULL,
             key TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             head TEXT,
             PRIMARY KEY (project, key)
         ) WITHOUT ROWID;",
    )
    .map_err(database)
}

impl Subject {
    fn project(&self) -> Option<&str> {
        self.place.as_ref().map(|(project, _)| project.as_str())
    }

    fn key(&self) -> Option<&str> {
        self.place.as_ref().map(|(_, key)| key.as_str())
    }

    fn look_key(&self) -> Option<String> {
        self.pull_request
            .as_ref()
            .map(|pull_request| format!("pull:{pull_request}"))
    }
}

/// What a comment ID stands for.
struct Kept {
    /// Absent once it was removed.
    text: Option<String>,
    place: Option<String>,
    reworded: bool,
    /// Whether a run took it, for an agent.
    given: bool,
    /// Whether the agent is yet to be done with it.
    in_hand: bool,
    /// Whether it is among the comments of the item in question.
    on_item: bool,
}

fn kept(tx: &Transaction<'_>, item: &Subject, id: Uuid) -> Result<Option<Kept>> {
    tx.query_row(
        &format!(
            "SELECT text, place, reworded,
                EXISTS(SELECT 1 FROM item_run_comments WHERE comment=c.sequence),
                EXISTS(SELECT 1 FROM item_run_comments g
                    JOIN item_run_parts p ON p.sequence = g.part
                    WHERE g.comment=c.sequence AND {UNFINISHED}),
                ((project=?2 AND key IN (?3, ?4)) OR pull_request=?5) IS TRUE
             FROM item_comments c WHERE id=?1"
        ),
        params![
            id.to_string(),
            item.project(),
            item.key(),
            item.before_its_branch,
            item.pull_request
        ],
        |row| {
            Ok(Kept {
                text: row.get(0)?,
                place: row.get(1)?,
                reworded: row.get(2)?,
                given: row.get(3)?,
                in_hand: row.get(4)?,
                on_item: row.get(5)?,
            })
        },
    )
    .optional()
    .map_err(database)
}

/// A comment is found under the item's key and under its pull request, so it
/// stays in sight when that pull request merges, is closed for another, or is
/// shown by another project, and when the branch is gone.
impl Store {
    pub(super) fn item_record(&self, item: &Subject) -> Result<ItemRecord> {
        record(self.connection(), item)
    }

    pub(super) fn keep_comment(&mut self, item: &Subject, comment: &Comment) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let place = comment.place.as_ref().map(encode).transpose()?;
            if let Some(kept) = kept(tx, item, comment.id)? {
                let same = match &kept.text {
                    None => true,
                    Some(text) => kept.place == place && (kept.reworded || *text == comment.text),
                };
                return if kept.on_item && same {
                    Ok(())
                } else {
                    Err(COMMENT_ID_TAKEN.into())
                };
            }
            insert(
                tx,
                item,
                comment.id,
                comment.at_unix_ms,
                Some((&comment.text, place)),
            )?;
            check_room(tx, item)
        })
    }

    /// Replaces the text `was` with `text`. Refused when the comment says
    /// something else again, which whoever asks has not seen.
    pub(super) fn reword_comment(
        &mut self,
        item: &Subject,
        id: Uuid,
        was: &str,
        text: &str,
    ) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let (kept, given) = kept(tx, item, id)?
                .filter(|kept| kept.on_item)
                .and_then(|kept| Some((kept.text?, kept.given)))
                .ok_or("That comment is gone")?;
            if kept == text {
                return Ok(());
            }
            if given {
                return Err("A run already took this comment. Leave another one.".into());
            }
            if kept != was {
                return Err("That comment was changed meanwhile".into());
            }
            tx.execute(
                "UPDATE item_comments SET text=?2, reworded=1 WHERE id=?1",
                params![id.to_string(), text],
            )
            .map_err(database)?;
            check_room(tx, item)
        })
    }

    /// Removes a comment, or keeps one that is yet to arrive from coming.
    /// Refused while a run is at it, as its agent does what it says all the
    /// same.
    pub(super) fn remove_comment(
        &mut self,
        item: &Subject,
        id: Uuid,
        at_unix_ms: u64,
    ) -> Result<ItemRecord> {
        self.change_item(item, |tx| match kept(tx, item, id)? {
            None => insert(tx, item, id, at_unix_ms, None),
            Some(Kept { on_item: false, .. }) => Err("That comment is on another candidate".into()),
            Some(Kept { text: None, .. }) => Ok(()),
            Some(Kept { in_hand: true, .. }) => {
                Err("A run is at work on this comment. Stop it there first.".into())
            }
            Some(_) => {
                tx.execute(
                    "UPDATE item_comments SET text=NULL, place=NULL WHERE id=?1",
                    [id.to_string()],
                )
                .map_err(database)?;
                Ok(())
            }
        })
    }

    /// Keeps a look, unless there was a later one.
    pub(super) fn keep_look(&mut self, item: &Subject, look: &Look) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let look_key = item.look_key();
            let names = [
                item.project().zip(item.key()),
                look_key.as_deref().map(|key| ("", key)),
            ];
            for (project, key) in names.into_iter().flatten() {
                tx.execute(
                    "INSERT INTO item_looks(project, key, at_ms, head) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(project, key) DO UPDATE
                     SET at_ms=excluded.at_ms, head=excluded.head
                     WHERE excluded.at_ms >= at_ms",
                    params![project, key, look.at_unix_ms, look.head],
                )
                .map_err(database)?;
            }
            Ok(())
        })
    }

    /// Applies `change` and returns the item's record after it. Comments left
    /// before the item had its branch or its pull request become those' too,
    /// so that they stay with this work when its worktree is used for another
    /// branch, or its branch is gone.
    fn change_item(
        &mut self,
        item: &Subject,
        change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<ItemRecord> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        if let Some(earlier) = &item.before_its_branch {
            tx.execute(
                "UPDATE item_comments SET key=?2 WHERE project=?1 AND key=?3",
                params![item.project(), item.key(), earlier],
            )
            .map_err(database)?;
        }
        if let Some(pull_request) = &item.pull_request {
            tx.execute(
                "UPDATE item_comments SET pull_request=?3
                 WHERE project=?1 AND key=?2 AND pull_request IS NULL",
                params![item.project(), item.key(), pull_request],
            )
            .map_err(database)?;
        }
        change(&tx)?;
        let record = record(&tx, item)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(record)
    }
}

/// Files a comment, or with no words the ID of one that was removed.
fn insert(
    tx: &Transaction<'_>,
    item: &Subject,
    id: Uuid,
    at_unix_ms: u64,
    words: Option<(&str, Option<String>)>,
) -> Result<()> {
    let (text, place) = words.unzip();
    tx.execute(
        "INSERT INTO item_comments(id, project, key, pull_request, at_ms, text, place)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id.to_string(),
            item.project().unwrap_or_default(),
            item.key().unwrap_or_default(),
            item.pull_request,
            at_unix_ms,
            text,
            place.flatten()
        ],
    )
    .map_err(database)?;
    Ok(())
}

fn check_room(tx: &Transaction<'_>, item: &Subject) -> Result<()> {
    if encode(&record(tx, item)?)?.len() > MAX_RECORD_BYTES {
        return Err("This candidate has as many comments as can be kept".into());
    }
    Ok(())
}

fn record(db: &Connection, item: &Subject) -> Result<ItemRecord> {
    let seen = db
        .prepare_cached(
            "SELECT at_ms, head FROM item_looks
             WHERE (project=?1 AND key IN (?2, ?3)) OR (project='' AND key=?4)
             ORDER BY at_ms DESC LIMIT 1",
        )
        .map_err(database)?
        .query_row(
            params![
                item.project(),
                item.key(),
                item.before_its_branch,
                item.look_key()
            ],
            |row| {
                Ok(Look {
                    at_unix_ms: row.get(0)?,
                    head: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(database)?;
    let mut statement = db
        .prepare_cached(
            "SELECT c.id, c.at_ms, c.text, c.place, c.pull_request, r.id, r.at_ms
             FROM item_comments c
             LEFT JOIN item_run_comments g ON g.comment = c.sequence
             LEFT JOIN item_run_parts p ON p.sequence = g.part
             LEFT JOIN item_runs r ON r.sequence = p.run
             WHERE ((c.project=?1 AND c.key IN (?2, ?3)) OR c.pull_request=?4)
               AND c.text IS NOT NULL
             ORDER BY c.sequence",
        )
        .map_err(database)?;
    let mut rows = statement
        .query(params![
            item.project(),
            item.key(),
            item.before_its_branch,
            item.pull_request
        ])
        .map_err(database)?;
    let mut comments = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let id: String = row.get(0).map_err(database)?;
        let place: Option<String> = row.get(3).map_err(database)?;
        let run: Option<String> = row.get(5).map_err(database)?;
        let left_on: Option<String> = row.get(4).map_err(database)?;
        let left_on = left_on.filter(|left_on| item.pull_request.as_ref() != Some(left_on));
        // Only one that waits is still to be dealt with here.
        if run.is_some() && left_on.is_some() {
            continue;
        }
        comments.push(Comment {
            id: id.parse().map_err(database)?,
            at_unix_ms: row.get(1).map_err(database)?,
            text: row.get(2).map_err(database)?,
            place: place
                .map(|json| serde_json::from_str::<Place>(&json))
                .transpose()
                .map_err(database)?,
            given: match run {
                Some(run) => Some(Given {
                    run: run.parse().map_err(database)?,
                    at_unix_ms: row.get(6).map_err(database)?,
                }),
                None => None,
            },
            earlier_pull_request: left_on.and_then(|left_on| address(&left_on)),
        });
    }
    Ok(ItemRecord { seen, comments })
}

/// The address of a pull request from its canonical form.
fn address(canonical: &str) -> Option<String> {
    let (repository, number) = canonical.rsplit_once('#')?;
    Some(format!("https://{repository}/pull/{number}"))
}
