//! What the person did with items of the Work board, filed as candidates or
//! not. Older daemons leave these tables alone.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use uuid::Uuid;

use crate::{
    candidates::items::{Comment, Given, GivenComment, ItemRecord, ItemRef, Look, Place},
    model::TerminalId,
    work::ItemKey,
};

use super::{
    items::subject,
    store::{Store, commit_change, database, encode},
};

type Result<T> = std::result::Result<T, String>;

/// How large a comment can make its item's record, which one reply has to
/// hold.
const MAX_RECORD_BYTES: usize = 1024 * 1024;

const CHANGED: &str = "That comment was changed meanwhile. Look at what it says now first.";

/// The names an item's comments and looks are kept under. It has at least one
/// of a project and a pull request.
#[derive(Debug)]
pub(super) struct Subject {
    pub(super) project: Option<String>,
    /// The item's key in that project.
    pub(super) key: String,
    /// The canonical form of the pull request its work is in.
    pub(super) pull_request: Option<String>,
}

/// A comment on a branch that was in no pull request.
pub(super) struct Loose {
    pub(super) sequence: i64,
    pub(super) key: String,
    pub(super) at_unix_ms: u64,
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
             head TEXT,
             revision INTEGER NOT NULL DEFAULT 0,
             given_revision INTEGER,
             given_at_ms INTEGER,
             given_session TEXT,
             by_session TEXT
         );
         CREATE INDEX IF NOT EXISTS item_comments_item
             ON item_comments(project, key, sequence);
         CREATE INDEX IF NOT EXISTS item_comments_pull_request
             ON item_comments(pull_request, sequence) WHERE pull_request IS NOT NULL;
         CREATE INDEX IF NOT EXISTS item_comments_loose
             ON item_comments(project)
             WHERE text IS NOT NULL AND pull_request IS NULL;
         CREATE TABLE IF NOT EXISTS item_looks (
             project TEXT NOT NULL,
             key TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             head TEXT,
             PRIMARY KEY (project, key)
         ) WITHOUT ROWID;",
    )
    .map_err(database)?;
    // The agent whose words a comment has, where they aren't the person's.
    // A daemon that doesn't know the column leaves it empty.
    let named = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('item_comments')
                 WHERE name='by_session')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(database)?;
    if !named {
        tx.execute_batch("ALTER TABLE item_comments ADD COLUMN by_session TEXT;")
            .map_err(database)?;
    }
    Ok(())
}

impl Subject {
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
    revision: u32,
}

