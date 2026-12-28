//! Finishes saves whose program ended in the middle.
//!
//! Every save keeps a record in its private directory of what it is about to
//! do, locked for as long as the save goes on. A record nobody holds is of a
//! save nobody finishes any more. Opening a file or a folder looks for those
//! where a save would have put them, unless nothing changed there, and
//! either undoes the save or clears away what it had no time to.
//!
//! A file is only ever put back where there is none, or in exchange for the
//! save's own replacement. Only what the save started from or wrote itself is
//! ever removed, told by its content, and only while the file has a version
//! at its name. Whatever isn't certain stays where it is.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::*;

const RECORD: &str = "save.json";
const MAX_RECORD_BYTES: u64 = 256 * 1024;
/// How many directories above a file a save looks for a place in, at most.
const MAX_PARENTS: usize = 256;
/// How old a private directory without a readable record is before it is
/// taken for an abandoned one rather than one about to get its record.
const SETTLED_AFTER: Duration = Duration::from_secs(60 * 60);
/// The same for one that has taken a file, which a save going on has only for
/// a moment.
const TAKEN_FOR: Duration = Duration::from_secs(10);

/// When a directory had last changed when this process looked in it. Locked
/// while it looks, so that a file opened meanwhile waits to be put back.
type LookedIn = Arc<Mutex<Option<(i64, i64)>>>;

/// The directories this process has looked in, by device and inode. Each has
/// its own lock, so that one that hangs holds up nothing elsewhere.
static LOOKED_IN: Mutex<BTreeMap<(u64, u64), LookedIn>> = Mutex::new(BTreeMap::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a save is about to do. Not every filesystem gives a file or directory
/// the same inode after it is mounted again, so contents tell versions apart.
#[derive(Serialize, Deserialize)]
struct Record {
    /// The directory of the file, as opened then.
    parent: OsString,
    name: OsString,
    /// The hash of the version the save started from.
    original: String,
    original_inode: u64,
    /// The hash of what the save puts there.
    replacement: String,
    /// What the replacement is called in the private directory. Once the two
    /// were swapped it is the name of the original.
    replacement_name: OsString,
}

/// Whether `name` has the content `hash`, or `None` if nothing is there.
fn has_content(directory: &Root, name: &OsStr, hash: &str) -> Result<Option<bool>, FileIoError> {
    let metadata = match fs_safety::metadata_beneath(directory, Path::new(name)) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(resolve_error(error)),
    };
    // No save reads or writes one that large.
    if !metadata.is_file() || metadata.len() > MAX_EDITABLE_FILE_BYTES {
        return Ok(Some(false));
    }
    let file = fs_safety::open_beneath(directory, Path::new(name)).map_err(resolve_error)?;
    let found = hash_file(&file, MAX_EDITABLE_FILE_BYTES)?;
    Ok(Some(found.to_hex().as_str() == hash))
}

/// Starts the record of a save in its private `directory` and says that the
/// save is going on until it is dropped. Closing the record wouldn't do: a
/// process that another thread is starting has a copy of it until it runs its
/// program, and the save would seem to go on for that long.
pub(super) fn begin(directory: &Root) -> io::Result<OwnedLock> {
    let record = fs_safety::open_or_create_within(directory, OsStr::new(RECORD), 0o600)
        .map_err(io::Error::other)?;
    record.set_permissions(Permissions::from_mode(0o600))?;
    // Free but for the moment another process takes to look at it.
    if let Err(error) = record.lock() {
        tracing::debug!(%error, "this filesystem doesn't lock the record of a save");
    }
    Ok(OwnedLock::held(record))
}

