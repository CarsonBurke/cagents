//! Files that a window's [carried](super::Carried) values name: what a person
//! put into it that is too large for a value and that nothing else has yet,
//! such as a picture pasted for a chat on another computer.
//!
//! Each is named after what it holds, so the same picture twice is one file.
//! It is whole and on disk before anything can name it, and it goes when no
//! value names it and this process has let go of it.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use rusqlite::OpenFlags;

use super::{
    Carried, CarriedBarrier, Result,
    carried::{check_schema, connect},
    prepare_private_directory,
};
use crate::{digest::sha256_hex, secure_file};

/// Where they are, beside the window's store.
const DIRECTORY: &str = "carried";

/// How long removing files waits for the values that name them to be on disk.
/// What is left over goes with the next ones.
const PATIENCE: Duration = Duration::from_secs(10);

/// The files beside a window's store.
#[derive(Clone)]
pub struct CarriedFiles(Arc<Shared>);

struct Shared {
    database: PathBuf,
    directory: PathBuf,
    /// Those this process kept or found, some of which it may have let go of
    /// since. Held while one is written or removed.
    held: Mutex<HashMap<String, Weak<Held>>>,
    /// Whether there may be one that nobody has any more.
    let_go: AtomicBool,
}

/// One file, there for as long as a clone of this is.
#[derive(Clone)]
pub struct CarriedFile(Arc<Held>);

struct Held {
    name: String,
    len: u64,
    files: Arc<Shared>,
}

impl std::fmt::Debug for CarriedFiles {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("CarriedFiles")
            .field(&self.0.directory)
            .finish()
    }
}

impl std::fmt::Debug for CarriedFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("CarriedFile")
            .field(&self.0.name)
            .finish()
    }
}

impl CarriedFiles {
    /// Those of the window that `store` saves.
    pub fn beside(store: &super::StateStore) -> Self {
        let directory = store.path.with_file_name(DIRECTORY);
        Self(Arc::new(Shared {
            let_go: AtomicBool::new(fs::symlink_metadata(&directory).is_ok()),
            database: store.path.clone(),
            directory,
            held: Mutex::default(),
        }))
    }

    /// Writes `bytes` to a file that only this person can read, unless they
    /// are in one already. Waits for the disk.
    pub fn keep(&self, bytes: &[u8]) -> io::Result<CarriedFile> {
        let name = sha256_hex(bytes);
        let len = bytes.len() as u64;
        let mut held = self.0.held()?;
        if !self.0.read(&name).is_ok_and(|there| there == bytes) {
            prepare_private_directory(&self.0.directory)?;
            secure_file::replace_private_file(&self.0.directory.join(&name), bytes)?;
        }
        Ok(self.hold(&mut held, name, len))
    }

    /// The file that a value calls `name`, if it is there.
    pub fn find(&self, name: &str) -> Option<CarriedFile> {
        if !is_name(name) {
            return None;
        }
        let mut held = self.0.held().ok()?;
        let len = self.0.len(name)?;
        Some(self.hold(&mut held, name.to_owned(), len))
    }

    fn hold(&self, held: &mut HashMap<String, Weak<Held>>, name: String, len: u64) -> CarriedFile {
        if let Some(file) = held.get(&name).and_then(Weak::upgrade) {
            return CarriedFile(file);
        }
        let file = Arc::new(Held {
            name: name.clone(),
            len,
            files: Arc::clone(&self.0),
        });
        held.insert(name, Arc::downgrade(&file));
        CarriedFile(file)
    }

    /// Removes, on a thread of its own, what no value names any more and this
    /// process has let go of. `carried` are the window's values. Costs nothing
    /// while there is no such file.
    pub fn clean_up(&self, carried: impl FnOnce() -> CarriedBarrier) {
        if !self.0.let_go.swap(false, Ordering::AcqRel) {
            return;
        }
        let (files, carried) = (Arc::clone(&self.0), carried());
        let spawned = thread::Builder::new()
            .name("cagents-carried-files".into())
            .spawn(move || {
                if let Err(error) = files.clean_up(&carried) {
                    tracing::warn!(%error, "could not remove files that a window no longer carries");
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start removing files that a window no longer carries");
        }
    }
}

impl CarriedFile {
    /// What a value calls it.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn len(&self) -> u64 {
        self.0.len
    }

    pub fn is_empty(&self) -> bool {
        self.0.len == 0
    }

    /// What it holds. If that is no longer what was put in, this fails with
    /// [`io::ErrorKind::InvalidData`].
    pub fn read(&self) -> io::Result<Vec<u8>> {
        self.0.files.read(&self.0.name)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.files.let_go.store(true, Ordering::Release);
    }
}

impl Shared {
    fn held(&self) -> io::Result<MutexGuard<'_, HashMap<String, Weak<Held>>>> {
        self.held
            .lock()
            .map_err(|_| io::Error::other("the window's files are in an unknown state"))
    }

    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        use std::io::Read;

