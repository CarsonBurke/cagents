//! Copies of edits no file holds yet, so a crash, a power cut or a killed
//! window doesn't take them.
//!
//! Autosave writes an edit to its own file once typing pauses. Until then, or
//! where it is off or paused because the reader has something to decide, the
//! text is only in memory; this keeps a private copy of it on this computer
//! until it is saved or given up, wherever the file itself is. Each running
//! process has a directory of its own, held by a lock, so a copy whose process
//! is gone is one nobody can save any more: opening its file again brings the
//! text back, as the unsaved edits it was.
//!
//! A copy follows its text closely and, handed to the system, outlives its
//! process at once. Only what is on the disk itself outlives a power cut, and
//! putting it there is slow, so that happens less often, beside the writing,
//! and the last copy known to be there stays until the next one is.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, SystemTime},
};

use tokio::time::Instant;

use super::MAX_EDITABLE_FILE_BYTES;
use crate::repository_widget::text_editor::TextSnapshot;

/// How long typing goes on between two copies of it.
const COPY_INTERVAL: Duration = Duration::from_millis(100);
/// How many times as long as a copy took the next one waits, so that a large
/// file's copies take little of the computer.
const REST: u32 = 10;
/// How long typing goes on between two copies put on the disk itself.
const SYNC_INTERVAL: Duration = Duration::from_secs(2);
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

    fn hash(&self) -> blake3::Hash {
        let mut name = blake3::Hasher::new();
        if let Some(device) = &self.device {
            // No path holds a zero byte, so none here reads as one there.
            name.update(device.as_bytes()).update(&[0]);
        }
        name.update(self.path.as_os_str().as_bytes());
        name.finalize()
    }
}

/// What the name of a copy says of the text in it.
///
/// Every version of the editor reads the place and the base, and that all of
/// the file is the text. The copies of versions that have only one for each
/// buffer end with something else that makes their name unique.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyName {
    place: blake3::Hash,
    base: blake3::Hash,
    saving: Option<blake3::Hash>,
    written: Option<Written>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    /// Tells the whole text from one a power cut left in part.
    check: String,
    /// The buffer the text is from, among those of its process.
    buffer: u32,
    /// Counts the copies of that buffer.
    number: u32,
}

impl CopyName {
    fn of(copy: &Path) -> Option<Self> {
        let mut parts = copy.file_name()?.to_str()?.split('-');
        let mut hash = || blake3::Hash::from_hex(parts.next()?).ok();
        let (place, base) = (hash()?, hash()?);
        let written = |check: &str, buffer: &str, number: &str| {
            Some(Written {
                check: check.to_owned(),
                buffer: buffer.parse().ok()?,
                number: number.parse().ok()?,
            })
        };
        let (saving, written) = match parts.collect::<Vec<_>>()[..] {
            [check, buffer, number] => (None, Some(written(check, buffer, number)?)),
            [saving, check, buffer, number] => (
                Some(blake3::Hash::from_hex(saving).ok()?),
                Some(written(check, buffer, number)?),
            ),
            _ => (None, None),
        };
        Some(Self {
            place,
            base,
            saving,
            written,
        })
    }
}

impl std::fmt::Display for CopyName {
    fn fmt(&self, name: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(name, "{}-{}", self.place.to_hex(), self.base.to_hex())?;
        if let Some(saving) = &self.saving {
            write!(name, "-{}", saving.to_hex())?;
        }
        match &self.written {
            Some(Written {
                check,
                buffer,
                number,
            }) => write!(name, "-{check}-{buffer}-{number}"),
            None => Ok(()),
        }
    }
}

/// What [`Written::check`] is for `text`: half a hash, as a file's name has no
/// room for another whole one.
fn check(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..32].to_owned()
}

/// The newest text a finished process left unsaved for the file at `place`.
pub(crate) fn find(place: &Place) -> Option<Recovered> {
    STORE.get()?.find(place)
}

/// The newest text a finished process left unsaved for the file at `place`,
/// unless `text`, which the file holds, is that text.
pub fn find_other_than(text: &str, place: &Place) -> Option<Recovered> {
    let found = find(place)?;
    if found.text == text {
        found.copies.iter().for_each(|copy| remove(copy));
        return None;
    }
    Some(found)
}

