//! Retire windows only on cold storage isolated from every client that can
//! reach it. Older clients can keep a claim open before flock and take that
//! lock after the name has moved, even if it was locked during the move.

use std::{
    ffi::OsStr,
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime},
};

use crate::{
    fs_safety::{self, ResolveError, Root},
    instance::state_claim::{self, CLAIMS_DIRECTORY},
};

pub const ARCHIVE_DIRECTORY: &str = "retired-device-windows";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Archived,
    AlreadyArchived,
}

/// Retire a selected slot on storage detached from every running client.
/// The operator must keep it offline until the archive is complete.
pub fn retire(data: &Path, slot: &str, apply: bool, legacy_fresh: bool) -> io::Result<Status> {
    validate_slot(slot, legacy_fresh)?;
    let active = crate::instance::project_dirs();
    let root = open_offline_data(data, active.as_ref().map(|dirs| dirs.data_dir()))?;
    retire_slot(&root, slot, apply)
}

fn open_offline_data(data: &Path, active: Option<&Path>) -> io::Result<Root> {
    if !data.is_absolute() {
        return Err(io::Error::other("The offline data path must be absolute"));
    }
    crate::secure_file::reject_symlink_components(data)?;
    let root = Root::open_local(data)?;
    if let Some(active) = active {
        reject_active_root(&root, active)?;
    }
    Ok(root)
}

fn validate_slot(slot: &str, legacy_fresh: bool) -> io::Result<()> {
    let legacy_hash = slot.strip_prefix("device-").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    });
    if super::is_fresh_window_slot(slot) || legacy_hash && legacy_fresh {
        return Ok(());
    }
    let message = if legacy_hash {
        "Legacy slot names also identify named windows. Use --legacy-fresh only for a slot known to have been created as a fresh window"
    } else {
        "Expected an exact fresh device-window slot"
    };
    Err(io::Error::new(io::ErrorKind::InvalidInput, message))
}

fn reject_active_root(data: &Root, active: &Path) -> io::Result<()> {
    match fs::metadata(active) {
        Ok(active) => {
            let data = data.metadata()?;
            if (active.dev(), active.ino()) == (data.dev(), data.ino()) {
                return Err(io::Error::other(
                    "The data is still available at its configured location",
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn lookup<T>(result: Result<T, ResolveError>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(io::Error::other(error)),
    }
}

fn retire_slot(root: &Root, slot: &str, apply: bool) -> io::Result<Status> {
    let metadata = root.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "The offline data directory must be private and owned by the current user",
        ));
    }
    let claim = format!("window.{slot}.lock");
    let slot = OsStr::new(slot);
    let claim = OsStr::new(&claim);
    let archive_path = Path::new(ARCHIVE_DIRECTORY);
    let archive = lookup(fs_safety::open_directory_beneath(root, archive_path))?;
    let windows = lookup(fs_safety::open_directory_beneath(
        root,
        Path::new("windows"),
    ))?;
    let claims = lookup(fs_safety::open_directory_beneath(
        root,
        Path::new(CLAIMS_DIRECTORY),
    ))?;

    let layout = checked_entry(windows.as_ref(), slot, Metadata::is_dir)?;
    let archived_layout = checked_entry(archive.as_ref(), slot, Metadata::is_dir)?;
    let private_claim = |metadata: &Metadata| {
        metadata.is_file()
            && metadata.uid() == uid
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1
    };
    let live_claim = checked_entry(claims.as_ref(), claim, private_claim)?;
    let archived_claim = checked_entry(archive.as_ref(), claim, private_claim)?;
    if layout && (archived_layout || archived_claim) || live_claim && archived_claim {
        return Err(io::Error::other(
            "The saved and archived entries conflict. Inspect both entries while the data is offline",
        ));
    }
    let pending = layout || live_claim;
    if !pending && !archived_layout && !archived_claim {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No layout or claim for this slot in the offline data",
        ));
    }
    if !apply {
        return Ok(if pending {
            Status::Pending
        } else {
            Status::AlreadyArchived
        });
    }

    // A held lock reveals a missed claimant. A free lock cannot establish
    // quiescence because legacy clients can hold open descriptors before flock.
    let _claim_lock = if let Some(claims) = claims.as_ref().filter(|_| live_claim) {
        let file = fs_safety::open_beneath_writable(claims, Path::new(claim))
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("The window claim is read-only"))?;
        if !private_claim(&file.metadata()?) {
            return Err(io::Error::other("Could not verify the window claim"));
        }
        Some(crate::instance::owned_file_lock(
            file,
            libc::LOCK_EX | libc::LOCK_NB,
        )?)
    } else {
        None
    };
    let archive = match archive {
        Some(archive) => archive,
        None => fs_safety::create_directories_beneath(root, archive_path, 0o700)
            .map_err(io::Error::other)?,
    };
    let metadata = archive.metadata()?;
    if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "The archive directory must be private and owned",
        ));
    }
    fs_safety::sync_directory(root)?;

    // Always make the layout rename durable before moving the claim. Sync
    // both directories again on retry, even when the source is already gone.
    archive_entry(&archive, windows.as_ref(), slot, layout)?;
    archive_entry(&archive, claims.as_ref(), claim, live_claim)?;
    Ok(if pending {
        Status::Archived
    } else {
        Status::AlreadyArchived
    })
}

