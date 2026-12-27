//! Whether this version can take over what is saved here.
//!
//! `cagentsd --try-out DIR` answers it before an update is offered. It copies
//! the [databases](stores) into `DIR/data`, opens the copies as a start would,
//! which brings them to this version's layout, and reads what a start and the
//! first windows read. It also saves a copy of the [accounts]. The service that
//! uses the originals goes on; they are only read.
//!
//! An update can also be taken back without losing what was saved since, and
//! only this computer's own data proves that. So the installed version is then
//! asked `cagentsd --try-out DIR --back` of the same copies: it opens what the
//! new one left there, reads it, and writes to further copies of it.
//!
//! Each of the two then [starts a service](start) on the copies, twice, and
//! asks it what a window asks first.
//!
//! `DIR/try-out.json` is the [`Marker`] that says how far the copies are, and
//! `DIR/run` the runtime directory of those services. The rest of DIR is for
//! whoever asked to delete.
//!
//! Both judge the version and not the files. A damaged database is repaired by
//! the next start of any version, so it is left out, unless it is the one
//! without which nothing can start: every version has to open that one. Any
//! other that the installed version can't open is no worse after the update,
//! and neither is what it can't read. Only that version can tell, so the new
//! one just notes what it couldn't, and `--back` looks at the originals.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use cagents_conversation_history::usage::store as usage;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension,
    backup::{Backup, StepResult},
};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempDir};
use uuid::Uuid;

mod accounts;
mod start;

use super::{
    candidates, damaged::quoted, model, notifications, prepare_workspace, schedules, unfinished,
    work, worktree_creation,
};
use crate::{
    damaged_database,
    digest::sha256_hex,
    model::{CardId, CardKind, CardState, ChannelId, Existence, ProjectKind, WorkspaceState},
    persistence::{Carried, SnapshotBase, StateStore, StoreError, WorkspaceCommit},
    secure_file,
    workspace_model::ModelEdit,
};

/// Whoever asked stops waiting after 180 seconds, so this answers before that.
const LIMIT: Duration = Duration::from_secs(170);

/// Where the copies are, as they would be in the data directory.
const DATA: &str = "data";
const MARKER: &str = "try-out.json";

/// How often the size of all databases has to fit on the disk: a copy, its log
/// while it is converted, and then what trying the way back needs.
const TIMES: u64 = 5;
/// The same for the way back alone: another copy, its log, and what a start
/// writes to the copies. A copy of an original is deleted before the database
/// is copied for that, so it fits too, unless a change failed: then the original
/// is changed as well, and where that takes too much room it can be tried again.
const TIMES_BACK: u64 = 3;
/// What has to stay free besides, for everything else that runs.
const RESERVE: u64 = 256 << 20;

/// What the updater reads, as one line of JSON.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub ok: bool,
    /// Why not, as a sentence for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether it says nothing against the version, as with a full disk, so
    /// that it is worth trying again soon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passing: Option<bool>,
    /// The oldest layout whose versions can use the projects' database. The
    /// installed version can be returned to, on the same database, if this
    /// version leaves the number as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<Layouts>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Layouts {
    pub before: u32,
    pub after: u32,
}

/// Why the answer is no. The reason holds nothing of what a person saved.
#[derive(Debug)]
struct Refusal {
    reason: String,
    passing: bool,
}

type Tried = Result<Option<Layouts>, Refusal>;

impl Refusal {
    /// Something other than the version is in the way.
    fn passing(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            passing: true,
        }
    }

    fn lasting(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            passing: false,
        }
    }

    /// This version `cant` do something with the copy of `store` in
    /// `directory`. The stores answer with text, so a disk that fails or filled
    /// up meanwhile is told by what SQLite says of it, or by looking again.
    fn of_version(cant: &str, store: &Store, error: &str, directory: &Path) -> Self {
        let error = unquoted(error);
        let passing = passes(&error) || free_space(directory).is_ok_and(|free| free < RESERVE);
        Self {
            reason: format!(
                "cagents {} {cant} {}: {error}",
                crate::version(),
                store.holds
            ),
            passing,
        }
    }
}

/// Whether `error`, which is [`unquoted`], is about what this computer can do at
/// the moment. That tells nothing about what is saved or who reads it.
fn passes(error: &str) -> bool {
    crate::terminal_ipc::says_disk_is_full(error)
        || [
            "disk I/O error",
            "(os error 5)",
            "unable to open database file",
            "out of memory",
            "database is locked",
        ]
        .iter()
        .any(|report| error.contains(report))
}

