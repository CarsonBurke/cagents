//! Authenticate exclusive flock owners using their exact locked descriptors.
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::{collections::BTreeSet, fs, io, path::Path};

/// Prove an inherited exclusive lock still protects the expected private path.
#[cfg(target_os = "macos")]
pub(crate) fn verify_inherited_exclusive_at(file: &fs::File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let actual = file.metadata()?;
    let same_path = || -> io::Result<bool> {
        let named = fs::symlink_metadata(path)?;
        Ok(named.is_file() && (named.dev(), named.ino()) == (actual.dev(), actual.ino()))
    };
    if !actual.is_file()
        || actual.uid() != crate::daemon::current_uid()
        || actual.mode() & 0o077 != 0
        || actual.nlink() != 1
        || !same_path()?
    {
        return Err(io::Error::other("inherited a different installation fence"));
    }
    verify_inherited_exclusive(file)?;
    if !same_path()? {
        return Err(io::Error::other(
            "installation fence changed during validation",
        ));
    }
    Ok(())
}

/// Verify an exclusive flock on a description passed by a trusted updater.
/// The caller must retain custody throughout transfer and never explicitly
/// unlock. Darwin cannot atomically inspect a flock's owning description:
/// independent contention alone could come from another description, and
/// attempting an exclusive flock alone could acquire a previously free lock.
#[cfg(target_os = "macos")]
pub(crate) fn verify_inherited_exclusive(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    require_lock_history(file)?;
    let independent = crate::descriptor::reopen(file, 0)?;
    // SAFETY: both files are live. The independent probe never changes the
    // supplied description's lock. Neither probe waits on a competing owner.
    if unsafe { libc::flock(independent.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        return Err(io::Error::other("inherited exclusive flock is not held"));
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::WouldBlock {
        return Err(error);
    }
    // SAFETY: `file` keeps the supplied descriptor live through validation.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other(
            "exclusive flock belongs to another description",
        ));
    }
    Ok(())
}

/// Reject newly opened descriptions even if they name a contended inode.
/// XNU's FWASLOCKED belongs to the open description. It survives LOCK_UN,
/// so the private transfer must still preserve custody without unlocking.
#[cfg(target_os = "macos")]
pub(crate) fn require_lock_history(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    const FWASLOCKED: libc::c_int = 0x4000;
    // SAFETY: F_GETFL reads flags on this live descriptor and takes no pointer.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if flags & FWASLOCKED == 0 {
        return Err(io::Error::other(
            "inherited description has never held a flock",
        ));
    }
    Ok(())
}

/// How many times the kernel index is read before believing that no
/// candidate it names holds the lock.
#[cfg(target_os = "linux")]
pub const INDEX_READS: usize = 3;

/// Inspect the flock on this exact Linux description, including a flock
/// originally acquired by another process before the descriptor was passed.
#[cfg(target_os = "linux")]
pub(crate) fn description_holds_exclusive_lock(file: &fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    Ok(info
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 8
                && fields[1..4] == ["FLOCK", "ADVISORY", "WRITE"]
                && fields[6..8] == ["0", "EOF"]
        }))
}

#[cfg(target_os = "linux")]
pub(crate) fn flock_owner(line: &str, metadata: &fs::Metadata) -> Option<u32> {
    let fields: Vec<_> = line.split_whitespace().collect();
    if fields.len() != 8
        || fields[1..4] != ["FLOCK", "ADVISORY", "WRITE"]
        || fields[6..8] != ["0", "EOF"]
    {
        return None;
    }
    let identity: Vec<_> = fields[5].split(':').collect();
    if identity.len() != 3
        || u64::from_str_radix(identity[0], 16).is_err()
        || u64::from_str_radix(identity[1], 16).is_err()
        || identity[2].parse::<u64>().ok() != Some(metadata.ino())
    {
        return None;
    }
    fields[4].parse::<u32>().ok().filter(|pid| *pid > 1)
}

