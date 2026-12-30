//! What a window holds that its next process must show again: text as it is
//! typed, the place in each conversation, the caret, open dialogs.
//!
//! The window's own store takes complete snapshots, each of which copies the
//! workspace on the UI thread, so it follows at most every second or so. This
//! file takes single values and has them on disk within [`WRITE_AFTER`], so a
//! window can be ended at any instant: by an update that replaces it, a crash
//! or a kill. It is a file of its own, so its writes never wait for a snapshot
//! being written, and no migration of the window's store concerns it.
//!
//! Each value is JSON under a key, such as a pane, and a facet, such as what
//! is typed in it. Another version of cagents, older or newer, reads this file
//! after an update or its undoing, so:
//!
//! - A facet never changes in meaning, and its fields are only ever added.
//! - What must not be lost gets a facet of its own. A version leaves a facet it
//!   doesn't know as it is, but writes one it knows without the fields it
//!   doesn't.
//! - A new kind of key comes with facets of its own too, by which an older
//!   version tells that it doesn't know the value.
//! - What is too large for a value is a [file](super::CarriedFiles) that the
//!   value names.
//! - A value that says `"unsent": true` holds something a person typed and
//!   hasn't sent, and a closed window that has one is not cleaned up. One that
//!   says `"draft": true` is kept as long as the draft of a closed chat is.
//!   See `device::window_retirement`.
//!
//! A value is at least as new as what the window's store has of the same
//! thing, unless a process that doesn't keep this file has saved the window
//! since. Each save that a process with this file makes says so in the store
//! ([`CarriedMark`]), in the same commit; a save without it, or one with
//! changes this file never got, makes every value here count as
//! [missed](CarriedState::take). Those that [can wait](Carried::sync_later) for
//! the disk don't count for that.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, config::DbConfig, params};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    CarriedMark, DEFAULT_BUSY_TIMEOUT, Result, StateStore, StoreError, WindowViewMark,
    enforce_private_database, enforce_sqlite_sidecars, i64_to_u64, invalid_state, is_damaged,
    prepare_private_database, sqlite_sidecar_path, u64_to_i64,
};
use crate::model::{CardId, WorkspaceId};

/// The versions that can be gone back to refuse a higher number, and with it the
/// update: raise it only once all of them read what it stands for. Until then
/// what is new goes into tables of its own.
const SCHEMA: u32 = 1;
const FILE: &str = "carried.sqlite3";

/// How long a change waits for others to be written with it.
const WRITE_AFTER: Duration = Duration::from_millis(80);
/// What each MiB waiting adds to that, so that typing in a very long text
/// doesn't rewrite all of it twelve times a second.
const WRITE_AFTER_PER_MIB: Duration = Duration::from_millis(200);
/// How often what is written is also made to survive a power cut.
const SYNC_AFTER: Duration = Duration::from_secs(1);
/// The same for what [can wait](Carried::sync_later). The kernel lets data wait
/// about as long by itself.
const SYNC_LATER: Duration = Duration::from_secs(30);
/// How large the log may grow before it is folded into the database.
const FOLD_LOG_AT: u64 = 1 << 20;
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// The change of a value that the window's store never had and that was last
/// passed over by a process that doesn't know its facet: later than any that a
/// save counts, until a process that does know it opens the window.
const PASSED_OVER: i64 = i64::MAX;

/// What a value belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CarriedKey {
    Window,
    Card(CardId),
}

impl CarriedKey {
    fn name(self) -> String {
        match self {
            Self::Window => "window".into(),
            Self::Card(card) => format!("card:{card}"),
        }
    }

    fn parse(name: &str) -> Option<Self> {
        if name == "window" {
            return Some(Self::Window);
        }
        name.strip_prefix("card:")?.parse().ok().map(Self::Card)
    }
}

/// One value as it was read.
struct Found {
    json: Arc<str>,
    change: u64,
    missed: bool,
    saved: bool,
}

/// Everything carried, as a window reads it once while it starts.
#[derive(Default)]
pub struct CarriedState {
    values: HashMap<(CarriedKey, String), Found>,
    /// Up to which change the file had them all, once it was read in full.
    changes: Option<u64>,
    /// Whether it has something that only another version knows and that the
    /// window's store never had.
    for_others: bool,
}

impl std::fmt::Debug for CarriedState {
    /// A person may have typed the values, so it doesn't show them.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CarriedState")
            .field("values", &self.values.len())
            .finish_non_exhaustive()
    }
}

impl CarriedState {
    /// Takes a value out, and whether it was missed: a process that doesn't
    /// keep this facet, or this file, has had the window open since.
    ///
    /// **A missed value loses to what the window's store has of the same
    /// thing**, which was saved later.
    ///
    /// A value that this version can't read counts as none.
    pub fn take<T: DeserializeOwned>(
        &mut self,
        key: CarriedKey,
        facet: &'static str,
    ) -> Option<(T, bool)> {
        let value = self.values.remove(&(key, facet.to_owned()))?;
        match serde_json::from_str(&value.json) {
            Ok(read) => Some((read, value.missed)),
            Err(error) => {
                // The error itself quotes the value, which a person may have
                // typed.
                let (line, column) = (error.line(), error.column());
                tracing::warn!(facet, line, column, "could not read a carried value");
                None
            }
        }
    }

    /// Whether the window's store has held what this value says of the same
    /// thing. If it now holds something else, that replaced this knowingly. A
    /// missed value that it never held is nowhere else.
    ///
    /// This goes by whole saves of the window, so it says nothing of what is
    /// saved with a card, which a save can refuse by itself.
    pub fn was_saved(&self, key: CarriedKey, facet: &'static str) -> bool {
        self.values
            .get(&(key, facet.to_owned()))
            .is_some_and(|value| value.saved)
    }

    /// The cards that `facet` is carried for.
    pub fn cards(&self, facet: &'static str) -> Vec<CardId> {
        self.values
            .keys()
            .filter(|(_, carried)| carried == facet)
            .filter_map(|(key, _)| match key {
                CarriedKey::Card(card) => Some(*card),
                CarriedKey::Window => None,
            })
            .collect()
    }

    /// What a snapshot of the window [says](crate::model::WorkspaceState::carried)
    /// if [`Carried::open`] found this but nothing more can be carried: that it
    /// was saved by a process that had all of it, and later than the file.
    /// Nothing, if the file has something only another version knows.
    pub fn later(&self) -> Option<u64> {
        self.changes
            .filter(|_| !self.for_others)
            .map(|changes| changes + 1)
    }

    /// What a save of the window's view
    /// [says](StateStore::save_window_view_carried) if
    /// [`Carried::open_with_view_facets`] found this but nothing more can be
    /// carried: that it was saved later than the file.
    pub fn view_later(&self) -> Option<u64> {
        self.changes.map(|changes| changes + 1)
    }

    /// What `database`'s window carries, read beside a window that has it
    /// open. Changes nothing.
    pub fn read(database: &Path) -> Result<Self> {
        let path = Carried::path_beside(database);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let connection = connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut state = Self::default();
        state.load(&connection, &[], &[], None)?;
        Ok(state)
    }