fn checked_entry(
    directory: Option<&Root>,
    name: &OsStr,
    expected: impl FnOnce(&Metadata) -> bool,
) -> io::Result<bool> {
    let Some(directory) = directory else {
        return Ok(false);
    };
    match lookup(fs_safety::metadata_beneath(directory, Path::new(name)))? {
        Some(metadata) if expected(&metadata) => Ok(true),
        Some(_) => Err(io::Error::other(format!(
            "Unexpected type or ownership for {}",
            directory.path().join(name).display()
        ))),
        None => Ok(false),
    }
}

fn archive_entry(
    archive: &Root,
    source: Option<&Root>,
    name: &OsStr,
    pending: bool,
) -> io::Result<()> {
    if let Some(source) = source {
        if pending {
            fs_safety::rename_new_between(source, name, archive, name).map_err(io::Error::other)?;
        }
        fs_safety::sync_directory(archive)?;
        fs_safety::sync_directory(source)?;
    }
    Ok(())
}

const WINDOW_DB_FILE: &str = "sessions.sqlite3";
/// What the window carries to its next process; see `Carried` in
/// `cagents-window-store`.
const CARRIED_DB_FILE: &str = "carried.sqlite3";
const KNOWN_WINDOW_DB_FILES: &[&str] = &[
    WINDOW_DB_FILE,
    "sessions.sqlite3-wal",
    "sessions.sqlite3-shm",
    "sessions.sqlite3-journal",
    OPENING_MARK_FILE,
    CARRIED_DB_FILE,
    "carried.sqlite3-wal",
    "carried.sqlite3-shm",
    "carried.sqlite3-journal",
];
/// Files that values in [`CARRIED_DB_FILE`] name; see `CarriedFiles` in
/// `cagents-window-store`.
const CARRIED_FILES_DIRECTORY: &str = "carried";
/// What a window that ended as it opened leaves. It holds nothing.
const OPENING_MARK_FILE: &str = "sessions.sqlite3.opening";

/// Safely reap empty `device-*` window directories and stale, closed fresh
/// (`device-w*`) window directories that are unheld and older than their
/// respective grace periods. Never touches active windows, windows a screen
/// waits to open again or a failed update still can (`reopening`), named
/// device windows that still hold a database, windows that hold text the
/// person did not send, symlinks, foreign-owned entries, or directories
/// containing unexpected files.
pub(crate) fn reap_stale_device_windows(
    data_dir: &Path,
    runtime_dir: &Path,
    empty_min_age: Duration,
    fresh_min_age: Duration,
    reopening: &[String],
) -> io::Result<usize> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let windows_dir = data_dir.join("windows");
    let windows_meta = match fs::symlink_metadata(&windows_dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !windows_meta.is_dir() || windows_meta.uid() != uid {
        return Ok(0);
    }
    let entries = match fs::read_dir(&windows_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let now = SystemTime::now();
    let claims_dir = data_dir.join(CLAIMS_DIRECTORY);
    // As claims record it.
    let runtime = fs::canonicalize(runtime_dir)?;
    let mut reaped = 0;
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(slot) = name.to_str() else { continue };
        if !slot.starts_with("device-")
            || crate::instance::validate_window_slot(slot).is_err()
            || reopening.iter().any(|name| name == slot)
        {
            continue;
        }
        let path = entry.path();
        let due = || {
            WindowDirectory::read(&path, uid)
                .filter(|directory| directory.is_due(slot, now, empty_min_age, fresh_min_age))
        };
        // Before any lock is tried: that would turn away a window that is
        // taking its own to open.
        if due().is_none() {
            continue;
        }
        // Hold every lock that says somebody still has this window, here and
        // where it was last open.
        let Ok(_closed) = hold_closed_window(runtime_dir, slot) else {
            continue;
        };
        let claim_path = claims_dir.join(format!("window.{slot}.lock"));
        let Ok(claim) = try_lock_if_exists(&claim_path, uid) else {
            continue;
        };
        let last_runtime = match claim.as_deref().map(state_claim::last_runtime) {
            Some(Ok(runtime)) => runtime,
            Some(Err(_)) => continue,
            None => None,
        };
        let _closed_elsewhere = match last_runtime.filter(|last| *last != runtime && last.is_dir())
        {
            Some(last) => match hold_closed_window(&last, slot) {
                Ok(locks) => Some(locks),
                Err(_) => continue,
            },
            None => None,
        };
        // Again, as a window can have opened and closed meanwhile.
        let Some(directory) = due() else { continue };
        // A window starts with the chat drafts and reviews of the one it was
        // opened from, so those can't keep it for good.
        let drafts = !is_older_than(directory.used, now, UNSENT_DRAFT_RETENTION);
        if directory.saved && may_hold_unsent_text(&path, drafts) {
            continue;
        }
        let mut removed_all = remove_carried_files(&path).is_ok();
        // Reading it can have left files beside it that weren't listed.
        for name in KNOWN_WINDOW_DB_FILES {
            if !removed_all {
                break;
            }
            if let Err(error) = fs::remove_file(path.join(name))
                && error.kind() != io::ErrorKind::NotFound
            {
                removed_all = false;
            }
        }
        if removed_all && fs::remove_dir(&path).is_ok() {
            reaped += 1;
        }
    }
    Ok(reaped)
}

