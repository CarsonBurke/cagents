//! Ingestion-owned edit metadata. Patch bytes remain pageable SQLite chunks.
use super::{Store, StoreError};
use crate::chat::{
    ChangeKind, Command, Event, FileChange, FileChangeKey, FileChangePage, FileChangePatch,
    FileChangeSource, FileChangeSummary, FileChangesCoverage, FileChangesSummary, FilePatchCursor,
    Item, ItemContent, LineOrigin, Role, Snapshot, ToolStatus,
};
use rusqlite::{Connection, OptionalExtension, params};

const FILES: usize = 128;
const PATCHES: usize = 32;
const PATCH_BYTES: usize = 256 * 1024;

pub(super) const SCHEMA: &str = "
CREATE TABLE file_metadata(revision INTEGER NOT NULL, keys INTEGER NOT NULL, applied INTEGER NOT NULL,
 earlier INTEGER NOT NULL, delegated INTEGER NOT NULL, incomplete INTEGER NOT NULL, valid INTEGER NOT NULL);
INSERT INTO file_metadata VALUES(0,0,0,0,0,0,1);
CREATE TABLE file_edits(source TEXT NOT NULL,item_id TEXT NOT NULL,file_index INTEGER NOT NULL,
 ordinal INTEGER NOT NULL,path TEXT NOT NULL,kind BLOB NOT NULL,status BLOB NOT NULL,
 imported INTEGER NOT NULL,additions INTEGER,deletions INTEGER,start INTEGER NOT NULL,len INTEGER NOT NULL,
 placed INTEGER NOT NULL,too_large INTEGER NOT NULL,PRIMARY KEY(source,item_id,file_index));
CREATE INDEX file_edits_path ON file_edits(source,path,ordinal,file_index);
CREATE INDEX file_edits_status ON file_edits(source,path,status,ordinal,file_index);
CREATE TABLE file_totals(source TEXT NOT NULL,path TEXT NOT NULL,succeeded INTEGER NOT NULL,
 pending INTEGER NOT NULL,failed INTEGER NOT NULL,imported INTEGER NOT NULL,
 additions INTEGER NOT NULL,deletions INTEGER NOT NULL,unknown INTEGER NOT NULL,too_large INTEGER NOT NULL,revision INTEGER NOT NULL,resolved TEXT,
 PRIMARY KEY(source,path));
CREATE INDEX file_totals_imported ON file_totals(imported);
CREATE TABLE file_paths(identity TEXT PRIMARY KEY,applied INTEGER NOT NULL);
CREATE TABLE file_patch_chunks(source TEXT NOT NULL,item_id TEXT NOT NULL,file_index INTEGER NOT NULL,
 position INTEGER NOT NULL,data BLOB NOT NULL,PRIMARY KEY(source,item_id,file_index,position),
 FOREIGN KEY(source,item_id,file_index) REFERENCES file_edits(source,item_id,file_index) ON DELETE CASCADE);";

fn source_key(source: &FileChangeSource) -> String {
    match source {
        FileChangeSource::Conversation => String::new(),
        FileChangeSource::Subagent { id } => format!("c:{id}"),
    }
}
fn source(value: String) -> FileChangeSource {
    match value.strip_prefix("c:") {
        Some(id) => FileChangeSource::Subagent { id: id.into() },
        None => FileChangeSource::Conversation,
    }
}
fn unresolved_file_identity(source: &str, path: &str) -> String {
    format!("u:{}", serde_json::to_string(&(source, path)).unwrap())
}

fn kind_bytes(kind: &crate::chat::ChangeKind) -> usize {
    match kind {
        crate::chat::ChangeKind::Renamed { from } => from.len(),
        _ => 0,
    }
}

/// Stop the file projection in the savepoint of the transcript cleanup. Waiting
/// edits already count as unsuccessful; only Running edits move out of pending.
pub(super) fn stop_running_edits(
    transaction: &Connection,
    revision: u64,
) -> Result<bool, StoreError> {
    let running = postcard::to_stdvec(&ToolStatus::Running)?;
    let waiting = postcard::to_stdvec(&ToolStatus::Waiting)?;
    transaction.execute(
        "UPDATE file_totals SET
         pending=pending-(SELECT COUNT(*) FROM file_edits e
             WHERE e.source=file_totals.source AND e.path=file_totals.path AND e.status=?1),
         failed=failed+(SELECT COUNT(*) FROM file_edits e
             WHERE e.source=file_totals.source AND e.path=file_totals.path AND e.status=?1),
         revision=?3
         WHERE EXISTS(SELECT 1 FROM file_edits e
             WHERE e.source=file_totals.source AND e.path=file_totals.path AND e.status IN (?1,?2))",
        params![running, waiting, revision],
    )?;
    Ok(transaction.execute(
        "UPDATE file_edits SET status=?3 WHERE status IN (?1,?2)",
        params![running, waiting, postcard::to_stdvec(&ToolStatus::Stopped)?],
    )? > 0)
}

/// Moves the edits of the owner `old` to `new`, and says whether there were any.
fn give_files_to(db: &Connection, old: &str, new: &str, revision: u64) -> Result<bool, StoreError> {
    // Unresolved paths are counted under their owner. Resolved paths share a
    // pathname key across owners and keep that key.
    let mut paths = db.prepare(
        "SELECT path FROM file_totals WHERE source=?1 AND resolved IS NULL AND succeeded>0",
    )?;
    for path in paths.query_map([old], |row| row.get::<_, String>(0))? {
        let path = path?;
        db.execute(
            "UPDATE file_paths SET identity=?1 WHERE identity=?2",
            params![
                unresolved_file_identity(new, &path),
                unresolved_file_identity(old, &path),
            ],
        )?;
    }
    let moved = db.execute(
        "UPDATE file_edits SET source=?1 WHERE source=?2",
        params![new, old],
    )?;
    db.execute(
        "UPDATE file_patch_chunks SET source=?1 WHERE source=?2",
        params![new, old],
    )?;
    // `new` may have edits of its own of the same file.
    db.execute(
        "INSERT INTO file_totals SELECT ?1,path,succeeded,pending,failed,imported,additions,
         deletions,unknown,too_large,?3,resolved FROM file_totals WHERE source=?2
         ON CONFLICT(source,path) DO UPDATE SET succeeded=succeeded+excluded.succeeded,
         pending=pending+excluded.pending,failed=failed+excluded.failed,
         imported=imported+excluded.imported,additions=additions+excluded.additions,
         deletions=deletions+excluded.deletions,unknown=unknown+excluded.unknown,
         too_large=too_large+excluded.too_large,revision=excluded.revision",
        params![new, old, revision],
    )?;
    db.execute("DELETE FROM file_totals WHERE source=?1", [old])?;
    Ok(moved > 0)
}

type FileEditTotals = (String, Vec<u8>, bool, Option<u64>, Option<u64>, bool);