    /// What the file at `path`, which nothing has open, holds, read without
    /// making a file beside it: that takes room that a full disk doesn't have.
    fn read_alone(
        &mut self,
        path: &Path,
        facets: &[&str],
        view_facets: &[&str],
        saved: &Saved,
    ) -> Result<()> {
        let logged = fs::metadata(sqlite_sidecar_path(path, "-wal")).is_ok_and(|log| log.len() > 0);
        let connection = if logged {
            // An exclusive reader keeps the index of the log in memory.
            let connection = Connection::open_with_flags(
                crate::secure_file::sqlite_path(path),
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            connection.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
            connection
        } else {
            let mut uri = url::Url::from_file_path(crate::secure_file::sqlite_path(path))
                .map_err(|()| std::io::Error::from(ErrorKind::InvalidInput))?;
            uri.set_query(Some("immutable=1"));
            Connection::open_with_flags(
                uri.as_str(),
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_URI
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?
        };
        self.load(&connection, facets, view_facets, Some(saved))?;
        Ok(())
    }

    /// Reads all of the file, or up to where it is damaged. Returns up to which
    /// change it has them all.
    fn load(
        &mut self,
        connection: &Connection,
        facets: &[&str],
        view_facets: &[&str],
        saved: Option<&Saved>,
    ) -> Result<u64> {
        // Ended before its tables were made.
        if check_schema(connection)? == 0 {
            self.changes = Some(0);
            return Ok(0);
        }
        let written = progress(connection)?;
        let missed = saved.is_some_and(|saved| saved.missed(written));
        let view_missed =
            !view_facets.is_empty() && saved.is_some_and(|saved| saved.view_missed(written));
        let saved_to = saved.map_or(0, Saved::changes);
        let mut statement =
            connection.prepare("SELECT key, facet, value, missed, change FROM carried")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let facet: String = row.get(1)?;
            let change = i64_to_u64(row.get(4)?, "carried changes")?;
            self.for_others |=
                change > saved_to && change <= written && !facets.contains(&facet.as_str());
            // A key of a kind this version doesn't know stays in the file.
            let Some(key) = CarriedKey::parse(&row.get::<_, String>(0)?) else {
                continue;
            };
            let facet_missed = missed || (view_missed && view_facets.contains(&facet.as_str()));
            self.values.insert(
                (key, facet),
                Found {
                    json: row.get(2)?,
                    change,
                    missed: facet_missed || row.get(3)?,
                    saved: change <= saved_to,
                },
            );
        }
        self.changes = Some(written);
        Ok(written)
    }
}

/// The window's store as it was last saved.
pub(super) struct Saved {
    pub(super) generation: u64,
    pub(super) mark: Option<CarriedMark>,
    pub(super) view_digest: String,
    pub(super) view_mark: Option<WindowViewMark>,
}

impl Saved {
    /// Whether that was by a process that doesn't keep this file, or with
    /// changes that the file, `written` up to one of them, never got.
    fn missed(&self, written: u64) -> bool {
        self.mark.map_or(written > 0, |mark| {
            mark.generation != self.generation || mark.changes > written
        })
    }

    /// Whether the window's view was saved by a process that doesn't mark it,
    /// or with changes that the file, `written` up to one of them, never got.
    fn view_missed(&self, written: u64) -> bool {
        match &self.view_mark {
            Some(mark) => mark.digest != self.view_digest || mark.changes > written,
            None => !self.view_digest.is_empty() && written > 0,
        }
    }

    /// Up to which change a store saved by one that does had them all.
    fn changes(&self) -> u64 {
        self.mark.map_or(0, |mark| mark.changes)
    }

    /// Up to which change the stored window view had them all.
    fn view_changes(&self) -> u64 {
        self.view_mark.as_ref().map_or(0, |mark| mark.changes)
    }
}

type Name = (CarriedKey, &'static str);

/// A value as it was last handed over, `None` if there is none any more, and
/// which change that was.
#[derive(Clone, PartialEq)]
struct Value {
    json: Option<Arc<str>>,
    change: u64,
}

impl Value {
    fn len(&self) -> usize {
        self.json.as_ref().map_or(0, |json| json.len())
    }
}

#[derive(Default)]
struct Waiting {
    /// All that the file is to have, which is what it had when this process
    /// started and what was handed over since.
    values: HashMap<Name, Value>,
    /// Those of them that the file doesn't have yet, and their size.
    changed: BTreeSet<Name>,
    bytes: usize,
    since: Option<Instant>,
    /// Counts what was handed over and what is on disk, for [`Carried::flush`].
    handed_over: u64,
    written: u64,
    failures: u64,
    flushing: bool,
    /// Whether more is about to be handed over that has to be written with
    /// what is here; see [`Carried::hold`].
    held: bool,
    /// Whether the writer thread is currently writing to the file.
    writing: bool,
    /// Whether the sync thread is currently touching the file.
    syncing: bool,
    /// Whether another program may hold the file, so nothing here writes or
    /// syncs until it is taken back.
    lent: bool,
    /// By when what is written is to survive a power cut too, or `None` once
    /// all of it does.
    sync_by: Option<Instant>,
    /// The facets that can wait longer for that.
    later: &'static [&'static str],
    /// The last change that wasn't to one of those.
    counted: u64,
    over: bool,
    /// Whether nothing is written any more.
    ended: bool,
}

impl Waiting {
    /// What a window starts with that took over `values` at `now`, and wrote
    /// down that it did: up to the change `written`.
    fn taken_over(values: HashMap<Name, Value>, written: u64, now: Instant) -> Self {
        Self {
            values,
            handed_over: written,
            written,
            counted: written,
            // The next save of the window counts what was just written.
            sync_by: Some(now + SYNC_AFTER),
            ..Self::default()
        }
    }

    fn change(&mut self, name: Name, json: Option<Arc<str>>) {
        self.handed_over += 1;
        if !self.later.contains(&name.1) {
            self.counted = self.handed_over;
        }
        let value = Value {
            json,
            change: self.handed_over,
        };
        let length = value.len();
        let replaced = self.values.insert(name, value);
        if !self.changed.insert(name) {
            self.bytes -= replaced.as_ref().map_or(0, Value::len);
        }
        self.bytes += length;
    }

    /// Notes at `now` that `names` were just written, with which the file has
    /// all of the first `changes`.
    fn wrote(&mut self, names: &BTreeSet<Name>, changes: u64, now: Instant) {
        let can_wait = (names.iter()).all(|(_, facet)| self.later.contains(facet));
        let by = now + if can_wait { SYNC_LATER } else { SYNC_AFTER };
        self.written = changes;
        self.sync_by = Some(self.sync_by.map_or(by, |due| due.min(by)));
    }

    /// Has `names` written again, as they are by now.
    fn again(&mut self, names: impl IntoIterator<Item = Name>) {
        self.changed.extend(names);
        self.bytes = (self.changed.iter())
            .filter_map(|name| self.values.get(name))
            .map(Value::len)
            .sum();
    }

    /// Has all of it written, to a file that has none.
    fn all_again(&mut self) {
        let kept: Vec<_> = (self.values.iter())
            .filter(|(_, value)| value.json.is_some())
            .map(|(name, _)| *name)
            .collect();
        self.again(kept);
    }
}

type Shared = Arc<(Mutex<Waiting>, Condvar)>;

/// A window's carried values. Handing one over never waits for the disk.
pub struct Carried {
    waiting: Shared,
    writer: Option<thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Carried {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Carried").finish_non_exhaustive()
    }
}

impl Carried {
    /// Where the window whose store is `database` keeps what it carries.
    pub fn path_beside(database: &Path) -> PathBuf {
        database.with_file_name(FILE)
    }

    /// Opens a copy of such a file, which nothing else has open, as a window
    /// does, and reads all of it.
    pub fn try_out(path: &Path) -> Result<()> {
        CarriedState::default().load(&open(path)?, &[], &[], None)?;
        Ok(())
    }

    /// Writes to a copy of such a file what a window writes.
    pub fn try_writing(path: &Path) -> Result<()> {
        let mut connection = open(path)?;
        let saved = Saved {
            generation: 0,
            mark: None,
            view_digest: String::new(),
            view_mark: None,
        };
        let mut found = CarriedState::default();
        let mut change = take_over(&mut connection, &[], &[], &saved, &mut found)?.changes;
        let names = [CarriedKey::Window, CarriedKey::Card(CardId::new())].map(|key| (key, FILE));
        for json in [Some("0"), Some("1"), None] {
            change += 1;
            let json: Option<Arc<str>> = json.map(Into::into);
            let changes = names.map(|name| {
                let json = json.clone();
                (name, Value { json, change })
            });
            write(&mut connection, &changes, change)?;
        }
        Ok(())
    }