fn remove_carried_files(window: &Path) -> io::Result<()> {
    let directory = window.join(CARRIED_FILES_DIRECTORY);
    let files = match fs::read_dir(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        files => files?,
    };
    for file in files {
        fs::remove_file(file?.path())?;
    }
    fs::remove_dir(directory)
}

/// Whether `name` is that of a carried file, or of one half written.
fn is_carried_file(name: &str) -> bool {
    let name = (name.strip_prefix('.'))
        .and_then(|name| name.strip_suffix(".cagents-new"))
        .unwrap_or(name);
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// How long a closed window is kept for what was typed in its chats and
/// reviews, the same as a closed chat's draft is.
const UNSENT_DRAFT_RETENTION: Duration =
    Duration::from_millis(crate::model::KeptChatDraft::RETENTION_MS.unsigned_abs());

/// A private window directory with nothing in it but a window's databases and
/// the files that go with them.
struct WindowDirectory {
    /// Whether it holds any of those.
    saved: bool,
    /// When its window last wrote to it. Reading a database leaves its `-shm`
    /// file new, and an empty log where it had none, so theirs say nothing.
    used: Option<SystemTime>,
}

impl WindowDirectory {
    fn read(path: &Path, uid: libc::uid_t) -> Option<Self> {
        let mut directory = Self {
            saved: false,
            used: Self::used(path, uid)?,
        };
        for child in fs::read_dir(path).ok()? {
            let child = child.ok()?;
            let metadata = fs::symlink_metadata(child.path()).ok()?;
            let name = child.file_name();
            let name = name.to_str()?;
            if name == CARRIED_FILES_DIRECTORY {
                directory.read_carried_files(&child.path(), uid)?;
                continue;
            }
            if !metadata.is_file()
                || metadata.uid() != uid
                || !KNOWN_WINDOW_DB_FILES.contains(&name)
            {
                return None;
            }
            directory.saved |= name != OPENING_MARK_FILE;
            let left_by_a_reader =
                name.ends_with("-shm") || (name.ends_with("-wal") && metadata.len() == 0);
            if !left_by_a_reader {
                directory.used = directory.used.max(metadata.modified().ok());
            }
        }
        Some(directory)
    }

    /// When the private directory at `path` last changed.
    fn used(path: &Path, uid: libc::uid_t) -> Option<Option<SystemTime>> {
        let metadata = fs::symlink_metadata(path).ok()?;
        let private = metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0;
        private.then(|| metadata.modified().ok())
    }

    fn read_carried_files(&mut self, path: &Path, uid: libc::uid_t) -> Option<()> {
        self.used = self.used.max(Self::used(path, uid)?);
        for file in fs::read_dir(path).ok()? {
            let file = file.ok()?;
            let metadata = fs::symlink_metadata(file.path()).ok()?;
            if !metadata.is_file()
                || metadata.uid() != uid
                || !is_carried_file(file.file_name().to_str()?)
            {
                return None;
            }
            self.saved = true;
            self.used = self.used.max(metadata.modified().ok());
        }
        Some(())
    }

    /// Only single-use fresh device slots (`device-w*`) go with what they
    /// saved; named scoped device slots can be reopened by name later.
    fn is_due(
        &self,
        slot: &str,
        now: SystemTime,
        empty_min_age: Duration,
        fresh_min_age: Duration,
    ) -> bool {
        if self.saved {
            super::is_fresh_window_slot(slot) && is_older_than(self.used, now, fresh_min_age)
        } else {
            is_older_than(self.used, now, empty_min_age)
        }
    }
}

/// Holds what an open window `slot` holds in `runtime`, and what the screen
/// that waits to open it does. Fails while either is held, or while an update
/// is to open the window again. Locks that don't exist yet, as after a
/// restart, are made, so that neither can be taken meanwhile.
fn hold_closed_window(runtime: &Path, slot: &str) -> io::Result<[crate::instance::OwnedLock; 2]> {
    let hold = |name: String| {
        crate::instance::owned_lock(&runtime.join(name), libc::LOCK_EX | libc::LOCK_NB)
    };
    // The screen's comes first: the window it opens may be taking its own now.
    let screen = hold(crate::instance::device_reconnect_lock_name(slot))?;
    let window = hold(crate::instance::slot_lock_name(slot))?;
    match fs::symlink_metadata(runtime.join(crate::instance::device_identity_file_name(slot))) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok([screen, window]),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
    }
}

/// Whether what the window in `directory` saved or carries holds something
/// typed and not sent, in its chats and reviews too with `drafts`, or can't be
/// read to tell.
#[cfg(any(feature = "ui", feature = "host"))]
fn may_hold_unsent_text(directory: &Path, drafts: bool) -> bool {
    may_say(&directory.join(WINDOW_DB_FILE), |window| {
        saved_unsent_text(window, drafts)
    }) || may_say(&directory.join(CARRIED_DB_FILE), |carried| {
        carries_unsent_text(carried, drafts)
    })
}

