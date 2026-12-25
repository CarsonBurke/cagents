//! Copies of edits no file holds yet, so a crash, a power cut or a killed
//! window doesn't take them.
//!
//! Autosave writes an edit to its own file once typing pauses. Until then, or
//! where it is off or paused because the reader has something to decide, the
//! text is only in memory; this keeps a private copy of it on this computer
//! until it is saved or given up, wherever the file itself is. Each running
//! process has a directory of its own, held by a lock, so a copy whose process
//! is gone is one nobody can save any more: opening its file again brings the
//! text back, as edits the reader decides about.
//!
//! A copy also stays after a save the disk didn't confirm, as a power cut can
//! undo that. It is then named as an edit of the version it holds itself.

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
/// What the name of a copy starts with until all of it is written.
const UNFINISHED: &str = "unfinished-";

static STORE: OnceLock<Store> = OnceLock::new();

/// Keeps this process's copies under `directory`. Until this is called, none
/// are kept. Copies nobody came back for are removed meanwhile.
pub fn keep_in(directory: PathBuf) {
    if STORE.set(Store::new(directory)).is_err() {
        return;
    }
    let pruning = std::thread::Builder::new()
        .name("unsaved-copies".into())
        .spawn(|| STORE.get().expect("just set").prune());
    if let Err(error) = pruning {
        tracing::warn!(%error, "could not look for old unsaved copies");
    }
}

/// Which file a copy belongs to. The same path is another file on every
/// computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The name of the device the file is on, unless it is on this computer.
    device: Option<String>,
    path: PathBuf,
}

impl Place {
    pub fn new(device: Option<String>, path: PathBuf) -> Self {
        Self { device, path }
    }

    /// What the names of every copy of this file start with. The version of
    /// the file the copy is an edit of comes next.
    fn copy_prefix(&self) -> String {
        let mut name = blake3::Hasher::new();
        if let Some(device) = &self.device {
            // No path holds a zero byte, so none here reads as one there.
            name.update(device.as_bytes()).update(&[0]);
        }
        name.update(self.path.as_os_str().as_bytes());
        format!("{}-", name.finalize().to_hex())
    }
}

/// The text a file holds now, and when that was written. Only this computer's
/// files say when, as another one's clock can't be compared with a copy's.
type OnDisk<'a> = (&'a str, Option<SystemTime>);

/// The newest text a finished process left for the file at `place`, which
/// can't be read or is missing.
pub(crate) fn find(place: &Place) -> Option<Recovered> {
    STORE.get()?.find(place, None)
}

/// The newest text a finished process left for the file at `place` that the
/// file lacks. It holds `text`, `written` then.
///
/// Text that was saved is passed over in a file written after its copy. One
/// that is older went back to what it was before that save.
pub fn find_other_than(
    text: &str,
    written: Option<SystemTime>,
    place: &Place,
) -> Option<Recovered> {
    let found = STORE.get()?.find(place, Some((text, written)))?;
    if found.text == text {
        remove(&found.copy);
        return None;
    }
    Some(found)
}

/// Unsaved text found again, and the copy it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub text: String,
    /// The version of the file the text was an edit of.
    pub base: blake3::Hash,
    copy: PathBuf,
}

struct Store {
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

    fn find(&self, place: &Place, on_disk: Option<OnDisk<'_>>) -> Option<Recovered> {
        let prefix = place.copy_prefix();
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
        // One that can't be read, or has nothing to offer, doesn't hide an
        // older one.
        found.into_iter().find_map(|(written, copy, mut base)| {
            let mut text = String::new();
            File::open(&copy)
                .and_then(|file| {
                    file.take(MAX_EDITABLE_FILE_BYTES + 1)
                        .read_to_string(&mut text)
                })
                .inspect_err(|error| tracing::warn!(%error, "could not read an unsaved copy"))
                .ok()?;
            if text.len() as u64 > MAX_EDITABLE_FILE_BYTES {
                return None;
            }
            // Where no time tells, it stays an edit of what the file held then,
            // so that the reader is asked before it replaces anything newer.
            if let Some((disk, Some(changed))) = on_disk
                && base == blake3::hash(text.as_bytes())
            {
                let disk = blake3::hash(disk.as_bytes());
                if base != disk && changed > written {
                    return None;
                }
                base = disk;
            }
            Some(Recovered { text, base, copy })
        })
    }

    /// Removes copies nobody came back for, and the directories left empty.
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

/// The finished copies in one process's directory, with when each was made.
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
pub struct UnsavedCopy(Arc<Mutex<Copy>>);

/// Text to keep, as its buffer hands it over.
pub enum Text {
    /// Put together by whoever writes it.
    Snapshot(TextSnapshot),
    Whole(Arc<str>),
}

impl Text {
    fn whole(&self) -> Arc<str> {
        match self {
            Self::Snapshot(text) => text.text(),
            Self::Whole(text) => text.clone(),
        }
    }
}

impl From<TextSnapshot> for Text {
    fn from(text: TextSnapshot) -> Self {
        Self::Snapshot(text.without_cached_text())
    }
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::Whole(text.into())
    }
}

