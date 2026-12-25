//! Whether this version can take over what the installed one has saved.
//!
//! `cagentsd --try-out DIR` answers it before an update is offered. It copies
//! every database into DIR, opens the copies as a start would, which brings
//! them to this version's layout, and reads what a start and the first windows
//! read. The service that uses the originals goes on; they are only read.
//!
//! An update can also be taken back without losing what was saved since, and
//! only this computer's own data proves that. So the installed version is then
//! asked `cagentsd --try-out DIR --back` of the same copies: it opens what the
//! new one left there, reads it, and changes it.
//!
//! Both judge the version and not the files: a database that is damaged is
//! repaired by the next start of any version, so it doesn't count, unless it
//! is the one without which nothing can start.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension,
    backup::{Backup, StepResult},
};
use serde::Serialize;
use tempfile::TempDir;

use super::{
    candidates, damaged::quoted, model, notifications, prepare_workspace, schedules, unfinished,
    work, worktree_creation,
};
use crate::{damaged_database, secure_file};

/// The updater waits for a minute.
const LIMIT: Duration = Duration::from_secs(50);

/// What the updater reads, as one line of JSON.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub ok: bool,
    /// Why not, as a sentence for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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

impl Outcome {
    fn refused(reason: String) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
            store: None,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let line = serde_json::to_string(self).map_err(|_| std::fmt::Error)?;
        formatter.write_str(&line)
    }
}

/// A database that a start opens.
struct Store {
    name: PathBuf,
    /// What it holds, for the person.
    holds: &'static str,
    /// Opens a copy as a start does and reads what the start reads.
    read: fn(&Path) -> Result<(), String>,
}

/// Tries this version on copies of this installation's databases in `directory`,
/// which is empty and private.
pub fn try_out(directory: &Path) -> Outcome {
    let Some(dirs) = crate::instance::project_dirs() else {
        return Outcome::refused("The data directory is unavailable.".into());
    };
    let (data, directory) = (dirs.data_dir().to_owned(), directory.to_owned());
    within(LIMIT, move || try_out_in(&data, &directory))
}

/// Tries this version on the copies in `directory` as another version left
/// them.
pub fn try_back(directory: &Path) -> Outcome {
    let directory = directory.to_owned();
    within(LIMIT, move || try_back_in(&directory))
}

/// What `work` finds, unless it takes longer than `limit` or panics.
fn within(limit: Duration, work: impl FnOnce() -> Outcome + Send + 'static) -> Outcome {
    let (found, outcome) = mpsc::sync_channel(1);
    let started = std::thread::Builder::new()
        .name("cagents-try-out".into())
        .spawn(move || {
            let _ = found.send(work());
        });
    if let Err(error) = started {
        return Outcome::refused(format!("This computer can't try the new version: {error}"));
    }
    outcome.recv_timeout(limit).unwrap_or_else(|error| {
        Outcome::refused(match error {
            mpsc::RecvTimeoutError::Timeout => {
                "The new version takes too long to open what is saved here.".into()
            }
            mpsc::RecvTimeoutError::Disconnected => {
                "The new version stops when it opens what is saved here.".into()
            }
        })
    })
}

fn try_out_in(data: &Path, directory: &Path) -> Outcome {
    let directory = match empty_directory(directory) {
        Ok(directory) => directory,
        Err(error) => {
            return Outcome::refused(format!("The copies have no place to go: {error}"));
        }
    };
    try_each(
        data,
        "The new version can't open",
        |name| copy_of(&data.join(name), &directory.join(name)),
        |_, _| Ok(()),
    )
}

fn try_back_in(directory: &Path) -> Outcome {
    // The databases refuse a path that leads through a link.
    let directory = directory.canonicalize();
    let (directory, own) = match directory.and_then(|directory| {
        let own = TempDir::with_prefix_in("own-", &directory)?;
        Ok((directory, own))
    }) {
        Ok(found) => found,
        Err(error) => {
            return Outcome::refused(format!("The copies can't be read: {error}"));
        }
    };
    try_each(
        &directory,
        "The installed version couldn't go on with",
        |name| {
            let copy = directory.join(name);
            match copy.try_exists() {
                Ok(there) => Ok(there.then_some(copy)),
                Err(error) => Err(error.to_string()),
            }
        },
        |store, copy| {
            let own = own.path().join(&store.name);
            (store.read)(&own)?;
            try_deleting(copy, &own)
        },
    )
}