    /// Opens what the window that saves `workspace` in `store` carries, which
    /// only that window may do. `facets` are all that this version keeps up
    /// to date.
    ///
    /// Without room on the disk nothing can be carried, but what was is still
    /// read.
    pub fn open(
        store: &StateStore,
        workspace: WorkspaceId,
        facets: &[&'static str],
    ) -> (Result<Self>, CarriedState) {
        Self::open_with_view_facets(store, workspace, facets, &[])
    }

    /// As [`Self::open`], noting `view_facets` as those whose state is also
    /// saved separately in `window_view_v1`.
    pub fn open_with_view_facets(
        store: &StateStore,
        workspace: WorkspaceId,
        facets: &[&'static str],
        view_facets: &[&'static str],
    ) -> (Result<Self>, CarriedState) {
        let mut found = CarriedState::default();
        let opened = Self::open_finding(store, workspace, facets, view_facets, &mut found);
        (opened, found)
    }

    fn open_finding(
        store: &StateStore,
        workspace: WorkspaceId,
        facets: &[&'static str],
        view_facets: &[&'static str],
        found: &mut CarriedState,
    ) -> Result<Self> {
        let path = Self::path_beside(&store.path);
        let saved = store.carried_marks(workspace)?;
        let mut connection = match open_or_replace(&path) {
            Ok(connection) => connection,
            Err(error) => {
                if let Err(error) = found.read_alone(&path, facets, view_facets, &saved) {
                    tracing::error!(%error, "could not read carried state");
                }
                return Err(error);
            }
        };
        let mut replaced = false;
        let taken = match take_over(&mut connection, facets, view_facets, &saved, found) {
            Err(error) if is_damaged(&error) => {
                tracing::error!(%error, "replacing a damaged file of carried state");
                connection = replace(&path)?;
                replaced = true;
                take_over(
                    &mut connection,
                    facets,
                    view_facets,
                    &saved,
                    &mut CarriedState::default(),
                )?
            }
            taken => taken?,
        };
        let written = taken.changes;
        found.changes = Some(written);
        // Those that were missed are handed over again as they are by now.
        let values = (found.values.iter())
            .filter(|(_, value)| !value.missed)
            .filter_map(|((key, facet), value)| {
                let facet = facets.iter().find(|known| *known == facet)?;
                let value = Value {
                    json: Some(Arc::clone(&value.json)),
                    // A new file counts from what the store had.
                    change: value.change.min(written),
                };
                Some(((*key, *facet), value))
            })
            .collect();
        let mark = (saved.mark.is_none() || taken.missed).then(|| CarriedMark {
            generation: saved.generation,
            changes: saved.changes(),
        });
        let view_mark = (!view_facets.is_empty()
            && (saved.view_mark.is_none() || taken.view_missed))
            .then(|| WindowViewMark {
                digest: saved.view_digest.clone(),
                changes: 0,
            });
        // Only now that this file says so itself. Failing leaves it all to
        // be missed again.
        if (mark.is_some() || view_mark.is_some())
            && let Err(error) = store.set_carried_marks(workspace, mark, view_mark.as_ref())
        {
            tracing::warn!(%error, "could not note that carried state was read");
        }
        let mut waiting = Waiting::taken_over(values, written, Instant::now());
        if replaced {
            waiting.all_again();
            waiting.since = Some(Instant::now());
            waiting.written = 0;
            waiting.flushing = true;
        }
        let waiting: Shared = Arc::new((Mutex::new(waiting), Condvar::new()));
        let mut carried = Self {
            waiting: Arc::clone(&waiting),
            writer: None,
        };
        // Whoever has it may open the file by its name, or replace it.
        let named = Arc::new(Mutex::new(()));
        let (beside, shared, alone) = (path.clone(), Arc::clone(&waiting), Arc::clone(&named));
        // Not waited for: what it does matters only to a power cut.
        thread::Builder::new()
            .name("cagents-carried-sync".into())
            .spawn(move || sync_changes(&beside, &shared, &alone))?;
        let writer = thread::Builder::new()
            .name("cagents-carried".into())
            .spawn(move || {
                write_changes(connection, &path, &waiting, &named);
                end(&waiting);
            })?;
        carried.writer = Some(writer);
        Ok(carried)
    }

    /// Keeps `value` in place of what was carried. The same value again costs
    /// no write.
    pub fn keep<T: Serialize>(&self, key: CarriedKey, facet: &'static str, value: &T) {
        match serde_json::to_string(value) {
            Ok(json) => self.hand_over((key, facet), Some(json.into())),
            Err(error) => tracing::error!(facet, %error, "could not carry a value"),
        }
    }

    /// Carries nothing under `facet` any more.
    pub fn forget(&self, key: CarriedKey, facet: &'static str) {
        self.hand_over((key, facet), None);
    }

    fn hand_over(&self, name: Name, value: Option<Arc<str>>) {
        let (lock, changed) = &*self.waiting;
        let Ok(mut waiting) = lock.lock() else {
            return;
        };
        if (waiting.values.get(&name)).is_some_and(|known| known.json == value) {
            return;
        }
        waiting.change(name, value);
        // The writer sleeps out the wait of the first change by itself.
        if waiting.since.is_none() {
            waiting.since = Some(Instant::now());
            if !waiting.lent {
                changed.notify_all();
            }
        }
    }

    /// Lets a power cut take the last half minute of changes under `facets`,
    /// rather than the last second. Whatever else ends the window takes none
    /// of them.
    ///
    /// For what follows each scroll and each message that arrives: syncing that
    /// every second writes many times what it holds. A save of the window
    /// [leaves it out](Self::counted), so that nothing else is missed because a
    /// power cut took some of it.
    pub fn sync_later(&self, facets: &'static [&'static str]) {
        if let Ok(mut waiting) = self.waiting.0.lock() {
            waiting.later = facets;
        }
    }

    /// Which change was the last that doesn't [wait longer](Self::sync_later)
    /// for the disk. A snapshot of the window
    /// [says so](crate::model::WorkspaceState::carried), having them all.
    pub fn counted(&self) -> u64 {
        self.waiting.0.lock().map_or(0, |waiting| waiting.counted)
    }

    /// How many changes were handed over so far.
    pub fn changes(&self) -> u64 {
        self.waiting
            .0
            .lock()
            .map_or(0, |waiting| waiting.handed_over)
    }

    /// Which of them was the last to change a value under one of `facets`.
    pub fn last_change(&self, facets: &[&'static str]) -> u64 {
        let Ok(waiting) = self.waiting.0.lock() else {
            return 0;
        };
        (waiting.values.iter())
            .filter(|((_, facet), _)| facets.contains(facet))
            .map(|(_, value)| value.change)
            .max()
            .unwrap_or_default()
    }

    /// Whether the first `changes` are where a kill leaves them.
    pub fn has_written(&self, changes: u64) -> bool {
        (self.waiting.0.lock()).is_ok_and(|waiting| waiting.written >= changes)
    }

    /// Keeps what is handed over from here on unwritten until [`Self::release`],
    /// so that all of it reaches the disk together or not at all: something
    /// that moves from one value to another is never in both, nor in neither.
    pub fn hold(&self) {
        if let Ok(mut waiting) = self.waiting.0.lock() {
            waiting.held = true;
        }
    }

    pub fn release(&self) {
        let (lock, changed) = &*self.waiting;
        if let Ok(mut waiting) = lock.lock() {
            waiting.held = false;
            if waiting.since.is_some() {
                changed.notify_all();
            }
        }
    }

    /// What a task on another thread waits with for this to be on disk.
    pub fn barrier(&self) -> CarriedBarrier {
        CarriedBarrier(Arc::clone(&self.waiting))
    }

    /// Writes everything handed over so far at once and waits for it, at most
    /// `limit`. Whether it is all where a kill leaves it.
    pub fn flush(&self, limit: Duration) -> bool {
        self.barrier().flush(limit)
    }
}

/// Waits for a window's carried values to be on disk; see
/// [`Carried::barrier`].
#[derive(Clone)]
pub struct CarriedBarrier(Shared);

impl std::fmt::Debug for CarriedBarrier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CarriedBarrier")
            .finish_non_exhaustive()
    }
}

impl CarriedBarrier {
    /// As [`Carried::flush`], for everything handed over by now.
    pub fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let (lock, changed) = &*self.0;
        let Ok(mut waiting) = lock.lock() else {
            return false;
        };
        if waiting.lent {
            return false;
        }
        let (wanted, failures) = (waiting.handed_over, waiting.failures);
        while waiting.written < wanted {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || waiting.failures != failures || waiting.ended || waiting.lent {
                return false;
            }
            waiting.flushing = true;
            changed.notify_all();
            match changed.wait_timeout(waiting, left) {
                Ok((next, _)) => waiting = next,
                Err(_) => return false,
            }
        }
        true
    }

    /// Writes everything handed over so far and stops writing or syncing until
    /// the returned guard is taken back or resumed. Dropping the guard leaves
    /// writes stopped for the rest of the process.
    pub fn lend(&self, limit: Duration) -> Option<LentCarried> {
        let deadline = Instant::now() + limit;
        let (lock, changed) = &*self.0;
        let Ok(mut waiting) = lock.lock() else {
            return None;
        };
        if waiting.lent {
            return None;
        }
        let (wanted, failures) = (waiting.handed_over, waiting.failures);
        while waiting.written < wanted {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || waiting.failures != failures || waiting.ended || waiting.lent {
                return None;
            }
            waiting.flushing = true;
            changed.notify_all();
            match changed.wait_timeout(waiting, left) {
                Ok((next, _)) => waiting = next,
                Err(_) => return None,
            }
        }
        if waiting.lent {
            return None;
        }
        waiting.lent = true;
        changed.notify_all();
        while waiting.writing || waiting.syncing {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || waiting.ended {
                waiting.lent = false;
                if waiting.since.is_some() || waiting.sync_by.is_some() {
                    changed.notify_all();
                }
                return None;
            }
            match changed.wait_timeout(waiting, left) {
                Ok((next, _)) => waiting = next,
                Err(_) => return None,
            }
        }
        // An in-flight write may have replaced a damaged file and reset
        // `written` to 0, leaving an empty database on disk until rewritten.
        if waiting.written < wanted {
            waiting.lent = false;
            if waiting.since.is_some() || waiting.sync_by.is_some() {
                changed.notify_all();
            }
            return None;
        }
        Some(LentCarried(Arc::clone(&self.0)))
    }

    /// Has all of it written once more, because another program had the file
    /// for a while: one of another version marks what it doesn't know.
    pub fn write_again(&self) {
        let (lock, changed) = &*self.0;
        if let Ok(mut waiting) = lock.lock() {
            waiting.all_again();
            waiting.written = 0;
            waiting.since.get_or_insert_with(Instant::now);
            waiting.flushing = true;
            changed.notify_all();
        }
    }
}

/// Carried values lent to another program; see [`CarriedBarrier::lend`].
pub struct LentCarried(Shared);

impl std::fmt::Debug for LentCarried {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LentCarried")
            .finish_non_exhaustive()
    }
}

impl LentCarried {
    /// Resumes writing without rewriting everything, when no other program was
    /// given the file.
    pub fn resume(self) {
        let (lock, changed) = &*self.0;
        if let Ok(mut waiting) = lock.lock() {
            waiting.lent = false;
            if waiting.since.is_some() || waiting.sync_by.is_some() {
                changed.notify_all();
            }
        }
    }