#[derive(Default)]
struct Copy {
    /// The text last asked for.
    asked: Option<Asked>,
    /// The text to write next, and what it is a copy of, while a write is
    /// due or running.
    next: Option<(Asked, Text)>,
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
    place: Place,
    /// The version of the file the text is an edit of.
    base: blake3::Hash,
    revision: u64,
}

impl UnsavedCopy {
    /// The copy of a buffer whose text was just recovered.
    pub fn recovered(from: Recovered) -> Self {
        Self(Arc::new(Mutex::new(Copy {
            recovered: Some(from.copy),
            ..Copy::default()
        })))
    }

    /// Keeps `text`, the buffer of the file at `place` at `revision` made from
    /// the version `base` of it, answering the work that writes it unless some
    /// is under way already, which then takes this text.
    pub fn keep<T: Into<Text>>(
        &self,
        place: Place,
        base: blake3::Hash,
        revision: u64,
        text: impl FnOnce() -> T,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        self.keep_with(STORE.get()?, place, base, revision, || text().into())
    }

    fn keep_with(
        &self,
        store: &'static Store,
        place: Place,
        base: blake3::Hash,
        revision: u64,
        text: impl FnOnce() -> Text,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        let asked = Asked {
            place,
            base,
            revision,
        };
        let mut copy = lock(&self.0);
        if copy.asked.as_ref() == Some(&asked) {
            return None;
        }
        copy.asked = Some(asked.clone());
        copy.next = Some((asked, text()));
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

    /// Removes the copy: the text is safely saved, or the reader gave it up.
    pub fn clear(&self) {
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

/// Leaves `text`, an edit of `base`, for the file at `place` under `directory`
/// as a process that is gone would.
#[cfg(any(test, feature = "test-support"))]
pub fn leave_for_test(directory: &Path, place: &Place, base: &str, text: &str) {
    let session = directory.join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().recursive(true).create(&session).unwrap();
    private_file(&session.join(LOCK)).unwrap();
    let copy = session.join(format!(
        "{}{}-1",
        place.copy_prefix(),
        blake3::hash(base.as_bytes()).to_hex()
    ));
    private_file(&copy)
        .and_then(|mut copy| copy.write_all(text.as_bytes()))
        .unwrap();
}

/// Ends this process as far as the copies it kept can tell.
#[cfg(test)]
pub(crate) fn end_for_test() {
    end(STORE.get().expect("a place for the copies"));
}

/// Ends the process `store` stands for, which lets its lock go. A child
/// another test is starting holds every open file until it runs its
/// program, so closing the lock file alone could leave it held.
#[cfg(test)]
fn end(store: &Store) {
    let ended = lock(&store.session).take();
    if let Some(Session { _lock: held, .. }) = ended {
        held.unlock().unwrap();
    }
}

/// What became of one turn at writing.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Done,
    /// The text is still to be written.
    Failed,
    NothingLeft,
}

/// Puts all of `text` on disk in `directory`, not yet as anybody's copy.
fn write_unfinished(directory: &Path, text: &str) -> io::Result<PathBuf> {
    let path = directory.join(format!("{UNFINISHED}{}", uuid::Uuid::new_v4()));
    let mut file = private_file(&path)?;
    file.write_all(text.as_bytes())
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
        let unfinished = write_unfinished(&directory, &text.whole())?;
        let path = directory.join(format!(
            "{}{}-{}",
            asked.place.copy_prefix(),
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

    fn snapshot(text: &str) -> Text {
        Content::<cosmic::Renderer>::with_text(text)
            .text_snapshot()
            .into()
    }

    fn here(path: &str) -> Place {
        Place::new(None, path.into())
    }

    fn store(directory: &Path) -> &'static Store {
        Box::leak(Box::new(Store::new(directory.join("unsaved"))))
    }

    fn version(text: &str) -> blake3::Hash {
        blake3::hash(text.as_bytes())
    }

    /// Asks for `text` to be kept and writes it, as the timer would.
    fn keep(copy: &UnsavedCopy, store: &'static Store, file: &Place, revision: u64, text: &str) {
        let _work = copy.keep_with(store, file.clone(), version("base"), revision, || {
            snapshot(text)
        });
        assert_eq!(write_next(store, &copy.0), Turn::Done);
    }

    #[test]
    fn unsaved_text_comes_back_once_its_process_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        let copy = UnsavedCopy::default();
        keep(&copy, before, file, 1, "first");
        keep(&copy, before, file, 2, "second");
        assert_eq!(after.find(file, None), None, "its window can still save it");

        end(before);
        let found = after.find(file, None).expect("the unsaved text");
        assert_eq!(found.text, "second");
        assert_eq!(found.base, version("base"));
        // Files opened together look for theirs at the same time.
        let looking = File::open(found.copy.with_file_name(LOCK)).unwrap();
        looking.try_lock_shared().unwrap();
        assert_eq!(after.find(file, None).as_ref(), Some(&found));
        drop(looking);
        assert_eq!(after.find(&here("/project/other.txt"), None), None);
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
        end(after);
        let last = store(root.path()).find(file, None).unwrap();
        assert_eq!(last.text, "second, and more");
        recovered.clear();
        assert_eq!(store(root.path()).find(file, None), None);
    }

    /// A copy of text that was saved is passed over once the file has moved
    /// on, and doesn't hide text that never was.
    #[test]
    fn saved_text_hides_no_unsaved_text() {
        let root = tempfile::tempdir().unwrap();
        let after = store(root.path());
        let file = &here("/project/notes.txt");
        let now = SystemTime::now();
        let minutes = |count: u64| Duration::from_secs(count * 60);
        leave_for_test(&after.directory, file, "base", "never saved");
        let older = after.find(file, None).unwrap();
        File::options()
            .write(true)
            .open(&older.copy)
            .unwrap()
            .set_modified(now - minutes(1))
            .unwrap();
        leave_for_test(&after.directory, file, "saved", "saved");

        let written_since = after.find(file, Some(("theirs", Some(now + minutes(1)))));
        assert_eq!(written_since, Some(older));
        let went_back = after
            .find(file, Some(("before", Some(now - minutes(2)))))
            .unwrap();
        assert_eq!(went_back.text, "saved");
        assert_eq!(went_back.base, version("before"));
        // The file holds it, so its copy can go.
        let there = after.find(file, Some(("saved", Some(now + minutes(1)))));
        assert_eq!(there.unwrap().text, "saved");
        // A device's file may be the newer one.
        let unknown = after.find(file, Some(("theirs", None))).unwrap();
        assert_eq!(unknown.text, "saved");
        assert_eq!(unknown.base, version("saved"));
        assert_eq!(after.find(file, None).unwrap().text, "saved");
    }

    /// Whatever a crash cut off, the last whole copy is what comes back.
    #[test]
    fn a_copy_cut_off_by_a_crash_hides_no_whole_one() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        keep(&UnsavedCopy::default(), before, file, 1, "all of it");
        end(before);
        let whole = after.find(file, None).unwrap();

        let unfinished = write_unfinished(whole.copy.parent().unwrap(), "all o").unwrap();
        assert_eq!(after.find(file, None).as_ref(), Some(&whole));

        // Newer and under its own name, but cut inside a letter.
        let broken = whole.copy.with_file_name(format!(
            "{}{}-1",
            file.copy_prefix(),
            version("base").to_hex()
        ));
        fs::write(&broken, [0xc3]).unwrap();
        File::options()
            .write(true)
            .open(&broken)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        assert_eq!(after.find(file, None).as_ref(), Some(&whole));

        after.prune();
        assert!(!unfinished.exists(), "nobody finishes it");
        assert_eq!(after.find(file, None).as_ref(), Some(&whole));
    }

    #[test]
    fn text_saved_while_its_copy_is_written_leaves_none() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        let copy = UnsavedCopy::default();
        let _work = copy.keep_with(before, file.clone(), version("base"), 1, || {
            snapshot("typed")
        });
        assert!(
            copy.keep_with(before, file.clone(), version("base"), 1, || unreachable!(
                "already asked for"
            ))
            .is_none()
        );
        copy.clear();
        assert_eq!(write_next(before, &copy.0), Turn::NothingLeft);
        end(before);
        assert_eq!(after.find(file, None), None);
    }

