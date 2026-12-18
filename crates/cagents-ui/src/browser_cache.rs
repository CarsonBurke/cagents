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
        let old = locked
            && directory
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > CACHE_LIFETIME);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        } else {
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
}
