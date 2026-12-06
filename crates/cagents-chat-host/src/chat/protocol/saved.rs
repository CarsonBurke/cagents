//! Private facts omitted from provider transcripts, stored by kind and session.
use crate::fs_safety::{self, ResolveError, Root};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CString, OsStr},
    fs::Metadata,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub(super) mod retention;

pub(super) const BLOCKED_CALLS: &str = "claude-blocked-calls";
pub(super) const STOP_MARKERS: &str = "claude-stop-markers";
pub(super) const QUESTIONS: &str = "antigravity-question-records";

const SOURCE: &str = ".provider";
const ACCESSED: &str = ".accessed";
const ACCESS_INTERVAL: Duration = Duration::from_secs(60 * 60);
const MAX_SOURCE_BYTES: u64 = 16 * 1024;
/// Bound the work of opening a conversation even before the first collection.
const MAX_FACTS: usize = 1024;

pub(super) trait Fact: Serialize + DeserializeOwned {
    const KIND: &'static str;
    const LABEL: &'static str;
    const MAX_BYTES: u64 = 16 * 1024;
    fn validate_scope(scope: &str) -> Result<(), String>;
    fn identity(&self) -> String;
}

/// Paths are for presence checks only. Every mutation stays under the cagents
/// data root. Legacy records without a source still expire by age and quota.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) enum Source {
    Claude {
        config: PathBuf,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inode: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<u64>,
    },
    Antigravity {
        home: PathBuf,
        inode: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<u64>,
        session: uuid::Uuid,
    },
}

impl Source {
    pub(super) fn claude(config: PathBuf, cwd: PathBuf) -> Self {
        // Use the provider directory itself for later no-follow probes. The
        // launch spelling can pass through an account or home symlink.
        let config = config.canonicalize().unwrap_or(config);
        let metadata = (|| {
            let system = Root::open(Path::new("/")).ok()?;
            let relative = system_relative(&config).ok()?;
            let home = fs_safety::open_directory_beneath(&system, &relative).ok()?;
            home.metadata().ok()
        })();
        Self::Claude {
            config,
            cwd,
            inode: metadata.as_ref().map(MetadataExt::ino),
            device: metadata.as_ref().map(MetadataExt::dev),
        }
    }
}

pub(super) fn root() -> Option<PathBuf> {
    // Tests, including other crates' harnesses, supply their own private roots.
    if cfg!(test) || crate::test_binary::is_test_binary() {
        return None;
    }
    Some(crate::instance::project_dirs()?.data_local_dir().to_owned())
}

fn file_name(identity: &str) -> String {
    format!("{:x}.json", Sha256::digest(identity.as_bytes()))
}

fn io_error(error: ResolveError) -> io::Error {
    let kind = if error.is_not_found() {
        io::ErrorKind::NotFound
    } else {
        io::ErrorKind::Other
    };
    io::Error::new(kind, error)
}

fn system_relative(path: &Path) -> io::Result<PathBuf> {
    crate::secure_file::sqlite_path(path)
        .strip_prefix("/")
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_owned)
        .ok_or_else(|| io::Error::other("Expected an absolute storage path below /"))
}

fn data_root(path: &Path, create: bool) -> io::Result<Root> {
    let system = Root::open(Path::new("/"))?;
    let path = system_relative(path)?;
    let directory = if create {
        fs_safety::create_directories_beneath(&system, &path, 0o700)
    } else {
        fs_safety::open_directory_beneath(&system, &path)
    }
    .map_err(io_error)?;
    require_owned(&directory)?;
    Ok(directory)
}

fn require_owned(directory: &Root) -> io::Result<()> {
    if directory.metadata()?.uid() != crate::daemon::current_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Storage directory has another owner",
        ));
    }
    Ok(())
}

fn locks(root: &Root) -> io::Result<Root> {
    let directory =
        fs_safety::create_directories_beneath(root, Path::new(".saved-transcript-locks"), 0o700)
            .map_err(io_error)?;
    require_owned(&directory)?;
    Ok(directory)
}