/// The holders of `expected` that `prove` accepts, from the pids
/// `/proc/locks` names for its inode and any `extra` candidates.
///
/// The kernel serves that file a page per read(2) and resumes each page by
/// position, so when other locks come and go between pages, a lock held
/// throughout can be skipped; on a host with hundreds of locks that happens
/// to a few percent of reads. The index is also keyed by inode alone here, so
/// another filesystem's row can stand in for the skipped one. Until some
/// candidate is proven, the index is read again.
#[cfg(target_os = "linux")]
pub(crate) fn proven_owners<T>(
    proc_root: &Path,
    expected: &fs::Metadata,
    extra: &[u32],
    prove: impl FnMut(u32) -> io::Result<Option<T>>,
) -> io::Result<Vec<T>> {
    proven_owners_from(
        || fs::read_to_string(proc_root.join("locks")),
        expected,
        extra,
        prove,
    )
}

/// Darwin keeps no lock index, so only the `extra` candidates a caller
/// recorded can be proven.
#[cfg(target_os = "macos")]
pub(crate) fn proven_owners<T>(
    _proc_root: &Path,
    _expected: &fs::Metadata,
    extra: &[u32],
    mut prove: impl FnMut(u32) -> io::Result<Option<T>>,
) -> io::Result<Vec<T>> {
    let candidates: BTreeSet<u32> = extra.iter().copied().filter(|pid| *pid > 1).collect();
    let mut proven = Vec::new();
    for pid in candidates {
        if let Some(owner) = prove(pid)? {
            proven.push(owner);
        }
    }
    Ok(proven)
}

#[cfg(target_os = "linux")]
fn proven_owners_from<T>(
    mut read: impl FnMut() -> io::Result<String>,
    expected: &fs::Metadata,
    extra: &[u32],
    mut prove: impl FnMut(u32) -> io::Result<Option<T>>,
) -> io::Result<Vec<T>> {
    for _ in 0..INDEX_READS {
        let candidates: BTreeSet<u32> = read()?
            .lines()
            .filter_map(|line| flock_owner(line, expected))
            .chain(extra.iter().copied().filter(|pid| *pid > 1))
            .collect();
        let mut proven = Vec::new();
        for pid in candidates {
            if let Some(owner) = prove(pid)? {
                proven.push(owner);
            }
        }
        if !proven.is_empty() {
            return Ok(proven);
        }
    }
    Ok(Vec::new())
}

#[cfg(any(test, feature = "update-worker"))]
#[cfg(target_os = "linux")]
pub(crate) fn fdinfo_owns_lock(info: &str, pid: u32, metadata: &fs::Metadata) -> bool {
    info.lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|line| flock_owner(line, metadata) == Some(pid))
}

#[cfg(any(test, feature = "update-worker"))]
#[cfg(target_os = "linux")]
pub(crate) fn process_owns_lock(
    process: &Path,
    pid: u32,
    expected: &fs::Metadata,
) -> io::Result<bool> {
    Ok(fs::read_dir(process.join("fdinfo"))?
        .filter_map(Result::ok)
        .any(|entry| {
            let descriptor = process.join("fd").join(entry.file_name());
            let matches = |actual: fs::Metadata| {
                actual.dev() == expected.dev() && actual.ino() == expected.ino()
            };
            fs::metadata(&descriptor).is_ok_and(&matches)
                && fs::read_to_string(entry.path())
                    .is_ok_and(|info| fdinfo_owns_lock(&info, pid, expected))
                && fs::metadata(&descriptor).is_ok_and(matches)
        }))
}

/// `/proc/locks` is an inode index, not a file identity proof: Btrfs prints
/// the superblock device there, while stat reports the subvolume device.
/// Disambiguate candidates with fdinfo and stat of the same descriptor.
#[cfg(all(target_os = "linux", any(test, feature = "update-worker")))]
pub(crate) fn holder_pid(proc_root: &Path, expected: &fs::Metadata) -> io::Result<Option<u32>> {
    // This index is advisory contender discovery. Losing procfs visibility is
    // not proof of an owner and must not abort a requested shutdown; flock on
    // the caller's own validated file remains the authoritative reservation.
    let owners = proven_owners(proc_root, expected, &[], |pid| {
        let process = proc_root.join(pid.to_string());
        // Inode collisions can belong to another user's filesystem. Exclude
        // those owners before their private fdinfo can refuse inspection.
        // A process may exit, revoke inspection, or change namespaces
        // between the index read and this proof. It is not a proven owner.
        Ok(match fs::metadata(&process) {
            Ok(metadata) if metadata.uid() == expected.uid() => {
                process_owns_lock(&process, pid, expected)
                    .unwrap_or(false)
                    .then_some(pid)
            }
            _ => None,
        })
    });
    Ok(owners.ok().and_then(|owners| owners.into_iter().next()))
}