        let path = self.directory.join(name);
        let (mut file, _) = secure_file::open_owned_regular_file_readonly(&path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if sha256_hex(&bytes) == name {
            Ok(bytes)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is damaged", path.display()),
            ))
        }
    }

    /// How long the file `name` is, if there is one.
    fn len(&self, name: &str) -> Option<u64> {
        match fs::symlink_metadata(self.directory.join(name)) {
            Ok(file) => file.is_file().then_some(file.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            // It may well be there, and reading it says what is wrong.
            Err(_) => Some(0),
        }
    }

    fn clean_up(&self, carried: &CarriedBarrier) -> Result<()> {
        let let_go = {
            let mut held = self.held()?;
            held.retain(|_, file| file.strong_count() > 0);
            let entries = match fs::read_dir(&self.directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                entries => entries?,
            };
            let mut names = Vec::new();
            for entry in entries {
                if let Ok(name) = entry?.file_name().into_string()
                    && is_ours(&name)
                    && !held.contains_key(&name)
                {
                    names.push(name);
                }
            }
            names
        };
        // Whatever named one of them did so while somebody still held it, so
        // it was handed over by now.
        if let_go.is_empty() || !carried.flush(PATIENCE) {
            return Ok(());
        }
        let named = carried_names(&self.database, &let_go)?;
        let held = self.held()?;
        for name in let_go {
            // One that is held again, even if only for a moment, may be named
            // by what was handed over since.
            if named.contains(&name) || held.contains_key(&name) {
                continue;
            }
            // One that stays is tried again with the next.
            match fs::remove_file(self.directory.join(name)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    tracing::warn!(%error, "could not remove a file that a window no longer carries");
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Which of `names` stand in what `database`'s window carries, in a value of
/// any version.
fn carried_names(database: &Path, names: &[String]) -> Result<HashSet<String>> {
    let path = Carried::path_beside(database);
    let connection = connect(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    check_schema(&connection)?;
    let mut stands =
        connection.prepare("SELECT EXISTS(SELECT 1 FROM carried WHERE instr(value, ?1))")?;
    let mut found = HashSet::new();
    for name in names {
        if stands.query_row([name], |row| row.get(0))? {
            found.insert(name.clone());
        }
    }
    Ok(found)
}

/// Whether `name` is one that [`CarriedFiles::keep`] gives, and so no path to
/// somewhere else.
fn is_name(name: &str) -> bool {
    name.len() == 64 && (name.bytes()).all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is that of a file kept here, or of what a process left that
/// was killed as it wrote one.
fn is_ours(name: &str) -> bool {
    let unfinished = (name.strip_prefix('.')).and_then(|name| name.strip_suffix(".cagents-new"));
    is_name(unfinished.unwrap_or(name))
}

#[cfg(test)]
mod tests {
    use super::{
        super::{CarriedKey, StateStore},
        *,
    };
    use crate::model::{BootId, CardId, WorkspaceId};
    use std::os::unix::fs::PermissionsExt;

    const FACETS: &[&str] = &["known"];

    struct Window {
        store: StateStore,
        id: WorkspaceId,
        directory: tempfile::TempDir,
    }

    impl Window {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            Self {
                store: StateStore::open(database, BootId::new("test")).unwrap(),
                id: WorkspaceId::new(),
                directory,
            }
        }

        fn carried(&self, facets: &[&'static str]) -> Carried {
            Carried::open(&self.store, self.id, facets).0.unwrap()
        }

        fn files(&self) -> CarriedFiles {
            CarriedFiles::beside(&self.store)
        }

        fn directory(&self) -> PathBuf {
            self.directory.path().join(DIRECTORY)
        }

        fn names(&self) -> Vec<String> {
            let Ok(entries) = fs::read_dir(self.directory()) else {
                return Vec::new();
            };
            let mut names: Vec<_> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort_unstable();
            names
        }
    }

    #[test]
    fn a_file_is_private_and_there_for_the_next_process() {
        let window = Window::new();
        let files = window.files();
        let kept = files.keep(b"a picture").unwrap();
        assert_eq!(files.keep(b"a picture").unwrap().name(), kept.name());
        let name = kept.name().to_owned();
        assert_eq!(window.names(), [name.as_str()]);
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&window.directory()), 0o700);
        assert_eq!(mode(&window.directory().join(&name)), 0o600);
        drop((kept, files));

        let next = window.files();
        let found = next.find(&name).unwrap();
        assert_eq!((found.len(), found.is_empty()), (9, false));
        assert_eq!(found.read().unwrap(), b"a picture");
        assert!(next.find("../sessions.sqlite3").is_none());
        assert!(next.find(&sha256_hex(b"another")).is_none());

        // A full disk or a person can leave something else under that name.
        fs::write(window.directory().join(&name), b"a pixture").unwrap();
        assert!(found.read().is_err());
        next.keep(b"a picture").unwrap();
        assert_eq!(found.read().unwrap(), b"a picture");
        drop((found, next));

        // It may have been cut short before this process saw it.
        fs::write(window.directory().join(&name), b"a pi").unwrap();
        let next = window.files();
        let found = next.find(&name).unwrap();
        let error = found.read().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        next.keep(b"a picture").unwrap();
        assert_eq!(found.read().unwrap(), b"a picture");
    }

    /// Only what nothing has any more goes: not what this process holds, nor
    /// what any version's value names, nor what is about to be written.
    #[test]
    fn a_file_goes_with_the_last_that_has_it() {
        let window = Window::new();
        let card = CarriedKey::Card(CardId::new());
        let named_by_another = {
            let newer = window.carried(&["known", "newer"]);
            let kept = window.files().keep(b"newer").unwrap();
            newer.keep(card, "newer", &[kept.name()]);
            kept.name().to_owned()
        };
        let half = format!(".{}.cagents-new", sha256_hex(b"half"));
        fs::write(window.directory().join(half), b"ha").unwrap();
        let orphan = window.files().keep(b"orphan").unwrap().name().to_owned();
        // Nobody knows whose that is.
        fs::write(window.directory().join("notes.txt"), b"notes").unwrap();
        assert_eq!(window.names().len(), 4);

        let carried = window.carried(FACETS);
        let files = window.files();
        let clean = || files.0.clean_up(&carried.barrier()).unwrap();
        let [held, named] = ["held", "named"].map(|text| files.keep(text.as_bytes()).unwrap());
        // Handed over, but not yet on disk.
        carried.hold();
        carried.keep(card, "known", &named.name());
        let named = {
            let name = named.name().to_owned();
            drop(named);
            name
        };
        carried.release();
        clean();
        let mut left = vec![
            held.name(),
            named.as_str(),
            named_by_another.as_str(),
            "notes.txt",
        ];
        left.sort_unstable();
        assert_eq!(window.names(), left);
        assert!(!left.contains(&orphan.as_str()));

        drop(held);
        carried.forget(card, "known");
        clean();
        assert_eq!(window.names(), [named_by_another.as_str(), "notes.txt"]);
    }

    #[test]
    fn nothing_is_removed_while_the_values_are_not_on_disk() {
        let window = Window::new();
        let carried = window.carried(FACETS);
        let barrier = carried.barrier();
        let files = window.files();
        let name = files.keep(b"a picture").unwrap().name().to_owned();
        let database =
            rusqlite::Connection::open(window.directory.path().join("carried.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER full BEFORE UPDATE ON progress
                 BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
            )
            .unwrap();
        carried.keep(CarriedKey::Window, "known", &name);
        files.0.clean_up(&barrier).unwrap();
        assert_eq!(window.names(), [name]);
    }

    #[test]
    fn letting_go_of_a_file_is_what_starts_a_clean_up() {
        let window = Window::new();
        let carried = window.carried(FACETS);
        let files = window.files();
        let started = || files.0.let_go.load(Ordering::Acquire);
        assert!(!started(), "there is no file yet");
        let kept = files.keep(b"a picture").unwrap();
        let clone = kept.clone();
        drop(kept);
        assert!(!started());
        drop(clone);
        assert!(started());
        files.clean_up(|| carried.barrier());
        assert!(!started());
        // What an earlier process left may be nobody's.
        assert!(window.files().0.let_go.load(Ordering::Acquire));
    }
}