fn lock(directory: &Root, name: &OsStr, operation: i32) -> io::Result<crate::instance::OwnedLock> {
    let file = fs_safety::open_or_create_within(directory, name, 0o600).map_err(io_error)?;
    if !private_file(&file.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe transcript lock",
        ));
    }
    crate::instance::owned_file_lock(file, operation)
}

fn lock_name(session: &str) -> String {
    // Both Claude kinds use the same lock, even before either scope exists.
    // A fixed set of locks avoids a second unbounded store of session IDs.
    format!("{:02x}", Sha256::digest(session.as_bytes())[0] % 64)
}

struct Scope {
    directory: Root,
    lock: Option<crate::instance::OwnedLock>,
}

impl Scope {
    fn open(
        root: &Path,
        kind: &str,
        session: &str,
        create: bool,
        operation: i32,
    ) -> io::Result<Self> {
        let root = data_root(root, create)?;
        let relative = Path::new(kind).join(session);
        if !create {
            // A missing scope needs no lock files or directories.
            fs_safety::open_directory_beneath(&root, &relative).map_err(io_error)?;
        }
        let lock =
            locks(&root).and_then(|locks| lock(&locks, OsStr::new(&lock_name(session)), operation));
        let lock = if operation == libc::LOCK_SH {
            // Read-only copies of instance state can still replay their facts.
            // Each file is opened beneath the pinned scope and read atomically.
            lock.ok()
        } else {
            Some(lock?)
        };
        let directory = if create {
            fs_safety::create_directories_beneath(&root, &relative, 0o700)
        } else {
            fs_safety::open_directory_beneath(&root, &relative)
        }
        .map_err(io_error)?;
        require_owned(&directory)?;
        Ok(Self { directory, lock })
    }
}

fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

fn private_file(metadata: &Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == crate::daemon::current_uid()
        && metadata.nlink() == 1
        && metadata.mode() & 0o077 == 0
}

fn oversized<T: Fact>() -> io::Error {
    io::Error::other(format!("{} exceeds its size limit", T::LABEL))
}

/// Publish an immutable fact once, with optional provider source information.
pub(super) fn save<T: Fact>(
    root: &Path,
    session: &str,
    fact: &T,
    source: Option<&Source>,
) -> io::Result<()> {
    save_with_sync(root, session, fact, source, fs_safety::sync_directory)
}

/// Replace a mutable fact atomically. Permission modes are outside transcript retention.
pub(super) fn replace<T: Fact>(root: &Path, session: &str, fact: &T) -> io::Result<()> {
    replace_with_sync(root, session, fact, fs_safety::sync_directory)
}

fn replace_with_sync<T: Fact>(
    root: &Path,
    session: &str,
    fact: &T,
    mut sync: impl FnMut(&Root) -> io::Result<()>,
) -> io::Result<()> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let bytes = fact_bytes(fact)?;
    let scope = Scope::open(root, T::KIND, session, true, libc::LOCK_EX)?;
    publish_with_time(
        &scope.directory,
        OsStr::new(&file_name(&fact.identity())),
        &bytes,
        true,
        None,
        &mut sync,
    )?;
    sync_fact_parents(&scope.directory, sync)
}

pub(super) fn remove<T: Fact>(root: &Path, session: &str, identity: &str) -> io::Result<()> {
    remove_with_sync::<T>(root, session, identity, fs_safety::sync_directory)
}

fn remove_with_sync<T: Fact>(
    root: &Path,
    session: &str,
    identity: &str,
    sync: impl FnOnce(&Root) -> io::Result<()>,
) -> io::Result<()> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let scope = match Scope::open(root, T::KIND, session, false, libc::LOCK_EX) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if let Err(error) = fs_safety::unlink_within(&scope.directory, OsStr::new(&file_name(identity)))
        && !error.is_not_found()
    {
        return Err(io_error(error));
    }
    // An earlier attempt may have unlinked the receipt but failed to flush it.
    sync(&scope.directory)
}

fn fact_bytes<T: Fact>(fact: &T) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(fact)?;
    if bytes.len() as u64 > T::MAX_BYTES {
        return Err(oversized::<T>());
    }
    Ok(bytes)
}

