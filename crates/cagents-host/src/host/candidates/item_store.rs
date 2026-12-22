//! What the person did with items of the Work board, filed as candidates or
//! not. Older daemons leave these tables alone.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

use crate::candidates::items::{Comment, Given, ItemRecord, Look, Place};

use super::store::{Store, commit_change, database, encode};

type Result<T> = std::result::Result<T, String>;

/// How large a comment can make its item's record, which one reply has to
/// hold.
const MAX_RECORD_BYTES: usize = 1024 * 1024;

const COMMENT_ID_TAKEN: &str = "That comment ID already names another comment";

/// The names an item's comments and looks are kept under. It has at least one
/// of the two.
#[derive(Debug)]
pub(super) struct Subject {
    /// The project, and the item's key in it.
    pub(super) place: Option<(String, String)>,
    /// The canonical form of the pull request its work is in.
    pub(super) pull_request: Option<String>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    // A comment names the item it was left on, and the pull request that
    // item's work was or came to be in. Its text is gone once it is removed;
    // the row stays, so that a late repeat does not bring it back.
    //
    // A look is at a pull request, kept without a project as it counts in
    // all of them, or at an item that has none yet.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS item_comments (
             sequence INTEGER PRIMARY KEY,
             id TEXT NOT NULL UNIQUE,
             project TEXT NOT NULL,
             key TEXT NOT NULL,
             pull_request TEXT,
             at_ms INTEGER NOT NULL,
             text TEXT,
             place TEXT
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

    /// The pull request, unless it has merged: from then on the branch may
    /// hold other work.
    fn unmerged<'a>(&'a self, merged: &HashSet<String>) -> Option<&'a str> {
        self.pull_request
            .as_deref()
            .filter(|pull_request| !merged.contains(*pull_request))
    }

    /// Whether a comment left on this item, or on another of its name, is
    /// about its work. One left while the work was in pull request `of` still
    /// is when that was closed and another opened in its place. It is not
    /// once either has merged: they then hold different work.
    fn covers(&self, of: Option<&str>, merged: &HashSet<String>) -> bool {
        let shown = self.pull_request.as_deref();
        of.is_none()
            || of == shown
            || ![of, shown]
                .into_iter()
                .flatten()
                .any(|pull_request| merged.contains(pull_request))
    }
}

/// `merged` in these is what the board knows to have merged, of the pull
/// requests in the item's project.
impl Store {
    pub(super) fn item_record(
        &self,
        item: &Subject,
        merged: &HashSet<String>,
    ) -> Result<ItemRecord> {
        record(self.connection(), item, merged)
    }

    pub(super) fn keep_comment(
        &mut self,
        item: &Subject,
        merged: &HashSet<String>,
        comment: &Comment,
    ) -> Result<ItemRecord> {
        self.change_item(item, merged, |tx| {
            let place = comment.place.as_ref().map(encode).transpose()?;
            let kept = tx
                .query_row(
                    "SELECT text, place, ((project=?2 AND key=?3) OR pull_request=?4) IS TRUE
                     FROM item_comments WHERE id=?1",
                    params![
                        comment.id.to_string(),
                        item.project(),
                        item.key(),
                        item.pull_request
                    ],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(database)?;
            if let Some((text, kept_place, on_item)) = kept {
                let same = text.is_none_or(|text| text == comment.text && kept_place == place);
                return if on_item && same {
                    Ok(())
                } else {
                    Err(COMMENT_ID_TAKEN.into())
                };
            }
            tx.execute(
                "INSERT INTO item_comments(id, project, key, pull_request, at_ms, text, place)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    comment.id.to_string(),
                    item.project().unwrap_or_default(),
                    item.key().unwrap_or_default(),
                    item.pull_request,
                    comment.at_unix_ms,
                    comment.text,
                    place
                ],
            )
            .map_err(database)?;
            check_room(tx, item, merged)
        })
    }

