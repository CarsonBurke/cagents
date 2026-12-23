//! What arrived of each file a phone is sending, kept past the connection
//! that brought it, so that a phone whose connection dropped carries on where
//! it was rather than from the start.
//!
//! The daemon's store forgets an unfinished file with the connection it came
//! on ([`super::files`]), so this copy is only ever read back to give it the
//! same bytes again; the store checks the whole file's digest whichever way
//! they came. Nothing here is needed: without the copy a phone starts over.
//!
//! A copy is named by the file's upload, size and digest, which are the
//! phone's own claims and hold no path. It goes once a message has the file,
//! once the phone drops it, or, older than [`KEPT_FOR`], when a phone next
//! connects or first sends a file on its connection ([`Partials::prune`]).

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{FileExt as _, OpenOptionsExt as _},
    path::PathBuf,
    time::{Duration, SystemTime},
};

use cagents_mobile_api as api;
use uuid::Uuid;

/// How long a file may surely wait for its phone to come back. Its message is a
/// draft there meanwhile, which can always send it whole again.
const KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// The most kept in all, the newest first.
const KEPT_BYTES: u64 = 4 * api::MAX_STAGED_BYTES;

/// Names one file: its upload, whole size and digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partial {
    upload: Uuid,
    total: u64,
    sha256: String,
}

impl Partial {
    /// None for a digest that isn't one, which the store refuses.
    pub fn new(upload: Uuid, total: u64, sha256: &str) -> Option<Self> {
        let digest = sha256.len() == 64
            && sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        digest.then(|| Self {
            upload,
            total,
            sha256: sha256.to_owned(),
        })
    }

    fn name(&self) -> String {
        format!("{}.{}.{}", self.upload, self.total, self.sha256)
    }
}

/// The folder of such copies.
pub struct Partials(Option<PathBuf>);

impl Default for Partials {
    fn default() -> Self {
        Self(cagents::instance::project_dirs().map(|dirs| dirs.data_dir().join("phone-uploads")))
    }
}

impl Partials {
    #[cfg(test)]
    pub fn at(folder: PathBuf) -> Self {
        Self(Some(folder))
    }

    /// Removes what is too old, or more than there is room for.
    pub fn prune(&self) {
        let Some(entries) = self.0.as_deref().and_then(|dir| fs::read_dir(dir).ok()) else {
            return;
        };
        let mut kept: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                Some((metadata.modified().ok()?, metadata.len(), entry.path()))
            })
            .collect();
        kept.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
        let oldest = SystemTime::now().checked_sub(KEPT_FOR);
        let mut total = 0;
        for (modified, bytes, path) in kept {
            total += bytes;
            if total > KEPT_BYTES || oldest.is_some_and(|oldest| modified < oldest) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// How much of `file` is kept, from its start.
    pub fn held(&self, file: &Partial) -> u64 {
        self.open(file, false)
            .and_then(|kept| kept.metadata())
            .map_or(0, |metadata| metadata.len())
    }

    /// Up to `count` bytes of `file` from `offset`.
    pub fn read(&self, file: &Partial, offset: u64, count: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; count];
        self.open(file, false)?.read_exact_at(&mut bytes, offset)?;
        Ok(bytes)
    }

    /// Keeps `bytes`, which start at `offset`. Bytes with a gap before them
    /// can't be kept, nor can any after a failure: the copy is dropped.
    pub fn keep(&self, file: &Partial, offset: u64, bytes: &[u8]) {
        let kept = self.open(file, true).and_then(|kept| {
            if kept.metadata()?.len() < offset {
                return Err(io::Error::other("a part before it is missing"));
            }
            kept.write_all_at(bytes, offset)
        });
        if let Err(error) = kept {
            eprintln!(
                "cagents daemon bridge --mobile: could not keep part of a file to resume: {error}"
            );
            self.remove(file.upload);
        }
    }

    /// Forgets the file sent as `upload`.
    pub fn remove(&self, upload: Uuid) {
        let Some(entries) = self.0.as_deref().and_then(|dir| fs::read_dir(dir).ok()) else {
            return;
        };
        let prefix = format!("{upload}.");
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn open(&self, file: &Partial, write: bool) -> io::Result<File> {
        let folder = self.0.as_deref().ok_or(io::ErrorKind::NotFound)?;
        if write {
            cagents::secure_file::prepare_private_directory(folder)?;
        }
        let path = folder.join(file.name());
        let kept = OpenOptions::new()
            .read(true)
            .write(write)
            .create(write)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&path)?;
        cagents::secure_file::validate_and_privatize_open_file(&path, &kept)?;
        Ok(kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn partial(total: u64) -> Partial {
        Partial::new(Uuid::new_v4(), total, &"a".repeat(64)).unwrap()
    }

    #[test]
    fn parts_add_up_and_a_repeated_one_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let kept = Partials::at(root.path().join("phone-uploads"));
        let file = partial(6);
        assert_eq!(kept.held(&file), 0);
        kept.keep(&file, 0, b"abc");
        kept.keep(&file, 3, b"def");
        // As from the last connection's bridge, still going through what it had read.
        kept.keep(&file, 3, b"def");
        assert_eq!(kept.held(&file), 6);
        assert_eq!(kept.read(&file, 2, 3).unwrap(), b"cde");
        assert!(kept.read(&file, 4, 3).is_err());

        let other = Partial::new(file.upload, 6, &"b".repeat(64)).unwrap();
        assert_eq!(kept.held(&other), 0, "another file's bytes aren't its own");
        kept.remove(file.upload);
        assert_eq!(kept.held(&file), 0);
    }

    #[test]
    fn a_gap_drops_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let kept = Partials::at(root.path().join("phone-uploads"));
        let file = partial(9);
        kept.keep(&file, 0, b"abc");
        kept.keep(&file, 6, b"ghi");
        assert_eq!(kept.held(&file), 0);
    }

    #[test]
    fn only_a_digest_names_a_copy() {
        for bad in ["", "../../secret", &"A".repeat(64), &"a".repeat(63)] {
            assert_eq!(Partial::new(Uuid::new_v4(), 1, bad), None);
        }
    }

    #[test]
    fn copies_no_phone_came_back_for_go() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("phone-uploads");
        let kept = Partials::at(folder.clone());
        let (old, new) = (partial(3), partial(3));
        kept.keep(&old, 0, b"abc");
        kept.keep(&new, 0, b"abc");
        File::options()
            .write(true)
            .open(folder.join(old.name()))
            .unwrap()
            .set_modified(SystemTime::now() - KEPT_FOR - Duration::from_secs(60))
            .unwrap();
        kept.prune();
        assert_eq!(kept.held(&old), 0);
        assert_eq!(kept.held(&new), 3);
    }
}
