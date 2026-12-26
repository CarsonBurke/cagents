//! Flat-file receipts from older holders. Index the upgrade cohort once,
//! including holders still running when the new daemon acquires its lease.

use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::{Kind, Process, Receipt, ReceiptKind, TerminalId, registry, store::Store};
use crate::model::BootId;

#[derive(Default)]
pub(super) struct Legacy {
    owners: HashMap<TerminalId, BTreeSet<(i32, u64)>>,
}

type Candidate = (TerminalId, Process, ReceiptKind);

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectoryStamp {
    device: u64,
    inode: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl DirectoryStamp {
    fn read(directory: &Path) -> Result<Option<Self>, String> {
        crate::secure_file::reject_symlink_components(directory).map_err(message)?;
        match fs::symlink_metadata(directory) {
            Ok(metadata) => Ok(Some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                mtime: metadata.mtime(),
                mtime_nsec: metadata.mtime_nsec(),
                ctime: metadata.ctime(),
                ctime_nsec: metadata.ctime_nsec(),
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(message(error)),
        }
    }
}

type CachedIndex = (PathBuf, Option<DirectoryStamp>, Arc<Legacy>);

static INDEX: Mutex<Option<CachedIndex>> = Mutex::new(None);

impl Legacy {
    pub(super) fn invalidate(directory: &Path) {
        let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        if index.as_ref().is_some_and(|(path, _, _)| path == directory) {
            *index = None;
        }
    }

    pub(super) fn for_directory(directory: &Path) -> Result<(Arc<Self>, bool), String> {
        let stamp = DirectoryStamp::read(directory)?;
        let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((path, cached_stamp, legacy)) = &*index
            && path == directory
            && *cached_stamp == stamp
        {
            return Ok((Arc::clone(legacy), false));
        }
        let (mut legacy, files) = Self::scan(directory)?;
        for (terminal, holder, _) in files {
            legacy.add(terminal, &holder);
        }
        let legacy = Arc::new(legacy);
        *index = Some((directory.to_path_buf(), stamp, Arc::clone(&legacy)));
        Ok((legacy, true))
    }

    /// Scan `directory` for flat receipt filenames belonging to `terminal`,
    /// catching files published or exported after a cached index scan (even
    /// within the same filesystem timestamp tick).
    pub(super) fn scan_terminal_files(
        directory: &Path,
        terminal: TerminalId,
    ) -> Result<Vec<Process>, String> {
        crate::secure_file::reject_symlink_components(directory).map_err(message)?;
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(message(error)),
        };
        let mut owners = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(message)?;
            let filename = entry.file_name();
            if let Some((candidate, holder, _)) = filename.to_str().and_then(parse_name)
                && candidate == terminal
            {
                owners.insert((holder.pid, holder.start));
            }
        }
        Ok(owners
            .into_iter()
            .map(|(pid, start)| Process { pid, start })
            .collect())
    }

    fn add(&mut self, terminal: TerminalId, holder: &Process) {
        self.owners
            .entry(terminal)
            .or_default()
            .insert((holder.pid, holder.start));
    }

    fn scan(directory: &Path) -> Result<(Self, Vec<Candidate>), String> {
        crate::secure_file::reject_symlink_components(directory).map_err(message)?;
        let mut legacy = Self::default();
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((legacy, Vec::new()));
            }
            Err(error) => return Err(message(error)),
        };
        // Read discovery first. An older holder may publish and retire while
        // we scan. Its identity is either here or in the later receipt pass.
        for entry in entries {
            let entry = entry.map_err(message)?;
            if !registry::is_discovery_record(&entry.file_name()) {
                continue;
            }
            let path = entry.path();
            let Some(terminal) = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            match registry::execution_record(&registry::socket(directory, terminal)) {
                Ok(Some(record)) if record.kind == Kind::Native => {
                    legacy.add(terminal, &record.holder)
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%terminal, %error, "could not index legacy native holder");
                }
            }
        }
        let mut files = Vec::new();
        for entry in fs::read_dir(directory).map_err(message)? {
            let entry = entry.map_err(message)?;
            let filename = entry.file_name();
            files.extend(filename.to_str().and_then(parse_name));
        }
        Ok((legacy, files))
    }

    pub(super) fn owners(&self, terminal: TerminalId) -> impl Iterator<Item = Process> + '_ {
        self.owners
            .get(&terminal)
            .into_iter()
            .flatten()
            .map(|&(pid, start)| Process { pid, start })
    }

    pub(super) fn compact(directory: &Path, boot: &BootId) -> Result<(), String> {
        let (mut legacy, files) = Self::scan(directory)?;
        // Batch disk reads and commits. A directory left by a long session
        // can contain thousands of receipts.
        for batch in files.chunks(64) {
            let mut receipts = Vec::new();
            let mut reclaimed = Vec::new();
            for (terminal, holder, kind) in batch {
                let path = path(directory, *terminal, holder, *kind);
                let receipt = match read(&path) {
                    Ok(Some(receipt)) => receipt,
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(%error, path = %path.display(), "could not migrate legacy native close receipt");
                        legacy.add(*terminal, holder);
                        continue;
                    }
                };
                if !receipt.names(*terminal, holder) {
                    legacy.add(*terminal, holder);
                    continue;
                }
                if &receipt.record.boot == boot {
                    if !kind.is_ordinary() {
                        continue;
                    }
                    match registry::retirement_pending_in(directory, &receipt.record) {
                        Ok(false) => {}
                        _ => {
                            legacy.add(*terminal, holder);
                            continue;
                        }
                    }
                    receipts.push((receipt, *kind));
                }
                reclaimed.push((path, *terminal, holder));
            }
            if !receipts.is_empty() {
                Store::writer(directory)?.insert(receipts)?;
            }
            // An interrupted sweep may leave both copies. The ledger wins,
            // and replaying an import cannot downgrade paired-close proof.
            for (path, terminal, holder) in reclaimed {
                if let Err(error) = remove(&path) {
                    tracing::warn!(%error, path = %path.display(), "could not reclaim legacy native close receipt");
                    legacy.add(terminal, holder);
                }
            }
        }
        let stamp = DirectoryStamp::read(directory)?;
        *INDEX.lock().unwrap_or_else(|error| error.into_inner()) =
            Some((directory.to_path_buf(), stamp, Arc::new(legacy)));
        Ok(())
    }
}