/// Unsaved text found again, and the copies its buffer left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub text: String,
    /// The version of the file the text was an edit of.
    base: blake3::Hash,
    /// What a save under way was putting in the file while the text was
    /// edited on.
    saving: Option<blake3::Hash>,
    /// The one the text was read from, and any earlier ones.
    copies: Vec<PathBuf>,
}

impl Recovered {
    /// The version of the file the text is an edit of, where the file now is
    /// the version `now`.
    pub fn base(&self, now: blake3::Hash) -> blake3::Hash {
        self.saving
            .filter(|saved| *saved == now)
            .unwrap_or(self.base)
    }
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

    fn find(&self, place: &Place) -> Option<Recovered> {
        let place = place.hash();
        let mut found: Vec<_> = self
            .abandoned()
            .flat_map(|directory| copies(&directory))
            .filter_map(|(written, copy)| {
                let name = CopyName::of(&copy).filter(|name| name.place == place)?;
                Some((written, copy, name))
            })
            .collect();
        found.sort_unstable_by(|left, right| (right.0, &right.1).cmp(&(left.0, &left.1)));
        // One that can't be read, or isn't whole, doesn't hide an older one.
        found.into_iter().find_map(|(_, copy, name)| {
            let mut text = String::new();
            File::open(&copy)
                .and_then(|file| {
                    file.take(MAX_EDITABLE_FILE_BYTES + 1)
                        .read_to_string(&mut text)
                })
                .inspect_err(|error| tracing::warn!(%error, "could not read an unsaved copy"))
                .ok()?;
            let whole = text.len() as u64 <= MAX_EDITABLE_FILE_BYTES
                && name
                    .written
                    .as_ref()
                    .is_none_or(|written| written.check == check(&text));
            whole.then(|| Recovered {
                text,
                base: name.base,
                saving: name.saving,
                copies: copies_of_its_buffer(copy, &name),
            })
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

/// `copy` and the others its buffer left, wherever its file was then: all are
/// settled with the newest, or an older one would come back after it.
fn copies_of_its_buffer(copy: PathBuf, name: &CopyName) -> Vec<PathBuf> {
    let (Some(written), Some(directory)) = (&name.written, copy.parent()) else {
        return vec![copy];
    };
    copies(directory)
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| {
            CopyName::of(path)
                .and_then(|other| other.written)
                .is_some_and(|other| other.buffer == written.buffer)
        })
        .collect()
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
pub struct UnsavedCopy(Arc<Shared>);

/// What a buffer and the writing of its copies share.
#[derive(Default)]
struct Shared {
    /// Held while a copy is written, as one that was overtaken would take the
    /// newer one's place. The buffer never waits for it.
    writing: Mutex<()>,
    copy: Mutex<Copy>,
}

/// What there is to keep of a buffer.
pub struct Edits {
    pub text: Text,
    /// What a save that hasn't answered may have put in the file, which the
    /// text is then an edit of.
    pub saving: Option<Saving>,
}

pub enum Saving {
    Text(Text),
    Version(blake3::Hash),
}

impl Saving {
    fn version(&self) -> blake3::Hash {
        match self {
            Self::Text(text) => blake3::hash(text.whole().as_bytes()),
            Self::Version(version) => *version,
        }
    }
}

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
    next: Option<(Asked, Edits)>,
    writing: bool,
    /// Counts the times the copy was given up, so a write that was running
    /// meanwhile puts nothing back.
    cleared: u64,
    /// This buffer's number in the names of its copies.
    buffer: Option<u32>,
    /// How many copies of it were written.
    count: u32,
    /// The newest copy.
    written: Option<PathBuf>,
    /// Whether the newest copy is still to be put on the disk itself.
    sync_due: bool,
    /// The copy being put there.
    syncing: Option<PathBuf>,
    /// The newest one that is there.
    synced: Option<PathBuf>,
    /// When the last one was, unless the next is to follow at once.
    last_sync: Option<Instant>,
    /// The copies this text was recovered from, kept until one of this
    /// buffer's own is on the disk itself.
    recovered: Vec<PathBuf>,
}

impl Copy {
    /// `older`, which another copy took the place of, unless it is still
    /// needed for another reason.
    fn unneeded(&self, older: Option<PathBuf>) -> Option<PathBuf> {
        let needed = [&self.written, &self.syncing, &self.synced];
        older.filter(|older| !needed.into_iter().flatten().any(|copy| copy == older))
    }

    /// The copy to put on the disk itself now, if it is time to.
    fn next_sync(&mut self) -> Option<PathBuf> {
        if !self.sync_due
            || self.syncing.is_some()
            || self
                .last_sync
                .is_some_and(|last| last.elapsed() < SYNC_INTERVAL)
        {
            return None;
        }
        self.sync_due = false;
        self.syncing = self.written.clone();
        self.syncing.clone()
    }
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
        Self(Arc::new(Shared {
            copy: Mutex::new(Copy {
                recovered: from.copies,
                ..Copy::default()
            }),
            ..Shared::default()
        }))
    }

    /// Takes `edits`, the buffer of the file at `place` at `revision` made
    /// from the version `base` of it, as the text to keep, unless it has them.
    pub fn take(
        &self,
        place: Place,
        base: blake3::Hash,
        revision: u64,
        edits: impl FnOnce() -> Edits,
    ) {
        let asked = Asked {
            place,
            base,
            revision,
        };
        let mut copy = lock(&self.0.copy);
        if copy.asked.as_ref() == Some(&asked) {
            return;
        }
        if copy
            .asked
            .as_ref()
            .is_some_and(|last| last.place != asked.place)
        {
            // Until the next sync, an earlier copy says the text belongs to
            // the file where it no longer is.
            copy.last_sync = None;
        }
        copy.asked = Some(asked.clone());
        copy.next = Some((asked, edits()));
    }

    /// The work that writes what was taken, unless some is under way already,
    /// which then writes this too.
    pub fn write_soon(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        self.write_soon_in(STORE.get()?)
    }

    /// Whatever isn't written yet, for a process about to be replaced, which
    /// can't leave it to the work of [`Self::write_soon`].
    pub fn unwritten(&self) -> Unwritten {
        Unwritten(self.0.clone())
    }

    fn write_soon_in(
        &self,
        store: &'static Store,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        {
            let mut copy = lock(&self.0.copy);
            if copy.next.is_none() || std::mem::replace(&mut copy.writing, true) {
                return None;
            }
        }
        let shared = self.0.clone();
        Some(async move {
            let mut wait = COPY_INTERVAL;
            loop {
                tokio::time::sleep(wait).await;
                let began = Instant::now();
                let writes = shared.clone();
                let written = tokio::task::spawn_blocking(move || write_next(store, &writes)).await;
                wait = match written {
                    Ok(Turn::Done) => (began.elapsed() * REST).clamp(COPY_INTERVAL, SYNC_INTERVAL),
                    Ok(Turn::Failed) => (wait * 2).clamp(SYNC_INTERVAL, LONGEST_RETRY),
                    Ok(Turn::NothingLeft) => {
                        let mut copy = lock(&shared.copy);
                        // Text taken since then counts on this work.
                        if copy.next.is_none() {
                            copy.writing = false;
                            break;
                        }
                        COPY_INTERVAL
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not keep a copy of unsaved text");
                        // Left for the next edit to start again.
                        let mut copy = lock(&shared.copy);
                        copy.asked = None;
                        copy.writing = false;
                        break;
                    }
                };
                let sync = lock(&shared.copy).next_sync();
                if let Some(path) = sync {
                    // On its own, as a busy disk can take seconds, and the
                    // next copy doesn't wait for it.
                    let syncs = shared.clone();
                    drop(tokio::task::spawn_blocking(move || {
                        sync_copy(&syncs, &path);
                    }));
                }
            }
        })
    }

    /// Removes the copy: the text is saved, or the reader gave it up.
    pub fn clear(&self) {
        let mut copy = lock(&self.0.copy);
        copy.asked = None;
        copy.next = None;
        copy.cleared += 1;
        copy.sync_due = false;
        let mut copies = std::mem::take(&mut copy.recovered);
        copies.extend(copy.written.take());
        copies.extend(copy.syncing.take());
        copies.extend(copy.synced.take());
        copies.iter().for_each(|copy| remove(copy));
    }
}

/// Text of one buffer that may not be in its copy yet.
pub struct Unwritten(Arc<Shared>);

impl Unwritten {
    /// Writes it now, answering whether the copy holds the newest text. Takes
    /// as long as the disk does.
    pub fn write(&self) -> bool {
        STORE
            .get()
            .is_some_and(|store| write_next(store, &self.0) != Turn::Failed)
    }
}

/// Leaves `text`, an edit of `base`, for the file at `place` under `directory`
/// as a process that is gone would.
#[cfg(any(test, feature = "test-support"))]
pub fn leave_for_test(directory: &Path, place: &Place, base: &str, text: &str) {
    let session = directory.join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().recursive(true).create(&session).unwrap();
    private_file(&session.join(LOCK)).unwrap();
    let name = CopyName {
        place: place.hash(),
        base: blake3::hash(base.as_bytes()),
        saving: None,
        written: None,
    };
    private_file(&session.join(name.to_string()))
        .and_then(|mut copy| copy.write_all(text.as_bytes()))
        .unwrap();
}

/// What became of one turn at writing.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// Wrote what there was, or only waits for the disk itself.
    Done,
    /// The text is still to be written.
    Failed,
    NothingLeft,
}

