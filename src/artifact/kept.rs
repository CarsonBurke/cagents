//! Reading the daemon's copies of shown pages back, for whoever shows one:
//! the store that wrote them, and the application, which opens a page and
//! draws its snapshot from the same files.
//!
//! A copy is read only through its private, owned store directory, beneath
//! which nothing may be linked, and only as the singly linked private file
//! the store wrote. Its bytes must be the ones its record names, by length
//! and SHA-256, so a copy changed or swapped since it was kept is refused.

use super::{Kind, MAX_PAGE_BYTES, Record, Shown, page_name};
use crate::digest::sha256_hex;
use crate::fs_safety::{self, Root};
use std::{os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

/// A page's copy, read and checked against its record.
#[derive(Debug, Clone)]
pub struct Kept {
    pub record: Record,
    pub bytes: Vec<u8>,
}

/// The page kept for `id` in the store at `directory`, with its record, when
/// its bytes are the ones the record names.
pub fn page(directory: &Path, id: Uuid) -> Result<Kept, String> {
    let store = open_existing(directory)?;
    let record = read_record(&store, id)?;
    if record.id != id || record.kind != Kind::Html {
        return Err("The page's record doesn't describe it.".into());
    }
    let mut file =
        fs_safety::open_beneath(&store, Path::new(&page_name(id))).map_err(storage_error)?;
    validate_private(&file)?;
    let bytes = fs_safety::read_bounded(&mut file, MAX_PAGE_BYTES).map_err(storage_error)?;
    if bytes.len() as u64 != record.bytes || sha256_hex(&bytes) != record.sha256 {
        return Err("The page's saved copy changed after it was shown.".into());
    }
    Ok(Kept { record, bytes })
}

/// Why a card's page can't be shown from its copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotKept {
    /// The copy kept under the card's ID is of another page.
    Another,
    /// The copy or its record can't be read, or changed since it was kept.
    Unreadable(String),
}

/// The page a card shows, as [`page`] reads it, when the copy kept under its
/// ID has the card's title and size. A card is read from what a command
/// printed, which can name any page's ID.
pub fn shown_page(directory: &Path, shown: &Shown) -> Result<Kept, NotKept> {
    let kept = page(directory, shown.id).map_err(NotKept::Unreadable)?;
    if kept.record.describes(shown) {
        Ok(kept)
    } else {
        Err(NotKept::Another)
    }
}

pub(super) fn record_name(id: Uuid) -> String {
    format!("{}.json", id.as_hyphenated())
}

pub(super) fn read_record(store: &Root, id: Uuid) -> Result<Record, String> {
    let mut file =
        fs_safety::open_beneath(store, Path::new(&record_name(id))).map_err(storage_error)?;
    validate_private(&file)?;
    let bytes = fs_safety::read_bounded(&mut file, 64 * 1024).map_err(storage_error)?;
    serde_json::from_slice(&bytes).map_err(|_| "The page's record is damaged.".into())
}

pub(super) fn open_existing(directory: &Path) -> Result<Root, String> {
    crate::secure_file::reject_symlink_components(directory).map_err(storage_error)?;
    crate::secure_file::validate_owned_directory(directory).map_err(storage_error)?;
    let root = Root::open_local(directory).map_err(storage_error)?;
    let metadata = root.metadata().map_err(storage_error)?;
    if metadata.uid() != effective_uid() || metadata.mode() & 0o077 != 0 {
        return Err("Artifact storage must be private to this account.".into());
    }
    Ok(root)
}

pub(super) fn validate_private(file: &std::fs::File) -> Result<(), String> {
    let metadata = file.metadata().map_err(storage_error)?;
    if !is_private_file(&metadata) {
        return Err("Artifact storage requires singly linked private regular files.".into());
    }
    Ok(())
}

pub(super) fn is_private_file(metadata: &std::fs::Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == effective_uid()
        && metadata.mode() & 0o077 == 0
        && metadata.nlink() == 1
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

pub(super) fn storage_error(error: impl std::fmt::Display) -> String {
    format!("Artifact storage: {error}")
}