fn save_with_sync<T: Fact>(
    root: &Path,
    session: &str,
    fact: &T,
    source: Option<&Source>,
    mut sync: impl FnMut(&Root) -> io::Result<()>,
) -> io::Result<()> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let bytes = fact_bytes(fact)?;
    let scope = Scope::open(root, T::KIND, session, true, libc::LOCK_EX)?;
    let directory = &scope.directory;
    if let Some(source) = source {
        remember(directory, source);
    }
    let name = file_name(&fact.identity());
    let name = OsStr::new(&name);
    let existing = match fs_safety::metadata_beneath(directory, Path::new(name)) {
        Ok(_) => true,
        Err(error) if error.is_not_found() => false,
        Err(error) => return Err(io_error(error)),
    };
    let mut sync_publication = |directory: &Root| {
        // Reject anything that replay could not open, including the two-link
        // state an older writer can leave during publication.
        open_private_record(directory, name)?;
        sync(directory)
    };
    if existing || !publish_with_time(directory, name, &bytes, false, None, &mut sync_publication)?
    {
        // A prior attempt may have made the name visible before its sync.
        sync_publication(directory)?;
    }
    sync_fact_parents(directory, sync)
}

fn sync_fact_parents(
    directory: &Root,
    mut sync: impl FnMut(&Root) -> io::Result<()>,
) -> io::Result<()> {
    let system = Root::open(Path::new("/"))?;
    let relative = system_relative(directory.path())?;
    let device = directory.metadata()?.dev();
    let mount = directory_mount(directory)?;

    // Existing names may come from an interrupted save or another session
    // creating shared parents. Sync each name in its parent on every retry.
    let mut child = directory.try_clone()?;
    for path in relative.ancestors().skip(1) {
        let parent = if path.as_os_str().is_empty() {
            system.try_clone()?
        } else {
            fs_safety::open_directory_beneath(&system, path).map_err(io_error)?
        };
        let name = child.path().file_name().expect("child is below /");
        let named = fs_safety::metadata_beneath(&parent, Path::new(name)).map_err(io_error)?;
        if !same_inode(&child.metadata()?, &named) {
            return Err(io::Error::other("Saved transcript directory moved"));
        }
        if parent.metadata()?.dev() != device
            || mount
                .zip(directory_mount(&parent)?)
                .is_some_and(|(child, parent)| child != parent)
        {
            break;
        }
        if let Err(error) = sync(&parent)
            && !can_skip_parent_sync(&parent, &error)
        {
            return Err(error);
        }
        child = parent;
    }
    Ok(())
}

fn can_skip_parent_sync(parent: &Root, error: &io::Error) -> bool {
    if error.raw_os_error() != Some(libc::EACCES) {
        return false;
    }
    // A searchable ancestor can forbid reopening for sync. If the kernel
    // also denies creating entries there, this write could only have used
    // its existing child. Keep walking to sync the ancestor's own entry.
    // SAFETY: parent keeps the descriptor live and both C strings are static.
    // Linux uses the kernel check directly so ACLs are honored.
    #[cfg(target_os = "linux")]
    let access = unsafe {
        libc::syscall(
            libc::SYS_faccessat2,
            parent.as_fd().as_raw_fd(),
            c"".as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EMPTY_PATH | libc::AT_EACCESS,
        )
    };
    #[cfg(target_os = "macos")]
    let access = {
        // Darwin's sys/unistd.h defines _APPEND_OK and _EXECUTE_OK for
        // creating a subdirectory and searching. W_OK also requires the
        // right to create files, which an ACL can deny independently.
        const APPEND_OK: libc::c_int = 1 << 13;
        const EXECUTE_OK: libc::c_int = 1 << 11;
        // SAFETY: parent retains its descriptor and the literal is static.
        unsafe {
            libc::faccessat(
                parent.as_fd().as_raw_fd(),
                c".".as_ptr(),
                APPEND_OK | EXECUTE_OK,
                libc::AT_EACCESS,
            )
        }
    };
    access < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EACCES)
}

