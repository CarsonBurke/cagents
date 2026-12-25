//! Putting a new file in the place of an SQLite database whose own is damaged,
//! while the damaged one is kept.
//!
//! What the new file holds is up to the database's owner. Everything here
//! works by path: closing a descriptor of a database that is open in this
//! process would drop SQLite's locks on it.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Write as _},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::secure_file::sqlite_path;

/// How many damaged files are kept of one database before it is left as it is,
/// so a failing disk can't be filled with them.
const MOST_COPIES: usize = 8;

/// What SQLite keeps beside a database that is open or wasn't closed.
const LOGS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Whether SQLite found the file itself damaged, rather than something wrong
/// with what is stored in it, or that it can't be read now.
pub fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(error, _)
            if matches!(error.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// What is wrong with the database at `path`, if it is damaged. Reads all of
/// it. Fails over anything that says nothing about the file.
pub fn find(path: &Path) -> rusqlite::Result<Option<String>> {
    let found = open_read_only(path)
        .and_then(|db| db.query_row("PRAGMA quick_check(1)", [], |row| row.get::<_, String>(0)));
    match found {
        Ok(found) if found == "ok" => Ok(None),
        Ok(found) => Ok(Some(found)),
        Err(error) if is_damage(&error) => Ok(Some(error.to_string())),
        Err(error) => Err(error),
    }
}

/// Has the next start [look](noted) for damage of the database at `path`,
/// which reading only its sound pages wouldn't find.
pub fn note(path: &Path) {
    let note = note_path(path);
    match crate::secure_file::open_private_append_file(&note) {
        Ok(file) => {
            let _ = file.sync_all();
            let _ = sync_parent(&note);
        }
        Err(error) => {
            tracing::warn!(%error, database = %path.display(), "could not note that a database is damaged");
        }
    }
}

/// What is wrong with the database at `path`, if it was [noted](note) as
/// damaged and still is.
pub fn noted(path: &Path) -> Option<String> {
    let note = note_path(path);
    if !note.exists() {
        return None;
    }
    match find(path) {
        Ok(None) => {}
        Ok(damage) => return damage,
        // It says nothing about the file, so the next start looks again.
        Err(error) => {
            tracing::warn!(%error, database = %path.display(), "could not check a database for damage");
            return None;
        }
    }
    if let Err(error) = fs::remove_file(&note) {
        tracing::warn!(%error, "could not remove the note of a database's damage");
    }
    None
}

fn note_path(path: &Path) -> PathBuf {
    beside(path, ".damage-noted")
}

/// What is missing from the registry that took a damaged one's place, each with
/// what the ones before it lack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Loss {
    /// Panes, channels or projects, which windows bring back.
    Arrangement,
    /// What agents were doing, so every run was ended.
    Work,
    /// What automations did, so they were turned off as well.
    Automations,
    Everything,
}

/// Tells a window of a registry that was replaced.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    /// Where the damaged file is kept.
    pub kept: PathBuf,
    pub loss: Loss,
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("missing file name for {}", path.display()),
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::secure_file::prepare_private_directory(parent)?;
    let root = crate::fs_safety::Root::open_local(parent)?;
    let (mut temporary, temporary_name) =
        crate::fs_safety::create_temporary_in(&root, 0o600).map_err(io::Error::other)?;
    let published = (|| -> io::Result<()> {
        temporary.set_permissions(fs::Permissions::from_mode(0o600))?;
        temporary.write_all(bytes)?;
        temporary.sync_all()?;
        crate::fs_safety::rename_within(&root, &temporary_name, name).map_err(io::Error::other)
    })();
    if published.is_err() {
        let _ = crate::fs_safety::unlink_within(&root, &temporary_name);
    }
    published?;
    crate::fs_safety::sync_directory(&root)
}

/// Leaves word beside the database at `path` of what the replacement about to
/// take its place lacks. Written first, so that a stop doesn't lose it.
fn report(path: &Path, report: &Report) {
    let path = report_path(path);
    let written = serde_json::to_vec(report)
        .map_err(io::Error::from)
        .and_then(|bytes| write_private_atomic(&path, &bytes));
    if let Err(error) = written {
        tracing::warn!(%error, "could not leave word of a damaged database");
    }
}

/// What the database at [`replacement`] lacks, noted beside it until it takes
/// the damaged one's place.
fn loss_path(path: &Path) -> PathBuf {
    beside(&replacement(path), ".loss")
}