/// Puts all of `text` in `directory`, not yet as anybody's copy.
fn write_unfinished(directory: &Path, text: &str) -> io::Result<PathBuf> {
    let path = directory.join(format!("{UNFINISHED}{}", uuid::Uuid::new_v4()));
    private_file(&path)?
        .write_all(text.as_bytes())
        .inspect_err(|_| remove(&path))?;
    Ok(path)
}

/// Writes the newest text asked for.
fn write_next(store: &Store, shared: &Shared) -> Turn {
    static BUFFERS: AtomicU32 = AtomicU32::new(0);
    let _turn = lock(&shared.writing);
    let (asked, edits, cleared, buffer, number) = {
        let mut copy = lock(&shared.copy);
        let Some((asked, edits)) = copy.next.take() else {
            return if copy.sync_due {
                Turn::Done
            } else {
                Turn::NothingLeft
            };
        };
        let buffer = *copy
            .buffer
            .get_or_insert_with(|| BUFFERS.fetch_add(1, Ordering::Relaxed));
        copy.count = copy.count.wrapping_add(1);
        (asked, edits, copy.cleared, buffer, copy.count)
    };
    // Written beside the last copy, which is only removed once this one is
    // whole and has its name: a crash at any point leaves one of them.
    let written = store.session().and_then(|directory| {
        let text = edits.text.whole();
        let name = CopyName {
            place: asked.place.hash(),
            base: asked.base,
            saving: edits.saving.as_ref().map(Saving::version),
            written: Some(Written {
                check: check(&text),
                buffer,
                number,
            }),
        };
        let unfinished = write_unfinished(&directory, &text)?;
        let path = directory.join(name.to_string());
        fs::rename(&unfinished, &path).inspect_err(|_| remove(&unfinished))?;
        Ok(path)
    });
    let mut copy = lock(&shared.copy);
    let unneeded = match written {
        Ok(path) if copy.cleared != cleared => Some(path),
        Ok(path) => {
            copy.sync_due = true;
            let older = copy.written.replace(path);
            copy.unneeded(older)
        }
        Err(error) => {
            tracing::warn!(%error, "could not keep a copy of unsaved text");
            if copy.cleared == cleared && copy.next.is_none() {
                copy.next = Some((asked, edits));
            }
            return Turn::Failed;
        }
    };
    // Typing waits for the lock, so not for this.
    drop(copy);
    if let Some(unneeded) = unneeded {
        remove(&unneeded);
    }
    Turn::Done
}