fn directory_mount(directory: &Root) -> io::Result<Option<u64>> {
    match fs_safety::recovery_directory_stamp(directory) {
        Ok(stamp) => Ok(Some(stamp.mount_id)),
        // Linux kernels and sandboxes without statx mount IDs still expose
        // filesystem device numbers through fstat.
        #[cfg(target_os = "linux")]
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                || matches!(
                    error.raw_os_error(),
                    Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
                ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Refresh the source after successful Claude history loading, including when
/// an existing UUID was reopened from a different provider account.
pub(super) fn remember_claude(root: &Path, session: &str, source: &Source) {
    for kind in [BLOCKED_CALLS, STOP_MARKERS] {
        if let Ok(scope) = Scope::open(root, kind, session, false, libc::LOCK_EX) {
            remember(&scope.directory, source);
        }
    }
}

fn remember(directory: &Root, source: &Source) {
    let result = (|| {
        if read_source(directory).as_ref() == Some(source) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(source)?;
        if bytes.len() as u64 <= MAX_SOURCE_BYTES {
            publish(directory, OsStr::new(SOURCE), &bytes, true)?;
        }
        Ok::<_, io::Error>(())
    })();
    if let Err(error) = result {
        tracing::debug!(%error, "Cannot save provider transcript location");
    }
}

fn read_source(directory: &Root) -> Option<Source> {
    serde_json::from_slice(&read_bytes(directory, OsStr::new(SOURCE), MAX_SOURCE_BYTES).ok()?).ok()
}

fn renew_loaded<T: Fact>(scope: &Scope) {
    if scope.lock.is_none() || !matches!(T::KIND, BLOCKED_CALLS | STOP_MARKERS | QUESTIONS) {
        return;
    }
    let path = Path::new(ACCESSED);
    let now = SystemTime::now();
    if fs_safety::metadata_beneath(&scope.directory, path)
        .ok()
        .filter(private_file)
        .and_then(|metadata| metadata.modified().ok())
        .is_some_and(|modified| now.duration_since(modified).unwrap_or_default() < ACCESS_INTERVAL)
    {
        return;
    }
    // Atomic replacement also changes the scope's directory stamp, so a
    // collector that inventoried the scope before this read defers eviction.
    if let Err(error) = publish_accessed(&scope.directory, now) {
        tracing::debug!(%error, "Could not renew saved transcript retention");
    }
}

fn publish_accessed(directory: &Root, time: SystemTime) -> io::Result<()> {
    publish_with_time(
        directory,
        OsStr::new(ACCESSED),
        b"",
        true,
        Some(time),
        fs_safety::sync_directory,
    )
    .map(drop)
}

fn publish(directory: &Root, name: &OsStr, bytes: &[u8], replace: bool) -> io::Result<bool> {
    publish_with_time(
        directory,
        name,
        bytes,
        replace,
        None,
        fs_safety::sync_directory,
    )
}

fn publish_with_time(
    directory: &Root,
    name: &OsStr,
    bytes: &[u8],
    replace: bool,
    modified: Option<SystemTime>,
    sync: impl FnOnce(&Root) -> io::Result<()>,
) -> io::Result<bool> {
    let (mut file, temporary) =
        fs_safety::create_temporary_in(directory, 0o600).map_err(io_error)?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(modified) = modified {
            file.set_modified(modified)?;
        }
        file.sync_all()?;
        if replace {
            fs_safety::rename_within(directory, &temporary, name).map_err(io_error)?;
        } else {
            match fs_safety::rename_new_within(directory, &temporary, name) {
                Ok(()) => {}
                Err(error) if error.is_already_exists() => return Ok(false),
                // Keep the hard-link fallback of tempfile::persist_noclobber
                // on filesystems that cannot rename with exclusive creation.
                Err(_) => match link_new(directory, &temporary, name) {
                    Ok(()) => fs_safety::unlink_within(directory, &temporary).map_err(io_error)?,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
                    Err(error) => return Err(error),
                },
            }
        }
        sync(directory)?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = fs_safety::unlink_within(directory, &temporary);
    }
    result
}

fn link_new(directory: &Root, temporary: &OsStr, name: &OsStr) -> io::Result<()> {
    let temporary = CString::new(temporary.as_encoded_bytes())?;
    let name = CString::new(name.as_encoded_bytes())?;
    let directory = directory.as_fd().as_raw_fd();
    // SAFETY: both names are generated single components, and the retained
    // directory and C strings outlive linkat. With no flags it follows no link.
    let status =
        unsafe { libc::linkat(directory, temporary.as_ptr(), directory, name.as_ptr(), 0) };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn load<T: Fact>(root: &Path, session: &str) -> io::Result<Vec<T>> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let scope = match Scope::open(root, T::KIND, session, false, libc::LOCK_SH) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let directory = &scope.directory;
    let (names, _) = fs_safety::first_entries_beneath(directory, Path::new(""), 2 * MAX_FACTS)
        .map_err(io_error)?;
    let mut facts = Vec::new();
    for name in names {
        if facts.len() == MAX_FACTS {
            tracing::warn!("Reading only the first {MAX_FACTS} saved {}s", T::LABEL);
            break;
        }
        if Path::new(&name).extension() != Some(OsStr::new("json")) {
            continue;
        }
        match read::<T>(directory, &name) {
            Ok(fact) => facts.push(fact),
            Err(error) => tracing::warn!(%error, "Cannot read a saved {}", T::LABEL),
        }
    }
    if !facts.is_empty() {
        renew_loaded::<T>(&scope);
    }
    Ok(facts)
}

pub(super) fn find<T: Fact>(root: &Path, session: &str, identity: &str) -> io::Result<Option<T>> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let scope = match Scope::open(root, T::KIND, session, false, libc::LOCK_SH) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    match read(&scope.directory, OsStr::new(&file_name(identity))) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(fact) => {
            renew_loaded::<T>(&scope);
            Ok(Some(fact))
        }
        Err(error) => Err(error),
    }
}