impl From<Tried> for Outcome {
    fn from(tried: Tried) -> Self {
        match tried {
            Ok(store) => Self {
                ok: true,
                reason: None,
                passing: None,
                store,
            },
            Err(Refusal { reason, passing }) => Self {
                ok: false,
                reason: Some(reason),
                passing: Some(passing),
                store: None,
            },
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let line = serde_json::to_string(self).map_err(|_| std::fmt::Error)?;
        formatter.write_str(&line)
    }
}

/// `error` without what it quotes, which can be what a person saved: a record
/// that can't be read is refused with the value that was in the way.
fn unquoted(error: &str) -> String {
    let mut error = error.to_owned();
    for quote in ['"', '`'] {
        if let (Some(first), Some(last)) = (error.find(quote), error.rfind(quote))
            && first < last
        {
            error.replace_range(first + 1..last, "…");
        }
    }
    error
}

/// What the copies in DIR are, once a version has tried them to the end. Until
/// then the file is empty.
///
/// A later version writes it and this one reads it, from 0.2.20 on. So a field
/// here stays, with its meaning, and one this version doesn't know is ignored.
/// One added after 0.2.20 needs a default that fits the versions without it.
#[derive(Debug, Serialize, Deserialize)]
struct Marker {
    /// The version that made the copies.
    version: String,
    /// The databases it copied, by their place in the data directory.
    stores: Vec<PathBuf>,
    /// Those of them it can't open. Without the field, it opened them all.
    #[serde(default)]
    unopened: BTreeSet<PathBuf>,
    /// What its lists leave out, since it can't read it.
    left_out: BTreeSet<Row>,
}

/// A saved row, by names alone.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Row {
    store: PathBuf,
    table: String,
    /// Its [`row_id`].
    id: String,
}

impl Marker {
    /// Takes `directory` for copies. Only one can.
    fn begin(directory: &Path) -> io::Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(MARKER))
            .map(drop)
    }

    fn complete(&self, directory: &Path) -> io::Result<()> {
        let mut file = NamedTempFile::new_in(directory)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.persist(directory.join(MARKER))?;
        Ok(())
    }

    fn read(directory: &Path) -> Result<Self, Refusal> {
        let found = match fs::read(directory.join(MARKER)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            found => found.map_err(unreadable)?,
        };
        if found.is_empty() {
            return Err(Refusal::passing(
                "The copies aren't ready: no version has tried them to the end.",
            ));
        }
        serde_json::from_slice(&found).map_err(|_| {
            Refusal::lasting(format!(
                "cagents {} can't read what another version says of the copies.",
                crate::version()
            ))
        })
    }
}

fn unreadable(error: io::Error) -> Refusal {
    Refusal::passing(format!("The copies can't be read: {error}"))
}

fn no_place(error: io::Error) -> Refusal {
    Refusal::passing(format!("The copies have no place to go: {error}"))
}

/// The rows of one database that lists asked for.
#[derive(Default)]
struct Rows {
    store: PathBuf,
    /// Those this version can't read.
    left_out: BTreeSet<Row>,
    /// Those another version couldn't read or broke,
    asked: BTreeSet<Row>,
    /// and which of them this one can read here.
    read: BTreeSet<Row>,
}

thread_local! {
    /// Set while a database is tried. Lists are far below, and used by all of
    /// the service, so they tell of their rows here rather than to a parameter.
    static ROWS: RefCell<Option<Rows>> = const { RefCell::new(None) };
}

/// Notes, if this thread tries a database, whether a list could `read` row
/// `id` of `table` or goes on without it.
///
/// Another version compares what it saw by these names. So what a list calls
/// its `table`, and what it makes an `id` of, stays as 0.2.20 has it, or a row
/// that is lost between the two goes unnoticed.
pub(super) fn saw(table: &str, id: &str, read: bool) {
    ROWS.with_borrow_mut(|rows| {
        let Some(rows) = rows else { return };
        if read && rows.asked.is_empty() {
            return;
        }
        let row = Row {
            store: rows.store.clone(),
            table: table.to_owned(),
            id: row_id(id),
        };
        if !read {
            rows.left_out.insert(row);
        } else if rows.asked.contains(&row) {
            rows.read.insert(row);
        }
    });
}

/// `id` itself if it only tells rows apart. Any other names something of the
/// person's, such as a repository, and is told by its digest.
fn row_id(id: &str) -> String {
    if Uuid::parse_str(id).is_ok() || id.bytes().all(|byte| byte.is_ascii_digit()) {
        id.to_owned()
    } else {
        sha256_hex(id)
    }
}

impl Rows {
    fn of(store: &Store, asked: &BTreeSet<Row>) -> Self {
        Self {
            store: store.name.clone(),
            asked: asked
                .iter()
                .filter(|row| row.store == store.name)
                .cloned()
                .collect(),
            ..Self::default()
        }
    }