fn kept(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Kept>> {
    tx.query_row(
        "SELECT text, place, revision FROM item_comments WHERE id=?1",
        [id.to_string()],
        |row| {
            Ok(Kept {
                text: row.get(0)?,
                place: row.get(1)?,
                revision: row.get(2)?,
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

    /// The items that have comments that wait, each with those filed under
    /// exactly its names: as many as fit in `max_bytes`, and at least one, that come
    /// after `after` in the order they are kept.
    pub(super) fn waiting_items(
        &self,
        after: Option<&Subject>,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<Vec<ItemRecord>> {
        let mut statement = self
            .connection()
            .prepare_cached(
                "SELECT id, at_ms, text, place, revision,
                        given_revision, given_at_ms, given_session, head, pull_request,
                        by_session, project, key, coalesce(pull_request, '')
                 FROM item_comments
                 WHERE text IS NOT NULL AND given_revision IS NOT revision
                   AND (?1 IS NULL
                        OR (project, key, coalesce(pull_request, '')) > (?1, ?2, ?3))
                 ORDER BY project, key, coalesce(pull_request, ''), sequence",
            )
            .map_err(database)?;
        let mut rows = statement
            .query(params![
                after.map(|item| item.project.as_deref().unwrap_or_default()),
                after.map(|item| &item.key),
                after.map(|item| item.pull_request.as_deref().unwrap_or_default()),
            ])
            .map_err(database)?;
        let mut records: Vec<ItemRecord> = Vec::new();
        let mut current = None;
        let mut size = 0;
        while let Some(row) = rows.next().map_err(database)? {
            let names: (String, String, String) = (
                row.get(11).map_err(database)?,
                row.get(12).map_err(database)?,
                row.get(13).map_err(database)?,
            );
            let Some(comment) = comment(row) else {
                continue;
            };
            size += encode(&comment)?.len();
            if current.as_ref() != Some(&names) {
                let Some(item) = named(&names) else {
                    tracing::warn!(id = %comment.id, ?names, "a kept comment names no candidate");
                    continue;
                };
                size += encode(&item)?.len();
                if records.len() == max_items {
                    break;
                }
                records.push(ItemRecord {
                    item: Some(item),
                    ..ItemRecord::default()
                });
                current = Some(names);
            }
            if size > max_bytes && records.len() > 1 {
                // The item it is filed under opens the next answer.
                records.pop();
                break;
            }
            if let Some(record) = records.last_mut() {
                record.comments.push(comment);
            }
        }
        Ok(records)
    }

    pub(super) fn keep_comment(&mut self, item: &Subject, comment: &Comment) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let place = comment.place.as_ref().map(encode).transpose()?;
            if let Some(kept) = kept(tx, comment.id)? {
                let same = match &kept.text {
                    None => true,
                    Some(text) => {
                        kept.place == place && (kept.revision > 0 || *text == comment.text)
                    }
                };
                return if same {
                    Ok(())
                } else {
                    Err("That comment ID already names another comment".into())
                };
            }
            insert(
                tx,
                item,
                comment.id,
                comment.at_unix_ms,
                Some((&comment.text, place, comment.head.as_deref(), comment.by)),
            )?;
            check_room(tx, item)
        })
    }

    /// Changes what a comment says from its `revision` to `text`, the words of
    /// the agent `by` or the person. Refused when it says something else by
    /// now, which whoever asks has not seen.
    pub(super) fn reword_comment(
        &mut self,
        item: &Subject,
        id: Uuid,
        revision: u32,
        text: &str,
        by: Option<TerminalId>,
    ) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let Some(Kept {
                text: Some(kept),
                revision: current,
                ..
            }) = kept(tx, id)?
            else {
                return Err("That comment was removed".into());
            };
            if kept == text {
                return Ok(());
            }
            if current != revision {
                return Err(CHANGED.into());
            }
            tx.execute(
                "UPDATE item_comments SET text=?2, revision=revision+1, by_session=?3
                 WHERE id=?1",
                params![id.to_string(), text, by.map(|session| session.to_string())],
            )
            .map_err(database)?;
            check_room(tx, item)
        })
    }

    /// Removes a comment that is still at `revision`, or keeps one that is yet
    /// to arrive from coming.
    pub(super) fn remove_comment(
        &mut self,
        item: &Subject,
        id: Uuid,
        revision: u32,
        at_unix_ms: u64,
    ) -> Result<ItemRecord> {
        self.change_item(item, |tx| match kept(tx, id)? {
            None => insert(tx, item, id, at_unix_ms, None),
            Some(Kept { text: None, .. }) => Ok(()),
            Some(kept) if kept.revision != revision => Err(CHANGED.into()),
            Some(_) => {
                tx.execute(
                    "UPDATE item_comments SET text=NULL, place=NULL, head=NULL WHERE id=?1",
                    [id.to_string()],
                )
                .map_err(database)?;
                Ok(())
            }
        })
    }

    /// Counts each of `comments` as given to `session`, unless it says
    /// something else by now or another got it first.
    pub(super) fn give_comments(
        &mut self,
        comments: &[GivenComment],
        session: Option<TerminalId>,
        at_unix_ms: u64,
    ) -> Result<()> {
        let session = session.map(|session| session.to_string());
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        for comment in comments {
            tx.execute(
                "UPDATE item_comments
                 SET given_revision=revision, given_at_ms=?3, given_session=?4
                 WHERE id=?1 AND revision=?2 AND text IS NOT NULL
                   AND given_revision IS NOT revision",
                params![
                    comment.id.to_string(),
                    comment.revision,
                    at_unix_ms,
                    session
                ],
            )
            .map_err(database)?;
        }
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(())
    }

    /// Keeps a look, unless there was a later one.
    pub(super) fn keep_look(&mut self, item: &Subject, look: &Look) -> Result<ItemRecord> {
        self.change_item(item, |tx| {
            let look_key = item.look_key();
            let names = [
                item.project
                    .as_deref()
                    .map(|project| (project, item.key.as_str())),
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

    /// Applies `change` and returns the item's record after it.
    fn change_item(
        &mut self,
        item: &Subject,
        change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<ItemRecord> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        change(&tx)?;
        let record = record(&tx, item)?;
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(record)
    }

    /// The comments in `project` on a branch that was in no pull request.
    pub(super) fn loose(&self, project: &str) -> Result<Vec<Loose>> {
        self.connection()
            .prepare_cached(
                "SELECT sequence, key, at_ms FROM item_comments
                 WHERE project=?1 AND text IS NOT NULL AND pull_request IS NULL",
            )
            .map_err(database)?
            .query_map([project], |row| {
                Ok(Loose {
                    sequence: row.get(0)?,
                    key: row.get(1)?,
                    at_unix_ms: row.get(2)?,
                })
            })
            .map_err(database)?
            .collect::<rusqlite::Result<_>>()
            .map_err(database)
    }

    /// Files each comment, by its sequence, under the canonical form of the
    /// pull request its branch went into.
    pub(super) fn tie(&mut self, ties: &[(i64, String)]) -> Result<()> {
        let (tx, revision) = self.begin_tx()?;
        let before = tx.total_changes();
        for (sequence, pull_request) in ties {
            tx.execute(
                "UPDATE item_comments SET pull_request=?2
                 WHERE sequence=?1 AND pull_request IS NULL",
                params![sequence, pull_request],
            )
            .map_err(database)?;
        }
        if tx.total_changes() > before {
            commit_change(tx, revision)?;
        }
        Ok(())
    }
}

/// Files a comment, or with no words the ID of one that was removed.
fn insert(
    tx: &Transaction<'_>,
    item: &Subject,
    id: Uuid,
    at_unix_ms: u64,
    words: Option<(&str, Option<String>, Option<&str>, Option<TerminalId>)>,
) -> Result<()> {
    let (text, place, head, by) = match words {
        Some((text, place, head, by)) => (Some(text), place, head, by),
        None => (None, None, None, None),
    };
    tx.execute(
        "INSERT INTO item_comments(id, project, key, pull_request, at_ms, text, place, head,
                                   by_session)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id.to_string(),
            item.project.as_deref().unwrap_or_default(),
            item.key,
            item.pull_request,
            at_unix_ms,
            text,
            place,
            head,
            by.map(|session| session.to_string())
        ],
    )
    .map_err(database)?;
    Ok(())
}

fn check_room(tx: &Transaction<'_>, item: &Subject) -> Result<()> {
    if encode(&record(tx, item)?)?.len() > MAX_RECORD_BYTES {
        return Err("This candidate has as many comments as can be kept. Remove one first.".into());
    }
    Ok(())
}

fn record(db: &Connection, item: &Subject) -> Result<ItemRecord> {
    let seen = db
        .prepare_cached(
            "SELECT at_ms, head FROM item_looks
             WHERE (project=?1 AND key=?2) OR (project='' AND key=?3)
             ORDER BY at_ms DESC LIMIT 1",
        )
        .map_err(database)?
        .query_row(params![item.project, item.key, item.look_key()], |row| {
            Ok(Look {
                at_unix_ms: row.get(0)?,
                head: row.get(1)?,
            })
        })
        .optional()
        .map_err(database)?;
    let mut statement = db
        .prepare_cached(
            "SELECT id, at_ms, text, place, revision,
                    given_revision, given_at_ms, given_session, head, pull_request,
                    by_session
             FROM item_comments
             WHERE ((project=?1 AND key=?2) OR pull_request=?3) AND text IS NOT NULL
             ORDER BY sequence",
        )
        .map_err(database)?;
    let mut rows = statement
        .query(params![item.project, item.key, item.pull_request])
        .map_err(database)?;
    let mut comments = Vec::new();
    while let Some(row) = rows.next().map_err(database)? {
        let Some(comment) = comment(row) else {
            continue;
        };
        let filed_under: Option<String> = row.get(9).map_err(database)?;
        // Of what was said about an earlier one, only what waits still matters.
        let earlier = filed_under.is_some() && filed_under != item.pull_request;
        if !earlier || comment.waits() {
            comments.push(comment);
        }
    }
    Ok(ItemRecord {
        item: None,
        seen,
        comments,
    })
}

/// The comment in the first columns of `row`: its ID, time, text, place and
/// revision; of the last time it was given its revision, time and session;
/// its head, its pull request and the agent whose words they are. One that
/// can't be read costs only itself.
fn comment(row: &Row<'_>) -> Option<Comment> {
    read_comment(row)
        .inspect_err(|error| tracing::warn!(%error, "a kept comment can't be read"))
        .ok()
}

fn read_comment(row: &Row<'_>) -> Result<Comment> {
    let id: String = row.get(0).map_err(database)?;
    let place: Option<String> = row.get(3).map_err(database)?;
    let pull_request: Option<String> = row.get(9).map_err(database)?;
    let by: Option<String> = row.get(10).map_err(database)?;
    Ok(Comment {
        id: id.parse().map_err(database)?,
        at_unix_ms: row.get(1).map_err(database)?,
        text: row.get(2).map_err(database)?,
        revision: row.get(4).map_err(database)?,
        // What the person said still counts when where they said it is lost.
        place: place.map(|json| {
            serde_json::from_str(&json).unwrap_or_else(|error| {
                tracing::warn!(%id, %error, "the place of a kept comment can't be read");
                Place::Other
            })
        }),
        head: row.get(8).map_err(database)?,
        by: by.map(|by| by.parse()).transpose().map_err(database)?,
        pull_request: pull_request.as_deref().and_then(address),
        given: match row.get(5).map_err(database)? {
            Some(revision) => Some(Given {
                revision,
                at_unix_ms: row.get(6).map_err(database)?,
                session: row
                    .get::<_, Option<String>>(7)
                    .map_err(database)?
                    .and_then(|session| session.parse().ok()),
            }),
            None => None,
        },
    })
}

/// The item kept as a project, a key and a pull request. `None` when a request
/// for what comes after it would not find its place again.
fn named(names: &(String, String, String)) -> Option<ItemRef> {
    let (project, key, pull_request) = names;
    let item = ItemRef {
        project: project.into(),
        key: ItemKey::from_storage_key(key)?,
        pull_request: address(pull_request),
    };
    let subject = subject(&item).ok()?;
    let its_names = (
        subject.project.unwrap_or_default(),
        subject.key,
        subject.pull_request.unwrap_or_default(),
    );
    (its_names == *names).then_some(item)
}

/// The address of a pull request from its canonical form.
fn address(canonical: &str) -> Option<String> {
    let (repository, number) = canonical.rsplit_once('#')?;
    Some(format!("https://{repository}/pull/{number}"))
}
