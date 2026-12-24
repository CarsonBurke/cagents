use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

use crate::{editor_history::History, fs_safety::FileRevision};

const MAX_FILES: usize = 16;
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(PartialEq, Eq)]
pub(super) struct DiskRevision {
    pub source: PathBuf,
    pub content_hash: blake3::Hash,
    pub file_revision: Option<FileRevision>,
}

pub(super) struct FileHistory {
    pub history: History,
    pub reload_undo: Option<(u64, blake3::Hash)>,
    pub recovered_edits: Option<super::RecoveredEdits>,
    pub line_layout: blake3::Hash,
}

struct Entry {
    path: PathBuf,
    revision: DiskRevision,
    history: FileHistory,
}

impl Entry {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.path.capacity()
            + self.revision.source.capacity()
            + self.history.history.retained_bytes()
    }
}

/// Histories for inactive files in one pane. The oldest entry is at the front.
pub(super) struct FileHistories {
    entries: VecDeque<Entry>,
    max_files: usize,
    max_bytes: usize,
    bytes: usize,
}

impl Default for FileHistories {
    fn default() -> Self {
        Self::new(MAX_FILES, MAX_BYTES)
    }
}

impl FileHistories {
    fn new(max_files: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_files,
            max_bytes,
            bytes: 0,
        }
    }

    pub fn insert(&mut self, path: PathBuf, revision: DiskRevision, mut history: FileHistory) {
        self.remove(&path);
        if !history.history.can_undo() && !history.history.can_redo() {
            return;
        }
        history.history.seal();
        let entry = Entry {
            path,
            revision,
            history,
        };
        let bytes = entry.bytes();
        if self.max_files == 0 || bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.max_files || self.bytes > self.max_bytes - bytes {
            let oldest = self
                .entries
                .pop_front()
                .expect("eviction requires an entry");
            self.bytes -= oldest.bytes();
        }
        self.entries.push_back(entry);
        self.bytes += bytes;
    }

    /// Marks a requested destination as recently used while its disk read
    /// is pending. Only the accepted read may take the history.
    pub fn touch(&mut self, path: &Path) {
        if let Some(entry) = self.remove(path) {
            self.bytes += entry.bytes();
            self.entries.push_back(entry);
        }
    }

    pub fn take(&mut self, path: &Path, revision: &DiskRevision) -> Option<FileHistory> {
        let entry = self.remove(path)?;
        (entry.revision == *revision).then_some(entry.history)
    }

    fn remove(&mut self, path: &Path) -> Option<Entry> {
        let index = self.entries.iter().position(|entry| entry.path == path)?;
        let entry = self.entries.remove(index)?;
        self.bytes -= entry.bytes();
        Some(entry)
    }

    /// A disappeared or renamed path may also be the source of a symlink.
    pub fn invalidate(&mut self, path: &Path) {
        self.entries.retain(|entry| {
            let keep = entry.path != path && entry.revision.source != path;
            if !keep {
                self.bytes -= entry.bytes();
            }
            keep
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use cosmic::iced::widget::text_editor::{Cursor, Position};

    use super::*;
    use crate::editor_history::{EditKind, TextChange};

    fn revision(source: &str, bytes: &[u8]) -> DiskRevision {
        DiskRevision {
            source: source.into(),
            content_hash: blake3::hash(bytes),
            file_revision: None,
        }
    }

    fn history(bytes: usize) -> FileHistory {
        let start = Position { line: 0, column: 0 };
        let cursor = Cursor {
            position: start,
            selection: None,
        };
        let mut history = History::new();
        history.record(
            TextChange {
                start,
                removed: String::new(),
                inserted: "x".repeat(bytes),
                removed_breaks: Vec::new(),
                inserted_breaks: Vec::new(),
            },
            EditKind::Insert,
            cursor,
            cursor,
            Instant::now(),
        );
        FileHistory {
            history,
            reload_undo: None,
            recovered_edits: None,
            line_layout: blake3::hash(b""),
        }
    }

    fn insert(cache: &mut FileHistories, path: &str, bytes: usize) {
        cache.insert(path.into(), revision(path, b"saved"), history(bytes));
    }

    #[test]
    fn entry_limit_evicts_the_least_recently_used_file() {
        let mut cache = FileHistories::new(2, usize::MAX);
        insert(&mut cache, "a", 1);
        insert(&mut cache, "b", 1);
        cache.touch(Path::new("a"));
        insert(&mut cache, "c", 1);
        for (path, expected) in [("a", true), ("b", false), ("c", true)] {
            assert_eq!(
                cache
                    .take(Path::new(path), &revision(path, b"saved"))
                    .is_some(),
                expected,
                "{path}"
            );
        }
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn byte_limit_evicts_old_entries_and_refuses_an_oversized_history() {
        let mut cache = FileHistories::new(16, usize::MAX);
        insert(&mut cache, "a", 1024);
        cache.max_bytes = cache.bytes;
        insert(&mut cache, "b", 1024);
        insert(&mut cache, "c", 2048);
        assert_eq!(cache.entries.len(), 1);
        assert!(
            cache
                .take(Path::new("a"), &revision("a", b"saved"))
                .is_none()
        );
        assert!(
            cache
                .take(Path::new("b"), &revision("b", b"saved"))
                .is_some()
        );
        assert!(
            cache
                .take(Path::new("c"), &revision("c", b"saved"))
                .is_none()
        );
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn a_different_disk_revision_permanently_drops_history() {
        for changed in [revision("a", b"changed"), revision("other", b"saved")] {
            let mut cache = FileHistories::default();
            insert(&mut cache, "a", 1);
            assert!(cache.take(Path::new("a"), &changed).is_none());
            assert!(
                cache
                    .take(Path::new("a"), &revision("a", b"saved"))
                    .is_none()
            );
            assert_eq!(cache.bytes, 0);
        }
    }

    #[test]
    fn a_rename_or_delete_invalidates_the_path_and_links_to_it() {
        let mut cache = FileHistories::default();
        insert(&mut cache, "old", 1);
        insert(&mut cache, "new", 1);
        insert(&mut cache, "other", 1);
        cache.insert("alias".into(), revision("old", b"saved"), history(1));
        cache.invalidate(Path::new("old"));
        cache.invalidate(Path::new("new"));
        for (path, source) in [("old", "old"), ("new", "new"), ("alias", "old")] {
            assert!(
                cache
                    .take(Path::new(path), &revision(source, b"saved"))
                    .is_none()
            );
        }
        assert!(
            cache
                .take(Path::new("other"), &revision("other", b"saved"))
                .is_some()
        );
        assert_eq!(cache.bytes, 0);
    }
}
