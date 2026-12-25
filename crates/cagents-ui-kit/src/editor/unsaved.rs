//! Copies of edits no file holds yet, so a crash, a power cut or a killed
//! window doesn't take them.
//!
//! Autosave writes an edit to its own file once typing pauses. Until then, or
//! where it is off or paused because the reader has something to decide, the
//! text is only in memory; this keeps a private copy of it on this computer
//! until it is saved or given up. Each running process has a directory of its own, held
//! by a lock, so a copy whose process is gone is one nobody can save any
//! more: opening its file again brings the text back, as edits the reader
//! decides about.
//!
//! The records of saves under way are kept here too, for the next start to
//! clear up after one that was cut short: see [`super::retained_save`].

use std::{
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, SystemTime},
};

use super::MAX_EDITABLE_FILE_BYTES;
use crate::repository_widget::text_editor::TextSnapshot;

/// How long typing goes on between two copies of it.
const COPY_INTERVAL: Duration = Duration::from_secs(2);
/// How long at most a copy that failed, as on a full disk, waits to be tried
/// again.
const LONGEST_RETRY: Duration = Duration::from_secs(60);
/// How long a copy waits for its file to be opened again.
const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// How old an empty directory is before it is taken for a finished
/// process's rather than one about to be locked.
const SETTLED_AFTER: Duration = Duration::from_secs(60 * 60);
const LOCK: &str = "lock";
/// What the name of every save's record starts with. A copy's starts with a
/// hash, so neither is taken for the other.
const RECORD: &str = "save-";
/// What the name of a copy starts with until all of it is written.
const UNFINISHED: &str = "unfinished-";

static STORE: OnceLock<Store> = OnceLock::new();
/// What the person is still to be told about saves that were cut short.
static NOTICES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keeps this process's copies under `directory`. Until this is called, none
/// are kept. Meanwhile the thread it answers clears up after saves that were
/// cut short, for [`take_notice`] to tell about, and removes copies nobody
/// came back for.
pub fn keep_in(directory: PathBuf) -> Option<std::thread::JoinHandle<()>> {
    STORE.set(Store::new(directory)).ok()?;
    std::thread::Builder::new()
        .name("unsaved-copies".into())
        .spawn(|| {
            let store = STORE.get().expect("just set");
            // First, as pruning gives up the records of old saves as well.
            let left = super::retained_save::settle(&store.records());
            lock(&NOTICES).extend(left);
            store.prune();
        })
        .inspect_err(|error| tracing::warn!(%error, "could not look for old unsaved copies"))
        .ok()
}

/// Something the person is to be told about what an earlier run left, once.
pub fn take_notice() -> Option<String> {
    lock(&NOTICES).pop()
}

/// Keeps the record of a save that `record` makes, until the caller removes
/// it. None is made where no copies are kept either.
pub(super) fn keep_record(
    record: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Option<PathBuf>> {
    #[cfg(test)]
    let store = TEST_STORE.get().or_else(|| STORE.get());
    #[cfg(not(test))]
    let store = STORE.get();
    let Some(store) = store else {
        return Ok(None);
    };
    let record = record()?;
    let path = store
        .session()?
        .join(format!("{RECORD}{}", uuid::Uuid::new_v4()));
    let mut file = private_file(&path)?;
    file.write_all(&record)
        .and_then(|()| file.sync_all())
        .inspect_err(|_| remove(&path))?;
    Ok(Some(path))
}

#[cfg(test)]
std::thread_local! {
    /// Where this thread's saves keep their records instead of [`STORE`].
    static TEST_STORE: std::cell::Cell<Option<&'static Store>> =
        const { std::cell::Cell::new(None) };
}

/// The newest text a finished process left unsaved for `file`.
pub(crate) fn find(file: &Path) -> Option<Recovered> {
    STORE.get()?.find(file)
}

/// Unsaved text found again, and the copy it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub(crate) text: String,
    /// The version of the file the text was an edit of.
    pub(crate) base: blake3::Hash,
    copy: PathBuf,
}

impl Recovered {
    /// Removes the copy, whose text the file already holds.
    pub(crate) fn discard(self) {
        remove(&self.copy);
    }
}

pub(super) struct Store {
    directory: PathBuf,
    session: Mutex<Option<Session>>,
}

/// This process's own directory, for as long as it holds the lock.
struct Session {
    directory: PathBuf,
    _lock: File,
}

