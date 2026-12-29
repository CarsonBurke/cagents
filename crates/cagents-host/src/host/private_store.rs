//! A small record this daemon keeps in one file only the user can read.
//!
//! The file is replaced whole, so a reader never sees half a change. Its
//! mode keeps other users out; it doesn't tell this user's programs apart.

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use serde::{Serialize, de::DeserializeOwned};

/// More than any record this daemon keeps this way.
const MAX_BYTES: u64 = 256 * 1024;

/// Why a record that is there wasn't loaded.
pub(super) enum LoadError {
    /// The file couldn't be read, which may pass.
    Unread(String),
    /// What it holds isn't the record, and never will be.
    Damaged(String),
}

impl From<LoadError> for String {
    fn from(error: LoadError) -> Self {
        match error {
            LoadError::Unread(error) | LoadError::Damaged(error) => error,
        }
    }
}

/// The record at `path`, or `None` when there is no file.
pub(super) fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, LoadError> {
    let unread =
        |error: io::Error| LoadError::Unread(format!("could not read {}: {error}", path.display()));
    let file = match crate::secure_file::open_existing_private_file_readonly(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unread(error)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unread)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(LoadError::Damaged(format!(
            "{} is larger than it can be",
            path.display()
        )));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| LoadError::Damaged(format!("{} is not readable: {error}", path.display())))
}

/// Replaces the record at `path`, creating its directory if needed.
pub(super) fn save<T: Serialize>(path: &Path, record: &T) -> Result<(), String> {
    let failed = |error: io::Error| format!("could not save {}: {error}", path.display());
    let (Some(directory), Some(name)) = (path.parent(), path.file_stem()) else {
        return Err(format!("{} names no file", path.display()));
    };
    crate::secure_file::prepare_private_directory(directory).map_err(failed)?;
    let mut bytes = serde_json::to_vec_pretty(record).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    // Written, it could never be read again.
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!(
            "could not save {}: it would be larger than it can be",
            path.display()
        ));
    }
    replace(directory, name, path, |file| file.write_all(&bytes)).map_err(failed)
}

/// Keeps what the file at `path` holds at `copy` too, beside it. A copy, not a
/// link: a private file is read only while it has one name.
pub(super) fn keep_copy(path: &Path, copy: &Path) -> io::Result<()> {
    let (Some(directory), Some(name)) = (copy.parent(), copy.file_stem()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let mut from = crate::secure_file::open_existing_private_file_readonly(path)?;
    replace(directory, name, copy, |file| {
        io::copy(&mut from, file).map(drop)
    })
}

/// Puts what `write` writes at `path`, whole or not at all.
fn replace(
    directory: &Path,
    name: &OsStr,
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = directory.join(format!(
        ".{}-{}.json",
        name.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        write(&mut file)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