/// Whether the database at `path` is `what`, or can't be read to tell. A file
/// that is no database isn't.
#[cfg(any(feature = "ui", feature = "host"))]
fn may_say(
    path: &Path,
    what: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<bool>,
) -> bool {
    use rusqlite::{Connection, OpenFlags};
    use std::io::Read;

    let mut header = [0; 16];
    match fs::File::open(path).and_then(|mut file| file.read_exact(&mut header)) {
        Ok(()) if header != *b"SQLite format 3\0" => return false,
        Ok(()) => {}
        Err(error) => {
            return !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            );
        }
    }
    Connection::open_with_flags(
        crate::secure_file::sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .and_then(|connection| what(&connection))
    .unwrap_or(true)
}

#[cfg(any(feature = "ui", feature = "host"))]
fn saved_unsent_text(window: &rusqlite::Connection, drafts: bool) -> rusqlite::Result<bool> {
    let mut statement = window.prepare(
        "SELECT value FROM metadata WHERE key LIKE 'workspace:%:navigation:unsent_text'",
    )?;
    let outside_chats = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if outside_chats.iter().any(|value| {
        !serde_json::from_str::<crate::model::UnsentText>(value)
            .is_ok_and(|unsent| unsent.is_empty())
    }) {
        return Ok(true);
    }
    if !drafts {
        return Ok(false);
    }
    let mut statement = window.prepare(
        "SELECT EXISTS(SELECT 1 FROM metadata
         WHERE key LIKE 'workspace:%:navigation:' || ?1 AND value NOT IN ('{}', '[]'))",
    )?;
    for field in crate::model::UNSENT_CHAT_FIELDS {
        if statement.query_row([field], |row| row.get(0))? {
            return Ok(true);
        }
    }
    // Comments, replies and summaries wait with the pull request they are for.
    // A window from before there were any has no table for them.
    let reviews: bool = window.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type = 'table' AND name = 'review_cache')",
        [],
        |row| row.get(0),
    )?;
    if !reviews {
        return Ok(false);
    }
    window.query_row(
        "SELECT EXISTS(SELECT 1 FROM review_cache
         WHERE json_extract(record, '$.drafts') IS NOT NULL)",
        [],
        |row| row.get(0),
    )
}

/// Each value there says itself whether it holds any.
#[cfg(any(feature = "ui", feature = "host"))]
fn carries_unsent_text(carried: &rusqlite::Connection, drafts: bool) -> rusqlite::Result<bool> {
    // Ended before its tables were made.
    if carried.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? == 0 {
        return Ok(false);
    }
    carried.query_row(
        "SELECT EXISTS(SELECT 1 FROM carried
         WHERE json_extract(value, '$.unsent') OR ?1 AND json_extract(value, '$.draft'))",
        [drafts],
        |row| row.get(0),
    )
}

/// Only the UI opens windows; a build that can't read their stores removes
/// none.
#[cfg(not(any(feature = "ui", feature = "host")))]
fn may_hold_unsent_text(_directory: &Path, _drafts: bool) -> bool {
    true
}

fn is_older_than(modified: Option<SystemTime>, now: SystemTime, min_age: Duration) -> bool {
    if min_age.is_zero() {
        return true;
    }
    modified
        .and_then(|time| now.duration_since(time).ok())
        .is_some_and(|age| age >= min_age)
}

