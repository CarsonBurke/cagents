//! Facts about a provider session that its transcript does not record, kept in
//! cagents' own local data as one small private file per fact, so that a
//! conversation read back later ends as it did live.
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// At most this many facts of a kind are read back for a session, and at most
/// twice as many entries looked at, so a directory that grew without bound,
/// by a fault or by hand, cannot stall opening its conversation.
const MAX_FACTS: usize = 1024;

pub(super) trait Fact: Serialize + DeserializeOwned {
    /// The directory under the data root that holds this kind, by session.
    const KIND: &'static str;
    /// What the fact is called in errors and warnings.
    const LABEL: &'static str;
    const MAX_BYTES: u64 = 16 * 1024;
    /// Validate the directory key before joining it to the storage root.
    fn validate_scope(scope: &str) -> Result<(), String>;
    /// What names this fact uniquely within its session, and so its file.
    fn identity(&self) -> String;
}

/// Where facts are kept: this instance's local data directory.
pub(super) fn root() -> Option<PathBuf> {
    // An adapter built by another crate's test harness also keeps no facts
    // unless its test supplies a private root.
    if cfg!(test) || crate::test_binary::is_test_binary() {
        return None;
    }
    Some(crate::instance::project_dirs()?.data_local_dir().to_owned())
}

fn file_name(identity: &str) -> String {
    format!("{:x}.json", Sha256::digest(identity.as_bytes()))
}

fn directory<T: Fact>(root: &Path, session: &str) -> io::Result<PathBuf> {
    T::validate_scope(session).map_err(io::Error::other)?;
    Ok(root.join(T::KIND).join(session))
}

fn oversized<T: Fact>() -> io::Error {
    io::Error::other(format!("{} exceeds its size limit", T::LABEL))
}

/// Save a fact once. Files are only ever added, so two writers never lose
/// each other's facts, and saving one already kept changes nothing.
pub(super) fn save<T: Fact>(root: &Path, session: &str, fact: &T) -> io::Result<()> {
    write(root, session, fact, false)
}

/// Atomically update a fact that may change, keeping the old value readable
/// until the complete replacement is ready.
pub(super) fn replace<T: Fact>(root: &Path, session: &str, fact: &T) -> io::Result<()> {
    write(root, session, fact, true)
}

/// Invalidate a mutable fact when its replacement cannot be written.
pub(super) fn remove<T: Fact>(root: &Path, session: &str, identity: &str) -> io::Result<()> {
    let directory = directory::<T>(root, session)?;
    crate::secure_file::reject_symlink_components(&directory)?;
    match fs::remove_file(directory.join(file_name(identity))) {
        Ok(()) => File::open(&directory)?.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write<T: Fact>(root: &Path, session: &str, fact: &T, replace: bool) -> io::Result<()> {
    let directory = directory::<T>(root, session)?;
    let bytes = serde_json::to_vec(fact)?;
    if bytes.len() as u64 > T::MAX_BYTES {
        return Err(oversized::<T>());
    }
    crate::secure_file::prepare_private_directory(&directory)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    let path = directory.join(file_name(&fact.identity()));
    let result = if replace {
        file.persist(path)
    } else {
        file.persist_noclobber(path)
    };
    match result {
        Ok(_) => File::open(&directory)?.sync_all(),
        Err(error) if !replace && error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error),
    }
}

/// Every fact of this kind saved for the session. One that cannot be read is
/// skipped with a warning rather than costing the others.
pub(super) fn load<T: Fact>(root: &Path, session: &str) -> io::Result<Vec<T>> {
    let directory = directory::<T>(root, session)?;
    crate::secure_file::reject_symlink_components(&directory)?;
    let entries = match fs::read_dir(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut facts = Vec::new();
    for entry in entries.take(2 * MAX_FACTS) {
        if facts.len() == MAX_FACTS {
            tracing::warn!("Reading only the first {MAX_FACTS} saved {}s", T::LABEL);
            break;
        }
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        match read::<T>(&path) {
            Ok(fact) => facts.push(fact),
            Err(error) => tracing::warn!(%error, "Cannot read a saved {}", T::LABEL),
        }
    }
    Ok(facts)
}

pub(super) fn find<T: Fact>(root: &Path, session: &str, identity: &str) -> io::Result<Option<T>> {
    let directory = directory::<T>(root, session)?;
    crate::secure_file::reject_symlink_components(&directory)?;
    match read(&directory.join(file_name(identity))) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

fn read<T: Fact>(path: &Path) -> io::Result<T> {
    let mut bytes = Vec::new();
    crate::secure_file::open_existing_private_file_readonly(path)?
        .take(T::MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > T::MAX_BYTES {
        return Err(oversized::<T>());
    }
    let fact: T = serde_json::from_slice(&bytes)?;
    if path
        .file_name()
        .is_none_or(|name| name != file_name(&fact.identity()).as_str())
    {
        return Err(io::Error::other(format!(
            "{} identity does not match its file",
            T::LABEL
        )));
    }
    Ok(fact)
}