    /// Takes the file back after another program may have had it, writing
    /// everything once more: a program of another version marks what it
    /// doesn't know.
    pub fn take_back(self) {
        let (lock, changed) = &*self.0;
        if let Ok(mut waiting) = lock.lock() {
            waiting.lent = false;
            waiting.all_again();
            waiting.written = 0;
            waiting.since.get_or_insert_with(Instant::now);
            waiting.flushing = true;
            changed.notify_all();
        }
    }
}

impl Drop for Carried {
    fn drop(&mut self) {
        if let Ok(mut waiting) = self.waiting.0.lock() {
            waiting.over = true;
        }
        self.waiting.1.notify_all();
        match self.writer.take() {
            Some(writer) => {
                let _ = writer.join();
            }
            None => end(&self.waiting),
        }
    }
}

/// Says that nothing is written any more.
fn end((lock, changed): &(Mutex<Waiting>, Condvar)) {
    if let Ok(mut waiting) = lock.lock() {
        waiting.ended = true;
    }
    changed.notify_all();
}

pub(super) fn check_schema(connection: &Connection) -> Result<u32> {
    let found: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > SCHEMA {
        return Err(StoreError::UnsupportedSchema {
            found,
            supported: SCHEMA,
        });
    }
    Ok(found)
}

fn open_or_replace(path: &Path) -> Result<Connection> {
    match open(path) {
        // The window's own store has most of it as well, as it was last saved.
        // What is lost is what only this file has: files pasted for a chat on
        // another computer, text in open dialogs and text set aside.
        Err(error) if is_damaged(&error) => {
            tracing::error!(%error, "replacing a damaged file of carried state");
            replace(path)
        }
        opened => opened,
    }
}

/// Opens an empty file in place of a damaged one.
fn replace(path: &Path) -> Result<Connection> {
    for suffix in ["-wal", "-shm", "-journal", ""] {
        match fs::remove_file(sqlite_sidecar_path(path, suffix)) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
    }
    open(path)
}

pub(super) fn connect(path: &Path, access: OpenFlags) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
    Ok(connection)
}

/// Opens the file for writing. This connection doesn't wait for the disk as it
/// commits, to fold the log into the database, or as it closes.
/// [`sync_changes`] does all that on a thread of its own.
///
/// It does wait when it creates the file, and when it starts the log over: the
/// log's new header is on the disk before anything follows it. Otherwise a
/// power cut could leave the old header before a log that was already cut, and
/// SQLite would lay the old pages behind it over newer ones.
///
/// A log that starts over is cut to what was written since. SQLite would leave
/// it as long as it was, and [`sync`] would fold it into the database each time
/// from then on.
fn open(path: &Path) -> Result<Connection> {
    prepare_private_database(path)?;
    let connection = connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let found = check_schema(&connection)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    connection.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         PRAGMA journal_size_limit = 0;",
    )?;
    let journal: String = connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !journal.eq_ignore_ascii_case("wal") {
        return Err(invalid_state!(
            "SQLite keeps carried state with a `{journal}` journal, not a log"
        ));
    }
    if found == 0 {
        connection.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS carried (
                key TEXT NOT NULL,
                facet TEXT NOT NULL,
                value TEXT NOT NULL,
                missed INTEGER NOT NULL DEFAULT 0,
                change INTEGER NOT NULL,
                PRIMARY KEY(key, facet)
             ) STRICT, WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS progress (
                only INTEGER PRIMARY KEY CHECK(only = 0),
                changes INTEGER NOT NULL
             ) STRICT;
             INSERT OR IGNORE INTO progress (only, changes) VALUES (0, 0);
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    enforce_private_database(path)?;
    enforce_sqlite_sidecars(path)?;
    Ok(connection)
}

struct TakenOver {
    changes: u64,
    missed: bool,
    view_missed: bool,
}

/// Reads the file into `found`, and has it say itself what of it was missed.
/// Returns up to which change is counted by now, and whether the window's store
/// or its view was last saved without what is here.
fn take_over(
    connection: &mut Connection,
    facets: &[&'static str],
    view_facets: &[&'static str],
    saved: &Saved,
    found: &mut CarriedState,
) -> Result<TakenOver> {
    let written = found.load(connection, facets, view_facets, Some(saved))?;
    let missed = saved.missed(written);
    let view_missed = !view_facets.is_empty() && saved.view_missed(written);
    // Ahead of what the store counted, so that every save from here on is
    // known to have been made by a process that had what is here.
    let changes = written.max(saved.changes()).max(saved.view_changes()) + 1;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let known = serde_json::to_string(facets).expect("facets are strings");
    if missed {
        transaction.execute("UPDATE carried SET missed = 1 WHERE missed = 0", [])?;
    } else if view_missed {
        let view = serde_json::to_string(view_facets).expect("facets are strings");
        transaction.execute(
            "UPDATE carried SET missed = 1 WHERE missed = 0
             AND facet IN (SELECT value FROM json_each(?1))",
            [view],
        )?;
    }
    transaction.execute(
        "UPDATE carried SET missed = 1, change = iif(change > ?1, ?2, change)
         WHERE facet NOT IN (SELECT value FROM json_each(?3))",
        params![
            u64_to_i64(saved.changes(), "carried changes")?,
            PASSED_OVER,
            known
        ],
    )?;
    transaction.execute(
        "UPDATE carried SET change = ?1
         WHERE change = ?2 AND facet IN (SELECT value FROM json_each(?3))",
        params![u64_to_i64(changes, "carried changes")?, PASSED_OVER, known],
    )?;
    set_progress(&transaction, changes)?;
    transaction.commit()?;
    Ok(TakenOver {
        changes,
        missed,
        view_missed,
    })
}

/// Up to which change the file has them all.
fn progress(connection: &Connection) -> Result<u64> {
    i64_to_u64(
        connection.query_row("SELECT changes FROM progress", [], |row| row.get(0))?,
        "carried changes",
    )
}

fn set_progress(connection: &Connection, changes: u64) -> Result<()> {
    connection
        .prepare_cached("UPDATE progress SET changes = ?1 WHERE changes != ?1")?
        .execute([u64_to_i64(changes, "carried changes")?])?;
    Ok(())
}

fn write_changes(
    mut connection: Connection,
    path: &Path,
    shared: &(Mutex<Waiting>, Condvar),
    named: &Mutex<()>,
) {
    let (lock, changed) = shared;
    // Whether the file was replaced and hasn't been written since.
    let mut replaced = false;
    let Ok(mut waiting) = lock.lock() else {
        return;
    };
    loop {
        let now = Instant::now();
        if waiting.since.is_none() {
            waiting.flushing = false;
            if waiting.over {
                return;
            }
        }
        let due = waiting
            .since
            .filter(|_| !waiting.held && !waiting.lent)
            .map(|since| {
                if waiting.over || waiting.flushing {
                    now
                } else {
                    since + write_after(waiting.bytes)
                }
            });
        if due.is_none_or(|due| due > now) {
            // Ended while it changed something: half of that is worse than
            // none.
            if waiting.over {
                return;
            }
            waiting = match due {
                Some(due) => match changed.wait_timeout(waiting, due - now) {
                    Ok((waiting, _)) => waiting,
                    Err(_) => return,
                },
                None => match changed.wait(waiting) {
                    Ok(waiting) => waiting,
                    Err(_) => return,
                },
            };
            continue;
        }
        let names = std::mem::take(&mut waiting.changed);
        let changes: Vec<_> = (names.iter())
            .filter_map(|name| Some((*name, waiting.values.get(name)?.clone())))
            .collect();
        let handed_over = waiting.handed_over;
        waiting.since = None;
        waiting.bytes = 0;
        waiting.flushing = false;
        waiting.writing = true;
        drop(waiting);
        let mut written = write(&mut connection, &changes, handed_over);
        let mut emptied = false;
        if let Err(error) = &written
            && is_damaged(error)
            && !std::mem::replace(&mut replaced, true)
        {
            tracing::error!(%error, "replacing the damaged file of carried state");
            let alone = named.lock();
            let opened = replace(path);
            drop(alone);
            match opened {
                Ok(replacement) => {
                    connection = replacement;
                    emptied = true;
                }
                Err(error) => written = Err(error),
            }
        }
        let Ok(next) = lock.lock() else {
            return;
        };
        waiting = next;
        waiting.writing = false;
        match written {
            Ok(()) => {
                replaced = false;
                waiting.wrote(&names, handed_over, now);
            }
            // The new file has none of what was written before.
            Err(_) if emptied => {
                waiting.written = 0;
                waiting.all_again();
                waiting.since = Some(now);
                waiting.flushing = true;
                changed.notify_all();
                continue;
            }
            Err(error) => {
                tracing::error!(%error, "could not write carried state");
                if waiting.over {
                    changed.notify_all();
                    return;
                }
                waiting.again(names);
                waiting.since = Some(now + RETRY_AFTER);
                waiting.failures += 1;
            }
        }
        changed.notify_all();
    }
}

/// Makes what is written survive a power cut too, and keeps the log short.
fn sync_changes(path: &Path, shared: &(Mutex<Waiting>, Condvar), named: &Mutex<()>) {
    let (lock, changed) = shared;
    let Ok(mut waiting) = lock.lock() else {
        return;
    };
    loop {
        let now = Instant::now();
        let due = (waiting.sync_by)
            .filter(|_| !waiting.lent)
            .map(|due| if waiting.ended { now } else { due });
        if due.is_none_or(|due| due > now) {
            if waiting.ended {
                return;
            }
            waiting = match due {
                Some(due) => match changed.wait_timeout(waiting, due - now) {
                    Ok((waiting, _)) => waiting,
                    Err(_) => return,
                },
                None => match changed.wait(waiting) {
                    Ok(waiting) => waiting,
                    Err(_) => return,
                },
            };
            continue;
        }
        waiting.sync_by = None;
        waiting.syncing = true;
        drop(waiting);
        let alone = named.lock();
        let synced = sync(path);
        drop(alone);
        let Ok(next) = lock.lock() else {
            return;
        };
        waiting = next;
        waiting.syncing = false;
        changed.notify_all();
        if let Err(error) = synced {
            tracing::warn!(%error, "could not sync carried state");
            if waiting.ended {
                return;
            }
            waiting.sync_by = Some(now + RETRY_AFTER);
        }
    }
}

fn sync(path: &Path) -> Result<()> {
    // The log holds everything not yet in the database itself.
    let log = match fs::File::open(sqlite_sidecar_path(path, "-wal")) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        log => log?,
    };
    log.sync_data()?;
    if log.metadata()?.len() > FOLD_LOG_AT {
        // Keeps nobody from writing meanwhile. The writer starts the log over
        // once all of it is in the database.
        connect(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?.query_row(
            "PRAGMA wal_checkpoint(PASSIVE)",
            [],
            |_| Ok(()),
        )?;
    }
    Ok(())
}

fn write_after(bytes: usize) -> Duration {
    WRITE_AFTER + WRITE_AFTER_PER_MIB.mul_f64(bytes as f64 / f64::from(1 << 20))
}

fn write(connection: &mut Connection, changes: &[(Name, Value)], handed_over: u64) -> Result<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for ((key, facet), value) in changes {
        match &value.json {
            Some(json) => transaction
                .prepare_cached(
                    "INSERT INTO carried (key, facet, value, missed, change)
                     VALUES (?1, ?2, ?3, 0, ?4)
                     ON CONFLICT(key, facet) DO UPDATE SET
                        value = excluded.value, missed = 0, change = excluded.change",
                )?
                .execute(params![
                    key.name(),
                    facet,
                    &**json,
                    u64_to_i64(value.change, "carried changes")?
                ])?,
            None => transaction
                .prepare_cached("DELETE FROM carried WHERE key = ?1 AND facet = ?2")?
                .execute(params![key.name(), facet])?,
        };
    }
    set_progress(&transaction, handed_over)?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, WorkspaceState};
    use crate::persistence::SnapshotBase;
    use std::{collections::BTreeMap, os::unix::fs::FileExt};

    const FACETS: &[&str] = &["draft", "reading"];

    /// A window's store, and what the window saves in it.
    struct Window {
        store: StateStore,
        saved: WorkspaceState,
        _directory: tempfile::TempDir,
    }

    impl Window {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            Self {
                store: StateStore::open(database, BootId::new("test")).unwrap(),
                saved: WorkspaceState::default(),
                _directory: directory,
            }
        }

        fn open_with(&self, facets: &[&'static str]) -> (Carried, CarriedState) {
            let (carried, state) = Carried::open(&self.store, self.saved.id, facets);
            (carried.unwrap(), state)
        }

        fn open_with_view(
            &self,
            facets: &[&'static str],
            view_facets: &[&'static str],
        ) -> (Carried, CarriedState) {
            let (carried, state) =
                Carried::open_with_view_facets(&self.store, self.saved.id, facets, view_facets);
            (carried.unwrap(), state)
        }

        fn open(&self) -> (Carried, CarriedState) {
            self.open_with(FACETS)
        }

        fn read(&self) -> CarriedState {
            CarriedState::read(&self.store.path).unwrap()
        }

        fn path(&self) -> PathBuf {
            Carried::path_beside(&self.store.path)
        }

        /// Saves the window as one that carried `changes` does, or as one that
        /// carries nothing.
        fn save(&mut self, changes: Option<u64>) {
            let card = CardId::new();
            let focus = PathBuf::from(format!("/{card}"));
            self.saved.active_worktree = Some(focus);
            self.save_as_it_was(changes);
        }

        fn save_as_it_was(&mut self, changes: Option<u64>) {
            self.saved.carried = changes;
            self.saved.generation = self
                .store
                .save_workspace(
                    &self.saved,
                    SnapshotBase {
                        workspace: self.saved.generation,
                        cards: &BTreeMap::new(),
                    },
                )
                .unwrap()
                .generation;
        }
    }

    fn written(carried: &Carried) -> bool {
        carried.flush(Duration::from_secs(5))
    }

    /// Opens the window where SQLite can't make its index of the file's log.
    fn open_without_room(window: &Window) -> CarriedState {
        let shared = sqlite_sidecar_path(&window.path(), "-shm");
        let _ = fs::remove_file(&shared);
        fs::create_dir(&shared).unwrap();
        let (carried, state) = Carried::open(&window.store, window.saved.id, FACETS);
        assert!(carried.is_err());
        fs::remove_dir(&shared).unwrap();
        state
    }

    /// Opens the window where the file can be read, but not a byte written.
    fn open_on_a_full_disk(window: &Window) -> CarriedState {
        let database = Connection::open(window.path()).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER full BEFORE UPDATE ON progress
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            )
            .unwrap();
        let (carried, state) = Carried::open(&window.store, window.saved.id, FACETS);
        assert!(carried.is_err());
        database.execute_batch("DROP TRIGGER full").unwrap();
        state
    }

    fn draft(state: &mut CarriedState, card: CardId) -> Option<(String, bool)> {
        state.take(CarriedKey::Card(card), "draft")
    }

    fn text(text: &str, missed: bool) -> Option<(String, bool)> {
        Some((text.to_owned(), missed))
    }

    /// The next program of a window can fail after it took over.
    #[test]
    fn what_another_version_passed_over_counts_again_for_the_one_that_goes_on() {
        let window = Window::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "draft", &"typed");
        assert!(written(&carried));
        drop(window.open_with(&["reading"]));
        let missed = || {
            let (_, missed) = (window.read())
                .take::<String>(CarriedKey::Window, "draft")
                .unwrap();
            missed
        };
        assert!(missed());

        carried.barrier().write_again();
        assert!(carried.barrier().flush(Duration::from_secs(5)));
        assert!(!missed());
    }

    #[test]
    fn a_change_is_readable_beside_the_window_without_any_goodbye() {
        let window = Window::new();
        let card = CardId::new();
        let (carried, state) = window.open();
        assert!(state.values.is_empty());
        carried.keep(CarriedKey::Card(card), "draft", &"half a sen");
        carried.keep(CarriedKey::Card(card), "draft", &"half a sentence");
        assert!(written(&carried));
        // Never closed, as after a kill.
        std::mem::forget(carried);
        let mut read = window.read();
        assert_eq!(read.cards("draft"), [card]);
        assert_eq!(draft(&mut read, card), text("half a sentence", false));
    }

    #[test]
    fn what_waits_is_written_as_the_window_closes() {
        let window = Window::new();
        let (kept, gone) = (CardId::new(), CardId::new());
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(kept), "draft", &"kept");
        carried.keep(CarriedKey::Card(gone), "draft", &"sent");
        carried.forget(CarriedKey::Card(gone), "draft");
        drop(carried);
        let (_carried, mut state) = window.open();
        assert_eq!(draft(&mut state, kept), text("kept", false));
        assert_eq!(draft(&mut state, gone), None);
    }