/// Writes down what the save does next.
pub(super) fn write(
    file: &mut File,
    parent: &Root,
    name: &Path,
    original: &SaveBaseline,
    replacement: &SaveBaseline,
    replacement_name: &OsStr,
) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_RECORD.with(|flag| flag.replace(false)) {
        file.write_all(b"{")?;
        return Err(io::Error::other("injected full disk"));
    }
    let record = serde_json::to_vec(&Record {
        parent: parent.path().as_os_str().to_owned(),
        name: name.as_os_str().to_owned(),
        original: original.hash.to_hex().to_string(),
        original_inode: original.metadata.ino(),
        replacement: replacement.hash.to_hex().to_string(),
        replacement_name: replacement_name.to_owned(),
    })
    .map_err(io::Error::other)?;
    file.write_all(&record)?;
    file.sync_all()
}

#[cfg(test)]
std::thread_local! {
    static FAIL_RECORD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Removes the record once it is all there is left of the save.
pub(super) fn remove_record(directory: &Root) -> Result<(), ResolveError> {
    let (names, _) = fs_safety::first_entries_within(directory, 2)?;
    if names == [RECORD] {
        fs_safety::unlink_within(directory, OsStr::new(RECORD))?;
    }
    Ok(())
}

/// Finishes the abandoned saves of files in `directory` beneath `root`, and
/// of other files whose saves used the same places.
pub(crate) fn finish(root: &Root, directory: &Path) {
    look(root, directory, false);
}

/// Brings back the file missing at `relative` if a save took it away and never
/// got to put its replacement there. `base` is the version that unsaved text
/// of the file was an edit of. Whether a file is there now.
pub(crate) fn bring_back(root: &Root, relative: &Path, base: Option<blake3::Hash>) -> bool {
    let directory = relative.parent().unwrap_or(Path::new(""));
    look(root, directory, true);
    if fs_safety::metadata_beneath(root, relative).is_ok() {
        return true;
    }
    let Some(base) = base else {
        return false;
    };
    let Ok((parent, name)) = fs_safety::open_parent_beneath(root, relative) else {
        return false;
    };
    places(root, directory).any(|place| bring_back_unrecorded(&place, &parent, &name, base))
}

/// Looks in every place a save of a file in `directory` could have used, or
/// in those that changed since this process last did.
fn look(root: &Root, directory: &Path, again: bool) {
    for place in places(root, directory) {
        let Ok(metadata) = place.metadata() else {
            return;
        };
        let looked_in = looked_in(&metadata);
        let mut looked_in = lock(&looked_in);
        let changed = (metadata.mtime(), metadata.mtime_nsec());
        if !again && *looked_in == Some(changed) {
            continue;
        }
        // The end of a save still going on would not change the place.
        *looked_in = finish_in(&place).then_some(changed);
    }
}

fn looked_in(place: &fs::Metadata) -> LookedIn {
    lock(&LOOKED_IN)
        .entry((place.dev(), place.ino()))
        .or_default()
        .clone()
}

/// `directory` beneath `root`, or what is left of it, and every directory
/// above on the same filesystem.
fn places(root: &Root, directory: &Path) -> impl Iterator<Item = Root> {
    let nearest = directory.ancestors().find_map(|directory| {
        if directory.as_os_str().is_empty() {
            root.try_clone().ok()
        } else {
            fs_safety::open_directory_beneath(root, directory).ok()
        }
    });
    std::iter::successors(nearest, |below| {
        let above = fs_safety::retained_parent_directory(below).ok()?;
        let (below, metadata) = (below.metadata().ok()?, above.metadata().ok()?);
        (metadata.dev() == below.dev() && metadata.ino() != below.ino()).then_some(above)
    })
    .take(MAX_PARENTS)
}

/// Finishes the abandoned saves whose private directories are in `place`.
/// Whether no save has one there any more.
pub(super) fn finish_in(place: &Root) -> bool {
    let mut none_left = true;
    for (within, name, directory) in private_directories(place) {
        let finished = finish_one(&directory).and_then(|finished| {
            if finished {
                fs_safety::remove_directory_within(&within, &name).map_err(resolve_error)?;
                sync(&within)?;
            }
            Ok(finished)
        });
        match finished {
            Ok(finished) => none_left &= finished,
            Err(error) => {
                none_left = false;
                tracing::debug!(
                    directory = %directory.path().display(),
                    %error,
                    "could not finish an interrupted save"
                );
            }
        }
    }
    none_left
}

/// The private directories of saves in `place`, each with its name and the
/// directory it is in. Where others can write to `place`, a save first makes
/// a directory of its own there.
fn private_directories(place: &Root) -> Vec<(Root, OsString, Root)> {
    let mut found = Vec::new();
    for name in names_where(place, |name| {
        is_save_name(name) || fs_safety::is_temporary_name(name)
    }) {
        let Some(directory) = open_private(place, &name) else {
            continue;
        };
        if is_save_name(&name) {
            if let Ok(place) = place.try_clone() {
                found.push((place, name, directory));
            }
            continue;
        }
        for name in names_where(&directory, is_save_name) {
            if let Some(save) = open_private(&directory, &name)
                && let Ok(directory) = directory.try_clone()
            {
                found.push((directory, name, save));
            }
        }
    }
    found
}

fn names_where(directory: &Root, wanted: impl Fn(&OsStr) -> bool) -> Vec<OsString> {
    let mut names = Vec::new();
    // A directory that can't be listed is one no save was made in.
    let _ = fs_safety::any_entry_within(directory, |name| {
        if wanted(name) {
            names.push(name.to_owned());
        }
        false
    });
    names
}

fn is_save_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(".cagents-save-"))
        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
}