// Older readers count every ordinary candidate with this pane's prefix,
// including malformed filenames, before checking its process identity.
pub(super) fn flat_counts(directory: &Path) -> Result<HashMap<TerminalId, usize>, String> {
    let mut counts = HashMap::new();
    for entry in fs::read_dir(directory).map_err(message)? {
        let name = entry.map_err(message)?.file_name();
        let Some((stem, extension)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
            continue;
        };
        if ReceiptKind::ordinary(extension).is_some()
            && let Some((terminal, owner)) = stem.split_at_checked(36)
            && owner.starts_with('-')
            && let Ok(terminal) = terminal.parse()
        {
            *counts.entry(terminal).or_default() += 1;
        }
    }
    Ok(counts)
}

fn parse_name(name: &str) -> Option<(TerminalId, Process, ReceiptKind)> {
    let (stem, extension) = name.rsplit_once('.')?;
    let kind = match extension {
        #[cfg(target_os = "macos")]
        "update-release" => ReceiptKind::Update,
        _ => ReceiptKind::ordinary(extension)?,
    };
    let (stem, start) = stem.rsplit_once('-')?;
    let (terminal, pid) = stem.rsplit_once('-')?;
    let terminal = terminal.parse().ok()?;
    let process = Process {
        pid: pid.parse().ok()?,
        start: start.parse().ok()?,
    };
    (name == filename(terminal, &process, kind)).then_some((terminal, process, kind))
}

fn filename(terminal: TerminalId, holder: &Process, kind: ReceiptKind) -> String {
    format!(
        "{}-{}-{}.{}",
        terminal,
        holder.pid,
        holder.start,
        kind.extension()
    )
}

pub(super) fn path(
    directory: &Path,
    terminal: TerminalId,
    holder: &Process,
    kind: ReceiptKind,
) -> PathBuf {
    directory.join(filename(terminal, holder, kind))
}

pub(super) fn read(path: &Path) -> Result<Option<Receipt>, String> {
    let open = || crate::secure_file::open_existing_private_file_readonly(path);
    let result = match open() {
        // The importer may have unlinked the opened inode before validation.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => open(),
        result => result,
    };
    match result {
        Ok(file) => super::read_receipt(file).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(message(error)),
    }
}

pub(super) fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(message(error)),
    }
}

fn message(error: impl std::fmt::Display) -> String {
    format!("Legacy native close receipt: {error}")
}