/// The report left beside the registry at `path`, for one window alone.
pub fn take_report(path: &Path) -> Option<Report> {
    let report = report_path(path);
    if !report.exists() {
        return None;
    }
    let taken = beside(&report, &format!(".{}", std::process::id()));
    fs::rename(&report, &taken).ok()?;
    let read = fs::read(&taken);
    if let Err(error) = fs::remove_file(&taken) {
        tracing::warn!(%error, "could not remove the word of a damaged database");
    }
    serde_json::from_slice(&read.ok()?).ok()
}

fn report_path(path: &Path) -> PathBuf {
    beside(path, ".repaired")
}

/// Whether a damaged file is kept of the database at `path`, which then may
/// lack what that file had.
pub fn is_kept(path: &Path) -> bool {
    (1..=MOST_COPIES).any(|copy| copy_path(path, copy).exists())
}

fn copy_path(path: &Path, copy: usize) -> PathBuf {
    if copy == 1 {
        beside(path, ".damaged")
    } else {
        beside(path, &format!(".damaged-{copy}"))
    }
}

/// Where the file that takes the place of the database at `path` is made. One
/// found there was never finished, unless [`finish`] says so.
pub fn replacement(path: &Path) -> PathBuf {
    beside(path, ".replacement")
}

/// Puts the database made at [`replacement`], which nothing has open any more,
/// in the place of the damaged one at `path`, and leaves a [`Report`] of what
/// it lacks, if anybody has to know. Returns where the damaged one is kept.
///
/// Stopped at any point, it has either not begun or is [finished](finish) by
/// the next start.
pub fn replace(path: &Path, loss: Option<Loss>) -> io::Result<PathBuf> {
    fold_log(&replacement(path))?;
    let noted = loss_path(path);
    remove_if_exists(&noted)?;
    if let Some(loss) = loss {
        write_private_atomic(&noted, &serde_json::to_vec(&loss)?)?;
    }
    let kept = keep(path)?;
    swap(path, &kept)?;
    Ok(kept)
}

/// Finishes a replacement of the database at `path` that was stopped once the
/// damaged file had its second name. The new file was complete by then, and
/// the damaged one may have lost its log at `path`, so it must not be opened
/// there. Returns where the damaged file is kept.
pub fn finish(path: &Path) -> io::Result<Option<PathBuf>> {
    if !replacement(path).exists() {
        return Ok(None);
    }
    let Some(kept) = kept_already(path)? else {
        return Ok(None);
    };
    keep_logs(path, &kept)?;
    swap(path, &kept)?;
    tracing::warn!(kept = %kept.display(), "finished replacing a damaged database");
    Ok(Some(kept))
}