/// The directory `name`, if it is one that only this user can use.
fn open_private(within: &Root, name: &OsStr) -> Option<Root> {
    let directory = fs_safety::open_directory_beneath(within, Path::new(name)).ok()?;
    let metadata = directory.metadata().ok()?;
    // SAFETY: `geteuid` has no preconditions.
    let own = metadata.uid() == unsafe { libc::geteuid() };
    (own && metadata.mode() & 0o7777 == 0o700).then_some(directory)
}

fn unchanged_for(directory: &Root, time: Duration) -> bool {
    directory
        .metadata()
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|changed| changed.elapsed().is_ok_and(|age| age >= time))
}

/// Finishes the save `directory` belongs to, if nobody else does. Whether it
/// is empty now and can go.
fn finish_one(directory: &Root) -> Result<bool, FileIoError> {
    let file = match fs_safety::open_beneath(directory, Path::new(RECORD)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => {
            let (names, _) =
                fs_safety::first_entries_within(directory, 1).map_err(resolve_error)?;
            return Ok(names.is_empty() && unchanged_for(directory, SETTLED_AFTER));
        }
        Err(error) => return Err(resolve_error(error)),
    };
    // Kept until this returns, so that no other process does the same.
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        // Without locks only its age tells an abandoned save.
        Err(fs::TryLockError::Error(_)) if unchanged_for(directory, SETTLED_AFTER) => {}
        Err(fs::TryLockError::Error(_)) => return Ok(false),
    }
    let mut file = OwnedLock::held(file);
    match read(file.file_mut())? {
        Some(record) => {
            if !settle(directory, &record)? {
                return Ok(false);
            }
        }
        // Without it nothing says what else is here, so all of that stays.
        None if unchanged_for(directory, SETTLED_AFTER) => {}
        None => return Ok(false),
    }
    remove_record(directory).map_err(resolve_error)?;
    let (names, _) = fs_safety::first_entries_within(directory, 1).map_err(resolve_error)?;
    Ok(names.is_empty())
}

/// The record in `file`, unless it was never written in full.
fn read(file: &mut File) -> Result<Option<Record>, FileIoError> {
    let bytes = fs_safety::read_bounded(file, MAX_RECORD_BYTES).map_err(io_error)?;
    Ok(serde_json::from_slice(&bytes).ok())
}