    #[test]
    fn what_is_handed_over_while_held_is_written_together() {
        let window = Window::new();
        let (from, to) = (CardId::new(), CardId::new());
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(from), "draft", &"moving");
        assert!(written(&carried));
        carried.hold();
        carried.keep(CarriedKey::Card(to), "draft", &"moving");
        // Even a flush doesn't write half of a change.
        assert!(!carried.barrier().flush(Duration::from_millis(50)));
        let mut half = window.read();
        assert_eq!(draft(&mut half, from), text("moving", false));
        assert_eq!(draft(&mut half, to), None);
        carried.forget(CarriedKey::Card(from), "draft");
        carried.release();
        assert!(written(&carried));
        std::mem::forget(carried);
        let mut whole = window.read();
        assert_eq!(draft(&mut whole, from), None);
        assert_eq!(draft(&mut whole, to), text("moving", false));
    }

    #[test]
    fn a_facet_this_version_does_not_know_stays_and_says_it_was_missed() {
        let mut window = Window::new();
        let card = CardId::new();
        let later = &["draft", "later"];
        let (newer, _) = window.open_with(later);
        newer.keep(CarriedKey::Window, "later", &0);
        window.save(Some(newer.changes()));
        newer.keep(CarriedKey::Card(card), "later", &1);
        newer.keep(CarriedKey::Card(card), "draft", &"text");
        drop(newer);
        // What this version saves counts more changes, none of them these.
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "draft", &"more");
        carried.keep(CarriedKey::Window, "draft", &"and more");
        carried.keep(CarriedKey::Window, "draft", &"and yet more");
        window.save(Some(carried.changes()));
        drop(carried);
        let (newer, mut state) = window.open_with(later);
        let key = CarriedKey::Card(card);
        assert!(state.was_saved(CarriedKey::Window, "later"));
        assert!(!state.was_saved(key, "later"));
        assert_eq!(state.take::<u32>(key, "later"), Some((1, true)));
        assert_eq!(draft(&mut state, card), text("text", false));
        // Written again by a version that knows it, it counts again.
        newer.keep(key, "later", &2);
        drop(newer);
        assert_eq!(window.read().take::<u32>(key, "later"), Some((2, false)));
    }

    #[test]
    fn a_save_by_a_process_that_carries_nothing_makes_every_value_missed() {
        let mut window = Window::new();
        let (saved, typed_last) = (CardId::new(), CardId::new());
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(saved), "draft", &"in both");
        window.save(Some(carried.changes()));
        carried.keep(CarriedKey::Card(typed_last), "draft", &"only here");
        assert!(written(&carried));
        drop(carried);

        // Its own save makes nothing missed.
        let (carried, mut state) = window.open();
        assert_eq!(draft(&mut state, saved), text("in both", false));
        assert_eq!(draft(&mut state, typed_last), text("only here", false));
        drop(carried);

        window.save(None);
        for _ in 0..2 {
            // Also for the process after one that ended before it wrote.
            let (_carried, mut state) = window.open();
            assert!(state.was_saved(CarriedKey::Card(saved), "draft"));
            assert!(!state.was_saved(CarriedKey::Card(typed_last), "draft"));
            assert_eq!(draft(&mut state, saved), text("in both", true));
            assert_eq!(draft(&mut state, typed_last), text("only here", true));
        }

        // Typed again, it is the newest again, and only it.
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(saved), "draft", &"newer");
        window.save(Some(carried.changes()));
        drop(carried);
        let (_carried, mut state) = window.open();
        assert_eq!(draft(&mut state, saved), text("newer", false));
        assert_eq!(draft(&mut state, typed_last), text("only here", true));
    }

    #[test]
    fn a_save_that_changes_nothing_else_still_has_what_was_carried() {
        let mut window = Window::new();
        let card = CardId::new();
        window.save(Some(0));
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(card), "draft", &"sent since");
        let changes = carried.changes();
        drop(carried);
        window.save_as_it_was(Some(changes));
        window.save(None);
        let (_carried, mut state) = window.open();
        assert!(state.was_saved(CarriedKey::Card(card), "draft"));
        assert_eq!(draft(&mut state, card), text("sent since", true));
    }

    #[test]
    fn a_save_with_changes_the_file_never_got_makes_its_values_missed() {
        let mut window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(card), "draft", &"old");
        assert!(written(&carried));
        // As when the disk was full for this file alone.
        window.save(Some(carried.changes() + 1));
        drop(carried);
        let (carried, mut state) = window.open();
        assert_eq!(draft(&mut state, card), text("old", true));
        // Counting goes on from there.
        carried.keep(CarriedKey::Card(card), "draft", &"new");
        window.save(Some(carried.changes()));
        drop(carried);
        let (_carried, mut state) = window.open();
        assert_eq!(draft(&mut state, card), text("new", false));
    }

    #[test]
    fn a_value_of_another_shape_counts_as_none() {
        let window = Window::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "reading", &"not a number");
        drop(carried);
        assert_eq!(
            window.read().take::<u32>(CarriedKey::Window, "reading"),
            None
        );
    }

    #[test]
    fn a_damaged_file_is_replaced() {
        let window = Window::new();
        fs::write(window.path(), [7; 8192]).unwrap();
        let (carried, state) = window.open();
        assert!(state.values.is_empty());
        carried.keep(CarriedKey::Window, "draft", &"after");
        assert!(written(&carried));
    }

    #[test]
    fn a_file_damaged_while_the_window_runs_is_written_anew() {
        let window = Window::new();
        let (before, after) = (CardId::new(), CardId::new());
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(before), "draft", &"before");
        assert!(written(&carried));
        Connection::open(window.path())
            .unwrap()
            .execute_batch(
                "PRAGMA writable_schema = ON;
                 UPDATE sqlite_schema SET sql = 'CREATE TABLE carried(' WHERE name = 'carried';
                 PRAGMA schema_version = 99;",
            )
            .unwrap();
        carried.keep(CarriedKey::Card(after), "draft", &"after");
        assert!(written(&carried));
        drop(carried);
        let mut state = window.read();
        assert_eq!(draft(&mut state, before), text("before", false));
        assert_eq!(draft(&mut state, after), text("after", false));
    }

    #[test]
    fn what_was_carried_is_read_where_nothing_can_be_written() {
        for killed in [false, true] {
            let window = Window::new();
            let card = CardId::new();
            let (carried, _) = window.open();
            carried.keep(CarriedKey::Card(card), "draft", &"typed");
            assert!(written(&carried));
            drop(carried);
            if !killed {
                // Folded into the database, as after its log grew long.
                Connection::open(window.path())
                    .unwrap()
                    .query_row("SELECT changes FROM progress", [], |_| Ok(()))
                    .unwrap();
            }
            let mut state = open_without_room(&window);
            assert_eq!(draft(&mut state, card), text("typed", false));
        }
    }

    /// It showed what was carried and saved the window as it was then.
    #[test]
    fn a_save_by_a_process_that_could_only_read_counts_as_later() {
        let mut window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Card(card), "draft", &"typed");
        drop(carried);
        let mut state = open_without_room(&window);
        assert_eq!(draft(&mut state, card), text("typed", false));
        assert!(state.later().is_some());
        window.save(state.later());
        for _ in 0..2 {
            let (_carried, mut state) = window.open();
            assert!(state.was_saved(CarriedKey::Card(card), "draft"));
            assert_eq!(draft(&mut state, card), text("typed", true));
        }
    }

    #[test]
    fn a_process_that_could_only_read_does_not_answer_for_facets_it_does_not_know() {
        for open in [open_without_room, open_on_a_full_disk] {
            let mut window = Window::new();
            let later = &["draft", "later"];
            let (newer, _) = window.open_with(later);
            newer.keep(CarriedKey::Window, "later", &1);
            drop(newer);
            let state = open(&window);
            assert_eq!(state.later(), None);
            window.save(state.later());
            let (_newer, mut state) = window.open_with(later);
            assert!(!state.was_saved(CarriedKey::Window, "later"));
            assert_eq!(
                state.take::<u32>(CarriedKey::Window, "later"),
                Some((1, true))
            );
        }
    }

    #[test]
    fn a_file_whose_values_are_damaged_is_replaced_as_it_opens() {
        let window = Window::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "draft", &"before");
        drop(carried);
        // Folds the log into the database as it closes.
        let database = Connection::open(window.path()).unwrap();
        let (page, size): (u32, u32) = database
            .query_row(
                "SELECT rootpage, page_size FROM sqlite_schema, pragma_page_size
                 WHERE name = 'carried'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        drop(database);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(window.path())
            .unwrap();
        file.write_all_at(
            &vec![0xff; size as usize],
            u64::from(page - 1) * u64::from(size),
        )
        .unwrap();
        for expected in [None, text("after", false)] {
            let (carried, mut state) = window.open();
            let found = state.take::<String>(CarriedKey::Window, "draft");
            assert_eq!(found, expected);
            carried.keep(CarriedKey::Window, "draft", &"after");
        }
    }

    /// What could still be read counts in the new file as it did in the old.
    #[test]
    fn what_is_left_of_a_damaged_file_is_saved_once_the_window_is() {
        let mut window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "draft", &"x".repeat(1 << 16));
        carried.keep(CarriedKey::Card(card), "draft", &"typed");
        drop(carried);
        let database = Connection::open(window.path()).unwrap();
        let (last_table, size): (u32, u32) = database
            .query_row(
                "SELECT max(rootpage), page_size FROM sqlite_schema, pragma_page_size",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        drop(database);
        // The rest of the long text, which comes after the other one.
        let file = fs::OpenOptions::new()
            .write(true)
            .open(window.path())
            .unwrap();
        let from = u64::from(last_table) * u64::from(size);
        let rest = file.metadata().unwrap().len() - from;
        file.write_all_at(&vec![0xff; usize::try_from(rest).unwrap()], from)
            .unwrap();

        let (carried, mut state) = window.open();
        assert_eq!(draft(&mut state, card), text("typed", false));
        assert_eq!(state.take::<String>(CarriedKey::Window, "draft"), None);
        assert!(written(&carried));
        let changes = carried.changes();
        std::mem::forget(carried);
        assert_eq!(draft(&mut window.read(), card), text("typed", false));
        window.save(Some(changes));
        window.save(None);
        let (_carried, state) = window.open();
        assert!(state.was_saved(CarriedKey::Card(card), "draft"));
    }

    #[test]
    fn a_window_ended_before_its_tables_were_made_carried_nothing() {
        let window = Window::new();
        fs::write(window.path(), []).unwrap();
        assert!(window.read().values.is_empty());
        Connection::open(window.path())
            .unwrap()
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        assert!(window.read().values.is_empty());
    }

    #[test]
    fn the_log_is_folded_into_the_database_once_it_is_long() {
        let window = Window::new();
        let (carried, _) = window.open();
        let long = "x".repeat(FOLD_LOG_AT as usize + 1);
        carried.keep(CarriedKey::Window, "draft", &long);
        assert!(written(&carried));
        sync(&window.path()).unwrap();
        assert!(fs::metadata(window.path()).unwrap().len() > FOLD_LOG_AT);
        // And starts over.
        let longer = "y".repeat(FOLD_LOG_AT as usize + 1);
        carried.keep(CarriedKey::Window, "draft", &longer);
        assert!(written(&carried));
        let log = sqlite_sidecar_path(&window.path(), "-wal");
        assert!(fs::metadata(log).unwrap().len() < 2 * FOLD_LOG_AT);
        assert_eq!(
            window.read().take::<String>(CarriedKey::Window, "draft"),
            text(&longer, false)
        );
    }

    #[test]
    fn a_log_that_was_folded_is_not_folded_again_until_it_is_long_again() {
        let window = Window::new();
        let mut connection = open(&window.path()).unwrap();
        // `OFF` wouldn't sync the header of a log that starts over.
        let synchronous: i64 = connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 1);
        let mut log_after = |text: &str, change| {
            let json = Some(serde_json::to_string(text).unwrap().into());
            let name = (CarriedKey::Window, "draft");
            write(&mut connection, &[(name, Value { json, change })], change).unwrap();
            fs::metadata(sqlite_sidecar_path(&window.path(), "-wal"))
                .unwrap()
                .len()
        };
        assert!(log_after(&"x".repeat(FOLD_LOG_AT as usize), 1) > FOLD_LOG_AT);
        sync(&window.path()).unwrap();
        assert!(log_after("short", 2) < FOLD_LOG_AT);
        assert_eq!(
            window.read().take::<String>(CarriedKey::Window, "draft"),
            text("short", false)
        );
    }

    #[test]
    fn what_can_wait_for_the_disk_waits_until_anything_else_is_written() {
        let now = Instant::now();
        let facet = |facet| BTreeSet::from([(CarriedKey::Window, facet)]);
        let mut waiting = Waiting {
            later: &["reading"],
            ..Waiting::default()
        };
        waiting.wrote(&facet("reading"), 1, now);
        assert_eq!(waiting.sync_by, Some(now + SYNC_LATER));
        // More of the same doesn't put it off.
        waiting.wrote(&facet("reading"), 2, now + SYNC_AFTER);
        assert_eq!(waiting.sync_by, Some(now + SYNC_LATER));
        waiting.wrote(&facet("draft"), 3, now + SYNC_AFTER);
        assert_eq!(waiting.sync_by, Some(now + 2 * SYNC_AFTER));
        waiting.wrote(&facet("reading"), 4, now + SYNC_AFTER);
        assert_eq!(waiting.sync_by, Some(now + 2 * SYNC_AFTER));
    }

    /// The next save of the window counts it.
    #[test]
    fn what_a_window_takes_over_is_synced_soon_whatever_follows() {
        let now = Instant::now();
        let mut waiting = Waiting {
            later: &["reading"],
            ..Waiting::taken_over(HashMap::new(), 4, now)
        };
        waiting.wrote(&BTreeSet::from([(CarriedKey::Window, "reading")]), 5, now);
        assert_eq!(waiting.sync_by, Some(now + SYNC_AFTER));
    }

    #[test]
    fn a_power_cut_that_takes_only_what_can_wait_makes_nothing_else_missed() {
        let mut window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open();
        carried.sync_later(&["reading"]);
        carried.keep(CarriedKey::Card(card), "draft", &"typed");
        carried.keep(CarriedKey::Card(card), "reading", &1);
        assert!(written(&carried));
        let log = sqlite_sidecar_path(&window.path(), "-wal");
        let on_disk = [window.path(), log].map(|path| (fs::read(&path).unwrap(), path));
        carried.keep(CarriedKey::Card(card), "reading", &2);
        window.save(Some(carried.counted()));
        drop(carried);
        for (bytes, path) in on_disk {
            fs::write(path, bytes).unwrap();
        }
        let _ = fs::remove_file(sqlite_sidecar_path(&window.path(), "-shm"));
        let (_carried, mut state) = window.open();
        assert_eq!(draft(&mut state, card), text("typed", false));
        assert_eq!(
            state.take(CarriedKey::Card(card), "reading"),
            Some((1, false))
        );
    }

    #[test]
    fn a_long_text_waits_longer_for_its_next_change() {
        assert_eq!(write_after(0), WRITE_AFTER);
        assert_eq!(write_after(2 << 20), WRITE_AFTER + WRITE_AFTER_PER_MIB * 2);
    }

    #[test]
    fn a_window_view_save_without_a_mark_makes_only_view_facets_missed() {
        const ALL: &[&str] = &["draft", "view", "strip"];
        const VIEW: &[&str] = &["view", "strip"];

        let mut window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open_with_view(ALL, VIEW);
        carried.keep(CarriedKey::Card(card), "draft", &"typed");
        carried.keep(CarriedKey::Window, "view", &"v1");
        carried.keep(CarriedKey::Window, "strip", &"s1");
        window.save(Some(carried.changes()));
        window
            .store
            .save_window_view_carried("v1", Some(carried.changes()))
            .unwrap();
        carried.keep(CarriedKey::Window, "view", &"v2");
        carried.keep(CarriedKey::Window, "strip", &"s2");
        assert!(written(&carried));
        drop(carried);

        let (carried, mut state) = window.open_with_view(ALL, VIEW);
        assert_eq!(draft(&mut state, card), text("typed", false));
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "view"),
            text("v2", false)
        );
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "strip"),
            text("s2", false)
        );
        drop(carried);

        // An older version saves only the window's view, without touching the
        // workspace or carried state.
        window.store.save_window_view("v3").unwrap();
        for _ in 0..2 {
            let (_carried, mut state) = window.open_with_view(ALL, VIEW);
            assert_eq!(draft(&mut state, card), text("typed", false));
            assert_eq!(
                state.take::<String>(CarriedKey::Window, "view"),
                text("v2", true)
            );
            assert_eq!(
                state.take::<String>(CarriedKey::Window, "strip"),
                text("s2", true)
            );
        }

        // Carried again, the newer view counts again even before window_view_v1
        // is saved again.
        let (carried, _) = window.open_with_view(ALL, VIEW);
        carried.keep(CarriedKey::Window, "view", &"v4");
        carried.keep(CarriedKey::Window, "strip", &"s4");
        assert!(written(&carried));
        drop(carried);
        let (_carried, mut state) = window.open_with_view(ALL, VIEW);
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "view"),
            text("v4", false)
        );
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "strip"),
            text("s4", false)
        );
    }

    #[test]
    fn a_window_view_save_with_unwritten_carried_changes_makes_view_facets_missed() {
        const ALL: &[&str] = &["draft", "view", "strip"];
        const VIEW: &[&str] = &["view", "strip"];

        let window = Window::new();
        let card = CardId::new();
        let (carried, _) = window.open_with_view(ALL, VIEW);
        carried.keep(CarriedKey::Card(card), "draft", &"typed");
        carried.keep(CarriedKey::Window, "view", &"v1");
        carried.keep(CarriedKey::Window, "strip", &"s1");
        assert!(written(&carried));
        window
            .store
            .save_window_view_carried("v2", Some(carried.changes() + 1))
            .unwrap();
        drop(carried);

        let (_carried, mut state) = window.open_with_view(ALL, VIEW);
        assert_eq!(draft(&mut state, card), text("typed", false));
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "view"),
            text("v1", true)
        );
        assert_eq!(
            state.take::<String>(CarriedKey::Window, "strip"),
            text("s1", true)
        );
    }

    #[test]
    fn lent_carried_state_writes_nothing_until_taken_back_or_resumed() {
        let window = Window::new();
        let (old, _) = window.open();
        old.keep(CarriedKey::Window, "draft", &"before");
        let lent = old
            .barrier()
            .lend(Duration::from_secs(5))
            .expect("flushed and lent");
        assert!(!old.barrier().flush(Duration::from_secs(5)));

        // The next program raises the change count and writes its own value.
        let (next, _) = window.open();
        next.keep(CarriedKey::Window, "draft", &"next");
        assert!(written(&next));
        let next_changes = next.changes();
        drop(next);

        // Changes handed over to the old program while lent stay off disk.
        old.keep(CarriedKey::Window, "draft", &"late");
        thread::sleep(WRITE_AFTER * 2);
        let mut on_disk = window.read();
        assert_eq!(on_disk.changes, Some(next_changes));
        assert_eq!(
            on_disk.take::<String>(CarriedKey::Window, "draft"),
            text("next", false)
        );

        // Dropping the guard leaves writes stopped even as `Carried` drops.
        drop(lent);
        drop(old);
        let mut on_disk = window.read();
        assert_eq!(on_disk.changes, Some(next_changes));
        assert_eq!(
            on_disk.take::<String>(CarriedKey::Window, "draft"),
            text("next", false)
        );
    }

    #[test]
    fn taking_back_or_resuming_lent_carried_state_writes_what_waited() {
        for take_back in [false, true] {
            let window = Window::new();
            let (carried, _) = window.open();
            carried.keep(CarriedKey::Window, "draft", &"before");
            let lent = carried
                .barrier()
                .lend(Duration::from_secs(5))
                .expect("flushed and lent");
            if take_back {
                // Another version passed over a facet before failing.
                drop(window.open_with(&["reading"]));
            }
            carried.keep(CarriedKey::Window, "draft", &"while still");
            if take_back {
                lent.take_back();
            } else {
                lent.resume();
            }
            assert!(written(&carried));
            assert_eq!(
                window.read().take::<String>(CarriedKey::Window, "draft"),
                text("while still", false)
            );
        }
    }

    #[test]
    fn lend_refuses_when_already_lent_or_when_an_in_flight_write_empties_the_file() {
        let window = Window::new();
        let (carried, _) = window.open();
        carried.keep(CarriedKey::Window, "draft", &"before");
        assert!(written(&carried));

        let lent = carried
            .barrier()
            .lend(Duration::from_secs(5))
            .expect("first lend succeeds");
        assert!(carried.barrier().lend(Duration::from_millis(50)).is_none());
        lent.resume();

        // Simulate an in-flight write that hits a damaged file and replaces it
        // (resetting `written` to 0 and scheduling a rewrite) while `lend`
        // waits for `writing` to clear.
        {
            let mut waiting = carried.waiting.0.lock().unwrap();
            waiting.writing = true;
        }
        let shared = Arc::clone(&carried.waiting);
        let finish_write = thread::spawn(move || {
            let (lock, changed) = &*shared;
            let mut waiting = lock.lock().unwrap();
            while !waiting.lent {
                waiting = changed.wait(waiting).unwrap();
            }
            waiting.writing = false;
            waiting.written = 0;
            waiting.all_again();
            waiting.since = Some(Instant::now());
            waiting.flushing = true;
            changed.notify_all();
        });
        assert!(carried.barrier().lend(Duration::from_secs(5)).is_none());
        finish_write.join().unwrap();

        // Writes resumed after the refused lend and flushed the rewrite.
        assert!(written(&carried));
        assert_eq!(
            window.read().take::<String>(CarriedKey::Window, "draft"),
            text("before", false)
        );
    }
}