    #[test]
    fn text_that_could_not_be_copied_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        // Something else stands where the copies go.
        fs::write(&before.directory, "").unwrap();
        let copy = UnsavedCopy::default();
        let _work = copy.keep_with(before, file.clone(), version("base"), 1, || {
            snapshot("typed")
        });
        assert_eq!(write_next(before, &copy.0), Turn::Failed);
        fs::remove_file(&before.directory).unwrap();
        assert_eq!(write_next(before, &copy.0), Turn::Done);
        end(before);
        assert_eq!(after.find(file, None).unwrap().text, "typed");
    }

    #[test]
    fn a_copy_follows_its_file_when_it_moves() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let (old, new) = (&here("/project/old"), &here("/project/new"));
        let copy = UnsavedCopy::default();
        keep(&copy, before, old, 1, "typed");
        // Nothing was typed since, and a write may be under way.
        keep(&copy, before, new, 1, "typed");
        end(before);
        assert_eq!(after.find(old, None), None);
        assert_eq!(after.find(new, None).unwrap().text, "typed");
    }

    #[test]
    fn copies_nobody_came_back_for_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let (old, recent) = (&here("/old"), &here("/recent"));
        let (first, second) = (UnsavedCopy::default(), UnsavedCopy::default());
        keep(&first, before, old, 1, "old");
        keep(&second, before, recent, 1, "recent");
        end(before);
        let found = after.find(old, None).unwrap();
        File::options()
            .write(true)
            .open(&found.copy)
            .unwrap()
            .set_modified(SystemTime::now() - KEPT_FOR - Duration::from_secs(60))
            .unwrap();
        after.prune();
        assert_eq!(after.find(old, None), None);
        assert_eq!(after.find(recent, None).unwrap().text, "recent");
    }
}