/// Reads each database of `data` in the copy that `copy` has of it, and then
/// has `change` try that. What fails is told the person after `cant`.
fn try_each(
    data: &Path,
    cant: &str,
    copy: impl Fn(&Path) -> Result<Option<PathBuf>, String>,
    change: impl Fn(&Store, &Path) -> Result<(), String>,
) -> Outcome {
    let refused = |holds: &str, error: String| Outcome::refused(format!("{cant} {holds}: {error}"));
    let stores = match stores(data) {
        Ok(stores) => stores,
        Err(error) => return refused("the saved windows", error.to_string()),
    };
    let mut layouts = None;
    for store in stores {
        let is_workspace = store.name == Path::new(model::FILE_NAME);
        let tried = copy(&store.name).and_then(|copy| {
            let Some(copy) = copy else { return Ok(()) };
            let layout = || {
                if is_workspace {
                    model::Registry::stored_schema_at(&copy)
                } else {
                    Ok(None)
                }
            };
            let before = layout()?;
            (store.read)(&copy)?;
            change(&store, &copy)?;
            if let Some((before, after)) = before.zip(layout()?) {
                layouts = Some(Layouts { before, after });
            }
            Ok(())
        });
        if let Err(error) = tried {
            let original = data.join(&store.name);
            match damaged_database::find(&original) {
                Ok(Some(damage)) if !is_workspace => {
                    tracing::warn!(%damage, database = %original.display(), "a damaged database wasn't tried");
                }
                _ => return refused(store.holds, error),
            }
        }
    }
    Outcome {
        ok: true,
        reason: None,
        store: layouts,
    }
}

/// Every database, the projects' own last: it needs one of the others beside
/// it.
fn stores(data: &Path) -> io::Result<Vec<Store>> {
    fn store(
        name: impl Into<PathBuf>,
        holds: &'static str,
        read: fn(&Path) -> Result<(), String>,
    ) -> Store {
        Store {
            name: name.into(),
            holds,
            read,
        }
    }
    let mut stores = vec![
        store(
            model::delivered_frames_beside(Path::new(model::FILE_NAME)),
            "delivered messages",
            model::try_delivered_frames,
        ),
        store(work::FILE_NAME, "the work board", work::try_out),
        store(
            notifications::FILE_NAME,
            "your notifications",
            notifications::try_out,
        ),
        store(candidates::FILE_NAME, "candidates", candidates::try_out),
        store(
            schedules::FILE_NAME,
            "scheduled prompts",
            schedules::try_out,
        ),
        store(
            unfinished::FILE_NAME,
            "the record of your chats",
            unfinished::try_out,
        ),
        store(
            worktree_creation::FILE_NAME,
            "the record of new worktrees",
            worktree_creation::try_out,
        ),
        store(
            crate::chat::runtime::Deliveries::FILE_NAME,
            "the record of sent messages",
            crate::chat::runtime::try_deliveries,
        ),
    ];
    for window in crate::instance::window_database_paths_in(data)? {
        if let Ok(name) = window.strip_prefix(data) {
            stores.push(store(name, "a saved window", window_layout));
        }
    }
    stores.push(store(
        model::FILE_NAME,
        "your projects and agents",
        workspace,
    ));
    Ok(stores)
}

fn empty_directory(directory: &Path) -> io::Result<PathBuf> {
    // The databases refuse a path that leads through a link.
    let directory = directory.canonicalize()?;
    if fs::read_dir(&directory)?.next().is_some() {
        return Err(io::Error::other(format!(
            "{} isn't empty",
            directory.display()
        )));
    }
    secure_file::prepare_private_directory(&directory)?;
    Ok(directory)
}

/// Copies the database at `from`, if there is one, as it is at one moment.
/// Whoever uses it can go on writing.
fn copy_of(from: &Path, to: &Path) -> Result<Option<PathBuf>, String> {
    if !from.try_exists().map_err(|error| error.to_string())? {
        return Ok(None);
    }
    secure_file::prepare_private_sqlite_file(to).map_err(|error| error.to_string())?;
    copy(from, to).map_err(|error| error.to_string())?;
    Ok(Some(to.to_owned()))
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
/// agents with their latest and waiting runs, and automations.
fn read_listed(registry: &model::Registry) -> Result<(), String> {
    registry.subscriber_snapshot()?;
    for agent in registry.agents(None)? {
        if registry.latest_agent_run_state(agent.id)?.is_some() {
            registry.latest_agent_run(agent.id)?;
        }
        registry.waiting_agent_runs(agent.id)?;
    }
    registry.queued_agent_runs()?;
    registry.held_agent_runs()?;
    registry.active_automation_firings()?;
    let mut after = None;
    loop {
        let page = registry.automations(after, usize::MAX)?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        after = Some(last.id);
        for automation in page {
            registry.automation(automation.id)?;
        }
    }
}

fn window_layout(path: &Path) -> Result<(), String> {
    let failed = |error: crate::persistence::StoreError| error.to_string();
    let boot = crate::model::current_boot_id().map_err(|error| error.to_string())?;
    let store = crate::persistence::StateStore::open(path, boot).map_err(failed)?;
    store.load_window_view().map_err(failed)?;
    for workspace in store.list_workspaces().map_err(failed)? {
        store
            .load_workspace_restored(workspace.id, None)
            .map_err(failed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