/// Settles what this process's own save left in `directory`, whose record it
/// still holds.
pub(super) fn settle_again(directory: &Root) -> Result<(), FileIoError> {
    let mut file = fs_safety::open_beneath(directory, Path::new(RECORD)).map_err(resolve_error)?;
    if let Some(record) = read(&mut file)? {
        settle(directory, &record)?;
    }
    Ok(())
}

/// Puts back what the save took and removes what it no longer needs. False if
/// something is left that may be the only copy of somebody's work.
fn settle(directory: &Root, record: &Record) -> Result<bool, FileIoError> {
    let parent = Root::open(Path::new(&record.parent)).map_err(io_error)?;
    let name = record.name.as_os_str();
    let kept = record.replacement_name.as_os_str();
    let taken = OsStr::new(TAKEN);

    let is_replacement = has_content(directory, kept, &record.replacement)?;
    // This also brings the file back if it was removed after its replacement
    // got there, as that can't be told from a replacement lost in a power cut.
    if let Some(is_original) = has_content(directory, taken, &record.original)? {
        match fs_safety::rename_new_between(directory, taken, &parent, name) {
            Ok(()) => sync(&parent)?,
            // The replacement got there, whatever was made of it since.
            Err(error) if error.is_already_exists() && is_original && is_replacement.is_none() => {
                sync(&parent)?;
                fs_safety::unlink_within(directory, taken).map_err(resolve_error)?;
            }
            Err(error) if error.is_already_exists() => return Ok(false),
            Err(error) => return Err(resolve_error(error)),
        }
    }
    let Some(is_replacement) = is_replacement else {
        return Ok(true);
    };
    let published = match fs_safety::metadata_beneath(&parent, Path::new(name)) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return Ok(false),
        Err(error) => return Err(resolve_error(error)),
    };
    if is_replacement || has_content(directory, kept, &record.original)? == Some(true) {
        sync(&parent)?;
        fs_safety::unlink_within(directory, kept).map_err(resolve_error)?;
        return Ok(true);
    }
    // Somebody else's version. Another file is one they had put at the name
    // before the swap, and the save would have given it back. The same file
    // may have been written to after the save was over, so it is left here.
    let is_another = fs_safety::metadata_beneath(directory, Path::new(kept))
        .map_err(resolve_error)?
        .ino()
        != record.original_inode;
    if is_another && has_content(&parent, name, &record.replacement)? == Some(true) {
        swap_back(directory, kept, &parent, name, &published)?;
        sync(&parent)?;
        // Without a record the text of the save stays here for good.
        fs_safety::unlink_within(directory, OsStr::new(RECORD)).map_err(resolve_error)?;
    }
    Ok(false)
}

fn sync(directory: &Root) -> Result<(), FileIoError> {
    match fs_safety::sync_directory(directory) {
        Err(error) if !cannot_sync_directories(&error) => Err(io_error(error)),
        _ => Ok(()),
    }
}

