//! Transcript cache and retained semantic-journal ownership, shared with diagnostics.
//! A creation gate closes the mkdir/lease race; per-cache leases protect other daemons.
#[cfg(feature = "host")]
mod actor_journal;
#[cfg(feature = "host")]
pub use actor_journal::ActorJournalRetention;
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
#[cfg(feature = "host")]
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};

#[cfg(feature = "host")]
const LEASE: &str = "lease.lock";

#[derive(Debug, Default, serde::Serialize)]
pub struct Usage {
    pub count: u64,
    pub bytes: u64,
}

#[derive(Default)]
pub(crate) struct CacheUsage {
    pub directories: Usage,
    pub databases: Usage,
}

pub fn disk_root() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join("transcript-caches"))
}

/// Both the daemon and its retained helpers can create stores. Avoid changing
/// directory metadata on every open, and refuse a substituted cache root.
#[cfg(feature = "host")]
pub fn prepare_disk_root(root: &Path) -> io::Result<PathBuf> {
    let (parent, _) = disk_root_parts(root)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let root = resolve_disk_root(root)?;
    match validate_disk_root(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            crate::secure_file::prepare_private_directory(&root)?;
        }
        result => result?,
    }
    Ok(root)
}

fn disk_root_parts(root: &Path) -> io::Result<(&Path, &std::ffi::OsStr)> {
    root.parent()
        .zip(root.file_name())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid transcript cache path"))
}

fn resolve_disk_root(root: &Path) -> io::Result<PathBuf> {
    let (parent, name) = disk_root_parts(root)?;
    // Respect a user-selected cache home on another volume, while checking
    // the app-owned transcript directory itself without following a symlink.
    Ok(fs::canonicalize(parent)?.join(name))
}

fn validate_disk_root(root: &Path) -> io::Result<()> {
    crate::secure_file::reject_symlink_components(root)?;
    crate::secure_file::validate_owned_directory(root)?;
    if fs::symlink_metadata(root)?.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "transcript cache directory must have mode 0700",
        ));
    }
    Ok(())
}

pub(crate) fn disk_usage(root: &Path) -> io::Result<CacheUsage> {
    with_disk_root(root, usage)
}

fn with_disk_root<T: Default>(
    root: &Path,
    scan: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    match resolve_disk_root(root).and_then(|root| {
        validate_disk_root(&root)?;
        Ok(root)
    }) {
        Ok(root) => scan(&root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

#[cfg(feature = "host")]
pub fn sweep_disk() -> io::Result<Usage> {
    if crate::test_binary::is_test_binary() {
        return Ok(Usage::default());
    }
    let root = disk_root().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no per-user transcript cache directory",
        )
    })?;
    sweep_disk_at(&root)
}

#[cfg(feature = "host")]
fn sweep_disk_at(root: &Path) -> io::Result<Usage> {
    // Every disk store takes a lease before opening SQLite. The creation gate
    // also makes a directory left by a crash before lease creation safe to reap.
    with_disk_root(root, |root| {
        sweep_at(root, None, std::time::SystemTime::now())
    })
}

#[cfg(feature = "host")]
fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.nlink() == 0 {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe transcript lease",
        ));
    }
    Ok(file)
}

#[cfg(feature = "host")]
pub fn create(root: &Path) -> io::Result<(PathBuf, crate::instance::OwnedLock)> {
    let _gate = crate::instance::owned_file_lock(
        private_file(&root.join("transcript-cache.lock"))?,
        libc::LOCK_SH,
    )?;
    let directory = root.join(format!("chat-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let result = (|| {
        let lease = crate::instance::owned_file_lock(
            private_file(&directory.join(LEASE))?,
            libc::LOCK_EX | libc::LOCK_NB,
        )?;
        Ok((directory.clone(), lease))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&directory);
    }
    result
}