    /// How many rows of each kind that were asked for this version can read.
    fn lost(&self) -> Option<String> {
        let mut kinds = BTreeMap::<&str, usize>::new();
        for row in self.read.difference(&self.left_out) {
            *kinds.entry(&row.table).or_default() += 1;
        }
        let kinds: Vec<_> = kinds
            .iter()
            .map(|(table, count)| format!("{} ({count})", table.replace('_', " ")))
            .collect();
        (!kinds.is_empty()).then(|| kinds.join(", "))
    }
}

/// A database that a start opens.
struct Store {
    name: PathBuf,
    /// What it holds, for the person.
    holds: &'static str,
    /// Opens a copy as a start does and reads what the start reads.
    read: fn(&Path) -> Result<(), String>,
    /// Writes to a copy with what this version writes to it with: rows that
    /// differ only in their key, which it then changes and deletes. Another
    /// version's trigger or unique index can stand in the way of each.
    write: fn(&Path) -> Result<(), String>,
}

impl Store {
    fn is_workspace(&self) -> bool {
        self.name == Path::new(model::FILE_NAME)
    }

    /// Reads the copy at `path`, telling `rows` of what lists leave out.
    fn try_reading(&self, path: &Path, rows: Rows) -> Result<(Option<Layouts>, Rows), String> {
        let layout = || {
            if self.is_workspace() {
                model::Registry::stored_schema_at(path)
            } else {
                Ok(None)
            }
        };
        let before = layout()?;
        ROWS.set(Some(rows));
        let read = (self.read)(path);
        let rows = ROWS.take().unwrap_or_default();
        read?;
        let layouts = before
            .zip(layout()?)
            .map(|(before, after)| Layouts { before, after });
        Ok((layouts, rows))
    }
}

/// Tries this version on copies of this installation's databases in `directory`,
/// which is empty.
pub fn try_out(directory: &Path) -> Outcome {
    try_with(directory, try_out_in, accounts::try_out)
}

/// Tries this version on the copies in `directory` as another version left
/// them.
pub fn try_back(directory: &Path) -> Outcome {
    try_with(directory, try_back_in, accounts::try_back)
}

fn try_with(
    directory: &Path,
    databases: fn(&Path, &Path) -> Tried,
    accounts: fn(&Path, &Path) -> Result<(), Refusal>,
) -> Outcome {
    end_with_whoever_asked();
    let directory = directory.to_owned();
    within(LIMIT, move || {
        let layouts = databases(&data_directory()?, &directory)?;
        accounts(&config_directory()?, &directory)?;
        let directory = directory.canonicalize().map_err(unreadable)?;
        start::Start::OWN.twice(&directory)?;
        Ok(layouts)
    })
}

/// Ends this process once nobody waits for its answer. Whoever asked keeps its
/// standard input open until then, and deletes DIR afterwards, where nothing
/// may be written any more.
fn end_with_whoever_asked() {
    let watching = std::thread::Builder::new()
        .name("cagents-try-asker".into())
        .spawn(|| {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            std::process::exit(1);
        });
    if let Err(error) = watching {
        tracing::warn!(%error, "a try-out goes on if whoever asked for it ends");
    }
}

fn data_directory() -> Result<PathBuf, Refusal> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.data_dir().to_owned())
        .ok_or_else(|| Refusal::passing("The data directory is unavailable."))
}

fn config_directory() -> Result<PathBuf, Refusal> {
    crate::instance::project_dirs()
        .map(|dirs| dirs.config_dir().to_owned())
        .ok_or_else(|| Refusal::passing("The configuration directory is unavailable."))
}