impl Store {
    fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            session: Mutex::new(None),
        }
    }

    /// This process's directory, made when it first has something to keep.
    fn session(&self) -> io::Result<PathBuf> {
        let mut session = lock(&self.session);
        if let Some(session) = &*session {
            return Ok(session.directory.clone());
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        let directory = self.directory.join(uuid::Uuid::new_v4().to_string());
        DirBuilder::new().mode(0o700).create(&directory)?;
        let held = private_file(&directory.join(LOCK))
            .and_then(|held| {
                // Free but for the moment another process takes to look at it.
                held.lock()?;
                Ok(held)
            })
            .inspect_err(|_| {
                // Nobody would take it for a finished process's.
                remove(&directory.join(LOCK));
                let _ = fs::remove_dir(&directory);
            })?;
        *session = Some(Session {
            directory: directory.clone(),
            _lock: held,
        });
        Ok(directory)
    }

    /// The directories whose processes are gone.
    fn abandoned(&self) -> impl Iterator<Item = PathBuf> {
        fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|directory| {
                // Without a lock file it was never finished being made.
                // Shared, as several files opened at once all look here, and
                // must not take each other for the process that is gone.
                File::open(directory.join(LOCK)).is_ok_and(|held| held.try_lock_shared().is_ok())
            })
    }

    /// The records of saves whose processes are gone.
    pub(super) fn records(&self) -> Vec<PathBuf> {
        self.abandoned()
            .flat_map(|directory| copies(&directory))
            .map(|(_, path)| path)
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.as_bytes().starts_with(RECORD.as_bytes()))
            })
            .collect()
    }

    fn find(&self, file: &Path) -> Option<Recovered> {
        let prefix = copy_prefix(file);
        let mut found: Vec<_> = self
            .abandoned()
            .flat_map(|directory| copies(&directory))
            .filter_map(|(written, copy)| {
                let base = copy
                    .file_name()?
                    .to_str()?
                    .strip_prefix(&prefix)?
                    .split_once('-')?
                    .0;
                let base = blake3::Hash::from_hex(base).ok()?;
                Some((written, copy, base))
            })
            .collect();
        found.sort_unstable_by(|left, right| (right.0, &right.1).cmp(&(left.0, &left.1)));
        // One that can't be read doesn't hide an older one that can.
        found.into_iter().find_map(|(_, copy, base)| {
            let mut text = String::new();
            File::open(&copy)
                .and_then(|file| {
                    file.take(MAX_EDITABLE_FILE_BYTES + 1)
                        .read_to_string(&mut text)
                })
                .inspect_err(|error| tracing::warn!(%error, "could not read an unsaved copy"))
                .ok()?;
            (text.len() as u64 <= MAX_EDITABLE_FILE_BYTES).then_some(Recovered { text, base, copy })
        })
    }

    /// Removes copies and records nobody came back for, and the directories
    /// left empty.
    fn prune(&self) {
        let now = SystemTime::now();
        let older = |time: SystemTime, than| now.duration_since(time).is_ok_and(|age| age > than);
        for directory in self.abandoned() {
            let mut kept = false;
            // Its process ended while writing them, so nothing finishes them.
            for (_, unfinished) in entries(&directory).filter(|(name, _)| is_unfinished(name)) {
                remove(&unfinished);
            }
            for (written, copy) in copies(&directory) {
                if older(written, KEPT_FOR) {
                    remove(&copy);
                } else {
                    kept = true;
                }
            }
            let settled = fs::metadata(&directory)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| older(modified, SETTLED_AFTER));
            if !kept && settled {
                remove(&directory.join(LOCK));
                let _ = fs::remove_dir(&directory);
            }
        }
    }
}

#[cfg(test)]
impl Store {
    pub(super) fn for_test(directory: PathBuf) -> &'static Self {
        Box::leak(Box::new(Self::new(directory)))
    }

    /// Keeps the records of this thread's saves here until the guard drops.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub(super) fn keep_this_threads_records(&'static self) -> impl Drop {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_STORE.set(None);
            }
        }
        TEST_STORE.set(Some(self));
        Reset
    }

    /// Ends the process the store stands for, which lets its lock go. A child
    /// another test is starting holds every open file until it runs its
    /// program, so closing the lock file alone could leave it held.
    pub(super) fn end(&self) {
        let ended = lock(&self.session).take();
        if let Some(Session { _lock: held, .. }) = ended {
            held.unlock().unwrap();
        }
    }
}

/// The finished copies and the records of saves in one process's directory,
/// with when each was made.
fn copies(directory: &Path) -> Vec<(SystemTime, PathBuf)> {
    entries(directory)
        .filter(|(name, _)| name != LOCK && !is_unfinished(name))
        .filter_map(|(_, path)| {
            let written = fs::symlink_metadata(&path).ok()?.modified().ok()?;
            Some((written, path))
        })
        .collect()
}