/// Leaves everything committed to the database at `path` in its main file,
/// which is all that is moved.
fn fold_log(path: &Path) -> io::Result<()> {
    let fold = || -> rusqlite::Result<i64> {
        let db = Connection::open_with_flags(
            sqlite_path(path),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.pragma_update(None, "synchronous", "FULL")?;
        let busy = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        db.close().map_err(|(_, error)| error)?;
        Ok(busy)
    };
    let busy = fold().map_err(io::Error::other)?;
    if busy != 0 || fs::metadata(beside(path, "-wal")).is_ok_and(|log| log.len() > 0) {
        return Err(io::Error::other("the new database still has a log"));
    }
    File::open(path)?.sync_all()
}

/// Puts the replacement in the place of the damaged database, all of which is
/// `kept` under a second name.
fn swap(path: &Path, kept: &Path) -> io::Result<()> {
    let noted = loss_path(path);
    if let Ok(loss) = fs::read(&noted)
        && let Ok(loss) = serde_json::from_slice(&loss)
    {
        report(
            path,
            &Report {
                kept: kept.to_owned(),
                loss,
            },
        );
    }
    for suffix in LOGS {
        remove_if_exists(&beside(path, suffix))?;
    }
    // Were the damaged database's log still there after a power cut, SQLite
    // would apply it to the replacement.
    sync_parent(path)?;
    let replacement = replacement(path);
    fs::rename(&replacement, path)?;
    for suffix in LOGS {
        remove_if_exists(&beside(&replacement, suffix))?;
    }
    remove_if_exists(&noted)?;
    remove_if_exists(&note_path(path))?;
    sync_parent(path)
}

/// Gives the files of the damaged database at `path` a second name, which they
/// keep.
fn keep(path: &Path) -> io::Result<PathBuf> {
    if let Some(kept) = kept_already(path)? {
        keep_logs(path, &kept)?;
        return Ok(kept);
    }
    for copy in 1..=MOST_COPIES {
        let kept = copy_path(path, copy);
        match fs::hard_link(path, &kept) {
            Ok(()) => {
                keep_logs(path, &kept)?;
                return Ok(kept);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(format!(
        "{MOST_COPIES} damaged copies of {} are kept already",
        path.display()
    )))
}

/// The second name the database at `path` has.
fn kept_already(path: &Path) -> io::Result<Option<PathBuf>> {
    let file = |path: &Path| match fs::symlink_metadata(path) {
        Ok(file) => Ok(Some((file.dev(), file.ino()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let Some(database) = file(path)? else {
        return Ok(None);
    };
    for copy in 1..=MOST_COPIES {
        let kept = copy_path(path, copy);
        if file(&kept)? == Some(database) {
            return Ok(Some(kept));
        }
    }
    Ok(None)
}

/// Gives the logs still at `path` their second name too. Those that are gone
/// have it already, and so do those whose place an empty one took, which even
/// a reader leaves.
fn keep_logs(path: &Path, kept: &Path) -> io::Result<()> {
    for suffix in ["-wal", "-journal"] {
        let log = beside(path, suffix);
        if fs::metadata(&log).is_ok_and(|log| log.len() > 0) {
            let kept = beside(kept, suffix);
            remove_if_exists(&kept)?;
            fs::hard_link(log, kept)?;
        }
    }
    sync_parent(path)
}

fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => File::open(".")?.sync_all(),
        Some(parent) => File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes the database at `path`, such as a [`replacement`] that wasn't
/// finished, with what SQLite keeps beside it.
pub fn remove(path: &Path) -> io::Result<()> {
    for suffix in LOGS {
        remove_if_exists(&beside(path, suffix))?;
    }
    remove_if_exists(path)
}

/// Reads the database at `path` without folding its log into it, so a damaged
/// one stays as it was found.
pub fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn take_report_never_sees_torn_or_empty_reads_during_concurrent_report() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("store.sqlite3");
        let expected = Report {
            kept: directory.path().join("store.sqlite3.damaged"),
            loss: Loss::Work,
        };
        let done = Arc::new(AtomicBool::new(false));
        let writer_done = Arc::clone(&done);
        let writer_db = db.clone();
        let writer_expected = expected.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..40 {
                report(&writer_db, &writer_expected);
            }
            writer_done.store(true, Ordering::Release);
        });

        let report_file = report_path(&db);
        let taken = beside(&report_file, &format!(".{}", std::process::id()));
        while !done.load(Ordering::Acquire) {
            if fs::rename(&report_file, &taken).is_ok() {
                let bytes = fs::read(&taken).unwrap();
                fs::remove_file(&taken).unwrap();
                assert!(!bytes.is_empty(), "report file was observed empty");
                let decoded: Report =
                    serde_json::from_slice(&bytes).expect("report file was observed torn");
                assert_eq!(decoded, expected);
            }
            std::thread::yield_now();
        }
        writer.join().unwrap();

        report(&db, &expected);
        assert_eq!(fs::metadata(&report_file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(take_report(&db), Some(expected));
        assert_eq!(take_report(&db), None);
    }

    #[test]
    fn sync_parent_accepts_empty_and_bare_paths_and_atomic_write_replaces_links() {
        sync_parent(Path::new("")).unwrap();
        sync_parent(Path::new("bare-store.sqlite3")).unwrap();

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("store.sqlite3.repaired");
        let elsewhere = directory.path().join("elsewhere");
        fs::write(&elsewhere, b"untouched").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &target).unwrap();

        write_private_atomic(&target, b"whole").unwrap();

        let metadata = fs::symlink_metadata(&target).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"whole");
        assert_eq!(fs::read(&elsewhere).unwrap(), b"untouched");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);

        let db = directory.path().join("store.sqlite3");
        note(&db);
        let noted = fs::symlink_metadata(note_path(&db)).unwrap();
        assert!(noted.is_file());
        assert_eq!(noted.mode() & 0o777, 0o600);
    }
}
