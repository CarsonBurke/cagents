//! Gathers changes to the cache in one transaction.
//!
//! In WAL mode a commit appends every page it changed to the log, whole, and
//! most changes to a transcript touch the same few pages. A chat that streamed
//! for two and a half minutes wrote 44 MB with a commit for each change, and
//! 0.7 MB with one for all of them: a page is then written at the commit, or
//! when SQLite's page cache needs its room, however often it changed.
//!
//! Waiting loses nothing. The cache is private to this process and gone with
//! it, and the store reads its own changes before they are committed. Only a
//! reader with a connection of its own does not, so handing one out commits
//! first.
use super::{CacheReader, Store, StoreError};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// What other threads hold of a store to read its file beside it.
#[derive(Clone)]
pub(in super::super) struct SharedCache {
    reader: CacheReader,
    epoch: Arc<AtomicU64>,
    /// The file lacks changes a reader may have been told of.
    behind: Arc<AtomicBool>,
}

impl SharedCache {
    pub(super) fn new(reader: CacheReader) -> Self {
        Self {
            reader,
            epoch: Arc::default(),
            behind: Arc::default(),
        }
    }

    /// Changes when what was presented so far no longer stands.
    pub(in super::super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(super) fn advance_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// A reader that sees everything written to `store` so far. It takes the
    /// store's lock only where that is not in the file yet, so a page of
    /// history being merged holds nobody up ([`Store::by_itself`]).
    pub(in super::super) fn reader(&self, store: &Mutex<Store>) -> Result<CacheReader, StoreError> {
        if self.behind.load(Ordering::Acquire) {
            store.lock().unwrap_or_else(|p| p.into_inner()).reader()
        } else {
            Ok(self.reader.clone())
        }
    }
}

impl Store {
    pub(in super::super) fn shared(&self) -> SharedCache {
        self.shared.clone()
    }

    /// A reader that sees everything written so far, and nothing written
    /// after.
    pub(in super::super) fn reader(&mut self) -> Result<CacheReader, StoreError> {
        self.commit()?;
        Ok(self.shared.reader.clone())
    }

    /// Opens the transaction for a change, unless one is open. Every change
    /// calls this first, then keeps to a savepoint of its own, so that one
    /// that fails takes only itself back.
    pub(super) fn gather(&mut self) -> Result<(), StoreError> {
        if self.gathered {
            return self.is_whole();
        }
        if !self.gathers {
            return Ok(());
        }
        self.db.execute_batch("BEGIN")?;
        self.gathered = true;
        self.shared.behind.store(!self.by_itself, Ordering::Release);
        Ok(())
    }

    pub(super) fn commit(&mut self) -> Result<(), StoreError> {
        if self.gathered {
            self.is_whole()?;
            self.db.execute_batch("COMMIT")?;
            self.gathered = false;
            self.shared.behind.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Commits what was gathered, and from now on each change by itself: the
    /// provider is gone, so few follow, and none of them ends a turn.
    pub(in super::super) fn stop_gathering(&mut self) -> Result<(), StoreError> {
        self.gathers = false;
        self.settle()
    }

    /// Out of memory, out of space or on a failed read or write, SQLite gives
    /// up the whole transaction and not only the statement at hand. What was
    /// gathered in it is gone then, while the store still counts it, so
    /// nothing may build on what is left.
    fn is_whole(&self) -> Result<(), StoreError> {
        if self.db.is_autocommit() {
            return Err(StoreError::Unavailable(
                "The transcript cache lost its latest changes".into(),
            ));
        }
        Ok(())
    }

    /// Runs `work` in a transaction of its own. It is for a page of history,
    /// which can take long to merge: until it is done readers see the cache as
    /// it was before, without waiting, since nobody was told of its items yet.
    pub(super) fn by_itself<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        self.commit()?;
        self.by_itself = true;
        let done = work(self);
        self.by_itself = false;
        self.shared.behind.store(self.gathered, Ordering::Release);
        // The items finished before a failure are counted, so they stay.
        let committed = self.commit();
        let value = done?;
        committed?;
        self.trim_wal()?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Event, Item, ItemContent, Phase, Role};

    fn message(id: &str) -> Item {
        Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: id.into(),
                thinking: false,
                phase: Phase::Final,
            },
            started_at: None,
            at: None,
        }
    }

    /// The messages in the file, as another connection finds them.
    fn seen(reader: &CacheReader) -> Vec<String> {
        reader
            .read(|db| {
                let mut rows = db.prepare("SELECT id FROM items ORDER BY ordinal")?;
                let ids = rows.query_map([], |row| row.get::<_, String>(0))?;
                Ok(ids.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    #[test]
    fn a_reader_finds_all_that_was_written_before_it_was_handed_out() {
        let store = Mutex::new(Store::new().unwrap());
        let cache = store.lock().unwrap().shared();
        let mut written = Vec::new();
        for id in ["first", "second"] {
            let change = Event::Item(message(id));
            store.lock().unwrap().apply(change).unwrap();
            written.push(id);
            assert!(cache.behind.load(Ordering::Acquire));
            assert_eq!(seen(&cache.reader(&store).unwrap()), written);
            // Until the next change, readers leave the store alone.
            assert!(!cache.behind.load(Ordering::Acquire));
        }
    }

    #[test]
    fn a_page_of_history_keeps_no_reader_waiting() {
        let mut store = Store::new().unwrap();
        store.apply(Event::Item(message("live"))).unwrap();
        let cache = store.shared();
        let during = Arc::new(Mutex::new(Vec::new()));
        store.after_history_item = Some(Box::new({
            let (cache, during) = (cache.clone(), during.clone());
            move || {
                let waits = cache.behind.load(Ordering::Acquire);
                during.lock().unwrap().push((waits, seen(&cache.reader)));
            }
        }));
        store
            .apply(Event::History {
                items: vec![message("older"), message("old")],
                has_earlier: false,
                unfetched: None,
            })
            .unwrap();
        let before = (false, vec!["live".to_owned()]);
        assert_eq!(*during.lock().unwrap(), [before.clone(), before]);
        assert!(!cache.behind.load(Ordering::Acquire));
        assert_eq!(seen(&cache.reader), ["older", "old", "live"]);
    }

    #[test]
    fn a_change_that_fails_takes_only_itself_back() {
        let mut store = Store::new().unwrap();
        // A message's text is written after its row.
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER refuse BEFORE INSERT ON chunks WHEN NEW.id='refused'
                 BEGIN SELECT RAISE(ABORT,'refused by the test'); END;",
            )
            .unwrap();
        store.apply(Event::Item(message("before"))).unwrap();
        let error = store.apply(Event::Item(message("refused"))).unwrap_err();
        assert!(error.contains("refused by the test"), "{error}");
        store.apply(Event::Item(message("after"))).unwrap();
        assert_eq!(seen(&store.reader().unwrap()), ["before", "after"]);
    }

    #[test]
    fn nothing_builds_on_changes_sqlite_gave_up() {
        let store = Mutex::new(Store::new().unwrap());
        let cache = store.lock().unwrap().shared();
        let next = {
            let mut store = store.lock().unwrap();
            store.apply(Event::Item(message("lost"))).unwrap();
            // SQLite does this by itself when it runs out of disk or memory.
            store.db.execute_batch("ROLLBACK").unwrap();
            store.apply(Event::Item(message("next"))).unwrap_err()
        };
        let reader = String::from(cache.reader(&store).err().unwrap());
        for error in [next, reader] {
            assert!(error.contains("lost its latest changes"), "{error}");
        }
    }
}