/// What `work` finds, unless it takes longer than `limit` or panics.
fn within(limit: Duration, work: impl FnOnce() -> Tried + Send + 'static) -> Outcome {
    let (found, outcome) = mpsc::sync_channel(1);
    let started = std::thread::Builder::new()
        .name("cagents-try-out".into())
        .spawn(move || {
            let _ = found.send(work());
        });
    let version = crate::version();
    let tried = match started {
        Err(error) => Err(Refusal::passing(format!(
            "This computer can't try cagents {version} now: {error}"
        ))),
        Ok(_) => match outcome.recv_timeout(limit) {
            Ok(tried) => tried,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Refusal::passing(format!(
                "Trying cagents {version} on what is saved here takes too long."
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Refusal::lasting(format!(
                "cagents {version} stops when it opens what is saved here."
            ))),
        },
    };
    tried.into()
}

fn try_out_in(data: &Path, directory: &Path) -> Tried {
    let directory = claim(data, directory).map_err(no_place)?;
    let stores = stores(data).map_err(|error| {
        Refusal::passing(format!("What is saved here can't be listed: {error}"))
    })?;
    check_room(data, &stores, &directory, TIMES)?;
    let copies = directory.join(DATA);
    let mut layouts = None;
    let mut marker = Marker {
        version: crate::version().to_owned(),
        stores: Vec::new(),
        unopened: BTreeSet::new(),
        left_out: BTreeSet::new(),
    };
    for store in &stores {
        let copy = copies.join(&store.name);
        if !copy_original(store, data, &copy)? {
            continue;
        }
        marker.stores.push(store.name.clone());
        match store.try_reading(&copy, Rows::of(store, &BTreeSet::new())) {
            Ok((found, rows)) => {
                layouts = layouts.or(found);
                marker.left_out.extend(rows.left_out);
            }
            Err(error) => {
                let refusal = Refusal::of_version("can't open", store, &error, &directory);
                if refusal.passing || store.is_workspace() {
                    return Err(refusal);
                }
                // Only the installed version can tell whether it does. The
                // marker says which, but not why.
                eprintln!("cagentsd: {}", refusal.reason);
                marker.unopened.insert(store.name.clone());
            }
        }
    }
    marker.complete(&directory).map_err(no_place)?;
    Ok(layouts)
}

fn try_back_in(data: &Path, directory: &Path) -> Tried {
    let directory = apart(data, directory).map_err(unreadable)?;
    let marker = Marker::read(&directory)?;
    let copies = directory.join(DATA);
    // A link could lead to the originals.
    if !fs::symlink_metadata(&copies).map_err(unreadable)?.is_dir() {
        return Err(unreadable(io::ErrorKind::NotADirectory.into()));
    }
    let stores = stores(&copies).map_err(unreadable)?;
    for name in &marker.stores {
        if !fs::symlink_metadata(copies.join(name)).is_ok_and(|found| found.is_file()) {
            let known = stores.iter().find(|store| store.name == *name);
            return Err(Refusal::lasting(format!(
                "The copy of {} is gone since cagents {} made it.",
                known.map_or("a database", |store| store.holds),
                marker.version
            )));
        }
    }
    check_room(&copies, &stores, &directory, TIMES_BACK)?;
    let mut layouts = None;
    for store in &stores {
        let copy = copies.join(&store.name);
        // Not only those there were: the other version may have made this one.
        if !copy.try_exists().map_err(unreadable)? {
            continue;
        }
        let original = |asked: &BTreeSet<Row>| read_original(store, data, &directory, asked);
        if marker.unopened.contains(&store.name) {
            let here = original(&BTreeSet::new())?.is_some();
            // What neither version opens isn't lost by the update. The projects
            // are what every version has to open.
            if !here && !store.is_workspace() {
                continue;
            }
            let but_here = if here {
                format!(", which cagents {} can", crate::version())
            } else {
                String::new()
            };
            return Err(Refusal::lasting(format!(
                "cagents {} can't open {}{but_here}.",
                marker.version, store.holds
            )));
        }
        let blamed =
            |error: String| Refusal::of_version("can't go on with", store, &error, &directory);
        let (found, rows) = match store.try_reading(&copy, Rows::of(store, &marker.left_out)) {
            Ok(read) => read,
            Err(error) => {
                let refusal = blamed(error);
                if refusal.passing || store.is_workspace() || original(&BTreeSet::new())?.is_some()
                {
                    return Err(refusal);
                }
                // Before the update it couldn't either.
                continue;
            }
        };
        layouts = layouts.or(found);
        if let Some(lost) = rows.lost() {
            return Err(Refusal::lasting(format!(
                "cagents {} can't read all of {} that cagents {} can: {lost}",
                marker.version,
                store.holds,
                crate::version()
            )));
        }
        // Also what the other version can't read, since that may have broken it.
        let mut unread = rows.left_out;
        unread.retain(|row| row.table != TERMINALS);
        if !unread.is_empty()
            && let Some(lost) = original(&unread)?.and_then(|rows| rows.lost())
        {
            return Err(Refusal::lasting(format!(
                "cagents {} leaves rows of {} that cagents {} can't read any more: {lost}",
                marker.version,
                store.holds,
                crate::version()
            )));
        }
        if let Err(error) = try_changing(store, &copy, &directory)? {
            let refusal = blamed(error);
            if refusal.passing {
                return Err(refusal);
            }
            // Damage that nobody finds until a write comes across it can stand
            // in the way there as well.
            match try_changing_original(store, data, &directory)?.map_err(blamed) {
                Err(before) if before.passing => return Err(before),
                Err(before) if before.reason == refusal.reason => {}
                _ => return Err(refusal),
            }
        }
    }
    Ok(layouts)
}

/// Whether this version can change the database at `copy` as it does in use,
/// and delete all of it that it knows. The copy itself stays as it is.
fn try_changing(
    store: &Store,
    copy: &Path,
    directory: &Path,
) -> Result<Result<(), String>, Refusal> {
    let own = TempDir::with_prefix_in("own-", directory).map_err(unreadable)?;
    // The database as this version makes it, and a copy for it to change.
    let (new, changed) = (own.path().join("new"), own.path().join("changed"));
    for own in [&new, &changed] {
        secure_file::prepare_private_directory(own).map_err(unreadable)?;
    }
    let (new, changed) = (new.join(&store.name), changed.join(&store.name));
    copy_of(copy, &changed).map_err(|error| {
        Refusal::passing(format!("A copy of {} can't be made: {error}", store.holds))
    })?;
    // Neither what is saved nor another version has a part in this.
    (store.read)(&new).map_err(|error| {
        Refusal::passing(format!(
            "A new database for {} can't be made: {}",
            store.holds,
            unquoted(&error)
        ))
    })?;
    Ok((store.write)(&changed).and_then(|()| try_deleting(&changed, &new)))
}

/// The same with the original of `store` in `data`, as no other version left it.
fn try_changing_original(
    store: &Store,
    data: &Path,
    directory: &Path,
) -> Result<Result<(), String>, Refusal> {
    let (_own, copy) = own_original(store, data, directory)?;
    match (store.read)(&copy) {
        Ok(()) => try_changing(store, &copy, directory),
        unopened => Ok(unopened),
    }
}

/// A copy of the original of `store` in `data` that no other version had, for
/// as long as the directory with it is kept. Where there is none, or a damaged
/// one, there is no copy either, and a start makes a new one.
fn own_original(
    store: &Store,
    data: &Path,
    directory: &Path,
) -> Result<(TempDir, PathBuf), Refusal> {
    let own = TempDir::with_prefix_in("original-", directory).map_err(unreadable)?;
    let copies = own.path().join(DATA);
    secure_file::prepare_private_directory(&copies).map_err(unreadable)?;
    let copy = copies.join(&store.name);
    copy_original(store, data, &copy)?;
    Ok((own, copy))
}

/// What this version reads of the original of `store` in `data`, with the rows
/// of `asked` it finds there. None if it can't open it.
fn read_original(
    store: &Store,
    data: &Path,
    directory: &Path,
    asked: &BTreeSet<Row>,
) -> Result<Option<Rows>, Refusal> {
    let (_own, copy) = own_original(store, data, directory)?;
    match store.try_reading(&copy, Rows::of(store, asked)) {
        Ok((_, rows)) => Ok(Some(rows)),
        Err(error) => {
            let refusal = Refusal::of_version("can't open", store, &error, directory);
            if refusal.passing {
                Err(refusal)
            } else {
                Ok(None)
            }
        }
    }
}

/// The databases that are tried, the projects' own last: it needs one of the
/// others beside it. Those of the pull requests chats named, of the
/// conversations an update stopped, and of the Permission reviewer from before
/// it was an automation are left out.
fn stores(data: &Path) -> io::Result<Vec<Store>> {
    type Try = fn(&Path) -> Result<(), String>;
    fn store(name: impl Into<PathBuf>, holds: &'static str, read: Try, write: Try) -> Store {
        Store {
            name: name.into(),
            holds,
            read,
            write,
        }
    }
    let mut stores = vec![
        store(
            model::delivered_frames_beside(Path::new(model::FILE_NAME)),
            "delivered messages",
            model::try_delivered_frames,
            model::try_writing_delivered_frames,
        ),
        store(
            work::FILE_NAME,
            "the work board",
            work::try_out,
            work::try_writing,
        ),
        store(
            notifications::FILE_NAME,
            "your notifications",
            notifications::try_out,
            notifications::try_writing,
        ),
        store(
            candidates::FILE_NAME,
            "candidates",
            candidates::try_out,
            candidates::try_writing,
        ),
        store(
            schedules::FILE_NAME,
            "scheduled prompts",
            schedules::try_out,
            schedules::try_writing,
        ),
        store(
            unfinished::FILE_NAME,
            "the record of your chats",
            unfinished::try_out,
            unfinished::try_writing,
        ),
        store(
            worktree_creation::FILE_NAME,
            "the record of new worktrees",
            worktree_creation::try_out,
            worktree_creation::try_writing,
        ),
        store(
            crate::chat::runtime::Deliveries::FILE_NAME,
            "the record of sent messages",
            crate::chat::runtime::try_deliveries,
            crate::chat::runtime::try_writing_deliveries,
        ),
        store(
            "usage.sqlite3",
            "the count of what agents used",
            usage::try_out,
            usage::try_writing,
        ),
    ];
    for window in crate::instance::window_database_paths_in(data)? {
        if let Ok(name) = window.strip_prefix(data) {
            stores.push(store(
                Carried::path_beside(name),
                "what a window was showing",
                |path| Carried::try_out(path).map_err(|error| error.to_string()),
                |path| Carried::try_writing(path).map_err(|error| error.to_string()),
            ));
            stores.push(store(name, "a saved window", window_layout, change_window));
        }
    }
    stores.push(store(
        model::FILE_NAME,
        "your projects and agents",
        workspace,
        change_workspace,
    ));
    Ok(stores)
}

/// `directory` without links, which the databases refuse in a path, unless it
/// is, holds or lies in `data`.
fn apart(data: &Path, directory: &Path) -> io::Result<PathBuf> {
    // By what they are, since a directory can have more than one path.
    fn lies_in(inner: &Path, outer: &Path) -> io::Result<bool> {
        let is = |path: &Path| fs::metadata(path).map(|found| (found.dev(), found.ino()));
        let outer = is(outer)?;
        for parent in inner.ancestors() {
            if is(parent)? == outer {
                return Ok(true);
            }
        }
        Ok(false)
    }
    let directory = directory.canonicalize()?;
    let data = match data.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(directory),
        data => data?,
    };
    if lies_in(&directory, &data)? || lies_in(&data, &directory)? {
        return Err(io::Error::other(format!(
            "{} isn't apart from what cagents uses",
            directory.display()
        )));
    }
    Ok(directory)
}