/// Puts the copy at `path` on the disk itself, and removes the ones that were
/// kept until it is there.
fn sync_copy(shared: &Shared, path: &Path) {
    let synced = File::open(path).and_then(|copy| copy.sync_all());
    // Not every filesystem can do this, and the copy is whole without it.
    if let Some(Err(error)) = path
        .parent()
        .map(|directory| File::open(directory).and_then(|directory| directory.sync_all()))
    {
        tracing::debug!(%error, "could not sync the directory of unsaved copies");
    }
    let mut copy = lock(&shared.copy);
    copy.last_sync = Some(Instant::now());
    // Not the one any more once the text was saved or given up meanwhile.
    let Some(path) = copy.syncing.take_if(|syncing| syncing.as_path() == path) else {
        return;
    };
    let mut unneeded = Vec::new();
    let older = match synced {
        Ok(()) => {
            unneeded = std::mem::take(&mut copy.recovered);
            copy.synced.replace(path)
        }
        // Trying again says nothing: the system forgets what it could not
        // write. The next copy is written afresh.
        Err(error) => {
            tracing::warn!(%error, "an unsaved copy might not survive a power cut");
            Some(path)
        }
    };
    unneeded.extend(copy.unneeded(older));
    drop(copy);
    unneeded.iter().for_each(|copy| remove(copy));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_widget::text_editor::Content;

    fn edits(text: &str) -> Edits {
        Edits {
            text: snapshot(text),
            saving: None,
        }
    }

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
    fn write(copy: &UnsavedCopy, store: &'static Store, file: &Place, revision: u64, text: &str) {
        copy.take(file.clone(), version("base"), revision, || edits(text));
        assert_eq!(write_next(store, &copy.0), Turn::Done);
    }

    /// Puts the newest copy on the disk itself, as the timer would in time.
    fn sync(copy: &UnsavedCopy) {
        let path = {
            let mut copy = lock(&copy.0.copy);
            copy.last_sync = None;
            copy.next_sync().expect("a copy to sync")
        };
        sync_copy(&copy.0, &path);
    }

    fn keep(copy: &UnsavedCopy, store: &'static Store, file: &Place, revision: u64, text: &str) {
        write(copy, store, file, revision, text);
        sync(copy);
    }

    /// The copy the text of `found` was read from.
    fn newest(found: &Recovered) -> &Path {
        let read = |copy: &&PathBuf| fs::read_to_string(copy).is_ok_and(|text| text == found.text);
        found.copies.iter().find(read).unwrap()
    }

    /// Ends the process `store` stands for, which lets its lock go. A child
    /// another test is starting holds every open file until it runs its
    /// program, so closing the lock file alone could leave it held.
    fn end(store: &Store) {
        let ended = lock(&store.session).take();
        if let Some(Session { _lock: held, .. }) = ended {
            held.unlock().unwrap();
        }
    }

    #[test]
    fn unsaved_text_comes_back_once_its_process_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        let copy = UnsavedCopy::default();
        keep(&copy, before, file, 1, "first");
        keep(&copy, before, file, 2, "second");
        assert_eq!(after.find(file), None, "its window can still save it");

        end(before);
        let found = after.find(file).expect("the unsaved text");
        assert_eq!(found.text, "second");
        assert_eq!(found.base(version("something else")), version("base"));
        assert_eq!(found.copies.len(), 1, "only the newest text is kept");
        let [copy] = &found.copies[..] else {
            unreachable!()
        };
        // Files opened together look for theirs at the same time.
        let looking = File::open(copy.with_file_name(LOCK)).unwrap();
        looking.try_lock_shared().unwrap();
        assert_eq!(after.find(file).as_ref(), Some(&found));
        drop(looking);
        assert_eq!(after.find(&here("/project/other.txt")), None);
        let mode =
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(copy).unwrap().permissions());
        assert_eq!(mode & 0o077, 0, "nobody else reads it");

        // The window that takes it over holds it until its own copy is on
        // the disk itself, and then only that one is left.
        let recovered = UnsavedCopy::recovered(found.clone());
        write(&recovered, after, file, 1, "second, and more");
        assert!(copy.exists());
        sync(&recovered);
        assert!(!copy.exists());
        end(after);
        let last = store(root.path()).find(file).unwrap();
        assert_eq!(last.text, "second, and more");
        recovered.clear();
        assert_eq!(store(root.path()).find(file), None);
    }

    /// Typing on, the newest text comes back after a kill. After a power cut,
    /// which can take what was not on the disk itself, the last text that was
    /// there does. Whichever is dealt with, no other one comes back later.
    #[test]
    fn the_newest_whole_text_comes_back_and_only_that() {
        for cut in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (before, after) = (store(root.path()), store(root.path()));
            let file = &here("/project/notes.txt");
            let copy = UnsavedCopy::default();
            // The first one is synced at once, and the next in its time.
            write(&copy, before, file, 1, "synced");
            let first = lock(&copy.0.copy).next_sync().unwrap();
            sync_copy(&copy.0, &first);
            write(&copy, before, file, 2, "typed on");
            write(&copy, before, file, 3, "typed on further");
            assert_eq!(write_next(before, &copy.0), Turn::Done, "a sync is due");
            end(before);

            let found = after.find(file).unwrap();
            assert_eq!(found.text, "typed on further");
            assert_eq!(found.copies.len(), 2);
            let found = if cut {
                fs::write(newest(&found), "typed").unwrap();
                after.find(file).unwrap()
            } else {
                found
            };
            assert_eq!(found.text, if cut { "synced" } else { "typed on further" });
            UnsavedCopy::recovered(found).clear();
            assert_eq!(after.find(file), None);
        }
    }

    /// Text typed on while it was being saved is an edit of whichever of the
    /// two versions the file was left with.
    #[test]
    fn text_typed_during_a_save_is_an_edit_of_what_was_saved() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        let copy = UnsavedCopy::default();
        copy.take(file.clone(), version("base"), 1, || Edits {
            text: snapshot("typed on"),
            saving: Some(Saving::Text(snapshot("typed"))),
        });
        assert_eq!(write_next(before, &copy.0), Turn::Done);
        end(before);
        let found = after.find(file).unwrap();
        assert_eq!(found.text, "typed on");
        assert_eq!(found.base(version("base")), version("base"));
        assert_eq!(found.base(version("typed")), version("typed"));
        assert_eq!(found.base(version("an agent's")), version("base"));
    }

    /// Whatever a crash cut off, the last whole copy is what comes back.
    #[test]
    fn a_copy_cut_off_by_a_crash_hides_no_whole_one() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        keep(&UnsavedCopy::default(), before, file, 1, "all of it");
        end(before);
        let whole = after.find(file).unwrap();
        let copy = &whole.copies[0];

        let unfinished = write_unfinished(copy.parent().unwrap(), "all o").unwrap();
        assert_eq!(after.find(file).as_ref(), Some(&whole));

        // Newer and under a name as an older version gives it, but cut
        // inside a letter.
        let broken = copy.with_file_name(format!(
            "{}-{}-{}",
            file.hash().to_hex(),
            version("base").to_hex(),
            uuid::Uuid::new_v4()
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

        fs::write(&broken, "from an older version").unwrap();
        assert_eq!(after.find(file).unwrap().text, "from an older version");
    }

    #[test]
    fn text_saved_while_its_copy_is_written_leaves_none() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        let copy = UnsavedCopy::default();
        copy.take(file.clone(), version("base"), 1, || edits("typed"));
        copy.take(file.clone(), version("base"), 1, || {
            unreachable!("already taken")
        });
        assert!(copy.write_soon_in(before).is_some());
        assert!(copy.write_soon_in(before).is_none(), "one at a time");
        copy.clear();
        assert_eq!(write_next(before, &copy.0), Turn::NothingLeft);
        end(before);
        assert_eq!(after.find(file), None);
    }

    #[test]
    fn text_that_could_not_be_copied_is_tried_again() {
        let root = tempfile::tempdir().unwrap();
        let (before, after) = (store(root.path()), store(root.path()));
        let file = &here("/project/notes.txt");
        // Something else stands where the copies go.
        fs::write(&before.directory, "").unwrap();
        let copy = UnsavedCopy::default();
        copy.take(file.clone(), version("base"), 1, || edits("typed"));
        assert_eq!(write_next(before, &copy.0), Turn::Failed);
        fs::remove_file(&before.directory).unwrap();
        assert_eq!(write_next(before, &copy.0), Turn::Done);
        end(before);
        assert_eq!(after.find(file).unwrap().text, "typed");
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
        assert_eq!(after.find(old), None);
        assert_eq!(after.find(new).unwrap().text, "typed");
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
        let found = after.find(old).unwrap();
        File::options()
            .write(true)
            .open(newest(&found))
            .unwrap()
            .set_modified(SystemTime::now() - KEPT_FOR - Duration::from_secs(60))
            .unwrap();
        after.prune();
        assert_eq!(after.find(old), None);
        assert_eq!(after.find(recent).unwrap().text, "recent");
    }
}