/// The names and paths of what is in one process's directory.
fn entries(directory: &Path) -> impl Iterator<Item = (OsString, PathBuf)> + use<> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| (entry.file_name(), entry.path()))
}

fn is_unfinished(name: &OsStr) -> bool {
    name.as_bytes().starts_with(UNFINISHED.as_bytes())
}

/// What the names of every copy of `file` start with. The version of the file
/// the copy is an edit of comes next.
fn copy_prefix(file: &Path) -> String {
    format!("{}-", blake3::hash(file.as_os_str().as_bytes()).to_hex())
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn remove(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "could not remove an unsaved copy");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The copy one open buffer keeps of its unsaved text.
///
/// Dropping it leaves the copy: a buffer that goes away while it holds edits
/// nobody saved or gave up went with its process.
#[derive(Default)]
pub(crate) struct UnsavedCopy(Arc<Mutex<Copy>>);

#[derive(Default)]
struct Copy {
    /// The text last asked for.
    asked: Option<Asked>,
    /// The text to write next, and what it is a copy of, while a write is
    /// due or running.
    next: Option<(Asked, TextSnapshot)>,
    writing: bool,
    /// Counts the times the copy was given up, so a write that was running
    /// meanwhile puts nothing back.
    cleared: u64,
    written: Option<PathBuf>,
    /// The copy this text was recovered from, kept until this buffer has its
    /// own.
    recovered: Option<PathBuf>,
}

/// One state of a buffer's text, and the file it belongs to, which can move
/// while the buffer holds it.
#[derive(Clone, PartialEq, Eq)]
struct Asked {
    file: PathBuf,
    /// The version of the file the text is an edit of.
    base: blake3::Hash,
    /// The byte order mark a save puts before the text, or nothing.
    mark: &'static str,
    revision: u64,
}

impl UnsavedCopy {
    /// The copy of a buffer whose text was just recovered.
    pub(crate) fn recovered(from: Recovered) -> Self {
        Self(Arc::new(Mutex::new(Copy {
            recovered: Some(from.copy),
            ..Copy::default()
        })))
    }

    /// Keeps `text`, the buffer of `file` at `revision` made from the version
    /// `base` of it and saved after `mark`, answering the work that writes it
    /// unless some is under way already, which then takes this text.
    pub(crate) fn keep(
        &self,
        file: &Path,
        base: blake3::Hash,
        mark: &'static str,
        revision: u64,
        text: impl FnOnce() -> TextSnapshot,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        self.keep_with(STORE.get()?, file, base, mark, revision, text)
    }

    fn keep_with(
        &self,
        store: &'static Store,
        file: &Path,
        base: blake3::Hash,
        mark: &'static str,
        revision: u64,
        text: impl FnOnce() -> TextSnapshot,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        let mut copy = lock(&self.0);
        if copy.asked.as_ref().is_some_and(|asked| {
            asked.revision == revision && asked.base == base && asked.file == file
        }) {
            return None;
        }
        let asked = Asked {
            file: file.to_owned(),
            base,
            mark,
            revision,
        };
        copy.asked = Some(asked.clone());
        copy.next = Some((asked, text().without_cached_text()));
        if std::mem::replace(&mut copy.writing, true) {
            return None;
        }
        drop(copy);
        let shared = self.0.clone();
        Some(async move {
            let mut wait = COPY_INTERVAL;
            loop {
                tokio::time::sleep(wait).await;
                let writes = shared.clone();
                let written = tokio::task::spawn_blocking(move || write_next(store, &writes)).await;
                wait = match written {
                    Ok(Turn::Done) => COPY_INTERVAL,
                    Ok(Turn::Failed) => (wait * 2).min(LONGEST_RETRY),
                    Ok(Turn::NothingLeft) => break,
                    Err(error) => {
                        tracing::warn!(%error, "could not keep a copy of unsaved text");
                        // Left for the next edit to start again.
                        let mut copy = lock(&shared);
                        copy.asked = None;
                        copy.writing = false;
                        break;
                    }
                };
            }
        })
    }

    /// Removes the copy: the text is saved, or the reader gave it up.
    pub(crate) fn clear(&self) {
        let mut copy = lock(&self.0);
        copy.asked = None;
        copy.next = None;
        copy.cleared += 1;
        for path in [copy.written.take(), copy.recovered.take()]
            .into_iter()
            .flatten()
        {
            remove(&path);
        }
    }
}

/// Leaves the directory of a process that is gone under `directory`.
#[cfg(any(test, feature = "test-support"))]
fn abandoned_for_test(directory: &Path) -> PathBuf {
    let session = directory.join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().recursive(true).create(&session).unwrap();
    private_file(&session.join(LOCK)).unwrap();
    session
}

/// Leaves `record` under `directory` as a process that is gone would.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn leave_record_for_test(directory: &Path, record: &[u8]) {
    let path = abandoned_for_test(directory).join(format!("{RECORD}left"));
    private_file(&path)
        .and_then(|mut file| file.write_all(record))
        .unwrap();
}