/// Brings `name` back from a save of a version that kept no records. Its
/// private directory doesn't say which file it took, but unsaved text of the
/// file does say what was in it.
fn bring_back_unrecorded(place: &Root, parent: &Root, name: &OsStr, base: blake3::Hash) -> bool {
    private_directories(place)
        .into_iter()
        .any(|(within, private, directory)| {
            if fs_safety::metadata_beneath(&directory, Path::new(RECORD)).is_ok()
                || !unchanged_for(&directory, TAKEN_FOR)
            {
                return false;
            }
            let is_base = fs_safety::open_beneath(&directory, Path::new(TAKEN))
                .ok()
                .and_then(|file| hash_file(&file, MAX_EDITABLE_FILE_BYTES).ok())
                == Some(base);
            if !is_base
                || fs_safety::rename_new_between(&directory, OsStr::new(TAKEN), parent, name)
                    .is_err()
            {
                return false;
            }
            // Its replacement, if it is still there, is kept.
            let cleared = sync(parent).and_then(|()| {
                fs_safety::remove_directory_within(&within, &private).map_err(resolve_error)
            });
            if let Err(error) = cleared {
                tracing::debug!(%error, "could not clear away an interrupted save");
            }
            true
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;
    use crate::filesystem_recovery_context::fixtures::fixture_context;

    #[derive(Clone, Copy, PartialEq)]
    enum Killed {
        Prepared,
        Taken,
        Published,
    }

    fn fixture() -> (tempfile::TempDir, Root, FilesystemRecoveryContext) {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("file"), "base").unwrap();
        let root = Root::open(directory.path()).unwrap();
        let context = fixture_context(&root).unwrap();
        (directory, root, context)
    }

    /// Saves "mine" over "base", calling `at` with the private directory of
    /// the save at every step.
    fn save(root: &Root, context: &FilesystemRecoveryContext, at: impl Fn(Killed, Option<&Root>)) {
        let destination = fs_safety::open_beneath(root, Path::new("file")).unwrap();
        let baseline = SaveBaseline::capture(&destination, Some(blake3::hash(b"base"))).unwrap();
        publish_with_hooks(
            root,
            Path::new("file"),
            &destination,
            b"mine",
            Permissions::from_mode(0o644),
            &baseline,
            context,
            || {
                at(Killed::Prepared, None);
                Ok(())
            },
            |_, private| {
                at(Killed::Taken, Some(private));
                Ok(())
            },
            |_, private| {
                at(Killed::Published, Some(private));
                Ok(())
            },
            fs_safety::sync_directory,
        )
        .unwrap();
    }

    /// Ends the save at `killed`. Unwinding closes what the save had open and
    /// cleans nothing up, as the end of the process does.
    fn kill(root: &Root, context: &FilesystemRecoveryContext, killed: Killed) {
        let ended = catch_unwind(AssertUnwindSafe(|| {
            save(root, context, |step, _| {
                assert!(step != killed, "the process ends here");
            });
        }));
        assert!(ended.is_err());
        assert_eq!(left(context).len(), 1);
    }

    fn left(context: &FilesystemRecoveryContext) -> Vec<PathBuf> {
        fs::read_dir(context.placement().directory().path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    /// Makes the private directory at `path` look abandoned long ago.
    fn age(path: &Path) {
        let long_ago = std::time::SystemTime::now() - 2 * SETTLED_AFTER;
        File::open(path).unwrap().set_modified(long_ago).unwrap();
    }

    fn contents(private: &Path) -> Vec<String> {
        let mut contents = fs::read_dir(private)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name() != RECORD)
            .map(|entry| fs::read_to_string(entry.path()).unwrap())
            .collect::<Vec<_>>();
        contents.sort();
        contents
    }

    /// Kills a save right after another program's "theirs" was swapped out.
    fn kill_with_theirs(
        root: &Root,
        context: &FilesystemRecoveryContext,
        put: impl Fn(&Path),
    ) -> PathBuf {
        let ended = catch_unwind(AssertUnwindSafe(|| {
            save(root, context, |step, private| {
                if step == Killed::Taken {
                    let entry = fs::read_dir(private.unwrap().path())
                        .unwrap()
                        .map(|entry| entry.unwrap())
                        .find(|entry| entry.file_name() != RECORD)
                        .unwrap();
                    put(&entry.path());
                    panic!("the process ends here");
                }
            });
        }));
        assert!(ended.is_err());
        left(context).remove(0)
    }

    /// A file of their own, as an editor or Git puts in place of the old one.
    fn replace_with_theirs(path: &Path) {
        let theirs = path.with_extension("theirs");
        fs::write(&theirs, "theirs").unwrap();
        fs::rename(&theirs, path).unwrap();
    }

    fn finish_after(context: &FilesystemRecoveryContext) {
        finish_in(context.placement().directory());
    }

    #[test]
    fn a_save_killed_at_any_step_leaves_one_whole_file() {
        for swaps in [true, false] {
            for (killed, now, then) in [
                (Killed::Prepared, Some("base"), "base"),
                (
                    Killed::Taken,
                    swaps.then_some("mine"),
                    if swaps { "mine" } else { "base" },
                ),
                (Killed::Published, Some("mine"), "mine"),
            ] {
                let (directory, root, context) = fixture();
                let file = directory.path().join("file");
                {
                    let _fault = (!swaps).then(fs_safety::fixture_no_exchange);
                    kill(&root, &context, killed);
                }
                assert_eq!(fs::read_to_string(&file).ok().as_deref(), now);
                finish_after(&context);
                assert_eq!(fs::read_to_string(&file).unwrap(), then);
                assert!(left(&context).is_empty());
            }
        }
    }

    #[test]
    fn a_file_made_since_the_kill_stays() {
        let (directory, root, context) = fixture();
        let file = directory.path().join("file");
        {
            let _fault = fs_safety::fixture_no_exchange();
            kill(&root, &context, Killed::Taken);
        }
        fs::write(&file, "newer").unwrap();
        finish_after(&context);
        assert_eq!(fs::read_to_string(&file).unwrap(), "newer");
        assert_eq!(
            fs::read_to_string(left(&context)[0].join(TAKEN)).unwrap(),
            "base"
        );
    }

    #[test]
    fn edits_made_after_a_killed_save_stay() {
        let (directory, root, context) = fixture();
        let file = directory.path().join("file");
        kill(&root, &context, Killed::Published);
        fs::write(&file, "edited since").unwrap();
        finish_after(&context);
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited since");
        assert!(left(&context).is_empty());
    }

    #[test]
    fn a_version_put_there_just_before_a_killed_swap_is_given_back() {
        let (directory, root, context) = fixture();
        let file = directory.path().join("file");
        let private = kill_with_theirs(&root, &context, replace_with_theirs);
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        for _ in 0..2 {
            finish_after(&context);
            assert_eq!(fs::read_to_string(&file).unwrap(), "theirs");
            assert_eq!(contents(&private), ["mine"]);
            age(&private);
        }
    }

    /// The save may have been over by then, and its text the newer one.
    #[test]
    fn a_change_to_the_file_that_was_swapped_out_is_kept() {
        let (directory, root, context) = fixture();
        let file = directory.path().join("file");
        let private = kill_with_theirs(&root, &context, |path| fs::write(path, "theirs").unwrap());
        finish_after(&context);
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(contents(&private), ["theirs"]);
    }

    #[test]
    fn nothing_is_removed_when_the_record_cannot_be_read() {
        let (directory, root, context) = fixture();
        let file = directory.path().join("file");
        let private = kill_with_theirs(&root, &context, replace_with_theirs);
        fs::write(private.join(RECORD), "{").unwrap();
        age(&private);
        finish_after(&context);
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(contents(&private), ["theirs"]);
    }

    #[test]
    fn a_save_that_cannot_be_recorded_leaves_the_file_alone() {
        for swaps in [true, false] {
            let (directory, root, context) = fixture();
            let _fault = (!swaps).then(fs_safety::fixture_no_exchange);
            FAIL_RECORD.with(|flag| flag.set(true));
            let refused = save_file_at(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                false,
                &context,
            );
            assert!(refused.is_err());
            let file = directory.path().join("file");
            assert_eq!(fs::read_to_string(file).unwrap(), "base");
            assert!(left(&context).is_empty());
        }
    }

    /// As on exFAT, which numbers a directory anew at every mount.
    #[test]
    fn a_taken_file_comes_back_to_a_directory_with_another_inode() {
        let (directory, root, context) = fixture();
        {
            let _fault = fs_safety::fixture_no_exchange();
            kill(&root, &context, Killed::Taken);
        }
        let elsewhere = tempfile::tempdir().unwrap();
        fs::rename(directory.path(), elsewhere.path().join("before")).unwrap();
        fs::create_dir(directory.path()).unwrap();
        finish_after(&context);
        let file = directory.path().join("file");
        assert_eq!(fs::read_to_string(file).unwrap(), "base");
        assert!(left(&context).is_empty());
    }

    #[test]
    fn a_taken_file_comes_back_however_large_it_has_become() {
        let (directory, root, context) = fixture();
        {
            let _fault = fs_safety::fixture_no_exchange();
            kill(&root, &context, Killed::Taken);
        }
        let grown = MAX_EDITABLE_FILE_BYTES + 1;
        File::options()
            .write(true)
            .open(left(&context)[0].join(TAKEN))
            .unwrap()
            .set_len(grown)
            .unwrap();
        finish_after(&context);
        let file = directory.path().join("file");
        assert_eq!(fs::metadata(file).unwrap().len(), grown);
        assert!(left(&context).is_empty());
    }

    /// A process that another thread is starting has one until it runs its
    /// program.
    #[test]
    fn a_copy_of_its_record_does_not_keep_a_save_going() {
        let private = tempfile::tempdir().unwrap();
        let directory = Root::open(private.path()).unwrap();
        let record = begin(&directory).unwrap();
        let _copy = record.try_clone().unwrap();
        age(private.path());
        assert!(!finish_one(&directory).unwrap(), "it is going on");
        drop(record);
        assert!(finish_one(&directory).unwrap());
    }

    #[test]
    fn a_directory_that_hangs_does_not_hold_up_another() {
        let (_hangs, hanging, _context) = fixture();
        let (_works, working, _other) = fixture();
        let hanging = looked_in(&hanging.metadata().unwrap());
        let _looking = lock(&hanging);
        finish(&working, Path::new(""));
    }

    #[test]
    fn a_save_still_going_on_is_left_to_finish() {
        for swaps in [true, false] {
            let (directory, root, context) = fixture();
            let _fault = (!swaps).then(fs_safety::fixture_no_exchange);
            save(&root, &context, |_, _| {
                finish_after(&context);
                assert_eq!(left(&context).len(), 1);
            });
            assert_eq!(
                fs::read_to_string(directory.path().join("file")).unwrap(),
                "mine"
            );
            assert!(left(&context).is_empty());
        }
    }

    /// Both what is recorded and, from a version that kept no records, what
    /// the unsaved text of the file tells.
    #[test]
    fn opening_a_file_a_killed_save_took_brings_it_back() {
        let above = tempfile::tempdir().unwrap();
        let worktree = above.path().join("worktree");
        fs::create_dir(&worktree).unwrap();
        fs::write(worktree.join("file"), "base").unwrap();
        let root = Root::open(&worktree).unwrap();
        let context = fixture_context(&root).unwrap();
        {
            let _fault = fs_safety::fixture_no_exchange();
            kill(&root, &context, Killed::Taken);
        }
        // The fixture's saves use a place that isn't above the file.
        let private = left(&context).remove(0);
        let private_above = above.path().join(private.file_name().unwrap());
        fs::rename(&private, &private_above).unwrap();
        let read = read_file_at(&worktree, Path::new("file"), PdfTone::Original, None).unwrap();
        assert!(read.result.is_ok(), "{:?}", read.result);
        assert_eq!(fs::read_to_string(worktree.join("file")).unwrap(), "base");
        assert!(!private_above.exists());

        fs::create_dir(&private_above).unwrap();
        fs::set_permissions(&private_above, Permissions::from_mode(0o700)).unwrap();
        fs::rename(worktree.join("file"), private_above.join(TAKEN)).unwrap();
        let file = Path::new("file");
        let base = Some(blake3::hash(b"base"));
        assert!(!bring_back(&root, file, base), "it may be going on");
        age(&private_above);
        assert!(!bring_back(&root, file, None));
        assert!(!bring_back(&root, file, Some(blake3::hash(b"other"))));
        assert!(private_above.join(TAKEN).exists());
        assert!(bring_back(&root, file, base));
        assert_eq!(fs::read_to_string(worktree.join("file")).unwrap(), "base");
        assert!(!private_above.exists());
    }
}