impl Store {
    /// Apply signed deltas instead of regrouping every old patch on each streamed
    /// replacement. Removing an item's old rows exactly reverses its contribution.
    fn resolved_file(&self, source: &str, path: &str) -> Option<String> {
        use std::path::{Component, Path, PathBuf};
        let path = Path::new(path);
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else if source.is_empty() {
            self.file_cwd.as_ref()?.join(path)
        } else {
            return None;
        };
        if !absolute.is_absolute() {
            return None;
        }
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::CurDir => {}
                // ParentDir cannot be collapsed lexically: a preceding
                // symlink changes which parent the kernel actually traverses.
                Component::ParentDir => normalized.push(".."),
                other => normalized.push(other.as_os_str()),
            }
        }
        Some(normalized.to_string_lossy().into_owned())
    }
    #[allow(clippy::too_many_arguments)]
    fn adjust_file_total(
        &mut self,
        source: &str,
        path: &str,
        status: ToolStatus,
        imported: bool,
        counts: Option<(u64, u64)>,
        too_large: bool,
        sign: i64,
    ) -> Result<(), StoreError> {
        let succeeded = i64::from(status == ToolStatus::Succeeded);
        let pending = i64::from(status == ToolStatus::Running);
        let failed = i64::from(succeeded == 0 && pending == 0);
        let before:Option<(i64,i64,Option<String>)>=self.db.query_row("SELECT succeeded,succeeded+pending+failed,resolved FROM file_totals WHERE source=?1 AND path=?2",params![source,path],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let (old_succeeded, old_count, resolved) =
            before.unwrap_or_else(|| (0, 0, self.resolved_file(source, path)));
        let new_succeeded = old_succeeded + sign * succeeded;
        let new_count = old_count + sign;
        if new_succeeded < 0 || new_count < 0 {
            return Err("File contribution count underflow".into());
        }
        if old_count == 0 && new_count > 0 {
            self.file_keys += 1;
        }
        if old_count > 0 && new_count == 0 {
            self.file_keys -= 1;
        }
        if (old_succeeded > 0) != (new_succeeded > 0) {
            // Known paths count once across explicit owner rows. Relative child
            // paths have no known cwd and retain an opaque scope-specific identity.
            let identity = resolved
                .as_ref()
                .map(|p| format!("p:{p}"))
                .unwrap_or_else(|| unresolved_file_identity(source, path));
            let old: i64 = self
                .db
                .query_row(
                    "SELECT applied FROM file_paths WHERE identity=?1",
                    [&identity],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let new = old + if new_succeeded > 0 { 1 } else { -1 };
            if new < 0 {
                return Err("Applied file count underflow".into());
            }
            if old == 0 && new > 0 {
                self.applied_files += 1;
            }
            if old > 0 && new == 0 {
                self.applied_files -= 1;
            }
            if new == 0 {
                self.db
                    .execute("DELETE FROM file_paths WHERE identity=?1", [identity])?;
            } else {
                self.db.execute("INSERT INTO file_paths VALUES(?1,?2) ON CONFLICT(identity) DO UPDATE SET applied=excluded.applied",params![identity,new])?;
            }
        }
        if new_count == 0 {
            self.db.execute(
                "DELETE FROM file_totals WHERE source=?1 AND path=?2",
                params![source, path],
            )?;
        } else {
            let (added, deleted) = counts.unwrap_or_default();
            self.db.execute("INSERT INTO file_totals VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                ON CONFLICT(source,path) DO UPDATE SET succeeded=succeeded+excluded.succeeded,
                pending=pending+excluded.pending,failed=failed+excluded.failed,imported=imported+excluded.imported,
                additions=additions+excluded.additions,deletions=deletions+excluded.deletions,unknown=unknown+excluded.unknown,
                too_large=too_large+excluded.too_large,revision=excluded.revision",
                params![source,path,sign*succeeded,sign*pending,sign*failed,sign*i64::from(imported),sign*succeeded*added as i64,sign*succeeded*deleted as i64,
                    sign*succeeded*i64::from(counts.is_none()),sign*succeeded*i64::from(too_large),self.file_revision.saturating_add(1),resolved])?;
        }
        Ok(())
    }
    fn file_item_totals(&self, source: &str, id: &str) -> Result<Vec<FileEditTotals>, StoreError> {
        let mut statement = self.db.prepare_cached("SELECT path,status,imported,additions,deletions,too_large FROM file_edits WHERE source=?1 AND item_id=?2")?;
        let rows = statement.query_map(params![source, id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(super) fn settle_file_item(
        &mut self,
        source: &str,
        id: &str,
        status: ToolStatus,
        updated: bool,
    ) -> Result<(), StoreError> {
        let rows = self.file_item_totals(source, id)?;
        let kind = (updated && rows.len() == 1)
            .then(|| postcard::to_stdvec(&ChangeKind::Updated))
            .transpose()?;
        let mut changed = false;
        for (path, previous, imported, added, deleted, too_large) in rows {
            let previous = postcard::from_bytes(&previous)?;
            if previous != status {
                let counts = added.zip(deleted);
                self.adjust_file_total(source, &path, previous, imported, counts, too_large, -1)?;
                self.adjust_file_total(source, &path, status, imported, counts, too_large, 1)?;
                changed = true;
            }
            if let Some(kind) = kind.as_deref()
                && self.db.execute(
                    "UPDATE file_edits SET kind=?3
                     WHERE source=?1 AND item_id=?2 AND kind<>?3",
                    params![source, id, kind],
                )? != 0
            {
                self.db.execute(
                    "UPDATE file_totals SET revision=?3 WHERE source=?1 AND path=?2",
                    params![source, path, self.file_revision.saturating_add(1)],
                )?;
                changed = true;
            }
        }
        if changed {
            self.db.execute(
                "UPDATE file_edits SET status=?3 WHERE source=?1 AND item_id=?2",
                params![source, id, postcard::to_stdvec(&status)?],
            )?;
            self.file_revision = self.file_revision.saturating_add(1);
        }
        Ok(())
    }

    /// The child transcript can trim the existing row but keeps its exact
    /// edit in the file index. A replacement needs the path and kind only.
    pub(super) fn child_edit(&self, source: &str, id: &str) -> Result<Option<Item>, StoreError> {
        let row: Option<(String, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT path,kind FROM file_edits
             WHERE source=?1 AND item_id=?2 AND file_index=0 AND NOT EXISTS (
                 SELECT 1 FROM file_edits WHERE source=?1 AND item_id=?2 AND file_index=1
             )",
                params![source, id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((path, kind)) = row else {
            return Ok(None);
        };
        Ok(Some(Item {
            id: id.to_owned(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![FileChange {
                    path,
                    kind: postcard::from_bytes(&kind)?,
                    diff: String::new(),
                    lines: LineOrigin::default(),
                    patch_too_large: false,
                }],
                status: ToolStatus::Running,
            },
        }))
    }

    fn remove_file_item(&mut self, source: &str, id: &str) -> Result<bool, StoreError> {
        let rows = self.file_item_totals(source, id)?;
        for (path, status, imported, added, deleted, too_large) in &rows {
            let status = postcard::from_bytes(status)?;
            self.adjust_file_total(
                source,
                path,
                status,
                *imported,
                added.zip(*deleted),
                *too_large,
                -1,
            )?;
        }
        self.db.execute(
            "DELETE FROM file_edits WHERE source=?1 AND item_id=?2",
            params![source, id],
        )?;
        for (path, _, _, _, _, _) in &rows {
            self.db.execute("DELETE FROM file_totals WHERE source=?1 AND path=?2 AND succeeded+pending+failed=0",params![source,path])?;
        }
        Ok(!rows.is_empty())
    }
    /// Keep the file index and the transcript chunks it refers to in one
    /// savepoint, so that no commit, and no reader on another SQLite
    /// connection, finds one without the other.
    pub(super) fn with_file_index<T>(
        &mut self,
        write: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.gather()?;
        let before = self.file_metadata();
        self.db.execute_batch("SAVEPOINT file_index")?;
        let result = write(self).and_then(|value| {
            if before != self.file_metadata() {
                self.db.execute(
                    "UPDATE file_metadata SET revision=?1,keys=?2,applied=?3,earlier=?4,delegated=?5,incomplete=?6",
                    self.file_metadata(),
                )?;
            }
            self.db.execute_batch("RELEASE file_index")?;
            Ok(value)
        });
        if result.is_err() {
            let _ = self
                .db
                .execute_batch("ROLLBACK TO file_index; RELEASE file_index");
            (
                self.file_revision,
                self.file_keys,
                self.applied_files,
                self.file_history_incomplete,
                self.child_files_seen,
                self.file_index_incomplete,
            ) = before;
        }
        result
    }
    fn file_metadata(&self) -> (u64, usize, usize, bool, bool, bool) {
        (
            self.file_revision,
            self.file_keys,
            self.applied_files,
            self.file_history_incomplete,
            self.child_files_seen,
            self.file_index_incomplete,
        )
    }
    /// `body` and `spans` describe the extracted parent patch. Child patches
    /// have their own chunks because their resident windows can evict.
    pub(super) fn index_file_item(
        &mut self,
        item: &Item,
        source: &str,
        ordinal: i64,
        imported: bool,
        body: &str,
        spans: &[usize],
    ) -> Result<(), StoreError> {
        let mut changed = self.remove_file_item(source, &item.id)?;
        if let ItemContent::Changes { changes, status } = &item.content {
            let identity =
                changes
                    .iter()
                    .fold(source.len().saturating_add(item.id.len()), |bytes, c| {
                        bytes
                            .saturating_add(c.path.len())
                            .saturating_add(kind_bytes(&c.kind))
                            .saturating_add(128)
                    });
            if identity > super::METADATA_LIMIT || item.id.is_empty()
                || changes.iter().any(|c|c.path.is_empty()||c.path.contains('\0')||matches!(&c.kind,crate::chat::ChangeKind::Renamed{from} if from.is_empty()||from.contains('\0'))) {
                self.file_index_incomplete = true;
                if changed {
                    self.file_revision = self.file_revision.saturating_add(1);
                }
                return Ok(());
            }
            let mut start = 0;
            for (index, change) in changes.iter().enumerate() {
                let length = spans.get(index).copied().unwrap_or(change.diff.len());
                let patch = if source.is_empty() {
                    &body[start..start + length]
                } else {
                    &change.diff
                };
                let count = crate::unified_diff::counts(patch);
                self.db.execute(
                    "INSERT INTO file_edits VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                    params![
                        source,
                        item.id,
                        index as i64,
                        ordinal,
                        change.path,
                        postcard::to_stdvec(&change.kind)?,
                        postcard::to_stdvec(status)?,
                        imported,
                        count.map(|v| v.0),
                        count.map(|v| v.1),
                        start as i64,
                        length as i64,
                        change.lines == crate::chat::LineOrigin::File,
                        change.patch_too_large,
                    ],
                )?;
                self.adjust_file_total(
                    source,
                    &change.path,
                    *status,
                    imported,
                    count,
                    change.patch_too_large,
                    1,
                )?;
                if !source.is_empty() {
                    for (part, bytes) in patch.as_bytes().chunks(super::PART_BYTES).enumerate() {
                        self.db.execute(
                            "INSERT INTO file_patch_chunks VALUES(?1,?2,?3,?4,?5)",
                            params![
                                source,
                                item.id,
                                index as i64,
                                (part * super::PART_BYTES) as i64,
                                bytes
                            ],
                        )?;
                    }
                }
                start += length;
                changed = true;
            }
        }
        if changed {
            self.file_revision = self.file_revision.saturating_add(1);
        }
        Ok(())
    }
    fn index_child_item(&mut self, id: &str, item: &Item) -> Result<(), StoreError> {
        self.child_files_seen = true;
        let key = format!("c:{id}");
        let old: Option<i64> = self
            .db
            .query_row(
                "SELECT ordinal FROM file_edits WHERE source=?1 AND item_id=?2 LIMIT 1",
                params![key, item.id],
                |r| r.get(0),
            )
            .optional()?;
        let ordinal = match old {
            Some(value) => value,
            None => {
                self.child_file_ordinal = self.child_file_ordinal.saturating_add(1);
                self.child_file_ordinal
            }
        };
        self.index_file_item(item, &key, ordinal, false, "", &[])?;
        Ok(())
    }

    /// Lets go of the edits of `old` that `new` has as well, as where a
    /// subagent was listed twice and its conversation read for both, and
    /// counts once the files that both have edits of.
    fn keep_one_of_each(&mut self, old: &str, new: &str) -> Result<bool, StoreError> {
        let both = {
            let mut items = self.db.prepare(
                "SELECT DISTINCT item_id FROM file_edits WHERE source=?1
                 AND item_id IN (SELECT item_id FROM file_edits WHERE source=?2)",
            )?;
            items
                .query_map([old, new], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut removed = false;
        for item in both {
            removed |= self.remove_file_item(old, &item)?;
        }
        let shared = {
            let mut paths = self.db.prepare(
                "SELECT o.path,o.resolved,o.succeeded>0 AND n.succeeded>0 FROM file_totals o
                 JOIN file_totals n ON n.source=?2 AND n.path=o.path WHERE o.source=?1",
            )?;
            paths
                .query_map([old, new], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        for (path, resolved, both_applied) in shared {
            removed = true;
            self.file_keys = self.file_keys.saturating_sub(1);
            if !both_applied {
                continue;
            }
            if let Some(resolved) = resolved {
                self.db.execute(
                    "UPDATE file_paths SET applied=applied-1 WHERE identity=?1",
                    [format!("p:{resolved}")],
                )?;
            } else {
                self.db.execute(
                    "DELETE FROM file_paths WHERE identity=?1",
                    [unresolved_file_identity(old, &path)],
                )?;
                self.applied_files = self.applied_files.saturating_sub(1);
            }
        }
        Ok(removed)
    }

    pub(super) fn index_child_event(&mut self, event: &Event) -> Result<(), StoreError> {
        if let Some((id, items)) = event.subagent_items() {
            for item in items {
                self.index_child_item(id, item)?;
            }
        }
        match event {
            Event::SubagentMerged { from, into } => {
                let revision = self.file_revision.saturating_add(1);
                // Patch chunks follow their edits to the new owner one
                // statement later. A commit would end this by itself, but the
                // file index savepoint is part of a longer transaction.
                self.db.execute_batch("PRAGMA defer_foreign_keys=ON")?;
                let (from, into) = (format!("c:{from}"), format!("c:{into}"));
                let changed = self.keep_one_of_each(&from, &into).and_then(|removed| {
                    let moved = give_files_to(&self.db, &from, &into, revision)?;
                    Ok(removed || moved)
                });
                self.db.execute_batch("PRAGMA defer_foreign_keys=OFF")?;
                if changed? {
                    self.file_revision = revision;
                }
            }
            Event::SubagentItemsRemoved { id, ids } => {
                for item in ids {
                    if self.remove_file_item(&format!("c:{id}"), item)? {
                        self.file_revision = self.file_revision.saturating_add(1);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    pub(super) fn files_removed(&mut self, ids: &[String]) -> Result<(), StoreError> {
        for id in ids {
            if self.remove_file_item("", id)? {
                self.file_revision = self.file_revision.saturating_add(1);
            }
        }
        Ok(())
    }
    pub(super) fn files_reset(&mut self) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM file_edits", [])?;
        self.db.execute("DELETE FROM file_totals", [])?;
        self.file_revision = self.file_revision.saturating_add(1);
        self.child_files_seen = false;
        self.file_index_incomplete = false;
        self.file_history_incomplete = false;
        self.db.execute("DELETE FROM file_paths", [])?;
        self.db.execute("UPDATE file_metadata SET valid=1", [])?;
        self.file_keys = 0;
        self.applied_files = 0;
        Ok(())
    }
    pub(crate) fn publish_files(&mut self, state: &mut Snapshot) -> Result<(), String> {
        // A held edit changes the index once it is written.
        self.flush_pending()?;
        if state.file_changes.revision != self.file_revision
            || state.file_changes.coverage.has_unloaded_history != self.file_history_incomplete
            || state.file_changes.coverage.has_incomplete_delegated_history != self.child_files_seen
            || state.file_changes.coverage.has_uncached_changes != self.file_index_incomplete
        {
            let index = FileIndex(&self.db);
            index.require_valid()?;
            state.file_changes = index.files_summary(0, None)?.into();
        }
        Ok(())
    }
    #[cfg(test)]
    fn file_query(
        &self,
        command: &Command,
    ) -> Result<Option<crate::chat::FileChangeReply>, String> {
        FileIndex(&self.db).query(command)
    }
}

pub(super) struct FileIndex<'a>(pub(super) &'a Connection);
impl FileIndex<'_> {
    fn require_valid(&self) -> Result<(), String> {
        let valid: bool = self
            .0
            .query_row("SELECT valid FROM file_metadata", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if !valid {
            return Err("The cached file edit index could not be updated".into());
        }
        Ok(())
    }

    fn files_summary(
        &self,
        request_id: u64,
        after: Option<&FileChangeKey>,
    ) -> Result<FileChangesSummary, String> {
        let (after_source, after_path) = after
            .map(|k| (source_key(&k.source), k.path.clone()))
            .unwrap_or_default();
        let mut statement=self.0.prepare_cached("SELECT source,path,succeeded,pending,failed,imported,additions,deletions,unknown,too_large,
            COALESCE((SELECT kind FROM file_edits e WHERE e.source=t.source AND e.path=t.path AND status=?5 ORDER BY ordinal DESC,file_index DESC LIMIT 1),
            (SELECT kind FROM file_edits e WHERE e.source=t.source AND e.path=t.path ORDER BY ordinal DESC,file_index DESC LIMIT 1)),revision,resolved
            FROM file_totals t WHERE (?1=0 OR (source,path)>(?2,?3)) ORDER BY source,path LIMIT ?4").map_err(|e|e.to_string())?;
        let rows = statement
            .query_map(
                params![
                    after.is_some(),
                    after_source,
                    after_path,
                    FILES as i64 + 1,
                    postcard::to_stdvec(&ToolStatus::Succeeded).map_err(|e| e.to_string())?
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, u64>(2)?,
                        r.get::<_, u64>(3)?,
                        r.get::<_, u64>(4)?,
                        r.get::<_, u64>(5)?,
                        r.get::<_, u64>(6)?,
                        r.get::<_, u64>(7)?,
                        r.get::<_, u64>(8)?,
                        r.get::<_, u64>(9)?,
                        r.get::<_, Vec<u8>>(10)?,
                        r.get::<_, u64>(11)?,
                        r.get::<_, Option<String>>(12)?,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        let mut files = Vec::new();
        let mut bytes = 128;
        let mut has_more = false;
        for row in rows {
            let (
                source_id,
                path,
                succeeded,
                pending,
                failed,
                imported,
                added,
                deleted,
                unknown,
                too_large,
                kind,
                revision,
                resolved_path,
            ) = row.map_err(|e| e.to_string())?;
            let file = FileChangeSummary {
                ownership_unverified: imported > 0 || !source_id.is_empty(),
                resolved_path,
                revision,
                key: FileChangeKey {
                    source: source(source_id),
                    path,
                },
                kind: postcard::from_bytes(&kind).map_err(|e| e.to_string())?,
                succeeded,
                pending,
                failed,
                imported,
                additions: (succeeded > 0 && unknown == 0).then_some(added),
                deletions: (succeeded > 0 && unknown == 0).then_some(deleted),
                patch_too_large: too_large > 0,
            };
            let size = postcard::to_stdvec(&file).map_err(|e| e.to_string())?.len() + 128;
            if files.len() == FILES || bytes + size > PATCH_BYTES {
                has_more = true;
                break;
            }
            bytes += size;
            files.push(file);
        }
        let (revision, total_files, applied_files, earlier, delegated, incomplete) = self
            .0
            .query_row(
                "SELECT revision,keys,applied,earlier,delegated,incomplete FROM file_metadata",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
        Ok(FileChangesSummary {
            request_id,
            revision,
            files,
            total_files,
            applied_files,
            has_more,
            coverage: FileChangesCoverage {
                has_unloaded_history: earlier,
                has_incomplete_delegated_history: delegated,
                has_uncached_changes: incomplete,
                has_imported_history: self
                    .0
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM file_totals WHERE imported>0)",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| e.to_string())?,
            },
        })
    }
    pub(super) fn query(
        &self,
        command: &Command,
    ) -> Result<Option<crate::chat::FileChangeReply>, String> {
        let requested_key = match command {
            Command::LoadFileChanges { after, .. } => after.as_ref(),
            Command::LoadFileChangePatches { key, .. } => Some(key),
            _ => return Ok(None),
        };
        self.require_valid()?;
        if requested_key.is_some_and(|key| {
            source_key(&key.source).len().saturating_add(key.path.len()) > super::METADATA_LIMIT
        }) {
            return Err("File identity exceeds the cached edit metadata limit".into());
        }
        let reply = match command {
            Command::LoadFileChanges { request_id, after } => crate::chat::FileChangeReply::Files(
                self.files_summary(*request_id, after.as_ref())?,
            ),
            Command::LoadFileChangePatches {
                request_id,
                key,
                cursor,
                revision,
            } => {
                let mut page = FileChangePage {
                    request_id: *request_id,
                    key: key.clone(),
                    revision: self
                        .0
                        .query_row(
                            "SELECT revision FROM file_totals WHERE source=?1 AND path=?2",
                            params![source_key(&key.source), key.path],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| e.to_string())?
                        .unwrap_or(0),
                    patches: Vec::new(),
                    next: None,
                    error: None,
                };
                if cursor.is_some() && *revision != page.revision {
                    page.error = Some(
                        "Reported edits changed; select the file again to read its current patches"
                            .into(),
                    );
                } else if let Err(error) = self.read_file_patches(&mut page, cursor.as_ref()) {
                    page.error = Some(error);
                }
                crate::chat::FileChangeReply::Patches(page)
            }
            _ => unreachable!(),
        };
        Ok(Some(reply))
    }
    fn read_file_patches(
        &self,
        page: &mut FileChangePage,
        cursor: Option<&FilePatchCursor>,
    ) -> Result<(), String> {
        let key = source_key(&page.key.source);
        let ordinal = cursor.map_or(i64::MIN, |c| c.ordinal);
        let index = cursor.map_or(0, |c| c.file_index);
        if let Some(cursor) = cursor {
            if cursor.file_index > i64::MAX as usize {
                return Err("Invalid patch continuation index".into());
            }
            let exists:bool=self.0.query_row("SELECT EXISTS(SELECT 1 FROM file_edits WHERE source=?1 AND path=?2 AND ordinal=?3 AND file_index=?4 AND len>=?5)",params![key,page.key.path,cursor.ordinal,cursor.file_index as i64,i64::try_from(cursor.offset).map_err(|_|"Invalid patch continuation offset")?],|r|r.get(0)).map_err(|e|e.to_string())?;
            if !exists {
                return Err("Patch continuation does not name a cached edit".into());
            }
        }

        let mut statement=self.0.prepare_cached("SELECT item_id,file_index,ordinal,kind,status,imported,start,len,placed,too_large FROM file_edits WHERE source=?1 AND path=?2 AND (ordinal,file_index)>=(?3,?4) ORDER BY ordinal,file_index LIMIT ?5").map_err(|e|e.to_string())?;
        let records = statement
            .query_map(
                params![
                    key,
                    page.key.path,
                    ordinal,
                    index as i64,
                    PATCHES as i64 + 1
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, usize>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                        r.get::<_, Vec<u8>>(4)?,
                        r.get::<_, bool>(5)?,
                        r.get::<_, usize>(6)?,
                        r.get::<_, usize>(7)?,
                        r.get::<_, bool>(8)?,
                        r.get::<_, bool>(9)?,
                    ))
                },
            )
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let mut remaining = PATCH_BYTES.saturating_sub(key.len() + page.key.path.len() + 256);
        for (id, index, ordinal, kind, status, imported, start, length, placed, patch_too_large) in
            records
        {
            let offset = cursor
                .filter(|c| c.ordinal == ordinal && c.file_index == index)
                .map_or(0, |c| c.offset);
            if offset > length {
                return Err("Invalid patch continuation offset".into());
            }
            let metadata_bytes = id.len() + kind.len() + status.len() + 128;
            if remaining <= metadata_bytes || page.patches.len() == PATCHES {
                page.next = Some(FilePatchCursor {
                    ordinal,
                    file_index: index,
                    offset,
                });
                break;
            }
            remaining -= metadata_bytes;
            let end = offset.saturating_add(remaining).min(length);
            let mut bytes = if key.is_empty() {
                super::read_field(self.0, &id, 0, start + offset, start + end)?
            } else {
                let mut statement=self.0.prepare_cached("SELECT substr(data,MAX(?4-position,0)+1,MIN(position+length(data),?5)-MAX(position,?4)) FROM file_patch_chunks WHERE source=?1 AND item_id=?2 AND file_index=?3 AND position>=COALESCE((SELECT MAX(position) FROM file_patch_chunks WHERE source=?1 AND item_id=?2 AND file_index=?3 AND position<=?4),?4) AND position<?5 AND position+length(data)>?4 ORDER BY position").map_err(|e|e.to_string())?;
                let rows = statement
                    .query_map(
                        params![key, id, index as i64, offset as i64, end as i64],
                        |r| r.get::<_, Vec<u8>>(0),
                    )
                    .map_err(|e| e.to_string())?;
                let mut bytes = Vec::with_capacity(end - offset);
                for row in rows {
                    bytes.extend(row.map_err(|e| e.to_string())?);
                }
                bytes
            };
            // A byte limit can land inside UTF-8; keep the cursor at the last
            // complete character. Never replace bytes and lose offset fidelity.
            let valid = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                Err(_) => return Err("Invalid UTF-8 patch cursor".into()),
            };
            bytes.truncate(valid);
            if valid == 0 && end > offset {
                if page.patches.is_empty() {
                    return Err("Invalid patch continuation boundary".into());
                }
                page.next = Some(FilePatchCursor {
                    ordinal,
                    file_index: index,
                    offset,
                });
                break;
            }
            remaining -= valid;
            page.patches.push(FileChangePatch {
                ownership_unverified: imported || !key.is_empty(),
                item_id: id,
                kind: postcard::from_bytes(&kind).map_err(|e| e.to_string())?,
                status: postcard::from_bytes(&status).map_err(|e| e.to_string())?,
                imported,
                offset,
                total_bytes: length,
                diff: String::from_utf8(bytes).map_err(|e| e.to_string())?,
                lines: if placed {
                    crate::chat::LineOrigin::File
                } else {
                    crate::chat::LineOrigin::Excerpt
                },
                patch_too_large,
            });
            if offset + valid < length {
                page.next = Some(FilePatchCursor {
                    ordinal,
                    file_index: index,
                    offset: offset + valid,
                });
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChangeKind, FileChange, Role};
    fn item(id: &str, path: &str, diff: &str, status: ToolStatus, kind: ChangeKind) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![FileChange {
                    lines: crate::chat::LineOrigin::File,
                    path: path.into(),
                    diff: diff.into(),
                    kind,
                    patch_too_large: false,
                }],
                status,
            },
        }
    }
    fn key(path: &str) -> FileChangeKey {
        FileChangeKey {
            source: FileChangeSource::Conversation,
            path: path.into(),
        }
    }
    fn summary(store: &mut Store) -> FileChangesSummary {
        let mut state = Snapshot::default();
        store.publish_files(&mut state).unwrap();
        state.file_changes.as_ref().clone()
    }
    #[test]
    fn a_running_edit_left_without_files_leaves_the_next_published_list() {
        let mut store = Store::new().unwrap();
        let mut state = Snapshot::default();
        let mut edit = item(
            "edit",
            "a.rs",
            "@@ -0,0 +1 @@\n+new\n",
            ToolStatus::Running,
            ChangeKind::Updated,
        );
        store.apply(Event::Item(edit.clone())).unwrap();
        store.publish_files(&mut state).unwrap();
        assert_eq!(state.file_changes.files.len(), 1);
        // Codex can take back a patch it proposed, by updating it to none.
        let ItemContent::Changes { changes, .. } = &mut edit.content else {
            unreachable!()
        };
        changes.clear();
        store.apply(Event::Item(edit)).unwrap();
        store.publish_files(&mut state).unwrap();
        assert!(state.file_changes.files.is_empty());
    }
    fn retained_summary(reader: &super::super::CacheReader) -> FileChangesSummary {
        let reply = reader
            .file_query(&Command::LoadFileChanges {
                request_id: 1,
                after: None,
            })
            .unwrap()
            .unwrap();
        let crate::chat::FileChangeReply::Files(summary) = reply else {
            panic!("expected files");
        };
        summary
    }
    fn history_edits() -> Vec<Item> {
        ["a.rs", "b.rs"]
            .into_iter()
            .map(|path| item(path, path, DIFF, ToolStatus::Succeeded, ChangeKind::Updated))
            .collect()
    }
    fn page(
        store: &mut Store,
        key: FileChangeKey,
        cursor: Option<FilePatchCursor>,
        revision: u64,
    ) -> FileChangePage {
        let reply = store
            .file_query(&Command::LoadFileChangePatches {
                request_id: 9,
                key,
                cursor,
                revision,
            })
            .unwrap();
        match reply.unwrap() {
            crate::chat::FileChangeReply::Patches(page) => page,
            _ => panic!("expected patches"),
        }
    }
    const DIFF: &str = "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1,2 @@\n-old\n+new\n+another\n";
    #[test]
    fn a_reader_sees_a_page_of_history_whole_unless_it_is_long() {
        use std::sync::{Arc, Mutex};
        let edit =
            |id: &str, diff: &str| item(id, id, diff, ToolStatus::Succeeded, ChangeKind::Updated);
        let long = format!(
            "--- a/a.rs\n+++ b/a.rs\n@@ -0,0 +1 @@\n+{}\n",
            "x".repeat(4 * super::super::WAL_LIMIT as usize)
        );
        // What a reader sees when the page's second and last edit is written:
        // the number of files, and whether more are said to be missing.
        for (first, seen) in [(DIFF, (1, false)), (long.as_str(), (2, true))] {
            for latest in [false, true] {
                let mut store = Store::new().unwrap();
                store.apply(Event::Item(edit("existing.rs", DIFF))).unwrap();
                let reader = store.reader().unwrap();
                let during = Arc::new(Mutex::new(Vec::new()));
                store.after_history_item = Some(Box::new({
                    let (reader, during) = (reader.clone(), during.clone());
                    move || {
                        let files = retained_summary(&reader);
                        let missing = files.coverage.has_unloaded_history;
                        during.lock().unwrap().push((files.total_files, missing));
                    }
                }));
                let items = vec![edit("a.rs", first), edit("b.rs", DIFF)];
                let (has_earlier, unfetched) = (false, None);
                let page = if latest {
                    Event::LatestHistory {
                        items,
                        has_earlier,
                        unfetched,
                    }
                } else {
                    Event::History {
                        items,
                        has_earlier,
                        unfetched,
                    }
                };
                store.apply(page).unwrap();
                assert_eq!(*during.lock().unwrap(), [(1, false), seen]);

                let after = retained_summary(&reader);
                assert_eq!(after.total_files, 3);
                assert!(!after.coverage.has_unloaded_history);
            }
        }
    }

    #[test]
    fn failed_history_merge_keeps_coverage_partial_until_retried() {
        let mut store = Store::new().unwrap();
        let reader = store.reader().unwrap();
        let page = || Event::LatestHistory {
            items: history_edits(),
            has_earlier: false,
            unfetched: None,
        };
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER reject_second_item BEFORE INSERT ON items
                 WHEN NEW.id='b.rs' BEGIN SELECT RAISE(ABORT,'injected item failure'); END;",
            )
            .unwrap();
        let error = store.apply(page()).unwrap_err();
        assert!(error.contains("injected item failure"), "{error}");
        let partial = retained_summary(&reader);
        assert_eq!(partial.total_files, 1);
        assert!(partial.coverage.has_unloaded_history);
        assert!(summary(&mut store).coverage.has_unloaded_history);
        assert!(!store.window().unwrap().has_earlier);

        store
            .db
            .execute_batch("DROP TRIGGER reject_second_item")
            .unwrap();
        store.apply(page()).unwrap();
        let complete = retained_summary(&reader);
        assert_eq!(complete.total_files, 2);
        assert!(!complete.coverage.has_unloaded_history);
    }

    #[test]
    fn reader_keeps_file_revision_and_patch_bytes_in_one_committed_view() {
        let mut store = Store::new().unwrap();
        let reader = store.reader().unwrap();
        let edit = |diff: &str| {
            item(
                "edit",
                "a.rs",
                diff,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )
        };
        let summary_query = Command::LoadFileChanges {
            request_id: 1,
            after: None,
        };
        let read_summary = || {
            let crate::chat::FileChangeReply::Files(summary) =
                reader.file_query(&summary_query).unwrap().unwrap()
            else {
                panic!("expected files");
            };
            summary
        };
        let read_patch = |revision| {
            let crate::chat::FileChangeReply::Patches(page) = reader
                .file_query(&Command::LoadFileChangePatches {
                    request_id: 2,
                    key: key("a.rs"),
                    cursor: None,
                    revision,
                })
                .unwrap()
                .unwrap()
            else {
                panic!("expected patches");
            };
            page
        };
        store.apply(Event::Item(edit(DIFF))).unwrap();
        store.commit().unwrap();
        let old = read_summary();
        let replacement = "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+replacement λ\n";

        store.apply(Event::Item(edit(replacement))).unwrap();
        assert_eq!(read_summary(), old);
        let old_patch = read_patch(old.files[0].revision);
        assert_eq!(old_patch.revision, old.files[0].revision);
        assert_eq!(old_patch.patches[0].diff, DIFF);

        store.commit().unwrap();
        let new = read_summary();
        assert!(new.revision > old.revision);
        assert_eq!(new.total_files, 1);
        let new_patch = read_patch(new.files[0].revision);
        assert_eq!(new_patch.revision, new.files[0].revision);
        assert_eq!(new_patch.patches[0].diff, replacement);
        store
            .db
            .execute_batch(
                "CREATE TRIGGER reject_file_index BEFORE INSERT ON file_edits
             BEGIN SELECT RAISE(ABORT,'injected edit failure'); END;",
            )
            .unwrap();
        let error = store.apply(Event::Item(edit(DIFF))).unwrap_err();
        assert!(error.contains("injected edit failure"), "{error}");
        store.commit().unwrap();
        assert_eq!(
            reader.file_query(&summary_query).unwrap_err(),
            "The cached file edit index could not be updated"
        );
    }

    #[test]
    fn stopping_delegated_edits_preserves_settled_contributions_and_is_idempotent() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::Item(item(
                "running",
                "a.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        store
            .apply(Event::History {
                items: vec![item(
                    "imported",
                    "b.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                )],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        for (id, status) in [
            ("running", ToolStatus::Running),
            ("waiting", ToolStatus::Waiting),
            ("done", ToolStatus::Succeeded),
            ("failed", ToolStatus::Failed),
        ] {
            store
                .apply(Event::SubagentItem {
                    id: "child".into(),
                    item: item(id, "a.rs", DIFF, status, ChangeKind::Updated),
                })
                .unwrap();
        }
        let before = summary(&mut store);
        let file = before.files.last().unwrap();
        assert_eq!((file.pending, file.failed, file.succeeded), (1, 2, 1));
        assert!(
            store
                .window()
                .unwrap()
                .items
                .iter()
                .all(|item| { item.content.status() == Some(ToolStatus::Succeeded) })
        );
        store.stop_running_steps().unwrap();
        let after = summary(&mut store);
        assert_eq!(&after.files[..2], &before.files[..2]);
        let stopped = after.files.last().unwrap();
        assert_eq!(
            (stopped.pending, stopped.failed, stopped.succeeded),
            (0, 3, 1)
        );
        let mut expected = file.clone();
        expected.pending = 0;
        expected.failed = 3;
        expected.revision = stopped.revision;
        assert_eq!(stopped, &expected);
        assert_eq!(after.applied_files, before.applied_files);
        assert_eq!(after.total_files, before.total_files);
        assert!(after.revision > before.revision);
        assert!(stopped.revision > file.revision);
        let patches = page(&mut store, file.key.clone(), None, file.revision);
        assert!(patches.error.is_none());
        assert_eq!(patches.patches.len(), 4);
        let statuses: Vec<_> = patches
            .patches
            .iter()
            .map(|patch| {
                assert_eq!(patch.diff, DIFF);
                patch.status
            })
            .collect();
        assert_eq!(
            statuses,
            [
                ToolStatus::Stopped,
                ToolStatus::Stopped,
                ToolStatus::Succeeded,
                ToolStatus::Failed
            ]
        );
        let stale = page(
            &mut store,
            file.key.clone(),
            Some(FilePatchCursor {
                ordinal: 1,
                file_index: 0,
                offset: 0,
            }),
            file.revision,
        );
        assert!(
            stale
                .error
                .as_deref()
                .unwrap()
                .contains("Reported edits changed")
        );
        store.dirty = false;
        store.stop_running_steps().unwrap();
        assert!(!store.dirty);
        assert_eq!(summary(&mut store), after);
    }

    #[test]
    fn stopping_edits_rolls_back_transcript_totals_and_revision_on_failure() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::Item(item(
                "running",
                "a.rs",
                DIFF,
                ToolStatus::Running,
                ChangeKind::Updated,
            )))
            .unwrap();
        let before = summary(&mut store);
        let transcript = store.window().unwrap().items;
        store
            .db
            .execute_batch(
                "CREATE TRIGGER reject_stop BEFORE UPDATE OF status ON file_edits
                 BEGIN SELECT RAISE(ABORT,'injected stopped file failure'); END;",
            )
            .unwrap();
        let error = store.stop_running_steps().unwrap_err();
        assert!(error.contains("injected stopped file failure"), "{error}");
        assert_eq!(summary(&mut store), before);
        assert_eq!(store.window().unwrap().items, transcript);
        let patches = page(
            &mut store,
            before.files[0].key.clone(),
            None,
            before.revision,
        );
        assert_eq!(patches.patches[0].status, ToolStatus::Running);
        assert_eq!(patches.patches[0].diff, DIFF);
        store.db.execute_batch("DROP TRIGGER reject_stop").unwrap();
        store.stop_running_steps().unwrap();
        assert_eq!(summary(&mut store).files[0].pending, 0);
    }

    #[test]
    fn file_changes_replace_remove_and_replay_stable_contributions() {
        let mut store = Store::new().unwrap();
        let edit = item(
            "edit",
            "a.rs",
            DIFF,
            ToolStatus::Running,
            ChangeKind::Updated,
        );
        store.apply(Event::Item(edit.clone())).unwrap();
        let first = summary(&mut store);
        assert_eq!(first.applied_files, 0);
        assert_eq!(first.files[0].pending, 1);
        let succeeded = item(
            "edit",
            "a.rs",
            DIFF,
            ToolStatus::Succeeded,
            ChangeKind::Added,
        );
        store.apply(Event::Item(succeeded.clone())).unwrap();
        store
            .apply(Event::History {
                items: vec![edit, succeeded],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!(result.applied_files, 1);
        assert_eq!(result.files[0].succeeded, 1);
        assert_eq!(
            (result.files[0].additions, result.files[0].deletions),
            (Some(2), Some(1))
        );
        assert_eq!(result.files[0].imported, 0);
        for (id, status) in [
            ("pending", ToolStatus::Running),
            ("failed", ToolStatus::Failed),
        ] {
            store
                .apply(Event::Item(item(
                    id,
                    "a.rs",
                    DIFF,
                    status,
                    ChangeKind::Deleted,
                )))
                .unwrap();
        }
        let row = summary(&mut store).files.remove(0);
        assert_eq!(row.kind, ChangeKind::Added);
        assert_eq!((row.succeeded, row.pending, row.failed), (1, 1, 1));
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["edit".into()],
            })
            .unwrap();
        assert_eq!(summary(&mut store).applied_files, 0);
        store
            .apply(Event::Reset {
                reason: "reset".into(),
            })
            .unwrap();
        assert_eq!(summary(&mut store).total_files, 0);
    }
    /// Its conversation can have been read for both of its listings.
    #[test]
    fn a_subagent_listed_twice_keeps_one_of_each_edit() {
        let mut store = Store::new().unwrap();
        let mut edit = |child: &str, id: &str, path: &str| {
            store
                .apply(Event::SubagentItem {
                    id: child.into(),
                    item: item(id, path, DIFF, ToolStatus::Succeeded, ChangeKind::Updated),
                })
                .unwrap();
        };
        for path in ["a.rs", "/work/b.rs"] {
            edit("child", &format!("both {path}"), path);
            edit("tool:invocation", &format!("both {path}"), path);
            edit("child", &format!("one {path}"), path);
        }
        edit("child", "alone", "c.rs");
        store
            .apply(Event::SubagentMerged {
                from: "child".into(),
                into: "tool:invocation".into(),
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!((result.total_files, result.applied_files), (3, 3));
        let files = result.files.iter();
        let mut edits: Vec<_> = files
            .map(|file| (file.key.path.as_str(), file.succeeded))
            .collect();
        edits.sort_unstable();
        assert_eq!(edits, [("/work/b.rs", 2), ("a.rs", 2), ("c.rs", 1)]);
        // Taking them back leaves nothing counted.
        let ids = [
            "both a.rs",
            "one a.rs",
            "both /work/b.rs",
            "one /work/b.rs",
            "alone",
        ];
        store
            .apply(Event::SubagentItemsRemoved {
                id: "tool:invocation".into(),
                ids: ids.map(str::to_owned).to_vec(),
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!((result.total_files, result.applied_files), (0, 0));
    }

    #[test]
    fn merging_a_child_whose_edits_are_all_duplicates_republishes_file_changes() {
        let mut store = Store::new().unwrap();
        let mut state = Snapshot::default();
        for owner in ["child", "tool:invocation"] {
            store
                .apply(Event::SubagentItem {
                    id: owner.into(),
                    item: item(
                        "duplicate",
                        "a.rs",
                        DIFF,
                        ToolStatus::Succeeded,
                        ChangeKind::Updated,
                    ),
                })
                .unwrap();
        }
        store.publish_files(&mut state).unwrap();
        let before_revision = state.file_changes.revision;
        assert_eq!(state.file_changes.total_files, 2);
        assert_eq!(state.file_changes.applied_files, 2);
        assert_eq!(state.file_changes.files.len(), 2);

        store
            .apply(Event::SubagentMerged {
                from: "child".into(),
                into: "tool:invocation".into(),
            })
            .unwrap();
        store.publish_files(&mut state).unwrap();
        assert!(state.file_changes.revision > before_revision);
        assert_eq!(state.file_changes.total_files, 1);
        assert_eq!(state.file_changes.applied_files, 1);
        assert_eq!(state.file_changes.files.len(), 1);
        assert_eq!(
            state.file_changes.files[0].key,
            FileChangeKey {
                source: FileChangeSource::Subagent {
                    id: "tool:invocation".into()
                },
                path: "a.rs".into(),
            }
        );
        assert_eq!(state.file_changes.files[0].succeeded, 1);
    }

    #[test]
    fn identifying_a_subagent_moves_its_file_patches_to_its_role() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::SubagentItem {
                id: "child".into(),
                item: item(
                    "edit",
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                ),
            })
            .unwrap();
        let previous_revision = summary(&mut store).revision;
        store
            .apply(Event::SubagentMerged {
                from: "child".into(),
                into: "tool:invocation".into(),
            })
            .unwrap();
        let deferred: bool = store
            .db
            .pragma_query_value(None, "defer_foreign_keys", |row| row.get(0))
            .unwrap();
        assert!(!deferred, "later changes are held to their references");
        let result = summary(&mut store);
        assert!(result.revision > previous_revision);
        assert_eq!(result.total_files, 1);
        assert_eq!(result.applied_files, 1);
        let file = &result.files[0];
        assert_eq!(
            file.key.source,
            FileChangeSource::Subagent {
                id: "tool:invocation".into()
            }
        );
        assert_eq!(
            page(&mut store, file.key.clone(), None, 0).patches[0].diff,
            DIFF
        );
        // A late revision replaces the same contribution under its new
        // owner and must find the successful file's count there.
        store
            .apply(Event::SubagentItem {
                id: "tool:invocation".into(),
                item: item(
                    "edit",
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                ),
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!(result.applied_files, 1);
        assert_eq!(result.total_files, 1);
        assert_eq!(result.files[0].succeeded, 1);
    }

    /// Where a patch's line numbers count from is kept with it, for the
    /// conversation and for a subagent whose patch is stored apart.
    #[test]
    fn file_changes_keep_what_each_patch_numbers_from() {
        let mut store = Store::new().unwrap();
        let mut excerpt = item(
            "pending",
            "a.rs",
            DIFF,
            ToolStatus::Running,
            ChangeKind::Updated,
        );
        let ItemContent::Changes { changes, .. } = &mut excerpt.content else {
            unreachable!()
        };
        changes[0].lines = crate::chat::LineOrigin::Excerpt;
        store.apply(Event::Item(excerpt.clone())).unwrap();
        store
            .apply(Event::Item(item(
                "applied",
                "a.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        store
            .apply(Event::SubagentItem {
                id: "delegate".into(),
                item: excerpt,
            })
            .unwrap();
        let origins = |page: FileChangePage| {
            page.patches
                .into_iter()
                .map(|patch| (patch.item_id, patch.lines))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            origins(page(&mut store, key("a.rs"), None, 0)),
            [
                ("pending".into(), crate::chat::LineOrigin::Excerpt),
                ("applied".into(), crate::chat::LineOrigin::File),
            ]
        );
        let delegated = FileChangeKey {
            source: FileChangeSource::Subagent {
                id: "delegate".into(),
            },
            path: "a.rs".into(),
        };
        assert_eq!(
            origins(page(&mut store, delegated, None, 0)),
            [("pending".into(), crate::chat::LineOrigin::Excerpt)]
        );
    }
    #[test]
    fn file_changes_survive_transcript_eviction_and_preserve_history_and_delegate_scope() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::History {
                items: vec![item(
                    "same",
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                )],
                has_earlier: true,
                unfetched: None,
            })
            .unwrap();
        store
            .apply(Event::SubagentItem {
                id: "delegate".into(),
                item: item(
                    "same",
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Added,
                ),
            })
            .unwrap();
        for n in 0..150 {
            store
                .apply(Event::Item(Item {
                    id: format!("text{n}"),
                    role: Role::Assistant,
                    content: ItemContent::Text {
                        text: "text".into(),
                        thinking: false,
                        phase: crate::chat::Phase::Final,
                    },
                    started_at: None,
                    at: None,
                }))
                .unwrap();
        }
        let window = store.window().unwrap();
        assert!(window.items.iter().all(|i| i.id != "same"));
        let cached_summary = summary(&mut store);
        assert_eq!(cached_summary.total_files, 2);
        assert_eq!(cached_summary.applied_files, 2);
        assert!(
            cached_summary.coverage.has_unloaded_history
                && cached_summary.coverage.has_imported_history
                && cached_summary.coverage.has_incomplete_delegated_history
        );
        assert!(cached_summary.files.iter().all(|f| f.ownership_unverified));
        let child = FileChangeKey {
            source: FileChangeSource::Subagent {
                id: "delegate".into(),
            },
            path: "a.rs".into(),
        };
        let patch = page(&mut store, child, None, 0);
        assert_eq!(patch.patches[0].diff, DIFF);
        assert!(patch.patches[0].ownership_unverified);
        store
            .apply(Event::SubagentItemsRemoved {
                id: "delegate".into(),
                ids: vec!["same".into()],
            })
            .unwrap();
        assert_eq!(summary(&mut store).total_files, 1);
    }
    #[test]
    fn file_changes_continuations_ignore_unrelated_edits_but_reject_replacement() {
        let mut store = Store::new().unwrap();
        let diff = "λ".repeat(PATCH_BYTES);
        store
            .apply(Event::Item(item(
                "edit",
                "a.rs",
                &diff,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        let first = page(&mut store, key("a.rs"), None, 0);
        assert!(first.error.is_none());
        let next = first.next.clone().unwrap();
        assert!(postcard::to_stdvec(&first).unwrap().len() <= PATCH_BYTES);
        store
            .apply(Event::Item(item(
                "other",
                "b.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        let second = page(&mut store, key("a.rs"), Some(next.clone()), first.revision);
        assert!(second.error.is_none());
        assert_eq!(second.patches[0].offset, next.offset);
        store
            .apply(Event::Item(item(
                "edit",
                "a.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        let stale = page(&mut store, key("a.rs"), Some(next), first.revision);
        assert!(stale.error.is_some());
        assert!(stale.patches.is_empty());
        assert!(
            page(&mut store, key("a.rs"), None, first.revision)
                .error
                .is_none()
        );
    }
    #[test]
    fn file_changes_utf8_page_boundary_preserves_prior_records_and_progresses() {
        for child in [false, true] {
            let mut store = Store::new().unwrap();
            let selected = FileChangeKey {
                source: if child {
                    FileChangeSource::Subagent {
                        id: "delegate".into(),
                    }
                } else {
                    FileChangeSource::Conversation
                },
                path: "a.rs".into(),
            };
            let budget =
                PATCH_BYTES - source_key(&selected.source).len() - selected.path.len() - 256;
            let metadata = "first".len()
                + postcard::to_stdvec(&ChangeKind::Updated).unwrap().len()
                + postcard::to_stdvec(&ToolStatus::Succeeded).unwrap().len()
                + 128;
            let metadata2 = "second".len()
                + postcard::to_stdvec(&ChangeKind::Updated).unwrap().len()
                + postcard::to_stdvec(&ToolStatus::Succeeded).unwrap().len()
                + 128;
            let first = "a".repeat(budget - metadata - metadata2 - 1);
            for (id, diff) in [("first", first.as_str()), ("second", "🙂last")] {
                let edit = item(id, "a.rs", diff, ToolStatus::Succeeded, ChangeKind::Updated);
                store
                    .apply(if child {
                        Event::SubagentItem {
                            id: "delegate".into(),
                            item: edit,
                        }
                    } else {
                        Event::Item(edit)
                    })
                    .unwrap();
            }
            let one = page(&mut store, selected.clone(), None, 0);
            assert!(one.error.is_none());
            assert_eq!(one.patches.len(), 1);
            let next = one.next.clone().unwrap();
            assert_eq!(next.offset, 0);
            let two = page(&mut store, selected, Some(next), one.revision);
            assert!(two.error.is_none());
            assert_eq!(two.patches[0].diff, "🙂last");
            assert!(two.next.is_none());
        }
    }
    #[test]
    fn file_changes_rebalance_remaps_edit_order_and_invalidates_byte_cursors() {
        let mut store = Store::new().unwrap();
        for id in ["one", "two"] {
            store
                .apply(Event::Item(item(
                    id,
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                )))
                .unwrap();
        }
        let prior = page(&mut store, key("a.rs"), None, 0);
        store
            .db
            .execute(
                "UPDATE items SET ordinal=CASE id WHEN 'one' THEN 1 ELSE 2 END",
                [],
            )
            .unwrap();
        store
            .db
            .execute(
                "UPDATE file_edits SET ordinal=CASE item_id WHEN 'one' THEN 1 ELSE 2 END",
                [],
            )
            .unwrap();
        store.rebalance().unwrap();
        store
            .apply(Event::History {
                items: vec![
                    item(
                        "one",
                        "a.rs",
                        DIFF,
                        ToolStatus::Succeeded,
                        ChangeKind::Updated,
                    ),
                    item(
                        "middle",
                        "a.rs",
                        DIFF,
                        ToolStatus::Succeeded,
                        ChangeKind::Updated,
                    ),
                    item(
                        "two",
                        "a.rs",
                        DIFF,
                        ToolStatus::Succeeded,
                        ChangeKind::Updated,
                    ),
                ],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let current = page(&mut store, key("a.rs"), None, 0);
        assert_ne!(prior.revision, current.revision);
        assert_eq!(
            current
                .patches
                .iter()
                .map(|p| p.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "middle", "two"]
        );
        let stale = page(
            &mut store,
            key("a.rs"),
            Some(FilePatchCursor {
                ordinal: 1,
                file_index: 0,
                offset: 0,
            }),
            prior.revision,
        );
        assert!(stale.error.is_some());
    }
    #[test]
    fn file_changes_lists_budget_metadata_and_refuse_colliding_truncated_keys() {
        let mut store = Store::new().unwrap();
        for n in 0..10 {
            store
                .apply(Event::Item(item(
                    &format!("item{n}"),
                    &format!("{n}{}", "p".repeat(30000)),
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                )))
                .unwrap();
        }
        let first = summary(&mut store);
        assert_eq!(first.total_files, 10);
        assert!(first.has_more);
        assert!(first.files.len() < 10);
        assert!(postcard::to_stdvec(&first).unwrap().len() <= PATCH_BYTES);
        let second = store
            .file_query(&Command::LoadFileChanges {
                request_id: 2,
                after: Some(first.files.last().unwrap().key.clone()),
            })
            .unwrap();
        let second = match second.unwrap() {
            crate::chat::FileChangeReply::Files(page) => page,
            _ => panic!("expected files"),
        };
        assert_eq!(second.total_files, 10);
        assert_ne!(first.files[0].key, second.files[0].key);
        store
            .apply(Event::Item(item(
                "oversized",
                &"p".repeat(super::super::METADATA_LIMIT + 1),
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        let result = summary(&mut store);
        assert!(result.coverage.has_uncached_changes);
        assert_eq!(result.total_files, 10);
    }
    #[test]
    fn file_changes_count_resolved_paths_once_without_losing_owner_rows() {
        let mut store = Store::new().unwrap();
        store.file_cwd = Some("/project".into());
        store
            .apply(Event::Item(item(
                "main",
                "src/a.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        store
            .apply(Event::SubagentItem {
                id: "delegate".into(),
                item: item(
                    "child",
                    "/project/src/a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                ),
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!(result.total_files, 2);
        assert_eq!(result.applied_files, 1);
        assert!(
            result
                .files
                .iter()
                .all(|f| f.resolved_path.as_deref() == Some("/project/src/a.rs"))
        );
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["main".into()],
            })
            .unwrap();
        assert_eq!(summary(&mut store).applied_files, 1);
        store
            .apply(Event::SubagentItem {
                id: "unknown".into(),
                item: item(
                    "relative",
                    "src/a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                ),
            })
            .unwrap();
        let result = summary(&mut store);
        assert_eq!(result.applied_files, 2);
        assert!(result.files.iter().any(|f| f.resolved_path.is_none()));
        store
            .apply(Event::SubagentItemsRemoved {
                id: "delegate".into(),
                ids: vec!["child".into()],
            })
            .unwrap();
        assert_eq!(summary(&mut store).applied_files, 1);
        store
            .apply(Event::SubagentItemsRemoved {
                id: "unknown".into(),
                ids: vec!["relative".into()],
            })
            .unwrap();
        assert_eq!(summary(&mut store).applied_files, 0);
    }

    #[test]
    fn file_changes_complete_coverage_is_independent_of_cached_transcript_window() {
        let mut store = Store::new().unwrap();
        store
            .apply(Event::History {
                items: vec![item(
                    "edit",
                    "a.rs",
                    DIFF,
                    ToolStatus::Succeeded,
                    ChangeKind::Updated,
                )],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        for n in 0..500 {
            store
                .apply(Event::Item(Item {
                    id: format!("text-{n}"),
                    role: Role::Assistant,
                    started_at: None,
                    at: None,
                    content: ItemContent::Text {
                        text: "text".into(),
                        thinking: false,
                        phase: crate::chat::Phase::Final,
                    },
                }))
                .unwrap();
        }
        assert!(store.window().unwrap().has_earlier);
        assert!(!summary(&mut store).coverage.has_unloaded_history);
        assert_eq!(store.earlier().unwrap(), super::super::PageResult::Cached);
        assert!(store.window().unwrap().has_earlier);
        let indexed = summary(&mut store);
        assert!(!indexed.coverage.has_unloaded_history);
        assert_eq!(indexed.applied_files, 1);
    }

    #[test]
    fn file_changes_open_path_preserves_parent_traversal_after_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let other = directory.path().join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(other.join("subdir")).unwrap();
        std::os::unix::fs::symlink(other.join("subdir"), project.join("link")).unwrap();
        std::fs::write(other.join("x.rs"), "actual provider target").unwrap();
        std::fs::write(project.join("x.rs"), "wrong lexical target").unwrap();
        let mut store = Store::new().unwrap();
        store.file_cwd = Some(project.clone());
        store
            .apply(Event::Item(item(
                "edit",
                "link/../x.rs",
                DIFF,
                ToolStatus::Succeeded,
                ChangeKind::Updated,
            )))
            .unwrap();
        let row = summary(&mut store).files.remove(0);
        let path = row.resolved_path.unwrap();
        assert_eq!(std::path::Path::new(&path), project.join("link/../x.rs"));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "actual provider target"
        );
    }

    #[test]
    fn oversized_patch_flag_survives_summary_patch_pages_settle_and_removal() {
        let mut store = Store::new().unwrap();
        let oversized = Item {
            id: "edit-huge".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Changes {
                changes: vec![
                    FileChange {
                        path: "src/huge.rs".into(),
                        kind: ChangeKind::Updated,
                        diff: String::new(),
                        lines: LineOrigin::File,
                        patch_too_large: true,
                    },
                    FileChange {
                        path: "src/empty.rs".into(),
                        kind: ChangeKind::Updated,
                        diff: String::new(),
                        lines: LineOrigin::File,
                        patch_too_large: false,
                    },
                ],
                status: ToolStatus::Running,
            },
        };
        store.apply(Event::Item(oversized)).unwrap();
        let files = summary(&mut store).files;
        let huge = files.iter().find(|f| f.key.path == "src/huge.rs").unwrap();
        let empty = files.iter().find(|f| f.key.path == "src/empty.rs").unwrap();
        // While still Running (not yet applied), summary-level `patch_too_large`
        // tracks applied edits only, while the patch page retains the flag.
        assert!(!huge.patch_too_large);
        assert!(!empty.patch_too_large);
        let running_page = page(&mut store, key("src/huge.rs"), None, 0);
        assert!(running_page.patches[0].patch_too_large);

        // Settling via ToolSettlement (`settle_file_item`) promotes `too_large`
        // into the applied summary totals.
        store
            .apply(Event::ToolSettlement {
                id: "edit-huge".into(),
                status: ToolStatus::Succeeded,
                exit_code: None,
                detail: None,
                parent: None,
            })
            .unwrap();
        let files = summary(&mut store).files;
        let huge = files.iter().find(|f| f.key.path == "src/huge.rs").unwrap();
        assert!(huge.patch_too_large);
        assert_eq!(huge.additions, None);
        assert_eq!(huge.deletions, None);

        let huge_page = page(&mut store, key("src/huge.rs"), None, 0);
        assert_eq!(huge_page.patches.len(), 1);
        assert!(huge_page.patches[0].patch_too_large);
        assert!(huge_page.patches[0].diff.is_empty());

        let empty_page = page(&mut store, key("src/empty.rs"), None, 0);
        assert!(!empty_page.patches[0].patch_too_large);

        // An unrelated failed oversized edit on `src/empty.rs` must not taint
        // the applied edit's absent-patch summary with `patch_too_large`.
        store
            .apply(Event::Item(Item {
                id: "edit-failed-huge".into(),
                role: Role::Assistant,
                started_at: None,
                at: None,
                content: ItemContent::Changes {
                    changes: vec![FileChange {
                        path: "src/empty.rs".into(),
                        kind: ChangeKind::Updated,
                        diff: String::new(),
                        lines: LineOrigin::File,
                        patch_too_large: true,
                    }],
                    status: ToolStatus::Failed,
                },
            }))
            .unwrap();
        let files = summary(&mut store).files;
        let empty = files.iter().find(|f| f.key.path == "src/empty.rs").unwrap();
        assert!(!empty.patch_too_large);

        // Removing the oversized item via ItemsRemoved clears `file_totals`
        // cleanly without underflow.
        store
            .apply(Event::ItemsRemoved {
                ids: vec!["edit-huge".into()],
            })
            .unwrap();
        let files = summary(&mut store).files;
        assert!(files.iter().all(|f| f.key.path != "src/huge.rs"));
    }
}
