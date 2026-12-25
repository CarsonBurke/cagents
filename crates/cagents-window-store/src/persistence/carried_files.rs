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
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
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
    /// Coordinates clean-up threads with lending the window to another program.
    cleanup: (Mutex<Cleanup>, Condvar),
}

#[derive(Default)]
struct Cleanup {
    /// How many clean-up threads are running now.
    running: usize,
    /// Whether another program may hold the window's files, so nothing here
    /// removes any until they are taken back.
    lent: bool,
    /// Whether a clean-up was skipped or cut short while lent.
    missed: bool,
}

/// Carried files lent to another program; see [`CarriedFiles::lend`].
pub struct LentCarriedFiles(Arc<Shared>);

impl std::fmt::Debug for LentCarriedFiles {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("LentCarriedFiles")
            .field(&self.0.directory)
            .finish()
    }
}

impl LentCarriedFiles {
    /// Allows clean-up again after this program keeps the window, re-arming
    /// any clean-up that was skipped or cut short while lent.
    pub fn take_back(self) {
        let (lock, _) = &self.0.cleanup;
        if let Ok(mut cleanup) = lock.lock() {
            cleanup.lent = false;
            if std::mem::take(&mut cleanup.missed) {
                self.0.let_go.store(true, Ordering::Release);
            }
        }
    }
}

struct FinishCleanup(Arc<Shared>);

impl Drop for FinishCleanup {
    fn drop(&mut self) {
        let (lock, done) = &self.0.cleanup;
        if let Ok(mut cleanup) = lock.lock() {
            cleanup.running -= 1;
            if cleanup.running == 0 {
                done.notify_all();
            }
        }
    }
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
            cleanup: Default::default(),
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
        {
            let Ok(mut cleanup) = self.0.cleanup.0.lock() else {
                return;
            };
            if cleanup.lent {
                cleanup.missed = true;
                return;
            }
            cleanup.running += 1;
        }
        let finish = FinishCleanup(Arc::clone(&self.0));
        let (files, carried) = (Arc::clone(&self.0), carried());
        let spawned = thread::Builder::new()
            .name("cagents-carried-files".into())
            .spawn(move || {
                let _finish = finish;
                if let Err(error) = files.clean_up(&carried) {
                    tracing::warn!(%error, "could not remove files that a window no longer carries");
                }
            });
        if let Err(error) = spawned {
            self.0.let_go.store(true, Ordering::Release);
            tracing::warn!(%error, "could not start removing files that a window no longer carries");
        }
    }

    /// Stops clean-up and waits up to `limit` for any clean-up thread in
    /// flight to finish, before another program may hold files in the same
    /// directory. Dropping the returned guard leaves clean-up stopped for the
    /// rest of the process.
    pub fn lend(&self, limit: Duration) -> Option<LentCarriedFiles> {
        let deadline = Instant::now() + limit;
        let (lock, done) = &self.0.cleanup;
        let Ok(mut cleanup) = lock.lock() else {
            return None;
        };
        if cleanup.lent {
            return None;
        }
        cleanup.lent = true;
        while cleanup.running > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                cleanup.lent = false;
                if std::mem::take(&mut cleanup.missed) {
                    self.0.let_go.store(true, Ordering::Release);
                }
                return None;
            }
            match done.wait_timeout(cleanup, left) {
                Ok((next, _)) => cleanup = next,
                Err(_) => return None,
            }
        }
        Some(LentCarriedFiles(Arc::clone(&self.0)))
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

    fn mark_missed_if_lent(&self) -> bool {
        let Ok(mut cleanup) = self.cleanup.0.lock() else {
            return true;
        };
        if cleanup.lent {
            cleanup.missed = true;
            return true;
        }
        false
    }

    fn clean_up(&self, carried: &CarriedBarrier) -> Result<()> {
        if self.mark_missed_if_lent() {
            return Ok(());
        }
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
        if let_go.is_empty() {
            return Ok(());
        }
        // Whatever named one of them did so while somebody still held it, so
        // it was handed over by now.
        if !carried.flush(PATIENCE) {
            self.mark_missed_if_lent();
            return Ok(());
        }
        let named = carried_names(&self.database, &let_go)?;
        let held = self.held()?;
        for name in let_go {
            if self.mark_missed_if_lent() {
                return Ok(());
            }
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

    #[test]
    fn lent_files_are_not_cleaned_up_until_taken_back() {
        let window = Window::new();
        let carried = window.carried(FACETS);
        let old_files = window.files();
        let orphan = old_files.keep(b"orphan").unwrap();
        let orphan_name = orphan.name().to_owned();
        drop(orphan);

        let lent_files = old_files
            .lend(Duration::from_secs(5))
            .expect("lent carried files");
        // The next program keeps a file of its own, held only in memory so far.
        let next_files = window.files();
        let next_held = next_files.keep(b"next program's picture").unwrap();
        let next_name = next_held.name().to_owned();

        // While lent, neither spawning clean_up nor running it directly deletes
        // any file.
        old_files.clean_up(|| carried.barrier());
        old_files.0.clean_up(&carried.barrier()).unwrap();
        let mut expected = vec![orphan_name, next_name];
        expected.sort_unstable();
        assert_eq!(window.names(), expected);

        // Once the next program is gone and the old one takes the files back,
        // the skipped clean-up is armed again and removes unreferenced files.
        drop(next_held);
        drop(next_files);
        lent_files.take_back();
        assert!(old_files.0.let_go.load(Ordering::Acquire));
        old_files.0.clean_up(&carried.barrier()).unwrap();
        assert!(window.names().is_empty());
    }

    #[test]
    fn lending_waits_for_an_in_flight_clean_up_to_finish() {
        let window = Window::new();
        let carried = window.carried(FACETS);
        let files = window.files();
        drop(files.keep(b"in flight").unwrap());

        // Hold carried writes so an in-flight clean-up blocks inside `flush`.
        carried.hold();
        carried.keep(CarriedKey::Window, "known", &"pending");
        files.clean_up(|| carried.barrier());

        // Wait until the clean-up thread is running.
        let deadline = Instant::now() + Duration::from_secs(5);
        while files.0.cleanup.0.lock().unwrap().running == 0 {
            assert!(Instant::now() < deadline, "clean-up thread did not start");
            thread::sleep(Duration::from_millis(5));
        }

        // Releasing lets `carried.lend` flush and freeze, which unblocks the
        // clean-up thread so `files.lend` returns with zero clean-up threads
        // running.
        carried.release();
        let lent_carried = carried
            .barrier()
            .lend(Duration::from_secs(5))
            .expect("carried lent");
        let lent_files = files.lend(Duration::from_secs(5)).expect("files lent");
        assert_eq!(files.0.cleanup.0.lock().unwrap().running, 0);
        // Any file added by the next program after `lend` stays untouched.
        let next = window.files().keep(b"after lend").unwrap();
        assert!(window.names().contains(&next.name().to_owned()));
        drop((lent_files, lent_carried));
    }
}