/// The caller owns this cache's lease. A dead helper's semantic journal is
/// evidence, not disposable transcript data, until explicitly sealed/drained.
#[cfg(feature = "host")]
pub fn remove_if_reclaimable(directory: &Path) -> io::Result<bool> {
    if !actor_journal::reclaimable(directory)? {
        return Ok(false);
    }
    match fs::remove_dir_all(directory) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn cache_directories(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(directories),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix("chat-")) else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_err() {
            continue;
        }
        let metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.is_dir() && metadata.uid() == crate::daemon::current_uid() {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

/// Never follows symlinks and never opens SQLite or contacts a daemon.
pub(crate) fn usage(root: &Path) -> io::Result<CacheUsage> {
    let mut usage = CacheUsage::default();
    for directory in cache_directories(root)? {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        usage.directories.count += 1;
        for entry in entries {
            let entry = entry?;
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.is_file() {
                continue;
            }
            usage.directories.bytes = usage.directories.bytes.saturating_add(metadata.len());
            match entry.file_name().to_str() {
                Some("transcript.sqlite") => {
                    usage.databases.count += 1;
                    usage.databases.bytes = usage.databases.bytes.saturating_add(metadata.len());
                }
                Some(
                    "transcript.sqlite-wal" | "transcript.sqlite-shm" | "transcript.sqlite-journal",
                ) => {
                    usage.databases.bytes = usage.databases.bytes.saturating_add(metadata.len());
                }
                _ => {}
            }
        }
    }
    Ok(usage)
}

/// Legacy caches predate leases. Do not reclaim them if any same-user process
/// has a file open beneath them, or if procfs cannot establish that safely.
#[cfg(feature = "host")]
fn legacy_open_directories(
    root: &Path,
    proc_root: &Path,
) -> io::Result<std::collections::HashSet<PathBuf>> {
    // Linux renders FD targets using resolved filesystem paths. RuntimePaths
    // intentionally preserves the caller's spelling, including symlinked
    // parents and `..`; compare against the same resolved root identity.
    // A resolution error propagates so the caller conservatively keeps legacy
    // caches instead of interpreting a failed census as proof of abandonment.
    let canonical_root = fs::canonicalize(root)?;
    let mut open = std::collections::HashSet::new();
    for process in fs::read_dir(proc_root)? {
        let process = process?;
        if process
            .file_name()
            .to_str()
            .is_none_or(|name| name.parse::<u32>().is_err())
        {
            continue;
        }
        let metadata = match process.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if metadata.uid() != crate::daemon::current_uid() {
            continue;
        }
        let fds = match fs::read_dir(process.path().join("fd")) {
            Ok(fds) => fds,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for fd in fds {
            let target = match fs::read_link(fd?.path()) {
                Ok(target) => target,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if let Ok(relative) = target.strip_prefix(&canonical_root)
                && let Some(component) = relative.components().next()
            {
                open.insert(root.join(component));
            }
        }
    }
    Ok(open)
}

#[cfg(feature = "host")]
pub fn sweep(root: &Path) -> io::Result<Usage> {
    sweep_with_procfs(root, Path::new("/proc"))
}

/// How long a dead helper's undrained journal stays as evidence after its
/// last write. Nothing reopens such a journal (each helper creates its own
/// exclusively), so after this it only holds RAM in the runtime directory.
#[cfg(feature = "host")]
pub(crate) const ORPHANED_JOURNAL_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

#[cfg(feature = "host")]
fn sweep_with_procfs(root: &Path, proc_root: &Path) -> io::Result<Usage> {
    sweep_at(root, Some(proc_root), std::time::SystemTime::now())
}

#[cfg(feature = "host")]
fn sweep_at(
    root: &Path,
    proc_root: Option<&Path>,
    now: std::time::SystemTime,
) -> io::Result<Usage> {
    let _sweep = match crate::instance::owned_file_lock(
        private_file(&root.join("transcript-cache-sweep.lock"))?,
        libc::LOCK_EX | libc::LOCK_NB,
    ) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(Usage::default()),
        Err(error) => return Err(error),
    };
    // Keep the creation gate held only long enough to snapshot the directory
    // list and note whether any entry lacks a lease, so `/proc` scans and
    // recursive removals never starve concurrent `create()` callers.
    let (directories, has_legacy) = {
        let _gate = match crate::instance::owned_file_lock(
            private_file(&root.join("transcript-cache.lock"))?,
            libc::LOCK_EX | libc::LOCK_NB,
        ) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Usage::default());
            }
            Err(error) => return Err(error),
        };
        let directories = cache_directories(root)?;
        let has_legacy = directories.iter().any(|path| !path.join(LEASE).exists());
        (directories, has_legacy)
    };
    let legacy_open = match proc_root {
        Some(proc_root) if has_legacy => {
            // Failure is conservative: leave legacy caches for a later startup.
            legacy_open_directories(root, proc_root).ok()
        }
        _ => Some(Default::default()),
    };
    let mut removed = Usage::default();
    for directory in directories {
        if !directory.join(LEASE).exists()
            && legacy_open
                .as_ref()
                .is_none_or(|open| open.contains(&directory))
        {
            continue;
        }
        let lease = match private_file(&directory.join(LEASE)) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let _lease = match crate::instance::owned_file_lock(lease, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        };
        // The lease is ours, so no helper or store owns this cache now.
        if !actor_journal::reclaimable(&directory)?
            && !actor_journal::orphan_expired(&directory, now, ORPHANED_JOURNAL_RETENTION)?
        {
            continue;
        }
        let mut entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let bytes = entries.try_fold(0u64, |total, entry| {
            let metadata = match fs::symlink_metadata(entry?.path()) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(total),
                Err(error) => return Err(error),
            };
            Ok::<_, io::Error>(total.saturating_add(if metadata.is_file() {
                metadata.len()
            } else {
                0
            }))
        })?;
        match fs::remove_dir_all(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        removed.count += 1;
        removed.bytes = removed.bytes.saturating_add(bytes);
    }
    Ok(removed)
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn disk_path_uses_the_instance_xdg_cache_home() {
        const EXPECTED: &str = "CAGENTS_TEST_TRANSCRIPT_CACHE_PATH";
        if let Some(expected) = std::env::var_os(EXPECTED) {
            let root = disk_root().unwrap();
            assert_eq!(root, PathBuf::from(expected));
            assert!(!root.exists(), "resolving a path must not create it");
            return;
        }
        let paths = tempfile::tempdir().unwrap();
        let cache = paths.path().join("cache");
        for name in ["", "transcripts-fixture"] {
            let namespace = if crate::instance::IS_DEVELOPMENT && !name.is_empty() {
                format!("{}-{name}", crate::instance::STORAGE_NAME)
            } else {
                crate::instance::STORAGE_NAME.to_owned()
            };
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(crate::instance::DEVELOPMENT_INSTANCE_ENV, name)
                .env("XDG_CACHE_HOME", &cache)
                .env("XDG_RUNTIME_DIR", paths.path().join("runtime"))
                .env(EXPECTED, cache.join(namespace).join("transcript-caches"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[test]
    fn disk_sweep_preserves_leases_and_reclaims_incomplete_creations() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("transcript-caches");
        assert_eq!(sweep_disk_at(&root).unwrap().count, 0);
        assert!(!root.exists());
        prepare_disk_root(&root).unwrap();
        assert_eq!(root.metadata().unwrap().mode() & 0o777, 0o700);

        let (live, lease) = create(&root).unwrap();
        let (abandoned, abandoned_lease) = create(&root).unwrap();
        fs::write(abandoned.join("transcript.sqlite-wal"), b"stale").unwrap();
        drop(abandoned_lease);
        let incomplete = root.join(format!("chat-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&incomplete).unwrap();

        let removed = sweep_disk_at(&root).unwrap();
        assert_eq!((removed.count, removed.bytes), (2, 5));
        assert!(!abandoned.exists());
        assert!(!incomplete.exists());
        assert!(live.exists());
        drop(lease);
        assert_eq!(sweep_disk_at(&root).unwrap().count, 1);

        let alias = parent.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert!(prepare_disk_root(&alias).is_err());
        assert!(sweep_disk_at(&alias).is_err());
        assert!(root.exists());

        let other_base = parent.path().join("other-base");
        fs::create_dir(&other_base).unwrap();
        let cache_base = parent.path().join("cache-base");
        std::os::unix::fs::symlink(&other_base, &cache_base).unwrap();
        let through_alias = cache_base.join("transcript-caches");
        let physical = prepare_disk_root(&through_alias).unwrap();
        assert_eq!(
            physical,
            other_base.canonicalize().unwrap().join("transcript-caches")
        );
        let (orphan, lease) = create(&physical).unwrap();
        drop(lease);
        assert_eq!(sweep_disk_at(&through_alias).unwrap().count, 1);
        assert!(!orphan.exists());
    }

    #[test]
    fn sweep_reclaims_orphans_and_preserves_live_and_legacy_open_caches() {
        let root = tempfile::tempdir().unwrap();
        let (live, lease) = create(root.path()).unwrap();
        fs::write(live.join("transcript.sqlite"), b"live").unwrap();
        let (orphan, abandoned) = create(root.path()).unwrap();
        fs::write(orphan.join("transcript.sqlite"), b"orphan").unwrap();
        drop(abandoned); // Represents process exit closing its lease without cleanup.
        let legacy = root.path().join(format!("chat-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&legacy).unwrap();
        let held = File::create(legacy.join("transcript.sqlite")).unwrap();
        // A deterministic procfs fixture: the host may have same-user
        // nondumpable processes whose fd directories cannot be inspected.
        let proc_root = tempfile::tempdir().unwrap();
        let fd = proc_root.path().join("123/fd");
        fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink(
            fs::canonicalize(&legacy).unwrap().join("transcript.sqlite"),
            fd.join("4"),
        )
        .unwrap();
        let removed = sweep_with_procfs(root.path(), proc_root.path()).unwrap();
        assert_eq!(removed.count, 1);
        assert!(!orphan.exists());
        assert!(legacy.exists());
        assert_eq!(fs::read(live.join("transcript.sqlite")).unwrap(), b"live");
        drop(held);
        fs::remove_file(fd.join("4")).unwrap();
        assert_eq!(
            sweep_with_procfs(root.path(), proc_root.path())
                .unwrap()
                .count,
            1
        );
        assert!(!legacy.exists());
        assert_eq!(usage(root.path()).unwrap().directories.count, 1);
        drop(lease);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn aliased_runtime_roots_preserve_real_open_legacy_files() {
        for symlinked in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let parent = fixture.path().join("actual");
            let root = parent.join("runtime");
            fs::create_dir_all(&root).unwrap();
            let alias = if symlinked {
                let link = fixture.path().join("alias-parent");
                std::os::unix::fs::symlink(&parent, &link).unwrap();
                link.join("runtime")
            } else {
                root.join("..").join("runtime")
            };
            let live_name = format!("chat-{}", uuid::Uuid::new_v4());
            let abandoned_name = format!("chat-{}", uuid::Uuid::new_v4());
            fs::create_dir(root.join(&live_name)).unwrap();
            fs::create_dir(root.join(&abandoned_name)).unwrap();
            let held = File::create(alias.join(&live_name).join("transcript.sqlite")).unwrap();
            // Use the actual kernel FD census for this process alone, making
            // the test independent of unrelated nondumpable host processes.
            let proc_root = fixture.path().join("proc");
            fs::create_dir_all(proc_root.join("123")).unwrap();
            std::os::unix::fs::symlink(
                format!("/proc/{}/fd", std::process::id()),
                proc_root.join("123/fd"),
            )
            .unwrap();
            let removed = sweep_with_procfs(&alias, &proc_root).unwrap();
            assert_eq!(
                removed.count, 1,
                "an unrelated abandoned legacy directory is reclaimed"
            );
            assert!(!root.join(&abandoned_name).exists());
            assert!(
                root.join(&live_name).exists(),
                "the real open FD protects either alias spelling"
            );
            drop(held);
            assert_eq!(sweep_with_procfs(&alias, &proc_root).unwrap().count, 1);
            assert!(!root.join(&live_name).exists());
        }
    }

    #[test]
    fn uncertain_legacy_liveness_preserves_history_without_blocking_leased_orphans() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join(format!("chat-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("transcript.sqlite"), b"unproven owner").unwrap();
        let (orphan, lease) = create(root.path()).unwrap();
        drop(lease);
        let unavailable_procfs = root.path().join("not-a-proc-directory");
        fs::write(&unavailable_procfs, b"inaccessible scan fixture").unwrap();
        assert_eq!(
            sweep_with_procfs(root.path(), &unavailable_procfs)
                .unwrap()
                .count,
            1
        );
        assert!(legacy.exists());
        assert!(!orphan.exists());
    }

    #[test]
    fn concurrent_sweeper_cannot_remove_another_holder() {
        let root = tempfile::tempdir().unwrap();
        let (directory, lease) = create(root.path()).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..32 {
                    assert_eq!(sweep(root.path()).unwrap().count, 0);
                }
            });
            for _ in 0..32 {
                fs::write(directory.join("transcript.sqlite"), b"still live").unwrap();
            }
        });
        assert!(directory.exists());
        drop(lease);
        assert_eq!(sweep(root.path()).unwrap().count, 1);
    }

    #[test]
    fn subprocess_lease_fixture() {
        let Some(root) = std::env::var_os("CAGENTS_CACHE_LEASE_FIXTURE") else {
            return;
        };
        let root = PathBuf::from(root);
        let (directory, _lease) = create(&root).unwrap();
        fs::write(
            root.join("ready.tmp"),
            directory.to_string_lossy().as_bytes(),
        )
        .unwrap();
        fs::rename(root.join("ready.tmp"), root.join("ready")).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn killed_second_process_is_reclaimed_but_its_live_lease_is_not() {
        let root = tempfile::tempdir().unwrap();
        let (live, _lease) = create(root.path()).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transcript_cache::tests::subprocess_lease_fixture",
                "--nocapture",
            ])
            .env("CAGENTS_CACHE_LEASE_FIXTURE", root.path())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !root.path().join("ready").exists() {
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("second cache holder never became ready");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let second = PathBuf::from(fs::read_to_string(root.path().join("ready")).unwrap());
        let protected = sweep(root.path());
        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(protected.unwrap().count, 0);
        assert!(second.exists());
        assert_eq!(sweep(root.path()).unwrap().count, 1);
        assert!(!second.exists());
        assert!(live.exists());
    }

    #[test]
    fn cache_scan_ignores_symlinks_and_non_cache_names() {
        let root = tempfile::tempdir().unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        fs::write(unrelated.path().join("keep"), "safe").unwrap();
        std::os::unix::fs::symlink(
            unrelated.path(),
            root.path().join(format!("chat-{}", uuid::Uuid::new_v4())),
        )
        .unwrap();
        fs::create_dir(root.path().join("chat-not-a-uuid")).unwrap();
        assert_eq!(usage(root.path()).unwrap().directories.count, 0);
        assert_eq!(sweep(root.path()).unwrap().count, 0);
        assert!(unrelated.path().join("keep").exists());
    }

    #[test]
    fn sweep_returns_immediately_when_creation_gate_is_held() {
        let root = tempfile::tempdir().unwrap();
        let (orphan, lease) = create(root.path()).unwrap();
        drop(lease);

        for mode in [libc::LOCK_SH, libc::LOCK_EX] {
            let gate = crate::instance::owned_file_lock(
                private_file(&root.path().join("transcript-cache.lock")).unwrap(),
                mode | libc::LOCK_NB,
            )
            .unwrap();
            let started = std::time::Instant::now();
            let removed = sweep(root.path()).unwrap();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "sweep blocked while creation gate was held"
            );
            assert_eq!((removed.count, removed.bytes), (0, 0));
            assert!(orphan.exists());
            drop(gate);
        }

        let sweep_lock = crate::instance::owned_file_lock(
            private_file(&root.path().join("transcript-cache-sweep.lock")).unwrap(),
            libc::LOCK_EX | libc::LOCK_NB,
        )
        .unwrap();
        let removed = sweep(root.path()).unwrap();
        assert_eq!((removed.count, removed.bytes), (0, 0));
        assert!(orphan.exists());
        drop(sweep_lock);

        assert_eq!(sweep(root.path()).unwrap().count, 1);
        assert!(!orphan.exists());
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn usage_counts_transcript_databases_separately_from_other_cache_files() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("payload"), b"outside").unwrap();
        let cache = root
            .path()
            .join(format!("chat-{}", uuid::Uuid::from_u128(1)));
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("transcript.sqlite"), b"abc").unwrap();
        fs::write(cache.join("transcript.sqlite-wal"), b"de").unwrap();
        fs::write(cache.join("actor-journal.sqlite"), b"f").unwrap();
        fs::create_dir(cache.join("nested")).unwrap();
        fs::write(cache.join("nested/file"), b"not direct").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("payload"),
            cache.join("transcript.sqlite-shm"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            root.path()
                .join(format!("chat-{}", uuid::Uuid::from_u128(2))),
        )
        .unwrap();
        fs::create_dir(root.path().join("chat-not-a-uuid")).unwrap();
        let observed = usage(root.path()).unwrap();
        assert_eq!(
            (observed.directories.count, observed.directories.bytes),
            (1, 6)
        );
        assert_eq!((observed.databases.count, observed.databases.bytes), (1, 5));
    }
}
