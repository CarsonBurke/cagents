//! Retire windows only on cold storage isolated from every client that can
//! reach it. Older clients can keep a claim open before flock and take that
//! lock after the name has moved, even if it was locked during the move.

use std::{
    ffi::OsStr,
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
};

use crate::{
    fs_safety::{self, ResolveError, Root},
    instance::state_claim::CLAIMS_DIRECTORY,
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
}