fn read<T: Fact>(directory: &Root, name: &OsStr) -> io::Result<T> {
    let bytes = read_bytes(directory, name, T::MAX_BYTES)?;
    if bytes.len() as u64 > T::MAX_BYTES {
        return Err(oversized::<T>());
    }
    let fact: T = serde_json::from_slice(&bytes)?;
    if name != OsStr::new(&file_name(&fact.identity())) {
        return Err(io::Error::other(format!(
            "{} identity does not match its file",
            T::LABEL
        )));
    }
    Ok(fact)
}

fn open_private_record(directory: &Root, name: &OsStr) -> io::Result<std::fs::File> {
    let file = fs_safety::open_beneath(directory, Path::new(name)).map_err(io_error)?;
    if !private_file(&file.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected a singly linked private file",
        ));
    }
    Ok(file)
}

fn read_bytes(directory: &Root, name: &OsStr, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_private_record(directory, name)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record(u32);

    impl Fact for Record {
        const KIND: &'static str = "records";
        const LABEL: &'static str = "test record";

        fn validate_scope(scope: &str) -> Result<(), String> {
            if scope == "session" {
                Ok(())
            } else {
                Err("invalid session".into())
            }
        }

        fn identity(&self) -> String {
            "record".into()
        }
    }

    #[test]
    fn retry_syncs_the_directory_chain_left_by_a_failed_write() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().canonicalize().unwrap();
        let data = anchor.join("data");
        let root = data.join("instance");
        let kind = root.join(Record::KIND);
        let session = kind.join("session");
        let expected = [session, kind, root.clone(), data, anchor];

        let error = save_with_sync(&root, "session", &Record(1), None, |directory| {
            if directory.path() == expected.last().unwrap() {
                return Err(io::Error::other("parent sync failed"));
            }
            fs_safety::sync_directory(directory)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "parent sync failed");
        assert_eq!(load::<Record>(&root, "session").unwrap(), [Record(1)]);

        let mut synced = Vec::new();
        save_with_sync(&root, "session", &Record(2), None, |directory| {
            fs_safety::sync_directory(directory)?;
            synced.push(directory.path().to_owned());
            Ok(())
        })
        .unwrap();
        assert!(synced.starts_with(&expected), "synced {synced:?}");
        let system = Root::open(Path::new("/")).unwrap();
        let anchor = Root::open(expected.last().unwrap()).unwrap();
        if system.metadata().unwrap().dev() == anchor.metadata().unwrap().dev()
            && directory_mount(&system).unwrap() == directory_mount(&anchor).unwrap()
        {
            assert_eq!(synced.last().unwrap(), system.path());
        }
        assert_eq!(load::<Record>(&root, "session").unwrap(), [Record(1)]);
    }

    #[test]
    fn replacement_syncs_new_ancestors_and_retries_after_a_sync_error() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().canonicalize().unwrap();
        let root = anchor.join("data").join("instance");
        let kind = root.join(Record::KIND);
        let session = kind.join("session");

        let error = replace_with_sync(&root, "session", &Record(1), |directory| {
            if directory.path() == anchor {
                return Err(io::Error::other("ancestor sync failed"));
            }
            fs_safety::sync_directory(directory)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "ancestor sync failed");
        assert_eq!(
            find::<Record>(&root, "session", "record").unwrap(),
            Some(Record(1))
        );

        let mut synced = Vec::new();
        replace_with_sync(&root, "session", &Record(2), |directory| {
            fs_safety::sync_directory(directory)?;
            synced.push(directory.path().to_owned());
            Ok(())
        })
        .unwrap();
        assert!(synced.starts_with(&[session, kind, root.clone(), anchor.join("data"), anchor]));
        assert_eq!(
            find::<Record>(&root, "session", "record").unwrap(),
            Some(Record(2))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacement_accepts_search_only_ancestors_that_cannot_publish_children() {
        use std::os::unix::fs::PermissionsExt;

        if crate::daemon::current_uid() == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap().join("parent");
        let root = parent.join("instance");
        fs::create_dir_all(&root).unwrap();

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o100)).unwrap();
        let established_parent = replace(&root, "session", &Record(1));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
        let writable_parent = replace(&root, "session", &Record(2));
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

        established_parent.unwrap();
        assert_eq!(
            writable_parent.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn invalidation_retries_the_directory_sync_after_unlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let session = root.join(Record::KIND).join("session");
        let record = session.join(file_name("record"));
        replace(&root, "session", &Record(1)).unwrap();

        for _ in 0..2 {
            let error = remove_with_sync::<Record>(&root, "session", "record", |directory| {
                assert_eq!(directory.path(), session);
                assert!(!record.exists());
                Err(io::Error::other("invalidation sync failed"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "invalidation sync failed");
        }

        remove::<Record>(&root, "session", "record").unwrap();
        assert_eq!(find::<Record>(&root, "session", "record").unwrap(), None);
    }

    #[test]
    fn duplicate_must_sync_the_existing_publication_and_keep_its_value() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let leaf = root.join(Record::KIND).join("session");
        let name = file_name("record");
        for value in [1, 2] {
            let error = save_with_sync(&root, "session", &Record(value), None, |directory| {
                assert_eq!(directory.path(), leaf);
                assert_eq!(read::<Record>(directory, OsStr::new(&name))?, Record(1));
                Err(io::Error::other("publication sync failed"))
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "publication sync failed");
        }

        save(&root, "session", &Record(3), None).unwrap();
        assert_eq!(load::<Record>(&root, "session").unwrap(), [Record(1)]);
    }

    #[test]
    fn duplicate_cannot_acknowledge_a_publication_with_two_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        save(root, "session", &Record(1), None).unwrap();
        let directory = root.join(Record::KIND).join("session");
        let temporary = directory.join(".temporary");
        fs::hard_link(directory.join(file_name("record")), &temporary).unwrap();

        let error = save_with_sync(root, "session", &Record(2), None, |_| {
            panic!("synced a fact that replay cannot read")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);

        fs::remove_file(temporary).unwrap();
        save(root, "session", &Record(2), None).unwrap();
        assert_eq!(load::<Record>(root, "session").unwrap(), [Record(1)]);
    }

    #[test]
    fn a_replaced_scope_cannot_be_acknowledged() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let scope = root.join(Record::KIND).join("session");
        let error = save_with_sync(&root, "session", &Record(1), None, |directory| {
            assert_eq!(directory.path(), scope);
            fs::rename(&scope, scope.with_file_name("detached"))?;
            fs::create_dir(&scope)?;
            fs_safety::sync_directory(directory)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Saved transcript directory moved");
        assert!(load::<Record>(&root, "session").unwrap().is_empty());
    }
}
