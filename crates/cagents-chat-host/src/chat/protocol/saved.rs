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
    write(root, session, fact, source, false)
}

/// Replace a mutable fact atomically. Permission modes are outside transcript retention.
pub(super) fn replace<T: Fact>(root: &Path, session: &str, fact: &T) -> io::Result<()> {
    write(root, session, fact, None, true)
}

pub(super) fn remove<T: Fact>(root: &Path, session: &str, identity: &str) -> io::Result<()> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let scope = match Scope::open(root, T::KIND, session, false, libc::LOCK_EX) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    match fs_safety::unlink_within(&scope.directory, OsStr::new(&file_name(identity))) {
        Ok(()) => fs_safety::sync_directory(&scope.directory),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn write<T: Fact>(
    root: &Path,
    session: &str,
    fact: &T,
    source: Option<&Source>,
    replace: bool,
) -> io::Result<()> {
    T::validate_scope(session).map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(fact)?;
    if bytes.len() as u64 > T::MAX_BYTES {
        return Err(oversized::<T>());
    }
    let scope = Scope::open(root, T::KIND, session, true, libc::LOCK_EX)?;
    let directory = &scope.directory;
    if let Some(source) = source {
        remember(directory, source);
    }
    let name = file_name(&fact.identity());
    if !replace && fs_safety::metadata_beneath(directory, Path::new(&name)).is_ok() {
        return Ok(());
    }
    publish(directory, OsStr::new(&name), &bytes, replace).map(drop)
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
    publish_with_time(directory, OsStr::new(ACCESSED), b"", true, Some(time)).map(drop)
}

fn publish(directory: &Root, name: &OsStr, bytes: &[u8], replace: bool) -> io::Result<bool> {
    publish_with_time(directory, name, bytes, replace, None)
}

fn publish_with_time(
    directory: &Root,
    name: &OsStr,
    bytes: &[u8],
    replace: bool,
    modified: Option<SystemTime>,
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
        fs_safety::sync_directory(directory)?;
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

fn read_bytes(directory: &Root, name: &OsStr, limit: u64) -> io::Result<Vec<u8>> {
    let file = fs_safety::open_beneath(directory, Path::new(name)).map_err(io_error)?;
    if !private_file(&file.metadata()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Expected a singly linked private file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}
