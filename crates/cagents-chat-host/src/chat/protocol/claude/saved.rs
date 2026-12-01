//! Facts about a Claude session that its transcript does not record, kept in
//! cagents' own local data as one small private file per fact, so that a
//! conversation read back later ends as it did live.
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_FACT_BYTES: u64 = 16 * 1024;
/// At most this many facts of a kind are read back for a session, and at most
/// twice as many entries looked at, so a directory that grew without bound,
/// by a fault or by hand, cannot stall opening its conversation.
const MAX_FACTS: usize = 1024;

pub(super) trait Fact: Serialize + DeserializeOwned {
    /// The directory under the data root that holds this kind, by session.
    const KIND: &'static str;
    /// What the fact is called in errors and warnings.
    const LABEL: &'static str;
    /// What names this fact uniquely within its session, and so its file.
    fn identity(&self) -> String;
}

/// Where facts are kept: this instance's local data directory.
#[cfg(not(test))]
pub(super) fn root() -> Option<PathBuf> {
    Some(crate::instance::project_dirs()?.data_local_dir().to_owned())
}

/// Tests never keep facts in the person's own data. One that needs them names
/// its own root, so an adapter a test builds through `create` keeps none.
#[cfg(test)]
pub(super) fn root() -> Option<PathBuf> {
    None
}

fn file_name(identity: &str) -> String {
    format!("{:x}.json", Sha256::digest(identity.as_bytes()))
}

fn directory<T: Fact>(root: &Path, session: &str) -> io::Result<PathBuf> {
    super::validate_id(session).map_err(io::Error::other)?;
    Ok(root.join(T::KIND).join(session))
}

fn oversized<T: Fact>() -> io::Error {
    io::Error::other(format!("{} exceeds its size limit", T::LABEL))
}

/// Save a fact once. Files are only ever added, so two writers never lose
/// each other's facts, and saving one already kept changes nothing.
pub(super) fn save<T: Fact>(root: &Path, session: &str, fact: &T) -> io::Result<()> {
    let directory = directory::<T>(root, session)?;
    let bytes = serde_json::to_vec(fact)?;
    if bytes.len() as u64 > MAX_FACT_BYTES {
        return Err(oversized::<T>());
    }
    crate::secure_file::prepare_private_directory(&directory)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(directory.join(file_name(&fact.identity()))) {
        Ok(_) => File::open(&directory)?.sync_all(),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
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

fn read<T: Fact>(path: &Path) -> io::Result<T> {
    let mut bytes = Vec::new();
    crate::secure_file::open_existing_private_file_readonly(path)?
        .take(MAX_FACT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FACT_BYTES {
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