/// Darwin never names a flock's holder: `F_GETLK` reports pid -1 for flock
/// locks and there is no lock index. Discovery is advisory, and a missing
/// index is already "no proven owner", so this answers that; flock on the
/// caller's own validated file remains the authoritative reservation.
#[cfg(all(target_os = "macos", any(test, feature = "update-worker")))]
pub(crate) fn holder_pid(_proc_root: &Path, _expected: &fs::Metadata) -> io::Result<Option<u32>> {
    Ok(None)
}

// These fixtures fake Linux's `/proc` lock index.
#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const PID: u32 = 42;

    fn lock_record(metadata: &fs::Metadata) -> String {
        // Deliberately differ from st_dev, as on Btrfs subvolumes.
        format!(
            "1: FLOCK ADVISORY WRITE {PID} {:02x}:{:02x}:{} 0 EOF\n",
            libc::major(metadata.dev()),
            libc::minor(metadata.dev()) ^ 1,
            metadata.ino(),
        )
    }

    fn fake_process(proc_root: &Path, record: &str) -> std::path::PathBuf {
        let process = proc_root.join(PID.to_string());
        fs::create_dir_all(process.join("fdinfo")).unwrap();
        fs::create_dir(process.join("fd")).unwrap();
        fs::write(proc_root.join("locks"), record).unwrap();
        process
    }

    #[test]
    fn lease_handoff_finds_holder_when_kernel_device_differs_from_stat() {
        let root = tempfile::tempdir().unwrap();
        let lock = tempfile::NamedTempFile::new().unwrap();
        let expected = lock.as_file().metadata().unwrap();
        let record = lock_record(&expected);
        let process = fake_process(root.path(), &record);
        symlink(lock.path(), process.join("fd/7")).unwrap();
        fs::write(process.join("fdinfo/7"), format!("lock: {record}")).unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), Some(PID));
    }

    #[test]
    fn lease_handoff_skips_foreign_candidate_before_authenticating_its_owner() {
        let root = tempfile::tempdir().unwrap();
        let lock = tempfile::NamedTempFile::new().unwrap();
        let expected = lock.as_file().metadata().unwrap();
        // An ordinary user cannot enumerate init's fdinfo. Root has no
        // foreign-owner permission boundary to exercise with this fixture.
        if fs::metadata("/proc/1").unwrap().uid() == expected.uid() {
            return;
        }
        let record = lock_record(&expected);
        let foreign = record.replace(&format!("WRITE {PID} "), "WRITE 41 ");
        let process = fake_process(root.path(), &format!("{foreign}{record}"));
        symlink("/proc/1", root.path().join("41")).unwrap();
        symlink(lock.path(), process.join("fd/7")).unwrap();
        fs::write(process.join("fdinfo/7"), format!("lock: {record}")).unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), Some(PID));
    }

    #[test]
    fn a_held_lock_skipped_by_one_index_read_is_found_by_the_next() {
        let lock = tempfile::NamedTempFile::new().unwrap();
        let expected = lock.as_file().metadata().unwrap();
        let prove = |pid: u32| Ok((pid == PID).then_some(pid));
        // The first read skipped the holder's row; another filesystem's lock
        // on the same inode number still matched, but proves nothing.
        let collision = lock_record(&expected).replace(&format!("WRITE {PID} "), "WRITE 41 ");
        let mut tables = vec![collision.clone(), collision + &lock_record(&expected)].into_iter();
        let owners = proven_owners_from(|| Ok(tables.next().unwrap()), &expected, &[], prove);
        assert_eq!(owners.unwrap(), [PID]);
        // A candidate from elsewhere needs no index row.
        let owners = proven_owners_from(|| Ok(String::new()), &expected, &[PID], prove);
        assert_eq!(owners.unwrap(), [PID]);
        // An unheld lock is believed absent after a bounded number of reads.
        let mut reads = 0;
        let read = || {
            reads += 1;
            Ok(String::new())
        };
        assert!(
            proven_owners_from(read, &expected, &[], prove)
                .unwrap()
                .is_empty()
        );
        assert_eq!(reads, INDEX_READS);
    }

    #[test]
    fn lease_handoff_missing_kernel_index_is_not_a_proven_owner() {
        let root = tempfile::tempdir().unwrap();
        let lock = tempfile::NamedTempFile::new().unwrap();
        let expected = lock.as_file().metadata().unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), None);
        fs::create_dir(root.path().join("locks")).unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), None);
    }

    #[test]
    fn lease_handoff_skips_uninspectable_candidates_and_continues_to_proven_owner() {
        let root = tempfile::tempdir().unwrap();
        let lock = tempfile::NamedTempFile::new().unwrap();
        let expected = lock.as_file().metadata().unwrap();
        let record = lock_record(&expected);
        let inaccessible = record.replace(&format!("WRITE {PID} "), "WRITE 41 ");
        let process = fake_process(root.path(), &format!("{inaccessible}{record}"));
        fs::create_dir(root.path().join("41")).unwrap();
        // Reading a vanished or inaccessible fdinfo is not ownership proof.
        // ENOTDIR also exercises the error path reliably under root test runs.
        fs::write(root.path().join("41/fdinfo"), "not a directory").unwrap();
        symlink(lock.path(), process.join("fd/7")).unwrap();
        fs::write(process.join("fdinfo/7"), format!("lock: {record}")).unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), Some(PID));
        fs::remove_file(process.join("fdinfo/7")).unwrap();
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), None);
    }

    #[test]
    fn lease_handoff_rejects_same_inode_on_another_device() {
        let root = tempfile::tempdir().unwrap();
        // Pseudo-filesystem roots usually share inode 1 on distinct devices,
        // so no mounts or changes to either filesystem are needed for the
        // fixture. A sandbox may bind-mount some of them instead, as the
        // release builder does /sys, so take the first that still qualifies.
        let expected = fs::metadata("/proc").unwrap();
        let Some((unrelated_path, unrelated)) =
            ["/sys", "/dev/pts", "/dev/mqueue", "/sys/fs/cgroup"]
                .into_iter()
                .filter_map(|path| Some((path, fs::metadata(path).ok()?)))
                .find(|(_, other)| other.ino() == expected.ino() && other.dev() != expected.dev())
        else {
            eprintln!("skipped: no filesystem root here shares /proc's inode on another device");
            return;
        };
        assert_eq!(expected.ino(), unrelated.ino());
        assert_ne!(expected.dev(), unrelated.dev());
        let record = lock_record(&expected);
        let process = fake_process(root.path(), &record);
        // The flock record matches the indexed inode, but fd stat proves it
        // belongs to another device. An unlocked target fd cannot supply proof.
        symlink(unrelated_path, process.join("fd/7")).unwrap();
        fs::write(process.join("fdinfo/7"), format!("lock: {record}")).unwrap();
        symlink("/proc", process.join("fd/8")).unwrap();
        fs::write(process.join("fdinfo/8"), "pos: 0\n").unwrap();
        assert!(!process_owns_lock(&process, PID, &expected).unwrap());
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), None);
        // Nor can an unrelated flock in the correct descriptor authenticate it.
        let other_inode = record.replace(&format!(":{} ", expected.ino()), ":2 ");
        fs::write(process.join("fdinfo/8"), format!("lock: {other_inode}")).unwrap();
        assert!(!process_owns_lock(&process, PID, &expected).unwrap());
        assert_eq!(holder_pid(root.path(), &expected).unwrap(), None);
    }
}
