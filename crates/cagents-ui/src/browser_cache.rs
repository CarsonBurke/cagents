//! Local cache entries shared by browser previews and desktop handoffs.
use std::{
    fs::{self, File, Permissions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Inactive cache entries older than this are removed during maintenance.
pub(crate) const CACHE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// Abandoned empty reservation directories (e.g. if the UI quits while a
/// download reservation is in flight) are reclaimed after this grace window,
/// which stays long enough to avoid racing a fresh `CacheDirectory::create`
/// between `tempdir_in` and `lock_shared` (#8120).
pub(crate) const EMPTY_CACHE_LIFETIME: Duration = Duration::from_secs(60);

pub(crate) fn directory() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join("browser-documents"))
}

pub(crate) async fn maintain(cache: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || prune(&cache, SystemTime::now())).await;
}

/// Removes expired cache entries that no reader or writer holds.
pub(crate) fn prune(cache: &Path, now: SystemTime) {
    if private_directory(cache).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(directory) = private_directory(&entry.path()) else {
            continue;
        };
        // A handoff can renew expiry before releasing the shared lock.
        let locked = directory.try_lock().is_ok();
        let age = locked
            .then(|| {
                directory
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
            })
            .flatten();
        let removed = if age.is_some_and(|age| age > CACHE_LIFETIME) {
            fs::remove_dir_all(entry.path()).is_ok()
        } else if age.is_some_and(|age| age > EMPTY_CACHE_LIFETIME) {
            // Atomic empty-directory removal (`rmdir`): fails safely with
            // `ENOTEMPTY` if any file exists inside, so a populated entry is
            // never deleted before `CACHE_LIFETIME`.
            fs::remove_dir(entry.path()).is_ok()
        } else {
            false
        };
        if !removed {
            privatize_cached_files(&entry.path());
        }
        if locked {
            let _ = directory.unlock();
        }
    }
}

pub(crate) fn private_directory(path: &Path) -> io::Result<File> {
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = directory.metadata()?;
    if metadata.uid() != cagents::daemon::current_uid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if metadata.mode() & 0o7777 != 0o700 {
        directory.set_permissions(Permissions::from_mode(0o700))?;
    }
    Ok(directory)
}

fn privatize_cached_files(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    let needs_private_mode = |metadata: fs::Metadata| {
        metadata.is_file()
            && metadata.uid() == cagents::daemon::current_uid()
            && metadata.nlink() == 1
            && metadata.mode() & 0o7777 != 0o600
    };
    for entry in entries.flatten() {
        if !entry.metadata().is_ok_and(needs_private_mode) {
            continue;
        }
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(entry.path())
        else {
            continue;
        };
        if file.metadata().is_ok_and(needs_private_mode) {
            let _ = file.set_permissions(Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn maintenance_makes_legacy_copies_private_even_while_locked() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let copy = cache.join("preview");
        fs::create_dir_all(&copy).unwrap();
        let document = copy.join("paper.pdf");
        let outside = root.path().join("outside.pdf");
        fs::write(&document, b"cached").unwrap();
        fs::write(&outside, b"outside").unwrap();
        for path in [&cache, &copy, &document, &outside] {
            fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&outside, copy.join("alias.pdf")).unwrap();
        fs::hard_link(&outside, copy.join("hard-link.pdf")).unwrap();
        let lock = File::open(&copy).unwrap();
        lock.set_modified(SystemTime::now() - CACHE_LIFETIME * 2)
            .unwrap();
        lock.lock_shared().unwrap();
        maintain(cache.clone()).await;
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&cache), 0o700);
        assert_eq!(mode(&copy), 0o700);
        assert_eq!(mode(&document), 0o600);
        assert_eq!(mode(&outside), 0o755);
        assert_eq!(fs::read(document).unwrap(), b"cached");
    }

    #[test]
    fn prune_reclaims_abandoned_empty_reservations_before_full_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let empty_stale = cache.join("empty-stale");
        let empty_locked = cache.join("empty-locked");
        let empty_fresh = cache.join("empty-fresh");
        let populated_recent = cache.join("populated-recent");
        for dir in [&empty_stale, &empty_locked, &empty_fresh, &populated_recent] {
            fs::create_dir_all(dir).unwrap();
            fs::set_permissions(dir, Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(&cache, Permissions::from_mode(0o700)).unwrap();
        fs::write(populated_recent.join("paper.pdf"), b"pdf").unwrap();

        let now = SystemTime::now();
        File::open(&empty_stale)
            .unwrap()
            .set_modified(now - EMPTY_CACHE_LIFETIME - Duration::from_secs(5))
            .unwrap();
        let held_lock = File::open(&empty_locked).unwrap();
        held_lock
            .set_modified(now - EMPTY_CACHE_LIFETIME - Duration::from_secs(5))
            .unwrap();
        held_lock.lock_shared().unwrap();
        File::open(&empty_fresh)
            .unwrap()
            .set_modified(now - Duration::from_secs(5))
            .unwrap();
        File::open(&populated_recent)
            .unwrap()
            .set_modified(now - EMPTY_CACHE_LIFETIME - Duration::from_secs(5))
            .unwrap();

        prune(&cache, now);

        assert!(
            !empty_stale.exists(),
            "abandoned empty reservation dir should be pruned past EMPTY_CACHE_LIFETIME"
        );
        assert!(
            empty_locked.exists(),
            "live slow reservation holding a shared flock must not be pruned"
        );
        assert!(
            empty_fresh.exists(),
            "fresh empty reservation dir inside grace window must be preserved"
        );
        assert!(
            populated_recent.exists(),
            "populated cache dir must remain until CACHE_LIFETIME"
        );
        drop(held_lock);
    }
}