fn try_lock_if_exists(
    path: &Path,
    uid: libc::uid_t,
) -> io::Result<Option<crate::instance::OwnedLock>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe window lock file"));
    }
    crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};

    fn private_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn claim_path(slot: &str) -> String {
        format!("claims/window.{slot}.lock")
    }

    fn seed(root: &Path, slot: &str) {
        let layout = root.join("windows").join(slot);
        fs::create_dir_all(&layout).unwrap();
        fs::write(layout.join("sessions.sqlite3"), b"layout").unwrap();
        fs::write(layout.join("sessions.sqlite3-wal"), b"pending pages").unwrap();
        fs::create_dir_all(root.join("claims")).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(root.join(claim_path(slot)))
            .unwrap();
    }

    #[test]
    fn active_path_is_refused_even_with_a_legacy_client_waiting_to_flock() {
        let storage = private_tempdir();
        let original = storage.path().join("active");
        fs::DirBuilder::new().mode(0o700).create(&original).unwrap();
        let offline = storage.path().join("offline");
        let slot =
            super::super::scoped_window_slot("build-host", "2cee6fa6-56d5-4faf-b0ec-e7b5141ae9a8");
        let claim = claim_path(&slot);
        seed(&original, &slot);
        let account = "accounts/example";
        fs::create_dir_all(original.join(account)).unwrap();
        let account_inode = fs::metadata(original.join(account)).unwrap().ino();
        // This is the legacy race window: the name has been opened while
        // another caller could still take the lock.
        let waiting = fs::File::open(original.join(&claim)).unwrap();
        let inode = waiting.metadata().unwrap().ino();
        assert!(open_offline_data(&original, Some(&original)).is_err());
        assert!(!original.join(ARCHIVE_DIRECTORY).exists());
        let named = fs::File::open(original.join(&claim)).unwrap();
        assert_eq!(named.metadata().unwrap().ino(), inode);
        let locked =
            crate::instance::owned_file_lock(waiting, libc::LOCK_EX | libc::LOCK_NB).unwrap();
        assert_eq!(
            crate::instance::owned_file_lock(named, libc::LOCK_EX | libc::LOCK_NB)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(locked);

        // Only after every client has closed its descriptors may the
        // operator detach the original storage for maintenance.
        fs::rename(&original, &offline).unwrap();
        let root = open_offline_data(&offline, Some(&original)).unwrap();
        assert!(validate_slot(&slot, false).is_err());
        assert!(validate_slot(&slot, true).is_ok());
        assert_eq!(retire_slot(&root, &slot, false).unwrap(), Status::Pending);
        assert!(!offline.join(ARCHIVE_DIRECTORY).exists());
        assert_eq!(retire_slot(&root, &slot, true).unwrap(), Status::Archived);
        assert!(!offline.join(claim).exists());
        assert_eq!(
            fs::metadata(
                offline
                    .join(ARCHIVE_DIRECTORY)
                    .join(format!("window.{slot}.lock"))
            )
            .unwrap()
            .ino(),
            inode
        );
        fs::rename(&offline, &original).unwrap();
        assert_eq!(
            fs::metadata(original.join(account)).unwrap().ino(),
            account_inode
        );
    }

    #[test]
    fn interruption_after_layout_archive_resumes_and_preserves_named_layouts() {
        let data = private_tempdir();
        let slot = super::super::fresh_window_slot();
        let named = super::super::scoped_window_slot("build-host", "my-window");
        for slot in [&slot, &named] {
            seed(data.path(), slot);
        }
        let archive = data.path().join(ARCHIVE_DIRECTORY);
        fs::DirBuilder::new().mode(0o700).create(&archive).unwrap();
        let layout = data.path().join("windows").join(&slot);
        fs::rename(&layout, archive.join(&slot)).unwrap();

        assert_eq!(
            retire(data.path(), &slot, true, false).unwrap(),
            Status::Archived
        );
        assert!(!layout.exists());
        assert_eq!(
            fs::read(archive.join(&slot).join("sessions.sqlite3-wal")).unwrap(),
            b"pending pages"
        );
        assert!(archive.join(format!("window.{slot}.lock")).is_file());
        assert!(!data.path().join(claim_path(&slot)).exists());
        assert!(retire(data.path(), &named, true, false).is_err());
        assert!(data.path().join("windows").join(&named).is_dir());
        assert!(data.path().join(claim_path(&named)).is_file());
        assert_eq!(
            retire(data.path(), &slot, true, false).unwrap(),
            Status::AlreadyArchived
        );

        // If the slot was recreated, the old archive must not be overwritten.
        seed(data.path(), &slot);
        assert!(retire(data.path(), &slot, true, false).is_err());
        assert!(layout.is_dir());
        assert!(data.path().join(claim_path(&slot)).is_file());
    }

    #[test]
    fn refuses_the_configured_root_and_claim_aliases() {
        let data = private_tempdir();
        let root = Root::open_local(data.path()).unwrap();
        let slot = super::super::fresh_window_slot();
        seed(data.path(), &slot);
        let active = private_tempdir();
        let alias = active.path().join("data");
        symlink(data.path(), &alias).unwrap();
        assert!(reject_active_root(&root, &alias).is_err());

        let claim = data.path().join(claim_path(&slot));
        let _lock = crate::instance::owned_file_lock(
            fs::File::open(&claim).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        assert_eq!(
            retire(data.path(), &slot, true, false).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fs::hard_link(&claim, active.path().join("shared-claim")).unwrap();
        assert!(retire(data.path(), &slot, true, false).is_err());
        assert!(!data.path().join(ARCHIVE_DIRECTORY).exists());
        assert!(data.path().join("windows").join(slot).is_dir());
    }

    /// However long the screen waits, whichever login session shows it, and
    /// though the window it opens holds no lock yet.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_waiting_to_reconnect_is_not_reaped() {
        let data = private_tempdir();
        let runtime = private_tempdir();
        let other_session = private_tempdir();
        let windows = data.path().join("windows");
        let wait_in = |runtime: &Path| {
            let slot = super::super::fresh_window_slot();
            seed(data.path(), &slot);
            let private = fs::Permissions::from_mode(0o700);
            fs::set_permissions(windows.join(&slot), private.clone()).unwrap();
            fs::set_permissions(data.path().join(CLAIMS_DIRECTORY), private).unwrap();
            fs::remove_file(data.path().join(claim_path(&slot))).unwrap();
            let lease = runtime.join(crate::instance::slot_lock_name(&slot));
            drop(
                state_claim::claim_window_state_in(
                    &data.path().join(CLAIMS_DIRECTORY),
                    &slot,
                    &lease,
                )
                .unwrap(),
            );
            let screen = crate::instance::owned_lock(
                &runtime.join(crate::instance::device_reconnect_lock_name(&slot)),
                libc::LOCK_EX | libc::LOCK_NB,
            )
            .unwrap();
            (windows.join(slot), screen)
        };
        let (here, here_screen) = wait_in(runtime.path());
        let (elsewhere, elsewhere_screen) = wait_in(other_session.path());
        let reap = || {
            reap_stale_device_windows(
                data.path(),
                runtime.path(),
                Duration::ZERO,
                Duration::ZERO,
                &[],
            )
            .unwrap()
        };
        assert_eq!(reap(), 0);
        assert!(here.join(WINDOW_DB_FILE).is_file());
        assert!(elsewhere.join(WINDOW_DB_FILE).is_file());

        drop((here_screen, elsewhere_screen));
        assert_eq!(reap(), 2);
        assert!(!here.exists());
        assert!(!elsewhere.exists());
    }

    /// `cagents daemon reopen-update-windows` opens it whenever it is run.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_an_update_may_reopen_is_not_reaped() {
        let data = private_tempdir();
        let runtime = private_tempdir();
        let slot = super::super::fresh_window_slot();
        seed(data.path(), &slot);
        let directory = data.path().join("windows").join(&slot);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let reap = |reopening: &[String]| {
            reap_stale_device_windows(
                data.path(),
                runtime.path(),
                Duration::ZERO,
                Duration::ZERO,
                reopening,
            )
            .unwrap()
        };
        assert_eq!(reap(std::slice::from_ref(&slot)), 0);
        assert!(directory.join(WINDOW_DB_FILE).is_file());

        assert_eq!(reap(&[]), 1);
        assert!(!directory.exists());
    }

    /// For as long as a closed chat's draft. Its window may have only been
    /// copied that text, so it isn't kept for good.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_with_unsent_chat_text_is_kept_for_a_month() {
        const HOUR: Duration = Duration::from_secs(3600);
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let data = private_tempdir();
        let runtime = private_tempdir();
        let store = |drafts: &str, closed: Duration| {
            let directory = data
                .path()
                .join("windows")
                .join(super::super::fresh_window_slot());
            fs::create_dir_all(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let database = directory.join(WINDOW_DB_FILE);
            let store = rusqlite::Connection::open(&database).unwrap();
            store
                .execute_batch("CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
            store
                .execute(
                    "INSERT INTO metadata VALUES('workspace:1:navigation:chat_drafts', ?1)",
                    [drafts],
                )
                .unwrap();
            drop(store);
            for path in [&database, &directory] {
                fs::File::open(path)
                    .unwrap()
                    .set_modified(SystemTime::now() - closed)
                    .unwrap();
            }
            directory
        };
        let typed = r#"{"chat":"still writing this"}"#;
        let written = store(typed, 29 * DAY);
        let forgotten = store(typed, 31 * DAY);
        let empty = store("{}", DAY);
        let reaped =
            reap_stale_device_windows(data.path(), runtime.path(), HOUR, HOUR, &[]).unwrap();
        assert_eq!(reaped, 2);
        assert!(written.join(WINDOW_DB_FILE).is_file());
        assert!(!forgotten.exists());
        assert!(!empty.exists());
    }

    /// It holds no lock until its device has answered, and trying one then
    /// would turn it away as already open.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_that_is_opening_is_left_alone() {
        const HOUR: Duration = Duration::from_secs(3600);
        let data = private_tempdir();
        let runtime = private_tempdir();
        let slot = super::super::fresh_window_slot();
        seed(data.path(), &slot);
        let directory = data.path().join("windows").join(&slot);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let long_ago = SystemTime::now() - 2 * HOUR;
        for name in [WINDOW_DB_FILE, "sessions.sqlite3-wal"] {
            fs::OpenOptions::new()
                .write(true)
                .open(directory.join(name))
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        let closed = || {
            fs::File::open(&directory)
                .unwrap()
                .set_modified(long_ago)
                .unwrap()
        };
        let reap =
            || reap_stale_device_windows(data.path(), runtime.path(), HOUR, HOUR, &[]).unwrap();
        closed();
        crate::instance::mark_window_opening_at(&directory.join(WINDOW_DB_FILE)).unwrap();
        assert_eq!(reap(), 0);
        assert!(directory.join(WINDOW_DB_FILE).is_file());
        assert!(
            !runtime
                .path()
                .join(crate::instance::slot_lock_name(&slot))
                .exists(),
            "its lock is not even tried"
        );

        closed();
        assert_eq!(reap(), 1);
        assert!(!directory.exists());
        for lock in [
            crate::instance::slot_lock_name(&slot),
            crate::instance::device_reconnect_lock_name(&slot),
        ] {
            assert!(
                runtime.path().join(&lock).exists(),
                "{lock} kept the window from opening while it was removed"
            );
        }
    }

    /// One that crashed as it opened, or lost power, is reaped like any other.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn the_mark_of_a_window_that_ended_early_does_not_keep_it() {
        const HOUR: Duration = Duration::from_secs(3600);
        let data = private_tempdir();
        let runtime = private_tempdir();
        let fresh = super::super::fresh_window_slot();
        seed(data.path(), &fresh);
        let windows = data.path().join("windows");
        let directories = [
            windows.join(&fresh),
            windows.join("device-0123456789abcdef"),
        ];
        let long_ago = SystemTime::now() - 2 * HOUR;
        for directory in &directories {
            fs::create_dir_all(directory).unwrap();
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(directory.join(OPENING_MARK_FILE), b".").unwrap();
            for file in fs::read_dir(directory).unwrap() {
                fs::OpenOptions::new()
                    .write(true)
                    .open(file.unwrap().path())
                    .unwrap()
                    .set_modified(long_ago)
                    .unwrap();
            }
            fs::File::open(directory)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        let reaped =
            reap_stale_device_windows(data.path(), runtime.path(), HOUR, HOUR, &[]).unwrap();
        assert_eq!(reaped, 2);
        assert!(directories.iter().all(|directory| !directory.exists()));
    }

    /// The last place that has what was typed in a window nothing reopens.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_that_holds_unsent_text_is_not_reaped() {
        let data = private_tempdir();
        let runtime = private_tempdir();
        let store = |unsent: &str| {
            let directory = data
                .path()
                .join("windows")
                .join(super::super::fresh_window_slot());
            fs::create_dir_all(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let store = rusqlite::Connection::open(directory.join(WINDOW_DB_FILE)).unwrap();
            store
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
                )
                .unwrap();
            store
                .execute(
                    "INSERT INTO metadata VALUES('workspace:1:navigation:unsent_text', ?1)",
                    [unsent],
                )
                .unwrap();
            directory
        };
        let written = store(
            &serde_json::to_string(&crate::model::UnsentText {
                runs: std::collections::BTreeMap::from([(
                    uuid::Uuid::from_u128(1),
                    crate::commands::UnsentRun {
                        subject: None,
                        held: false,
                        input: "why is CI red".into(),
                        project: None,
                        unconfirmed: None,
                    },
                )]),
                ..Default::default()
            })
            .unwrap(),
        );
        let newer = store(r#"{"feedback":"kept in a way this build can't read"}"#);
        let empty = store(&serde_json::to_string(&crate::model::UnsentText::default()).unwrap());
        let reaped = reap_stale_device_windows(
            data.path(),
            runtime.path(),
            Duration::ZERO,
            Duration::ZERO,
            &[],
        )
        .unwrap();
        assert_eq!(reaped, 1);
        assert!(written.join(WINDOW_DB_FILE).is_file());
        assert!(newer.join(WINDOW_DB_FILE).is_file());
        assert!(!empty.exists());
    }

    /// The window's database gets it only a second or so later, so one that
    /// was killed can have it only here.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_that_only_carries_unsent_text_is_not_reaped() {
        const HOUR: Duration = Duration::from_secs(3600);
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let data = private_tempdir();
        let runtime = private_tempdir();
        let carried = |value: Option<&str>, closed: Duration| {
            let directory = data
                .path()
                .join("windows")
                .join(super::super::fresh_window_slot());
            fs::create_dir_all(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let store = rusqlite::Connection::open(directory.join(CARRIED_DB_FILE)).unwrap();
            store.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
            if let Some(value) = value {
                store
                    .execute_batch(
                        "CREATE TABLE carried(value TEXT NOT NULL);
                         PRAGMA user_version = 1;",
                    )
                    .unwrap();
                store
                    .execute("INSERT INTO carried VALUES('\"looks\"'), (?1)", [value])
                    .unwrap();
            }
            drop(store);
            for file in fs::read_dir(&directory).unwrap() {
                fs::File::open(file.unwrap().path())
                    .unwrap()
                    .set_modified(SystemTime::now() - closed)
                    .unwrap();
            }
            fs::File::open(&directory)
                .unwrap()
                .set_modified(SystemTime::now() - closed)
                .unwrap();
            directory
        };
        let message = carried(Some(r#"{"unsent":true,"text":"a commit"}"#), 31 * DAY);
        let draft = r#"{"draft":true,"text":"a message"}"#;
        let written = carried(Some(draft), 29 * DAY);
        let forgotten = carried(Some(draft), 31 * DAY);
        let sent = carried(Some(r#"{"draft":false}"#), DAY);
        let early = carried(None, DAY);
        let reap =
            || reap_stale_device_windows(data.path(), runtime.path(), HOUR, HOUR, &[]).unwrap();
        assert_eq!(reap(), 3);
        assert!(!forgotten.exists() && !sent.exists() && !early.exists());
        assert!(message.join(CARRIED_DB_FILE).is_file());
        assert!(written.join(CARRIED_DB_FILE).is_file());
        // Having been read isn't use, except that the directory got a log.
        let used = |directory: &Path| {
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            WindowDirectory::read(directory, uid).unwrap()
        };
        for directory in [&message, &written] {
            fs::File::open(directory)
                .unwrap()
                .set_modified(SystemTime::now() - 29 * DAY)
                .unwrap();
            assert!(is_older_than(
                used(directory).used,
                SystemTime::now(),
                28 * DAY
            ));
        }
    }

    /// They go with the window that carried them, and anything else beside
    /// them stays.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn files_a_window_carried_go_with_it() {
        let data = private_tempdir();
        let runtime = private_tempdir();
        let picture = "0f".repeat(32);
        let window = |files: &[&str]| {
            let directory = data
                .path()
                .join("windows")
                .join(super::super::fresh_window_slot());
            let carried = directory.join(CARRIED_FILES_DIRECTORY);
            fs::create_dir_all(&carried).unwrap();
            for directory in [&directory, &carried] {
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
            }
            for file in files {
                fs::write(carried.join(file), b"a picture").unwrap();
            }
            directory
        };
        let half = format!(".{picture}.cagents-new");
        let reaped = [window(&[]), window(&[&picture, &half])];
        let kept = window(&[&picture, "notes.txt"]);
        let reap =
            |age| reap_stale_device_windows(data.path(), runtime.path(), age, age, &[]).unwrap();
        assert_eq!(reap(Duration::from_secs(3600)), 0);
        assert_eq!(reap(Duration::ZERO), 2);
        assert!(reaped.iter().all(|window| !window.exists()));
        let carried = kept.join(CARRIED_FILES_DIRECTORY);
        assert_eq!(fs::read_dir(carried).unwrap().count(), 2);
    }

    /// A review is saved in a table of its own, and one with nothing written
    /// is only a copy of what GitHub has. As with a chat's draft, the window may
    /// have only been copied it, so it isn't kept for good.
    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_window_with_an_unsent_review_is_kept_for_a_month() {
        const HOUR: Duration = Duration::from_secs(3600);
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let data = private_tempdir();
        let runtime = private_tempdir();
        let store = |record: &str, closed: Duration| {
            let directory = data
                .path()
                .join("windows")
                .join(super::super::fresh_window_slot());
            fs::create_dir_all(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let database = directory.join(WINDOW_DB_FILE);
            let store = rusqlite::Connection::open(&database).unwrap();
            store
                .execute_batch(
                    "CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     CREATE TABLE review_cache(record TEXT NOT NULL);",
                )
                .unwrap();
            store
                .execute("INSERT INTO review_cache VALUES(?1)", [record])
                .unwrap();
            drop(store);
            for path in [&database, &directory] {
                fs::File::open(path)
                    .unwrap()
                    .set_modified(SystemTime::now() - closed)
                    .unwrap();
            }
            directory
        };
        let typed = r#"{"drafts":{"comment":"this can be null"}}"#;
        let written = store(typed, 29 * DAY);
        let forgotten = store(typed, 31 * DAY);
        let unreadable = store("not a review", DAY);
        let read_only = store(r#"{"drafts":null}"#, DAY);
        let older = store("{}", DAY);
        let reaped =
            reap_stale_device_windows(data.path(), runtime.path(), HOUR, HOUR, &[]).unwrap();
        assert_eq!(reaped, 3);
        assert!(!forgotten.exists());
        assert!(written.join(WINDOW_DB_FILE).is_file());
        assert!(unreadable.join(WINDOW_DB_FILE).is_file());
        assert!(!read_only.exists());
        assert!(!older.exists());
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn reaps_empty_and_stale_fresh_device_dirs_while_preserving_active_and_named() {
        let data = private_tempdir();
        let runtime = private_tempdir();
        let windows = data.path().join("windows");
        fs::create_dir_all(&windows).unwrap();

        // 1. Empty device-* dir -> reaped.
        let empty_slot = super::super::scoped_window_slot("build-host", "empty");
        let empty_dir = windows.join(&empty_slot);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&empty_dir)
            .unwrap();

        // 2. Stale closed fresh device-w* dir with sqlite files -> reaped.
        let fresh_stale = super::super::fresh_window_slot();
        seed(data.path(), &fresh_stale);
        fs::set_permissions(
            windows.join(&fresh_stale),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        // 3. Active locked fresh device-w* dir -> preserved.
        let fresh_active = super::super::fresh_window_slot();
        seed(data.path(), &fresh_active);
        fs::set_permissions(
            windows.join(&fresh_active),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let _active_lock = crate::instance::owned_lock(
            &runtime
                .path()
                .join(crate::instance::slot_lock_name(&fresh_active)),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();

        // 4. Named scoped device-<hex> dir with sqlite files -> preserved.
        let named = super::super::scoped_window_slot("build-host", "primary");
        seed(data.path(), &named);
        fs::set_permissions(windows.join(&named), fs::Permissions::from_mode(0o700)).unwrap();

        // 5. Fresh device-w* dir with an unexpected user file -> preserved.
        let fresh_extra = super::super::fresh_window_slot();
        seed(data.path(), &fresh_extra);
        fs::set_permissions(
            windows.join(&fresh_extra),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::write(windows.join(&fresh_extra).join("notes.txt"), b"keep").unwrap();

        let reaped = reap_stale_device_windows(
            data.path(),
            runtime.path(),
            Duration::ZERO,
            Duration::ZERO,
            &[],
        )
        .unwrap();
        assert_eq!(reaped, 2);
        assert!(!empty_dir.exists());
        assert!(!windows.join(&fresh_stale).exists());
        assert!(windows.join(&fresh_active).is_dir());
        assert!(windows.join(&named).is_dir());
        assert!(windows.join(&fresh_extra).is_dir());
    }
}