/// Leaves `text`, an edit of `base`, for `file` under `directory` as a process
/// that is gone would.
#[cfg(test)]
pub(crate) fn leave_for_test(directory: &Path, file: &Path, base: &str, text: &str) {
    let copy = abandoned_for_test(directory).join(format!(
        "{}{}-1",
        copy_prefix(file),
        blake3::hash(base.as_bytes()).to_hex()
    ));
    private_file(&copy)
        .and_then(|mut copy| copy.write_all(text.as_bytes()))
        .unwrap();
}

/// What became of one turn at writing.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Done,
    /// The text is still to be written.
    Failed,
    NothingLeft,
}

/// Puts all of `text` on disk in `directory` after its `mark`, not yet as
/// anybody's copy.
fn write_unfinished(directory: &Path, mark: &str, text: &str) -> io::Result<PathBuf> {
    let path = directory.join(format!("{UNFINISHED}{}", uuid::Uuid::new_v4()));
    let mut file = private_file(&path)?;
    file.write_all(mark.as_bytes())
        .and_then(|()| file.write_all(text.as_bytes()))
        .and_then(|()| file.sync_all())
        .inspect_err(|_| remove(&path))?;
    Ok(path)
}

/// Writes the newest text asked for.
fn write_next(store: &Store, shared: &Mutex<Copy>) -> Turn {
    let (asked, text, cleared) = {
        let mut copy = lock(shared);
        let Some((asked, text)) = copy.next.take() else {
            copy.writing = false;
            return Turn::NothingLeft;
        };
        (asked, text, copy.cleared)
    };
    // Written beside the last copy, which is only removed once this one is
    // whole and has its name: a crash at any point leaves one of them.
    let written = store.session().and_then(|directory| {
        let unfinished = write_unfinished(&directory, asked.mark, &text.text())?;
        let path = directory.join(format!(
            "{}{}-{}",
            copy_prefix(&asked.file),
            asked.base.to_hex(),
            uuid::Uuid::new_v4()
        ));
        fs::rename(&unfinished, &path).inspect_err(|_| remove(&unfinished))?;
        // Not every filesystem can do this, and the copy is whole without it.
        if let Err(error) = File::open(&directory).and_then(|directory| directory.sync_all()) {
            tracing::debug!(%error, "could not sync the directory of unsaved copies");
        }
        Ok(path)
    });
    let path = match written {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, "could not keep a copy of unsaved text");
            let mut copy = lock(shared);
            if copy.cleared == cleared && copy.next.is_none() {
                copy.next = Some((asked, text));
            }
            return Turn::Failed;
        }
    };
    let mut copy = lock(shared);
    if copy.cleared != cleared {
        remove(&path);
        return Turn::Done;
    }
    for older in [copy.written.replace(path), copy.recovered.take()]
        .into_iter()
        .flatten()
    {
        remove(&older);
    }
    Turn::Done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_widget::text_editor::Content;

    fn snapshot(text: &str) -> TextSnapshot {
        Content::<cosmic::Renderer>::with_text(text).text_snapshot()
    }

    fn store(directory: &Path) -> &'static Store {
        Store::for_test(directory.join("unsaved"))
    }

    fn version(text: &str) -> blake3::Hash {
        blake3::hash(text.as_bytes())
    }

    /// Asks for `text` to be kept and writes it, as the timer would.
    fn keep(copy: &UnsavedCopy, store: &'static Store, file: &Path, revision: u64, text: &str) {
        let _work = copy.keep_with(store, file, version("base"), "", revision, || {
            snapshot(text)
        });
        assert_eq!(write_next(store, &copy.0), Turn::Done);
    }

    #[test]
    fn unsaved_text_comes_back_once_its_process_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = Path::new("/project/notes.txt");
        let copy = UnsavedCopy::default();
        keep(&copy, before, file, 1, "first");
        keep(&copy, before, file, 2, "second");
        assert_eq!(after.find(file), None, "its window can still save it");

        before.end();
        let found = after.find(file).expect("the unsaved text");
        assert_eq!(found.text, "second");
        assert_eq!(found.base, version("base"));
        // Files opened together look for theirs at the same time.
        let looking = File::open(found.copy.with_file_name(LOCK)).unwrap();
        looking.try_lock_shared().unwrap();
        assert_eq!(after.find(file).as_ref(), Some(&found));
        drop(looking);
        assert_eq!(after.find(Path::new("/project/other.txt")), None);
        assert_eq!(
            copies(found.copy.parent().unwrap()).len(),
            1,
            "only the newest text is kept"
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(&found.copy).unwrap().permissions(),
        );
        assert_eq!(mode & 0o077, 0, "nobody else reads it");

        // The window that takes it over holds it until its own copy is
        // written, and then only that one is left.
        let recovered = UnsavedCopy::recovered(found.clone());
        assert!(found.copy.exists());
        keep(&recovered, after, file, 1, "second, and more");
        assert!(!found.copy.exists());
        after.end();
        let last = store(root.path()).find(file).unwrap();
        assert_eq!(last.text, "second, and more");
        recovered.clear();
        assert_eq!(store(root.path()).find(file), None);
    }

    /// Whatever a crash cut off, the last whole copy is what comes back.
    #[test]
    fn a_copy_cut_off_by_a_crash_hides_no_whole_one() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = Path::new("/project/notes.txt");
        keep(&UnsavedCopy::default(), before, file, 1, "all of it");
        before.end();
        let whole = after.find(file).unwrap();

        let unfinished = write_unfinished(whole.copy.parent().unwrap(), "", "all o").unwrap();
        assert_eq!(after.find(file).as_ref(), Some(&whole));

        // Newer and under its own name, but cut inside a letter.
        let broken = whole.copy.with_file_name(format!(
            "{}{}-1",
            copy_prefix(file),
            version("base").to_hex()
        ));
        fs::write(&broken, [0xc3]).unwrap();
        File::options()
            .write(true)
            .open(&broken)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        assert_eq!(after.find(file).as_ref(), Some(&whole));

        after.prune();
        assert!(!unfinished.exists(), "nobody finishes it");
        assert_eq!(after.find(file).as_ref(), Some(&whole));
    }

    #[test]
    fn text_saved_while_its_copy_is_written_leaves_none() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = Path::new("/project/notes.txt");
        let copy = UnsavedCopy::default();
        let _work = copy.keep_with(before, file, version("base"), "", 1, || snapshot("typed"));
        assert!(
            copy.keep_with(before, file, version("base"), "", 1, || unreachable!(
                "already asked for"
            ))
            .is_none()
        );
        copy.clear();
        assert_eq!(write_next(before, &copy.0), Turn::NothingLeft);
        before.end();
        assert_eq!(after.find(file), None);
    }

    #[test]
    fn text_that_could_not_be_copied_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = Path::new("/project/notes.txt");
        // Something else stands where the copies go.
        fs::write(&before.directory, "").unwrap();
        let copy = UnsavedCopy::default();
        let _work = copy.keep_with(before, file, version("base"), "", 1, || snapshot("typed"));
        assert_eq!(write_next(before, &copy.0), Turn::Failed);
        fs::remove_file(&before.directory).unwrap();
        assert_eq!(write_next(before, &copy.0), Turn::Done);
        before.end();
        assert_eq!(after.find(file).unwrap().text, "typed");
    }

    #[test]
    fn a_copy_follows_its_file_when_it_moves() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let (old, new) = (Path::new("/project/old"), Path::new("/project/new"));
        let copy = UnsavedCopy::default();
        keep(&copy, before, old, 1, "typed");
        // Nothing was typed since, and a write may be under way.
        keep(&copy, before, new, 1, "typed");
        before.end();
        assert_eq!(after.find(old), None);
        assert_eq!(after.find(new).unwrap().text, "typed");
    }

    #[test]
    fn copies_nobody_came_back_for_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let (old, recent) = (Path::new("/old"), Path::new("/recent"));
        let (first, second) = (UnsavedCopy::default(), UnsavedCopy::default());
        keep(&first, before, old, 1, "old");
        keep(&second, before, recent, 1, "recent");
        before.end();
        let found = after.find(old).unwrap();
        File::options()
            .write(true)
            .open(&found.copy)
            .unwrap()
            .set_modified(SystemTime::now() - KEPT_FOR - Duration::from_secs(60))
            .unwrap();
        after.prune();
        assert_eq!(after.find(old), None);
        assert_eq!(after.find(recent).unwrap().text, "recent");
    }
}