/// Takes `directory`, which has to be empty, for copies of what is in `data`.
fn claim(data: &Path, directory: &Path) -> io::Result<PathBuf> {
    let directory = apart(data, directory)?;
    let check_empty = || match fs::read_dir(&directory)?.next() {
        None => Ok(()),
        Some(_) => Err(io::Error::other(format!(
            "{} isn't empty",
            directory.display()
        ))),
    };
    // Somebody's own files keep their permissions,
    check_empty()?;
    secure_file::prepare_private_directory(&directory)?;
    // and nobody else can have left anything here from now on.
    check_empty()?;
    Marker::begin(&directory)?;
    secure_file::prepare_private_directory(&directory.join(DATA))?;
    Ok(directory)
}

/// Whether the disk `directory` is on has room for the databases in `data`,
/// `times` over.
fn check_room(data: &Path, stores: &[Store], directory: &Path, times: u64) -> Result<(), Refusal> {
    let unknown =
        |error: io::Error| Refusal::passing(format!("The room on the disk is unknown: {error}"));
    let mut size: u64 = 0;
    for store in stores {
        for file in ["", "-wal"].map(|suffix| with_suffix(&data.join(&store.name), suffix)) {
            match fs::metadata(file) {
                Ok(found) => size = size.saturating_add(found.len()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(unknown(error)),
            }
        }
    }
    let needed = size.saturating_mul(times).saturating_add(RESERVE);
    let free = free_space(directory).map_err(unknown)?;
    if free < needed {
        return Err(Refusal::passing(format!(
            "The disk has too little room to try cagents {}: it takes {} MB and {} MB are free.",
            crate::version(),
            needed.div_ceil(1_000_000),
            free / 1_000_000
        )));
    }
    Ok(())
}

pub(super) fn free_space(directory: &Path) -> io::Result<u64> {
    let disk = rustix::fs::statvfs(directory)?;
    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// Copies the original of `store` in `data` to `to`. False if there is none, or
/// if it is damaged: SQLite can still read much of such a file, so what goes
/// wrong with it later would seem to be a version's fault. A link, which every
/// version refuses to open, counts as none too.
fn copy_original(store: &Store, data: &Path, to: &Path) -> Result<bool, Refusal> {
    let original = data.join(&store.name);
    if original.is_symlink() {
        return if store.is_workspace() {
            Err(Refusal::passing(
                "The database of your projects and agents is a link here, which no version opens.",
            ))
        } else {
            Ok(false)
        };
    }
    let copied = copy_of(&original, to);
    let damage = match copied {
        Ok(false) => return Ok(false),
        Ok(true) => damaged_database::find(to),
        // The damage may be why.
        Err(_) => damaged_database::find(&original),
    };
    match (damage, copied) {
        (Ok(Some(_)), _) if store.is_workspace() => Err(Refusal::passing(
            "The database of your projects and agents is damaged here, so no version can be tried \
             on it.",
        )),
        (Ok(Some(_)), _) => {
            delete_copy(to).map_err(no_place)?;
            Ok(false)
        }
        (_, Err(error)) => Err(Refusal::passing(format!(
            "A copy of {} can't be made: {error}",
            store.holds
        ))),
        (Err(error), Ok(_)) => Err(Refusal::passing(format!(
            "A copy of {} can't be read: {error}",
            store.holds
        ))),
        (Ok(None), Ok(_)) => Ok(true),
    }
}

/// Copies the database at `from`, if there is one, as it is at one moment.
/// Whoever uses it can go on writing.
fn copy_of(from: &Path, to: &Path) -> Result<bool, String> {
    if !from.try_exists().map_err(|error| error.to_string())? {
        return Ok(false);
    }
    secure_file::prepare_private_sqlite_file(to).map_err(|error| error.to_string())?;
    copy(from, to).map_err(|error| error.to_string())?;
    Ok(true)
}

fn delete_copy(copy: &Path) -> io::Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        match fs::remove_file(with_suffix(copy, suffix)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

fn copy(from: &Path, to: &Path) -> rusqlite::Result<()> {
    let from = damaged_database::open_read_only(from)?;
    let mut to = open_copy(to)?;
    let backup = Backup::new(&from, &mut to)?;
    // All of it in one step, which a writer can't make start again.
    while backup.step(-1)? != StepResult::Done {
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn open_copy(path: &Path) -> rusqlite::Result<Connection> {
    let copy = Connection::open_with_flags(
        secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    // Nobody needs the copy after a power cut.
    copy.pragma_update(None, "synchronous", "OFF")?;
    Ok(copy)
}

/// Deletes everything that this version knows of in the copy at `path`, and
/// takes it back. That is the change another version's additions can stand in
/// the way of, since they may refer to it. `own` is a new database as this
/// version makes it.
fn try_deleting(path: &Path, own: &Path) -> Result<(), String> {
    let held = tables(own).and_then(|known| kept_after_deleting(path, &known));
    match held.map_err(|error| error.to_string())? {
        None => Ok(()),
        Some(table) => Err(format!("{table} refers to what it deletes")),
    }
}

fn tables(path: &Path) -> rusqlite::Result<Vec<String>> {
    let db = damaged_database::open_read_only(path)?;
    let mut tables = db.prepare(
        "SELECT name FROM pragma_table_list
         WHERE schema = 'main' AND type = 'table' AND substr(name, 1, 7) <> 'sqlite_'",
    )?;
    tables.query_map([], |row| row.get(0))?.collect()
}

/// A table that still refers to a row of `known` once those are empty.
fn kept_after_deleting(path: &Path, known: &[String]) -> rusqlite::Result<Option<String>> {
    let mut copy = open_copy(path)?;
    copy.pragma_update(None, "foreign_keys", "ON")?;
    // Never committed.
    let deleting = copy.transaction()?;
    // The tables also refer to each other.
    deleting.pragma_update(None, "defer_foreign_keys", "ON")?;
    for table in known {
        deleting.execute(&format!("DELETE FROM {}", quoted(table)), [])?;
    }
    deleting
        .query_row(
            "SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
}

/// Opens the copy of the projects' database at `path` as the service does when
/// it takes over, and reads what it and the first window then ask for.
fn workspace(path: &Path) -> Result<(), String> {
    let (connections, _) = prepare_workspace(model::Registry::at(path)?, false, true)
        .map_err(|error| error.to_string())?;
    if !connections.durable() {
        return Err("messages between agents are unavailable".into());
    }
    read_listed(&model::Registry::at(path)?)
}

/// Reads what the service and its windows list: projects, channels, panes,
/// agents with their latest and waiting runs, the permission modes chats are
/// still to get back, and automations.
fn read_listed(registry: &model::Registry) -> Result<(), String> {
    registry.subscriber_snapshot()?;
    for agent in registry.agents(None)? {
        let id = agent.id.to_string();
        let latest = registry.latest_agent_run_state(agent.id);
        if let Some((run, _)) = listed("latest_runs", &id, latest)?.flatten() {
            let read = registry.latest_agent_run(agent.id);
            listed("agent_runs", &run.to_string(), read)?;
        }
        listed("waiting_runs", &id, registry.waiting_agent_runs(agent.id))?;
    }
    listed("queued_runs", "", registry.queued_agent_runs())?;
    listed("held_runs", "", registry.held_agent_runs())?;
    listed("active_firings", "", registry.active_automation_firings())?;
    listed("chat_owed_modes", "", registry.owed_modes())?;
    let mut after = None;
    while let Some(page) = listed(
        "automation_list",
        "",
        registry.automations(after, usize::MAX),
    )? {
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        for automation in page {
            let read = registry.automation(automation.id);
            listed("automations", &automation.id.to_string(), read)?;
        }
    }
    Ok(())
}

/// What was `read` of row `id` of `table`, or of the list of that name. The
/// service opens the database without it, so if it can't be read that is
/// [noted](saw) and no error, unless it only failed this time.
fn listed<T>(table: &str, id: &str, read: Result<T, String>) -> Result<Option<T>, String> {
    match read {
        Err(error) if passes(&unquoted(&error)) => Err(error),
        read => {
            saw(table, id, read.is_ok());
            Ok(read.ok())
        }
    }
}

/// Changes the copy of the projects' database at `path` as windows do. Its
/// other tables need no such try: this version opens it only if it knows every
/// index and trigger on them.
fn change_workspace(path: &Path) -> Result<(), String> {
    let mut registry = model::Registry::at(path)?;
    let projects = ["/try-out/1", "/try-out/2"].map(PathBuf::from);
    let channels = [ChannelId::new(), ChannelId::new()];
    let mut edits = Vec::new();
    edits.extend(projects.iter().map(|project| ModelEdit::OpenProject {
        repository: project.clone(),
        name: "Try-out".into(),
        kind: ProjectKind::Folder,
    }));
    edits.extend(channels.map(|id| ModelEdit::CreateChannel {
        id,
        repository: projects[0].clone(),
        title: "New".into(),
        title_source: Default::default(),
        checkout: None,
    }));
    edits.extend(channels.map(|id| ModelEdit::RetitleChannel {
        id,
        title: "Changed".into(),
    }));
    edits.push(ModelEdit::DeleteChannel { id: channels[0] });
    edits.extend(projects.map(|repository| ModelEdit::CloseProject { repository }));
    for edit in &edits {
        if !registry.apply_delta(edit)?.changed {
            return Err("a change isn't kept".into());
        }
    }
    // A chat keeps the permissions it had, so its mode has to be kept here.
    let owed = BTreeMap::from([("try-out".to_owned(), "plan".to_owned())]);
    registry.save_owed_modes(&owed)?;
    if registry.owed_modes()? != owed {
        return Err("a permission mode isn't kept".into());
    }
    Ok(())
}

fn window_store(path: &Path) -> Result<StateStore, String> {
    let boot = crate::model::current_boot_id().map_err(|error| error.to_string())?;
    StateStore::open(path, boot).map_err(|error| error.to_string())
}

/// The terminals of a window. Its database reads them when it is opened, unless
/// the window had closed as it should. A try-out doesn't close the copy so, and
/// whoever opens it next reads them. That some can't be read, which shows only
/// then, is no version's doing.
const TERMINALS: &str = "terminals";

fn window_layout(path: &Path) -> Result<(), String> {
    let failed = |error: StoreError| error.to_string();
    let store = window_store(path)?;
    // It says how many it can't read, but not which.
    let unreadable = store.recovery_report().terminals_unreadable;
    saw(TERMINALS, "", unreadable == 0);
    store.load_window_view().map_err(failed)?;
    for workspace in store.list_workspaces().map_err(failed)? {
        let Some(restored) = store
            .load_workspace_restored(workspace.id, None)
            .map_err(failed)?
        else {
            continue;
        };
        for card in restored.state.cards.iter() {
            saw("cards", &card.id.to_string(), true);
        }
        let missing = restored.warnings.iter().map(|warning| &warning.card);
        for card in missing.chain(restored.unrestored.keys()) {
            saw("cards", &card.to_string(), false);
        }
        saw(
            "device_layouts",
            &workspace.id.to_string(),
            restored.unread_device_layouts == 0,
        );
    }
    Ok(())
}

/// Changes the copy of a window's database at `path` as the window does. What
/// a window closes stays there, marked as closed, so there is nothing to delete.
fn change_window(path: &Path) -> Result<(), String> {
    let failed = |error: StoreError| error.to_string();
    let store = window_store(path)?;
    for _ in 0..2 {
        let cards = [CardId::new(), CardId::new()];
        let mut state = WorkspaceState::default();
        let mut saved = WorkspaceCommit::default();
        for title in ["New", "Changed"] {
            store.save_window_view(title).map_err(failed)?;
            state.cards = Vec::from(cards.map(|id| CardState {
                id,
                generation: 0,
                title: title.into(),
                width_fraction: 1.0,
                existence: Existence::Open,
                kind: CardKind::Settings,
            }))
            .into();
            let base = SnapshotBase {
                workspace: saved.generation,
                cards: &saved.card_generations,
            };
            saved = store.save_workspace(&state, base).map_err(failed)?;
            if let Some(refused) = saved.refused.first() {
                return Err(refused.to_string());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