    pub(super) fn reword_comment(
        &mut self,
        item: &Subject,
        merged: &HashSet<String>,
        id: Uuid,
        text: &str,
    ) -> Result<ItemRecord> {
        self.change_item(item, merged, |tx| {
            let (kept, given): (String, bool) = tx
                .query_row(
                    "SELECT text, EXISTS(SELECT 1 FROM item_run_comments WHERE comment=sequence)
                     FROM item_comments WHERE id=?1 AND text IS NOT NULL",
                    [id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(database)?
                .ok_or("That comment is gone")?;
            if kept == text {
                return Ok(());
            }
            if given {
                return Err("An agent was already given this comment. Leave another one.".into());
            }
            tx.execute(
                "UPDATE item_comments SET text=?2 WHERE id=?1",
                params![id.to_string(), text],
            )
            .map_err(database)?;
            check_room(tx, item, merged)
        })
    }

    pub(super) fn remove_comment(
        &mut self,
        item: &Subject,
        merged: &HashSet<String>,
        id: Uuid,
    ) -> Result<ItemRecord> {
        self.change_item(item, merged, |tx| {
            tx.execute(
                "UPDATE item_comments SET text=NULL, place=NULL WHERE id=?1 AND text IS NOT NULL",
                [id.to_string()],
            )
            .map_err(database)?;
            Ok(())
        })
    }

    pub(super) fn keep_look(
        &mut self,
        item: &Subject,
        merged: &HashSet<String>,
        look: &Look,
    ) -> Result<ItemRecord> {
        self.change_item(item, merged, |tx| {
            // The pull request holds what the item was before it was opened,
            // so its look stands for both.
            if item.unmerged(merged).is_some() {
                tx.execute(
                    "DELETE FROM item_looks WHERE project=?1 AND key=?2",
                    params![item.project(), item.key()],
                )
                .map_err(database)?;
            }
            let look_key = item.look_key();
            let (project, key) = match &look_key {
                Some(key) => (Some(""), Some(key.as_str())),
                None => (item.project(), item.key()),
            };
            tx.execute(
                "INSERT INTO item_looks(project, key, at_ms, head) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(project, key) DO UPDATE
                 SET at_ms=max(at_ms, excluded.at_ms), head=excluded.head",
                params![project, key, look.at_unix_ms, look.head],
            )
            .map_err(database)?;
            Ok(())
        })
    }

    /// Applies `change` and returns the item's record after it. Comments left
    /// before the item's pull request was opened become its too, so that they
    /// stay with this work when its branch is gone or holds something else.
    fn change_item(
        &mut self,
        item: &Subject,
        merged: &HashSet<String>,
        change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<ItemRecord> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        if let Some(pull_request) = item.unmerged(merged) {
            tx.execute(
                "UPDATE item_comments SET pull_request=?3
                 WHERE project=?1 AND key=?2 AND pull_request IS NULL",
                params![item.project(), item.key(), pull_request],
            )
            .map_err(database)?;
        }
        change(&tx)?;
        let record = record(&tx, item, merged)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(record)
    }
}

fn check_room(tx: &Transaction<'_>, item: &Subject, merged: &HashSet<String>) -> Result<()> {
    if encode(&record(tx, item, merged)?)?.len() > MAX_RECORD_BYTES {
        return Err("This candidate has as many comments as can be kept".into());
    }
    Ok(())
}

fn record(db: &Connection, item: &Subject, merged: &HashSet<String>) -> Result<ItemRecord> {
    let seen = db
        .prepare_cached(
            "SELECT at_ms, head FROM item_looks
             WHERE (project=?1 AND key=?2) OR (project='' AND key=?3)
             ORDER BY at_ms DESC LIMIT 1",
        )
        .map_err(database)?
        .query_row(
            params![item.project(), item.key(), item.look_key()],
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
             WHERE ((c.project=?1 AND c.key=?2) OR c.pull_request=?3) AND c.text IS NOT NULL
             ORDER BY c.sequence",
        )
        .map_err(database)?;
    let mut rows = statement
        .query(params![item.project(), item.key(), item.pull_request])
        .map_err(database)?;
    let mut comments = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let of: Option<String> = row.get(4).map_err(database)?;
        if !item.covers(of.as_deref(), merged) {
            continue;
        }
        let id: String = row.get(0).map_err(database)?;
        let place: Option<String> = row.get(3).map_err(database)?;
        let run: Option<String> = row.get(5).map_err(database)?;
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
        });
    }
    Ok(ItemRecord { seen, comments })
}
