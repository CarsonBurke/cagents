//! Bounded, read-only discovery. No provider process or model request is needed.
//!
//! Discovery takes two passes so that a large history is listed at once. The
//! first only stats each provider's session store, which stays cheap at any
//! size and orders every transcript newest first. The second summarizes each
//! transcript, newest first. A summary is kept with the file version it
//! describes, in memory and on disk between runs, and a transcript that only
//! grew is read from where its last summary stopped, so a history is read in
//! full once and then only as it changes.
mod sqlite_store;

use crate::agent::Provider;
use crate::chat;
use crate::model::TerminalId;
use crate::scan::{self, Scan, Summary};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Read};
#[cfg(test)]
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Directory entries walked per session store, which bounds a store that is
/// not one, such as a home directory configured by mistake.
const ENTRY_LIMIT: usize = 262_144;
/// Transcripts remembered across openings of the picker.
const CACHE_LIMIT: usize = 131_072;
/// Looks up cached titles for specific transcript paths from one SQLite
/// catalog store without loading the full catalog.
#[cfg(feature = "host")]
pub(crate) fn lookup_titles(store_path: &Path, paths: &[&Path]) -> HashMap<PathBuf, String> {
    sqlite_store::lookup_titles(store_path, paths)
}

/// The maximum bytes in the reconstructible catalog on disk.
const STORE_LIMIT: u64 = 256 << 20;
/// Changes when what a saved catalog holds changes meaning, so an older one
/// is read again from the transcripts rather than misread.
const STORE_FORMAT: u32 = 6;

/// A transcript found by its file alone, before anything in it is read.
pub struct Candidate {
    /// The index of the session whose account and launch it resumes with.
    pub seed: usize,
    pub path: PathBuf,
    modified_ms: i64,
    version: FileVersion,
    /// The number its file system has now.
    #[cfg(feature = "host")]
    device: u64,
}

#[cfg(feature = "host")]
impl Candidate {
    /// The file system it is on, and which file there it is.
    pub(crate) fn file(&self) -> (u64, u64) {
        (self.device, self.version.inode)
    }

    /// The version of the file it was found as, to tell whether it changed.
    pub(crate) fn stamp(&self) -> Vec<u8> {
        self.version.stamp()
    }
}

/// The [`Candidate::stamp`] of the file `metadata` is of.
#[cfg(feature = "host")]
pub(crate) fn stamp(metadata: &std::fs::Metadata) -> Vec<u8> {
    FileVersion::new(metadata).stamp()
}

/// A saved conversation as listed, without the session it would resume as.
/// The session is built only for the one the reader chooses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Found {
    pub seed: usize,
    pub path: PathBuf,
    pub summary: Arc<Summary>,
    pub title: String,
    /// The transcript's size, as a measure of how long the conversation ran.
    pub bytes: u64,
    /// Whether the transcript gives a title at all, its first message or the
    /// task it was started with included, rather than going by its provider.
    pub titled: bool,
    /// Whether that title is a name or summary the provider or the reader
    /// gave the conversation, rather than its first message.
    pub named: bool,
    pub updated_at_unix_ms: i64,
}

impl Found {
    pub fn id(&self) -> &str {
        &self.summary.id
    }

    pub fn directory(&self) -> &Path {
        &self.summary.directory
    }
}

/// File identity and nanosecond change stamps distinguish replacement and
/// same-size rewrites too; the millisecond UI timestamp is not a cache key.
///
/// The number of the file system is left out, since the same one can have
/// another after a restart. Versions are only compared for one path, so files
/// that two file systems give the same inode are never taken for each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileVersion {
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl FileVersion {
    #[cfg(feature = "host")]
    fn stamp(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    /// Whether both versions are of the same file, however it changed, so a
    /// transcript replaced at its path is read from its start. Only a
    /// heuristic: a file deleted and created again can reuse the inode, so a
    /// scan also confirms the bytes it read before it is reused.
    fn same_file(&self, other: &Self) -> bool {
        self.inode == other.inode
    }

    fn new(metadata: &std::fs::Metadata) -> Self {
        Self {
            inode: metadata.ino(),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// A transcript's summary and the version of the file it describes.
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    version: FileVersion,
    scan: Arc<Scan>,
}

/// Advisory `flock` guard on `<catalog>.lock`, explicitly unlocked on drop so a
/// forked child that briefly inherited the descriptor cannot hold the fence.
struct CatalogLock(File);

impl CatalogLock {
    fn lock_path(path: &Path) -> PathBuf {
        let mut os = OsString::from(path.as_os_str());
        os.push(".lock");
        PathBuf::from(os)
    }

    fn acquire(path: &Path, operation: libc::c_int) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let lock_path = Self::lock_path(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Catalog lock path is not a regular file",
            ));
        }
        loop {
            // SAFETY: `file` owns a live file descriptor for the duration of
            // the `flock` call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), operation) };
            if rc == 0 {
                return Ok(Self(file));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

impl Drop for CatalogLock {
    fn drop(&mut self) {
        // SAFETY: `self.0` owns a live descriptor locked by this guard.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

enum ReadOutcome {
    Loaded(Stored),
    Oversized,
    MissingOrInvalid,
}

fn read_stored(path: &Path) -> ReadOutcome {
    let Ok(file) = File::open(path) else {
        return ReadOutcome::MissingOrInvalid;
    };
    let Ok(metadata) = file.metadata() else {
        return ReadOutcome::MissingOrInvalid;
    };
    if !metadata.is_file() {
        return ReadOutcome::MissingOrInvalid;
    }
    if metadata.len() > STORE_LIMIT {
        return ReadOutcome::Oversized;
    }
    let mut bytes = Vec::new();
    if file.take(STORE_LIMIT + 1).read_to_end(&mut bytes).is_err() {
        return ReadOutcome::MissingOrInvalid;
    }
    if bytes.len() as u64 > STORE_LIMIT {
        return ReadOutcome::Oversized;
    }
    let Ok(stored) = postcard::from_bytes::<Stored>(&bytes) else {
        return ReadOutcome::MissingOrInvalid;
    };
    if stored.format != STORE_FORMAT {
        return ReadOutcome::MissingOrInvalid;
    }
    ReadOutcome::Loaded(stored)
}

#[derive(Serialize, Deserialize)]
struct Stored {
    format: u32,
    entries: Vec<(PathBuf, Entry)>,
}

#[cfg(test)]
impl Stored {
    fn save(mut self, path: &Path, limit: u64) -> io::Result<()> {
        self.entries
            .sort_unstable_by(|(left_path, left), (right_path, right)| {
                right
                    .version
                    .modified
                    .cmp(&left.version.modified)
                    .then_with(|| left_path.cmp(right_path))
            });
        // Postcard stores a format number and sequence length before the
        // entries. Dropping entries can only make that prefix shorter.
        let size = |result: Result<usize, postcard::Error>| {
            result.map(|bytes| bytes as u64).map_err(io::Error::other)
        };
        let header = size(postcard::experimental::serialized_size(&(
            self.format,
            self.entries.len(),
        )))?;
        let mut remaining = limit.checked_sub(header).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Catalog byte limit is too small",
            )
        })?;
        let mut keep = 0;
        for entry in &self.entries {
            let bytes = size(postcard::experimental::serialized_size(entry))?;
            let Some(after) = remaining.checked_sub(bytes) else {
                break;
            };
            remaining = after;
            keep += 1;
        }
        self.entries.truncate(keep);

        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let mut temporary = tempfile::Builder::new()
            .prefix(".resume-catalog.")
            .tempfile_in(parent)?;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        postcard::to_io(&self, BufWriter::new(&mut temporary))
            .map_err(io::Error::other)?
            .flush()?;
        temporary.as_file().sync_all()?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

/// Transcript summaries by exact file version, retained across picker
/// openings and, through [`Cache::restore`] and [`Cache::save`], across runs.
#[derive(Default)]
pub struct Cache {
    entries: Mutex<HashMap<PathBuf, Entry>>,
    /// Paths added or updated since the last save, so [`Cache::save`] writes
    /// only changed rows incrementally into SQLite.
    dirty: Mutex<HashSet<PathBuf>>,
    /// Whether the saved catalog was read, which happens once per run.
    restored: AtomicBool,
    /// Whether the on-disk catalog needs a one-time reset or legacy postcard
    /// migration even when no individual entry changed.
    needs_rewrite: AtomicBool,
}

/// Evicts the oldest `count` entries by file modification time when the
/// in-memory cache reaches [`CACHE_LIMIT`], preserving recent summaries instead
/// of wiping the entire cache.
fn evict_oldest(entries: &mut HashMap<PathBuf, Entry>, count: usize) {
    if count == 0 || entries.is_empty() {
        return;
    }
    let mut ranked: Vec<(PathBuf, (i64, i64))> = entries
        .iter()
        .map(|(path, entry)| (path.clone(), entry.version.modified))
        .collect();
    let drop_count = count.min(ranked.len());
    ranked.select_nth_unstable_by(drop_count.saturating_sub(1), |left, right| {
        left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0))
    });
    for (path, _) in ranked.into_iter().take(drop_count) {
        entries.remove(&path);
    }
}

/// Every transcript in the seeds' session stores, newest first, or as many
/// as were found before `cancel` was set.
pub fn candidates(seeds: &[chat::Launch], cancel: &AtomicBool) -> Vec<Candidate> {
    let mut roots = HashSet::new();
    let mut paths = HashSet::new();
    let mut candidates = Vec::new();
    for (index, seed) in seeds.iter().enumerate() {
        let provider = seed.provider;
        let Some(root) = provider.session_root(&seed.recipe) else {
            continue;
        };
        let (root, depth, file_name) = match provider {
            Provider::Claude => (root.join("projects"), 2, None),
            Provider::Codex => (root.join("sessions"), 4, None),
            Provider::Omp => (root.join("sessions"), 3, None),
            Provider::Muse => (root.join("sessions"), 5, Some("session.jsonl")),
            // Other ACP agents keep no transcript files this list reads.
            _ => continue,
        };
        let root = root.canonicalize().unwrap_or(root);
        if !roots.insert((provider, root.clone())) {
            continue;
        }
        let mut files = Vec::new();
        let mut budget = ENTRY_LIMIT;
        collect(&root, depth, file_name, &mut budget, cancel, &mut files);
        for (path, metadata) in files {
            if !paths.insert(path.clone()) {
                continue;
            }
            let Some(modified_ms) = modified_ms(&metadata) else {
                continue;
            };
            candidates.push(Candidate {
                seed: index,
                path,
                modified_ms,
                version: FileVersion::new(&metadata),
                #[cfg(feature = "host")]
                device: metadata.dev(),
            });
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.modified_ms));
    candidates
}

fn collect(
    root: &Path,
    depth: usize,
    file_name: Option<&str>,
    budget: &mut usize,
    cancel: &AtomicBool,
    files: &mut Vec<(PathBuf, std::fs::Metadata)>,
) {
    if depth == 0 || *budget == 0 || cancel.load(Ordering::Relaxed) {
        return;
    }
    let Ok(directory) = std::fs::read_dir(root) else {
        return;
    };
    // Bound directory entries too, including unrelated files and symlinks.
    for entry in directory.flatten() {
        if *budget == 0 || cancel.load(Ordering::Relaxed) {
            break;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() && path.file_name().is_none_or(|name| name != "subagents") {
            collect(&path, depth - 1, file_name, budget, cancel, files);
        } else if kind.is_file()
            && match file_name {
                Some(expected) => path.file_name().and_then(|name| name.to_str()) == Some(expected),
                None => path.extension().is_some_and(|ext| ext == "jsonl"),
            }
            && let Ok(metadata) = entry.metadata()
        {
            files.push((path, metadata));
        }
    }
}

pub(crate) fn modified_ms(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

impl Cache {
    /// The conversation `candidate` holds, read only as far as it changed
    /// since it was last read.
    #[cfg(test)]
    pub fn find(&self, provider: Provider, candidate: &Candidate) -> Option<Found> {
        self.find_with_cancel(provider, candidate, &AtomicBool::new(false))
    }

    fn find_with_cancel(
        &self,
        provider: Provider,
        candidate: &Candidate,
        cancel: &AtomicBool,
    ) -> Option<Found> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let previous = self.entries.lock().ok()?.get(&candidate.path).cloned();
        let scan = match previous {
            Some(entry) if entry.version == candidate.version => entry.scan,
            previous => {
                // A cancelled or unreadable read is never remembered.
                let scan = Arc::new(scan::scan(
                    provider,
                    &candidate.path,
                    previous
                        .as_ref()
                        .filter(|entry| entry.version.same_file(&candidate.version))
                        .map(|entry| &*entry.scan),
                    cancel,
                )?);
                let mut entries = self.entries.lock().ok()?;
                if entries.len() >= CACHE_LIMIT && !entries.contains_key(&candidate.path) {
                    evict_oldest(&mut entries, (CACHE_LIMIT / 10).max(1));
                }
                entries.insert(
                    candidate.path.clone(),
                    Entry {
                        version: candidate.version,
                        scan: scan.clone(),
                    },
                );
                if let Ok(mut dirty) = self.dirty.lock() {
                    dirty.insert(candidate.path.clone());
                }
                scan
            }
        };
        let summary = scan.summary()?;
        // A transcript of nothing, such as a session opened and left at
        // once, has nothing to return to.
        if summary.messages() == 0 && summary.name.is_none() {
            return None;
        }
        let title = summary.title();
        Some(Found {
            seed: candidate.seed,
            path: candidate.path.clone(),
            titled: title.is_some(),
            named: summary.name.is_some(),
            title: title.unwrap_or_else(|| crate::workspace_model::NEW_CHAT.to_owned()),
            summary: Arc::new(summary.clone()),
            bytes: candidate.version.len,
            updated_at_unix_ms: candidate.modified_ms,
        })
    }

    /// Reads the catalog saved by an earlier run, once per run. A missing,
    /// damaged or foreign one is ignored: the transcripts are read instead.
    pub fn restore(&self, path: &Path) {
        if self.restored.swap(true, Ordering::Relaxed) {
            return;
        }
        if !path.exists() {
            return;
        }
        let _lock = CatalogLock::acquire(path, libc::LOCK_SH).ok();
        let loaded = match sqlite_store::load(path) {
            sqlite_store::LoadOutcome::Sqlite(entries) => entries,
            sqlite_store::LoadOutcome::LegacyPostcard(entries) => {
                // Migrate a legacy postcard catalog to incremental SQLite on
                // the next save.
                self.needs_rewrite.store(true, Ordering::Relaxed);
                entries
            }
            sqlite_store::LoadOutcome::Oversized => {
                // Replace an oversized legacy catalog even when the scan finds
                // nothing to save. The original transcripts need no changes.
                self.needs_rewrite.store(true, Ordering::Relaxed);
                return;
            }
            sqlite_store::LoadOutcome::MissingOrInvalid => return,
        };
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        for (path, entry) in loaded.into_iter().take(CACHE_LIMIT) {
            entries.entry(path).or_insert(entry);
        }
    }

    /// The transcripts held beside `found` that were not deleted.
    pub(crate) fn existing_beside(&self, found: &HashSet<&Path>) -> Vec<PathBuf> {
        let beside: Vec<PathBuf> = {
            let entries = self
                .entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            entries
                .keys()
                .filter(|path| !found.contains(path.as_path()))
                .cloned()
                .collect()
        };
        let deleted = |path: &PathBuf| {
            std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        };
        beside.into_iter().filter(|path| !deleted(path)).collect()
    }

    /// Persists changed and pruned entries incrementally to the WAL SQLite
    /// catalog at `path`. Serializes writers via [`CatalogLock`] and uses
    /// row-level conditional upserts so concurrent windows preserve each
    /// other's entries and a stale snapshot never rolls back a newer scan.
    pub fn save(&self, path: &Path, live: Option<&HashSet<&Path>>) -> io::Result<()> {
        let (upserts, pruned, needs_rewrite) = {
            let Ok(mut entries) = self.entries.lock() else {
                return Ok(());
            };
            let Ok(mut dirty) = self.dirty.lock() else {
                return Ok(());
            };
            let pruned: Vec<(PathBuf, Entry)> = live.map_or_else(Vec::new, |live| {
                entries
                    .extract_if(|entry_path, _| !live.contains(entry_path.as_path()))
                    .collect()
            });
            for (entry_path, _) in &pruned {
                dirty.remove(entry_path);
            }
            let needs_rewrite = self.needs_rewrite.swap(false, Ordering::Relaxed);
            if dirty.is_empty() && pruned.is_empty() && !needs_rewrite {
                return Ok(());
            }
            let upserts = dirty
                .drain()
                .filter_map(|entry_path| {
                    entries
                        .get(&entry_path)
                        .cloned()
                        .map(|entry| (entry_path, entry))
                })
                .collect::<Vec<_>>();
            (upserts, pruned, needs_rewrite)
        };
        let deletes: Vec<_> = pruned.iter().map(|(path, _)| path.clone()).collect();
        let result = (|| -> io::Result<()> {
            let _lock = CatalogLock::acquire(path, libc::LOCK_EX)?;
            sqlite_store::save_incremental(
                path,
                &upserts,
                &deletes,
                CACHE_LIMIT,
                STORE_LIMIT * 3 / 4,
                STORE_LIMIT,
            )
        })();
        if let Err(error) = result {
            if needs_rewrite {
                self.needs_rewrite.store(true, Ordering::Relaxed);
            }
            // Known again, so the next save finds them gone and deletes their
            // rows.
            if let Ok(mut entries) = self.entries.lock() {
                for (entry_path, entry) in pruned {
                    entries.entry(entry_path).or_insert(entry);
                }
            }
            if let Ok(mut dirty) = self.dirty.lock() {
                for (entry_path, _) in upserts {
                    dirty.insert(entry_path);
                }
            }
            return Err(error);
        }
        Ok(())
    }
}

/// The conversations `candidates` hold, in their order, each with its index
/// in `candidates`, read by up to `workers` threads until `cancel` is set.
pub fn find_all(
    cache: &Cache,
    seeds: &[chat::Launch],
    candidates: &[Candidate],
    workers: usize,
    cancel: &AtomicBool,
) -> Vec<(usize, Found)> {
    let find = |start: usize, chunk: &[Candidate]| {
        chunk
            .iter()
            .enumerate()
            .take_while(|_| !cancel.load(Ordering::Relaxed))
            .filter_map(|(index, candidate)| {
                cache
                    .find_with_cancel(seeds[candidate.seed].provider, candidate, cancel)
                    .map(|found| (start + index, found))
            })
            .collect::<Vec<_>>()
    };
    let size = candidates.len().div_ceil(workers.max(1)).max(1);
    if candidates.len() <= size {
        return find(0, candidates);
    }
    std::thread::scope(|scope| {
        candidates
            .chunks(size)
            .enumerate()
            .map(|(chunk, candidates)| scope.spawn(move || find(chunk * size, candidates)))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|reader| reader.join().unwrap_or_default())
            .collect()
    })
}

/// Codex names by the seed's actual account root and conversation ID. A
/// copied session ID in another account is a different resume choice. Shared
/// roots are read once and share their immutable result across seed recipes.
pub fn names(seeds: &[chat::Launch]) -> Vec<Arc<HashMap<String, String>>> {
    let mut roots = HashMap::<PathBuf, Arc<HashMap<String, String>>>::new();
    let empty = Arc::new(HashMap::new());
    seeds
        .iter()
        .map(|seed| {
            if seed.provider != Provider::Codex {
                return empty.clone();
            }
            let Some(root) = Provider::Codex.session_root(&seed.recipe) else {
                return empty.clone();
            };
            let path = root.join("session_index.jsonl");
            roots
                .entry(path.clone())
                .or_insert_with(|| {
                    let mut names = HashMap::new();
                    if let Ok(file) = std::fs::File::open(&path) {
                        for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
                            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            if let (Some(id), Some(name)) = (
                                value["id"].as_str(),
                                value["thread_name"]
                                    .as_str()
                                    .and_then(crate::workspace_model::channel_title),
                            ) {
                                names.insert(id.to_owned(), name);
                            }
                        }
                    }
                    Arc::new(names)
                })
                .clone()
        })
        .collect()
}

/// The session `found` resumes as: `seed`'s account and launch, with the
/// conversation's own identity and directory.
pub fn session(seed: &chat::Session, found: &Found) -> Option<chat::Session> {
    resumed(seed, found.id(), found.directory(), Some(&found.path))
}

/// The session the conversation `id`, which ran in `directory`, resumes as
/// on `seed`'s account and launch. `transcript` is where it was found, for
/// a provider that is told where its conversations are kept.
pub fn resumed(
    seed: &chat::Session,
    id: &str,
    directory: &Path,
    transcript: Option<&Path>,
) -> Option<chat::Session> {
    let provider = seed.launch.provider;
    let mut session = seed.clone();
    session.reset_owned_codex_listener();
    session.id = TerminalId::new();
    session.proof = None;
    session.terminal = None;
    session.launch.recipe.working_directory = directory.to_path_buf();
    session.launch.session_id = Some(id.to_owned());
    if provider == Provider::Omp {
        let args = &mut session.launch.recipe.arguments;
        let mut index = 0;
        while index < args.len() {
            if args[index] == "--session-dir" {
                args.drain(index..(index + 2).min(args.len()));
            } else if args[index].starts_with("--session-dir=") {
                args.remove(index);
            } else {
                index += 1;
            }
        }
        args.extend([
            "--session-dir".into(),
            transcript?.parent()?.to_string_lossy().into_owned(),
        ]);
    }
    // Rebuild resume arguments from the exact discovered identity rather than
    // carry another saved conversation's resume selector into its launch.
    session.launch.recipe = session.launch.terminal_recipe()?;
    Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(seed: usize, path: &Path) -> Candidate {
        let metadata = std::fs::metadata(path).unwrap();
        Candidate {
            seed,
            path: path.to_path_buf(),
            modified_ms: modified_ms(&metadata).unwrap(),
            version: FileVersion::new(&metadata),
            #[cfg(feature = "host")]
            device: metadata.dev(),
        }
    }

    /// What a fresh picker lists for one transcript.
    fn header(provider: Provider, path: &Path) -> Option<Found> {
        Cache::default().find(provider, &candidate(0, path))
    }

    fn discover(seeds: &[chat::Session]) -> Vec<(Found, chat::Session)> {
        let cache = Cache::default();
        let launches = seeds
            .iter()
            .map(|seed| seed.launch.clone())
            .collect::<Vec<_>>();
        candidates(&launches, &AtomicBool::new(false))
            .iter()
            .filter_map(|candidate| {
                let seed = &seeds[candidate.seed];
                let found = cache.find(seed.launch.provider, candidate)?;
                let session = session(seed, &found)?;
                Some((found, session))
            })
            .collect()
    }

    #[test]
    fn discovers_all_provider_history_without_changing_account_or_identity() {
        let root = tempfile::tempdir().unwrap();
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        // The others' history isn't listed yet: an ACP agent's is its own
        // database, which only the agent reads.
        for provider in Provider::ALL
            .into_iter()
            .filter(|p| p.has_native_chat() && !p.speaks_acp())
        {
            let account_home = root.path().join(provider.executable());
            std::fs::create_dir_all(&account_home).unwrap();
            let account = crate::account::Account {
                provider,
                home: crate::account::AccountHome::Linked {
                    key: uuid::Uuid::new_v4(),
                    path: account_home.clone(),
                },
            };
            let mut seed =
                chat::fresh_session(provider, TerminalId::new(), root.path().into(), &account)
                    .unwrap();
            if provider == Provider::Omp {
                seed.launch.recipe.environment.insert(
                    "PI_CODING_AGENT_DIR".into(),
                    account_home.to_string_lossy().into_owned(),
                );
            }
            let base = provider.session_root(&seed.launch.recipe).unwrap();
            let directory = base.join(if provider == Provider::Claude {
                "projects/project"
            } else {
                "sessions/native"
            });
            std::fs::create_dir_all(&directory).unwrap();
            let records = match provider {
                Provider::Claude => vec![
                    json!({"type":"user","sessionId":id,"cwd":root.path(),"message":{"content":"Restore me"}}),
                ],
                Provider::Codex => vec![
                    json!({"type":"session_meta","payload":{"id":id,"cwd":root.path(),"source":"cli"}}),
                    json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"Restore me"}]}}}),
                ],
                Provider::Omp => vec![
                    json!({"type":"session","id":id,"cwd":root.path()}),
                    json!({"type":"message","message":{"role":"user","content":"Restore me"}}),
                ],
                _ => unreachable!("not listed"),
            };
            std::fs::write(
                directory.join(format!("{id}.jsonl")),
                records
                    .iter()
                    .map(|record| format!("{record}\n"))
                    .collect::<String>(),
            )
            .unwrap();
            let entries = discover(&[seed.clone()]);
            assert_eq!(entries.len(), 1, "{provider:?}");
            let (found, session) = &entries[0];
            assert_eq!(found.id(), id);
            assert_eq!(found.title, "Restore me", "{provider:?}");
            assert_eq!(session.launch.session_id.as_deref(), Some(id));
            assert_eq!(session.launch.recipe.working_directory, root.path());
            assert_eq!(provider.session_root(&session.launch.recipe), Some(base));
            assert!(
                !session
                    .launch
                    .recipe
                    .arguments
                    .contains(&"bypassPermissions".into())
            );
        }
    }

    #[test]
    fn discovers_muse_sessions_under_isolated_xdg_data_home() {
        let root = tempfile::tempdir().unwrap();
        let xdg_data = root.path().join("xdg-data");
        let work = root.path().join("workspace");
        std::fs::create_dir_all(&work).unwrap();
        let id = "01a2c8e9-62ed-7d02-8ad3-b8fdcd86f1ff";
        let account = crate::account::Account::system(Provider::Muse);
        let mut seed =
            chat::fresh_session(Provider::Muse, TerminalId::new(), work.clone(), &account).unwrap();
        seed.launch.recipe.environment.insert(
            "XDG_DATA_HOME".into(),
            xdg_data.to_string_lossy().into_owned(),
        );
        let session_dir = xdg_data
            .join("muse")
            .join("sessions")
            .join("2026/12/30")
            .join(id);
        std::fs::create_dir_all(&session_dir).unwrap();
        let records = [
            json!({
                "schema_version": 1,
                "stream": {"kind": "session", "id": id},
                "record_type": "event",
                "durability": "durable",
                "sequence": 7,
                "recorded_at": 1_798_667_068_100_000i64,
                "payload_type": "runtime.session.metadata",
                "payload_schema_version": 1,
                "payload": {
                    "kind": "metadata",
                    "record": {
                        "workspace_root": work,
                        "provider_id": "meta",
                        "model_id": "muse-spark-1.2"
                    }
                }
            }),
            json!({
                "schema_version": 1,
                "stream": {"kind": "session", "id": id},
                "record_type": "event",
                "durability": "durable",
                "sequence": 16,
                "recorded_at": 1_798_667_068_452_509i64,
                "payload_type": "session.name.changed",
                "payload_schema_version": 1,
                "payload": {"source": "automatic", "new_name": "cool-canis"}
            }),
            json!({
                "schema_version": 1,
                "stream": {"kind": "session", "id": id},
                "record_type": "event",
                "durability": "durable",
                "sequence": 23,
                "recorded_at": 1_798_667_068_589_904i64,
                "payload_type": "runtime.session",
                "payload_schema_version": 1,
                "payload": {
                    "kind": "run",
                    "run_id": "01a2c8e9-648a-74d2-b3a3-74db90583ff5",
                    "event": {"kind": "started", "prompt": "Audit Muse permissions"}
                }
            }),
        ];
        std::fs::write(
            session_dir.join("session.jsonl"),
            records
                .iter()
                .map(|record| format!("{record}\n"))
                .collect::<String>(),
        )
        .unwrap();
        // Stray non-session JSONL files are ignored for Muse.
        std::fs::write(session_dir.join("trace.jsonl"), "{}\n").unwrap();

        let entries = discover(&[seed]);
        assert_eq!(entries.len(), 1);
        let (found, resumed_session) = &entries[0];
        assert_eq!(found.id(), id);
        assert_eq!(found.title, "Audit Muse permissions");
        assert_eq!(found.summary.model.as_deref(), Some("muse-spark-1.2"));
        assert_eq!(resumed_session.launch.session_id.as_deref(), Some(id));
        assert_eq!(resumed_session.launch.recipe.working_directory, work);
    }

    #[test]
    fn directory_budget_bounds_empty_trees_and_excludes_child_transcripts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("subagents")).unwrap();
        std::fs::write(root.path().join("subagents/child.jsonl"), "{}").unwrap();
        for index in 0..10 {
            std::fs::create_dir(root.path().join(format!("empty-{index}"))).unwrap();
        }
        let mut files = Vec::new();
        let mut budget = 3;
        collect(
            root.path(),
            3,
            None,
            &mut budget,
            &AtomicBool::new(false),
            &mut files,
        );
        assert_eq!(budget, 0);
        assert!(files.is_empty());
    }

    /// A title set by renaming outranks a summary, which outranks the first
    /// message, and none of them is looked for in a subagent's records.
    #[test]
    fn a_transcript_titles_itself_by_its_name_then_summary_then_first_message() {
        let directory = tempfile::tempdir().unwrap();
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let cwd = directory.path().display().to_string();
        let record = |value: Value| format!("{value}\n");
        let path = directory.path().join("transcript.jsonl");
        let mut text = [
            json!({"type":"user","sessionId":id,"cwd":cwd,"isSidechain":true,"message":{"content":"Wrong subagent"}}),
            json!({"type":"user","sessionId":id,"cwd":cwd,"message":{"content":[{"type":"text","text":"Review Rust"}]}}),
        ]
        .into_iter()
        .map(record)
        .collect::<String>();
        std::fs::write(&path, &text).unwrap();
        let title = || header(Provider::Claude, &path).unwrap().title;
        assert_eq!(title(), "Review Rust");
        // A title is found however far into the file it was written.
        text.push_str(&record(
            json!({"type":"assistant","message":{"content":"x".repeat(1 << 20)}}),
        ));
        text.push_str(&record(
            json!({"type":"summary","summary":"Generated summary"}),
        ));
        std::fs::write(&path, &text).unwrap();
        assert_eq!(title(), "Generated summary");
        text.push_str(&record(
            json!({"type":"custom-title","customTitle":"My saved review"}),
        ));
        std::fs::write(&path, &text).unwrap();
        assert_eq!(title(), "My saved review");
        assert_eq!(header(Provider::Claude, &path).unwrap().id(), id);
    }

    /// A Codex subagent's rollout is its parent's history once over, so it
    /// is never listed, whatever it goes on to record.
    #[test]
    fn a_codex_subagent_rollout_is_not_a_conversation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let meta = |id: &str, source: Value| json!({"type":"session_meta","payload":{"id":id,"cwd":directory.path(),"source":source}});
        let asked =
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Profile it"}});
        let parent = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let child = "01a0bffc-5aa8-7d30-bd0b-3589308d81a1";
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{asked}\n",
                meta(child, json!({"subagent":{"thread_spawn":{}}})),
                meta(parent, json!("cli"))
            ),
        )
        .unwrap();
        assert!(header(Provider::Codex, &path).is_none());
        std::fs::write(&path, format!("{}\n{asked}\n", meta(parent, json!("cli")))).unwrap();
        assert_eq!(header(Provider::Codex, &path).unwrap().id(), parent);
    }

    /// A rollout found to be a subagent's stays unlisted as it grows, but a
    /// conversation written over it, in place or by replacing the file, is
    /// listed.
    #[test]
    fn a_conversation_written_over_a_subagent_rollout_is_listed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let cwd = directory.path().to_str().unwrap();
        let asked =
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Profile it"}});
        let cache = Cache::default();
        let find = |path: &Path| cache.find(Provider::Codex, &candidate(0, path));
        let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();

        let meta = |source: &str| {
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"{cwd}","source":{source}}}}}"#
            )
        };
        std::fs::write(&path, format!("{}\n", meta(r#"{"subagent":{}}"#))).unwrap();
        assert!(find(&path).is_none());
        let written = inode(&path);
        std::fs::write(&path, format!("{}\n{asked}\n", meta(r#"{"subagent":{}}"#))).unwrap();
        assert!(find(&path).is_none());
        std::fs::write(&path, format!("{}\n{asked}\n", meta(r#""cli""#))).unwrap();
        assert_eq!(inode(&path), written);
        assert_eq!(find(&path).unwrap().id(), id);

        // The replacement's first record is as long as the subagent's and
        // ends in the same bytes, so only the file's identity tells them
        // apart.
        let padded = |source: &str| {
            format!(
                r#"{{"type":"session_meta","payload":{{"source":{source},"id":"{id}","cwd":"{cwd}","note":"{}"}}}}"#,
                "n".repeat(300)
            )
        };
        let (subagent, main) = (padded(r#"{"subagent":{}}"#), padded(r#""cli","xxxx":12"#));
        assert_eq!(subagent.len(), main.len());
        std::fs::write(&path, format!("{subagent}\n")).unwrap();
        assert!(find(&path).is_none());
        let replaced = inode(&path);
        let replacement = path.with_extension("replacement");
        std::fs::write(&replacement, format!("{main}\n{asked}\n")).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_ne!(inode(&path), replaced);
        assert_eq!(find(&path).unwrap().id(), id);

        // Rewritten in place, the same file differs only before the bytes
        // that end its first record.
        std::fs::write(&path, format!("{subagent}\n")).unwrap();
        assert!(find(&path).is_none());
        let rewritten = inode(&path);
        std::fs::write(&path, format!("{main}\n{asked}\n")).unwrap();
        assert_eq!(inode(&path), rewritten);
        assert_eq!(find(&path).unwrap().id(), id);
    }

    /// A transcript with nothing in it has nothing to return to.
    #[test]
    fn an_empty_conversation_is_not_listed_unless_named() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout.jsonl");
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let meta = json!({"type":"session_meta","payload":{"id":id,"cwd":directory.path(),"source":"cli"}});
        std::fs::write(&path, format!("{meta}\n")).unwrap();
        assert!(header(Provider::Codex, &path).is_none());
        let named = json!({"type":"session_info","name":"Kept for later"});
        std::fs::write(&path, format!("{meta}\n{named}\n")).unwrap();
        assert_eq!(
            header(Provider::Codex, &path).unwrap().title,
            "Kept for later"
        );
    }

    #[test]
    fn claude_resume_uses_custom_then_generated_name_then_content_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "12345678-1234-4234-8234-123456789abc";
        let prompt = json!({"type":"user","sessionId":id,"cwd":"/project","message":{"content":"\"\n> Quoted old context\nReview bundle encryption and performance"}});
        let ai = json!({"type":"ai-title","sessionId":id,"aiTitle":"Generated encryption audit"});
        std::fs::write(&path, format!("{prompt}\n{ai}\n")).unwrap();
        let found = header(Provider::Claude, &path).unwrap();
        assert_eq!(found.title, "Generated encryption audit");
        assert!(found.named);
        let custom =
            json!({"type":"custom-title","sessionId":id,"customTitle":"My bundle project"});
        std::fs::write(&path, format!("{prompt}\n{custom}\n{ai}\n")).unwrap();
        assert_eq!(
            header(Provider::Claude, &path).unwrap().title,
            "My bundle project"
        );
        for title in ["1341", "🔐", "🧑‍💻"] {
            let custom = json!({"type":"custom-title","sessionId":id,"customTitle":title});
            std::fs::write(&path, format!("{prompt}\n{custom}\n")).unwrap();
            let found = header(Provider::Claude, &path).unwrap();
            assert_eq!(found.title, title);
            assert!(found.named);
            assert_eq!(
                Some(found.title),
                crate::workspace_model::channel_title(title)
            );
        }
        std::fs::write(&path, format!("{prompt}\n")).unwrap();
        let found = header(Provider::Claude, &path).unwrap();
        assert_eq!(found.title, "Review bundle encryption and performance");
        assert!(found.titled);
        assert!(!found.named);
    }

    /// Codex names a conversation in its session index, where the latest
    /// name stands.
    #[test]
    fn codex_names_come_from_its_session_index() {
        let home = tempfile::tempdir().unwrap();
        let account = crate::account::Account {
            provider: Provider::Codex,
            home: crate::account::AccountHome::Linked {
                key: uuid::Uuid::new_v4(),
                path: home.path().into(),
            },
        };
        let seed = chat::fresh_session(
            Provider::Codex,
            TerminalId::new(),
            home.path().into(),
            &account,
        )
        .unwrap();
        let root = Provider::Codex.session_root(&seed.launch.recipe).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let id = "01a0743a-ccb3-7990-b840-3a0779cca5dd";
        std::fs::write(
            root.join("session_index.jsonl"),
            [
                json!({"id":id,"thread_name":"First name"}),
                json!({"id":id,"thread_name":"Renamed"}),
            ]
            .map(|record| format!("{record}\n"))
            .concat(),
        )
        .unwrap();
        assert_eq!(
            names(std::slice::from_ref(&seed.launch))[0]
                .get(id)
                .map(String::as_str),
            Some("Renamed")
        );
        for title in [
            "A".repeat(70),
            "🔐".repeat(90),
            "\u{202e}Bundle\nreview\u{2066}".into(),
        ] {
            std::fs::write(
                root.join("session_index.jsonl"),
                format!("{}\n", json!({"id":id,"thread_name":title})),
            )
            .unwrap();
            assert_eq!(
                names(std::slice::from_ref(&seed.launch))[0]
                    .get(id)
                    .cloned(),
                crate::workspace_model::channel_title(&title)
            );
        }
    }

    #[test]
    fn codex_names_stay_with_the_original_account_and_provider() {
        let directory = tempfile::tempdir().unwrap();
        let mut seeds = Vec::new();
        let id = "01a0743a-ccb3-7990-b840-3a0779cca5dd";
        for (slot, provider) in [Provider::Codex, Provider::Codex, Provider::Claude]
            .into_iter()
            .enumerate()
        {
            let home = directory.path().join(slot.to_string());
            std::fs::create_dir_all(&home).unwrap();
            let account = crate::account::Account {
                provider,
                home: crate::account::AccountHome::Linked {
                    key: uuid::Uuid::new_v4(),
                    path: home,
                },
            };
            let seed = chat::fresh_session(
                provider,
                TerminalId::new(),
                directory.path().into(),
                &account,
            )
            .unwrap();
            if provider == Provider::Codex {
                let root = provider.session_root(&seed.launch.recipe).unwrap();
                std::fs::create_dir_all(&root).unwrap();
                std::fs::write(
                    root.join("session_index.jsonl"),
                    format!(
                        "{}\n",
                        json!({"id":id,"thread_name":format!("Account {slot} title")})
                    ),
                )
                .unwrap();
            }
            seeds.push(seed);
        }
        seeds.push(seeds[0].clone());
        let names = names(
            &seeds
                .iter()
                .map(|seed| seed.launch.clone())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            names[0].get(id).map(String::as_str),
            Some("Account 0 title")
        );
        assert_eq!(
            names[1].get(id).map(String::as_str),
            Some("Account 1 title")
        );
        assert!(
            names[2].is_empty(),
            "Claude cannot borrow a same-ID Codex name"
        );
        assert!(
            Arc::ptr_eq(&names[0], &names[3]),
            "one account root is read only once"
        );
    }

    #[test]
    fn provider_resume_names_share_live_label_sanitization_and_bounds() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "12345678-1234-4234-8234-123456789abc";
        let prompt = json!({"type":"user","sessionId":id,"cwd":"/project","message":{"content":"Review encryption performance"}});
        for title in [
            "A".repeat(70),
            "🧑‍💻".repeat(40),
            "\u{202e}Bundle\nreview\u{2066}".into(),
        ] {
            let custom = json!({"type":"custom-title","sessionId":id,"customTitle":title});
            std::fs::write(&path, format!("{prompt}\n{custom}\n")).unwrap();
            let found = header(Provider::Claude, &path).unwrap();
            assert_eq!(
                Some(found.title),
                crate::workspace_model::channel_title(&title)
            );
            assert!(found.named);
        }
    }

    /// The cache answers for a file until it changes.
    #[test]
    fn a_changed_transcript_is_read_again() {
        let directory = tempfile::tempdir().unwrap();
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let path = directory.path().join(format!("{id}.jsonl"));
        let write = |text: &str| {
            std::fs::write(&path, format!("{}\n", json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":text}}))).unwrap();
        };
        let cache = Cache::default();
        write("Review encryption");
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Review encryption"
        );
        write("Review encryption throughput");
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Review encryption throughput"
        );
    }

    #[test]
    fn a_growing_claude_transcript_keeps_its_custom_name_wherever_it_was_set() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "00000000-0000-4000-8000-000000000001";
        let cwd = directory.path();
        let mut file = std::fs::File::create(&path).unwrap();
        for record in [
            json!({"type":"user","sessionId":id,"cwd":cwd,"message":{"content":"First fallback"}}),
            json!({"type":"ai-title","sessionId":id,"aiTitle":"Earlier generated"}),
            json!({"type":"assistant","message":{"content":"x".repeat(1 << 20)}}),
            json!({"type":"custom-title","sessionId":id,"customTitle":"Middle custom"}),
        ] {
            writeln!(file, "{record}").unwrap();
        }
        file.flush().unwrap();
        let cache = Cache::default();
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Middle custom"
        );
        for record in [
            json!({"type":"assistant","message":{"content":"y".repeat(128*1024)}}),
            json!({"type":"ai-title","sessionId":id,"aiTitle":"Later generated"}),
        ] {
            writeln!(file, "{record}").unwrap();
        }
        file.flush().unwrap();
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Middle custom"
        );
        let fresh = header(Provider::Claude, &path).unwrap();
        assert_eq!(fresh.title, "Middle custom");
        assert!(fresh.named);
        assert_eq!(fresh.id(), id);
        assert_eq!(fresh.directory(), cwd);
        writeln!(
            file,
            "{}",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Latest custom"})
        )
        .unwrap();
        file.flush().unwrap();
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Latest custom"
        );
    }

    #[test]
    fn claude_picker_scopes_names_and_does_not_cache_cancelled_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "00000000-0000-4000-8000-000000000001";
        let records = [
            json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Original fallback"}}),
            json!({"type":"custom-title","sessionId":"00000000-0000-4000-8000-000000000002","customTitle":"Other session"}),
            json!({"type":"custom-title","sessionId":id,"cwd":"/foreign","customTitle":"Other directory"}),
            json!({"type":"custom-title","sessionId":id,"isSidechain":true,"customTitle":"Sidechain"}),
        ];
        std::fs::write(
            &path,
            records
                .iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let cache = Cache::default();
        assert!(
            cache
                .find_with_cancel(
                    Provider::Claude,
                    &candidate(0, &path),
                    &AtomicBool::new(true)
                )
                .is_none()
        );
        assert!(cache.entries.lock().unwrap().is_empty());
        let found = cache.find(Provider::Claude, &candidate(0, &path)).unwrap();
        assert_eq!(found.title, "Original fallback");
        assert!(!found.named);
        let other = directory.path().join("another-account.jsonl");
        std::fs::write(
            &other,
            format!(
                "{}\n{}\n",
                records[0],
                json!({"type":"custom-title","sessionId":id,"customTitle":"Another account name"})
            ),
        )
        .unwrap();
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(1, &other))
                .unwrap()
                .title,
            "Another account name"
        );
        assert_eq!(
            cache
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Original fallback"
        );
    }

    /// A conversation renamed over another is read from its start, even
    /// where the bytes the earlier scan stopped after are the same.
    #[test]
    fn a_conversation_replaced_by_rename_is_read_afresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "00000000-0000-4000-8000-000000000001";
        let reply = json!({"type":"assistant","sessionId":id,"message":{"role":"assistant","content":[{"type":"text","text":"r".repeat(400)}]}});
        let write = |path: &Path, prompt: &str| {
            let user = json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":prompt}});
            std::fs::write(path, format!("{user}\n{reply}\n")).unwrap();
        };
        write(&path, "Profile the importer");
        let cache = Cache::default();
        let before = candidate(0, &path);
        assert_eq!(
            cache.find(Provider::Claude, &before).unwrap().title,
            "Profile the importer"
        );
        let replacement = path.with_extension("replacement");
        write(&replacement, "Profile the exporter");
        std::fs::rename(&replacement, &path).unwrap();
        let after = candidate(0, &path);
        assert_eq!(before.version.len, after.version.len);
        assert_ne!(before.version.inode, after.version.inode);
        assert_eq!(
            cache.find(Provider::Claude, &after).unwrap().title,
            "Profile the exporter"
        );
    }

    #[test]
    fn same_size_replacement_invalidates_claude_picker_cache() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let id = "00000000-0000-4000-8000-000000000001";
        let write = |path: &Path, name: &str| {
            std::fs::write(path,format!("{}\n{}\n",json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Fallback"}}),json!({"type":"custom-title","sessionId":id,"customTitle":name}))).unwrap();
        };
        write(&path, "First custom");
        let before = candidate(0, &path);
        let cache = Cache::default();
        assert_eq!(
            cache.find(Provider::Claude, &before).unwrap().title,
            "First custom"
        );
        let replacement = path.with_extension("replacement");
        write(&replacement, "Other custom");
        std::fs::rename(replacement, &path).unwrap();
        let after = candidate(0, &path);
        assert_eq!(before.version.len, after.version.len);
        assert_ne!(before.version.inode, after.version.inode);
        assert_eq!(
            cache.find(Provider::Claude, &after).unwrap().title,
            "Other custom"
        );
    }

    /// A catalog saved by one run answers the next for every transcript
    /// that did not change, without reading it, and forgets transcripts
    /// that are gone.
    #[test]
    fn a_saved_catalog_answers_the_next_run_for_unchanged_transcripts() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let id = "00000000-0000-4000-8000-000000000001";
        let kept = directory.path().join("kept.jsonl");
        let gone = directory.path().join("gone.jsonl");
        for path in [&kept, &gone] {
            std::fs::write(path, format!("{}\n", json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Remembered question"}}))).unwrap();
        }
        let store = directory.path().join("cache/resume-catalog");
        let first = Cache::default();
        for path in [&kept, &gone] {
            assert!(first.find(Provider::Claude, &candidate(0, path)).is_some());
        }
        let kept_candidate = candidate(0, &kept);
        std::fs::remove_file(&gone).unwrap();
        first
            .save(&store, Some(&HashSet::from([kept.as_path()])))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Unreadable now, so only the saved catalog can answer.
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o000)).unwrap();
        let next = Cache::default();
        next.restore(&store);
        assert_eq!(next.entries.lock().unwrap().len(), 1);
        let found = next.find(Provider::Claude, &kept_candidate).unwrap();
        assert_eq!(found.title, "Remembered question");
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o600)).unwrap();
        // A damaged catalog is ignored rather than trusted.
        std::fs::write(&store, b"not a catalog").unwrap();
        let damaged = Cache::default();
        damaged.restore(&store);
        assert!(damaged.entries.lock().unwrap().is_empty());
    }

    /// A file system can have another number after a restart. Kept with a row,
    /// the number it had then would have every transcript read again.
    #[test]
    fn a_saved_catalog_does_not_go_by_the_number_of_the_file_system() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("chat.jsonl");
        std::fs::write(&path, format!("{}\n", json!({"type":"user","sessionId":"00000000-0000-4000-8000-000000000001","cwd":directory.path(),"message":{"content":"Question"}}))).unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let cache = Cache::default();
        assert!(cache.find(Provider::Claude, &candidate(0, &path)).is_some());
        cache.save(&store, None).unwrap();
        let columns: Vec<String> = rusqlite::Connection::open(&store)
            .unwrap()
            .prepare("SELECT name FROM pragma_table_info('entries')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(columns.iter().any(|name| name == "inode"), "{columns:?}");
        assert!(!columns.iter().any(|name| name == "device"), "{columns:?}");
    }

    /// Two disks can give their files the same inode, size and times.
    #[test]
    fn histories_on_two_disks_are_told_apart_by_their_paths() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let mut files = ["one", "two"].map(|title| {
            let path = directory.path().join(format!("{title}.jsonl"));
            std::fs::write(&path, format!("{}\n", json!({"type":"user","sessionId":"00000000-0000-4000-8000-000000000001","cwd":directory.path(),"message":{"content":title}}))).unwrap();
            candidate(0, &path)
        });
        files[1].version = files[0].version;
        let titles = |cache: &Cache| {
            files
                .each_ref()
                .map(|file| cache.find(Provider::Claude, file).unwrap().summary)
                .map(|summary| summary.first_prompt.clone().unwrap())
        };
        let cache = Cache::default();
        assert_eq!(titles(&cache), ["one", "two"]);
        cache.save(&store, None).unwrap();
        let next = Cache::default();
        next.restore(&store);
        assert_eq!(titles(&next), ["one", "two"]);
    }

    #[test]
    fn the_disk_budget_keeps_the_newest_catalog_entries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resume-catalog");
        let entry = |name, modified| {
            (
                PathBuf::from(name),
                Entry {
                    version: FileVersion {
                        inode: 0,
                        len: 0,
                        modified: (modified, 0),
                        changed: (modified, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            )
        };
        let newest = entry("newest", 3);
        let limit = postcard::experimental::serialized_size(&Stored {
            format: STORE_FORMAT,
            entries: vec![newest.clone()],
        })
        .unwrap() as u64;
        Stored {
            format: STORE_FORMAT,
            entries: vec![entry("oldest", 1), entry("middle", 2), newest],
        }
        .save(&path, limit)
        .unwrap();

        assert_eq!(std::fs::metadata(&path).unwrap().len(), limit);
        let cache = Cache::default();
        cache.restore(&path);
        let entries = cache.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(Path::new("newest")));
    }

    #[test]
    fn an_oversized_legacy_catalog_is_replaced_even_without_transcripts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resume-catalog");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(STORE_LIMIT + 1)
            .unwrap();

        let cache = Cache::default();
        cache.restore(&path);
        cache.save(&path, None).unwrap();

        let metadata = std::fs::metadata(&path).unwrap();
        assert!(metadata.len() < STORE_LIMIT);
        let reloaded = Cache::default();
        reloaded.restore(&path);
        assert!(reloaded.entries.lock().unwrap().is_empty());
    }

    #[test]
    fn concurrent_windows_preserve_each_others_catalog_entries_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let first_path = directory.path().join("window-a.jsonl");
        let second_path = directory.path().join("window-b.jsonl");
        let write = |path: &Path, id: &str, text: &str| {
            std::fs::write(
                path,
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":text}})
                ),
            )
            .unwrap();
        };
        write(
            &first_path,
            "00000000-0000-4000-8000-0000000000a1",
            "Window A conversation",
        );
        write(
            &second_path,
            "00000000-0000-4000-8000-0000000000b2",
            "Window B conversation",
        );

        let window_a = Cache::default();
        let window_b = Cache::default();
        assert_eq!(
            window_a
                .find(Provider::Claude, &candidate(0, &first_path))
                .unwrap()
                .title,
            "Window A conversation"
        );
        assert_eq!(
            window_b
                .find(Provider::Claude, &candidate(0, &second_path))
                .unwrap()
                .title,
            "Window B conversation"
        );

        window_a
            .save(&store, Some(&HashSet::from([first_path.as_path()])))
            .unwrap();
        window_b
            .save(&store, Some(&HashSet::from([second_path.as_path()])))
            .unwrap();

        let reloaded = Cache::default();
        reloaded.restore(&store);
        let entries = reloaded.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains_key(&first_path));
        assert!(entries.contains_key(&second_path));
    }

    #[test]
    fn saving_a_stale_cache_keeps_a_newer_entry_already_on_disk() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let path = directory.path().join("shared.jsonl");
        let id = "00000000-0000-4000-8000-0000000000c3";
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Initial title"}})
            ),
        )
        .unwrap();

        let stale_window = Cache::default();
        assert_eq!(
            stale_window
                .find(Provider::Claude, &candidate(0, &path))
                .unwrap()
                .title,
            "Initial title"
        );

        // Append a custom title so a second window observes a newer version of
        // the same file and persists it first.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(
            file,
            "{}",
            json!({"type":"custom-title","sessionId":id,"customTitle":"Updated title"})
        )
        .unwrap();
        file.flush().unwrap();
        let newer_candidate = candidate(0, &path);

        let fresh_window = Cache::default();
        assert_eq!(
            fresh_window
                .find(Provider::Claude, &newer_candidate)
                .unwrap()
                .title,
            "Updated title"
        );
        fresh_window.save(&store, None).unwrap();

        // Stale window now saves its earlier snapshot; the newer on-disk entry
        // must survive.
        stale_window.save(&store, None).unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let reloaded = Cache::default();
        reloaded.restore(&store);
        let found = reloaded.find(Provider::Claude, &newer_candidate).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(found.title, "Updated title");
    }

    #[test]
    fn pruned_missing_transcript_is_not_resurrected_from_on_disk_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let kept = directory.path().join("kept.jsonl");
        let gone = directory.path().join("gone.jsonl");
        let id = "00000000-0000-4000-8000-0000000000d4";
        for path in [&kept, &gone] {
            std::fs::write(
                path,
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Tracked"}})
                ),
            )
            .unwrap();
        }
        let cache = Cache::default();
        assert!(cache.find(Provider::Claude, &candidate(0, &kept)).is_some());
        assert!(cache.find(Provider::Claude, &candidate(0, &gone)).is_some());
        cache.save(&store, None).unwrap();

        std::fs::remove_file(&gone).unwrap();
        cache
            .save(&store, Some(&HashSet::from([kept.as_path()])))
            .unwrap();

        let reloaded = Cache::default();
        reloaded.restore(&store);
        let entries = reloaded.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(&kept));
        assert!(!entries.contains_key(&gone));
    }

    #[test]
    fn save_waits_for_the_catalog_lock_held_by_another_writer() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let path = directory.path().join("locked.jsonl");
        let id = "00000000-0000-4000-8000-0000000000e5";
        std::fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":"Locked save"}})
            ),
        )
        .unwrap();

        let cache = Arc::new(Cache::default());
        assert!(cache.find(Provider::Claude, &candidate(0, &path)).is_some());

        let held = CatalogLock::acquire(&store, libc::LOCK_EX).unwrap();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_writer = finished.clone();
        let cache_writer = cache.clone();
        let store_writer = store.clone();
        let handle = std::thread::spawn(move || {
            cache_writer.save(&store_writer, None).unwrap();
            finished_writer.store(true, Ordering::SeqCst);
        });

        std::thread::sleep(std::time::Duration::from_millis(80));
        assert!(!finished.load(Ordering::SeqCst));
        drop(held);
        handle.join().unwrap();
        assert!(finished.load(Ordering::SeqCst));

        let reloaded = Cache::default();
        reloaded.restore(&store);
        assert!(reloaded.entries.lock().unwrap().contains_key(&path));
    }

    #[test]
    fn legacy_postcard_catalog_migrates_seamlessly_to_sqlite_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let legacy_path = directory.path().join("legacy.jsonl");
        let new_path = directory.path().join("new.jsonl");
        let write = |path: &Path, id: &str, text: &str| {
            std::fs::write(
                path,
                format!(
                    "{}\n",
                    json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":text}})
                ),
            )
            .unwrap();
        };
        write(
            &legacy_path,
            "00000000-0000-4000-8000-0000000000f1",
            "Legacy conversation",
        );
        write(
            &new_path,
            "00000000-0000-4000-8000-0000000000f2",
            "New SQLite conversation",
        );

        let seed = Cache::default();
        assert!(
            seed.find(Provider::Claude, &candidate(0, &legacy_path))
                .is_some()
        );
        let legacy_entries: Vec<_> = seed
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        Stored {
            format: STORE_FORMAT,
            entries: legacy_entries,
        }
        .save(&store, STORE_LIMIT)
        .unwrap();

        let upgraded = Cache::default();
        upgraded.restore(&store);
        assert_eq!(upgraded.entries.lock().unwrap().len(), 1);
        assert!(
            upgraded
                .find(Provider::Claude, &candidate(0, &new_path))
                .is_some()
        );
        upgraded.save(&store, None).unwrap();

        let header = &std::fs::read(&store).unwrap()[..16];
        assert_eq!(header, b"SQLite format 3\0");
        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let reloaded = Cache::default();
        reloaded.restore(&store);
        let entries = reloaded.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains_key(&legacy_path));
        assert!(entries.contains_key(&new_path));
    }

    #[test]
    fn sqlite_catalog_budget_keeps_newest_entries_under_row_and_byte_limits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resume-catalog");
        let entry = |name: &str, modified: i64| {
            (
                PathBuf::from(name),
                Entry {
                    version: FileVersion {
                        inode: 0,
                        len: 0,
                        modified: (modified, 0),
                        changed: (modified, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            )
        };
        let rows = vec![entry("oldest", 1), entry("middle", 2), entry("newest", 3)];
        sqlite_store::save_incremental(&path, &rows, &[], 2, STORE_LIMIT, STORE_LIMIT).unwrap();
        let reloaded = Cache::default();
        reloaded.restore(&path);
        let entries = reloaded.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.contains_key(Path::new("newest")));
        assert!(entries.contains_key(Path::new("middle")));
        assert!(!entries.contains_key(Path::new("oldest")));

        // Enforce a tight payload byte budget that fits only the single newest row.
        let one_row_bytes =
            "newest".len() as u64 + postcard::to_stdvec(&Scan::default()).unwrap().len() as u64;
        sqlite_store::save_incremental(&path, &[], &[], CACHE_LIMIT, one_row_bytes, STORE_LIMIT)
            .unwrap();
        let trimmed = Cache::default();
        trimmed.restore(&path);
        let entries = trimmed.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(Path::new("newest")));
    }

    #[test]
    fn sqlite_catalog_compacts_and_evicts_to_stay_under_file_size_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resume-catalog");
        let file_limit = 64 * 1024_u64;
        // Build rows whose raw payload fits inside file_limit, while SQLite's
        // B-tree, secondary index, and freelist pages exceed file_limit unless
        // save_incremental enforces the actual file size and compacts.
        let make_row = |idx: i64| {
            let scan =
                Scan::for_test_with_title(format!("conversation-{idx:04}-{}", "x".repeat(400)));
            (
                PathBuf::from(format!("/sessions/project/sub/transcript-{idx:04}.jsonl")),
                Entry {
                    version: FileVersion {
                        inode: idx as u64,
                        len: 1024,
                        modified: (idx, 0),
                        changed: (idx, 0),
                    },
                    scan: Arc::new(scan),
                },
            )
        };
        let batch1: Vec<_> = (1..=140).map(make_row).collect();
        sqlite_store::save_incremental(&path, &batch1, &[], CACHE_LIMIT, file_limit, file_limit)
            .unwrap();
        let size_after_batch1 = std::fs::metadata(&path).unwrap().len();
        assert!(
            size_after_batch1 <= file_limit,
            "SQLite catalog grew to {size_after_batch1} bytes > limit {file_limit}"
        );
        assert!(matches!(
            sqlite_store::classify_file(&path, file_limit),
            sqlite_store::FileKind::Sqlite
        ));
        let conn = rusqlite::Connection::open(&path).unwrap();
        let auto_vacuum: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .unwrap();
        assert_eq!(
            auto_vacuum, 2,
            "new SQLite catalog must use auto_vacuum=INCREMENTAL"
        );
        drop(conn);

        // Delete surviving older rows and insert fresh ones to exercise
        // freelist reclamation + vacuum under the same file-size ceiling.
        let deletes: Vec<_> = (50..=120)
            .map(|idx| PathBuf::from(format!("/sessions/project/sub/transcript-{idx:04}.jsonl")))
            .collect();
        let batch2: Vec<_> = (141..=220).map(make_row).collect();
        sqlite_store::save_incremental(
            &path,
            &batch2,
            &deletes,
            CACHE_LIMIT,
            file_limit,
            file_limit,
        )
        .unwrap();
        let size_after_batch2 = std::fs::metadata(&path).unwrap().len();
        assert!(
            size_after_batch2 <= file_limit,
            "SQLite catalog grew to {size_after_batch2} bytes > limit {file_limit} after churn"
        );
        assert!(matches!(
            sqlite_store::classify_file(&path, file_limit),
            sqlite_store::FileKind::Sqlite
        ));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Newest entries must survive and load cleanly without hitting Oversized.
        let reloaded = Cache::default();
        reloaded.restore(&path);
        let entries = reloaded.entries.lock().unwrap();
        assert!(!entries.is_empty());
        assert!(entries.contains_key(Path::new("/sessions/project/sub/transcript-0220.jsonl")));
    }

    #[test]
    fn a_catalog_from_before_scans_changed_meaning_is_read_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("resume-catalog");
        let row = |name: &str| {
            (
                PathBuf::from(name),
                Entry {
                    version: FileVersion {
                        inode: 1,
                        len: 1,
                        modified: (1, 0),
                        changed: (1, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            )
        };
        let save = |name: &str| {
            sqlite_store::save_incremental(
                &path,
                &[row(name)],
                &[],
                CACHE_LIMIT,
                STORE_LIMIT,
                STORE_LIMIT,
            )
            .unwrap();
        };
        let restored = || {
            let cache = Cache::default();
            cache.restore(&path);
            cache.entries.into_inner().unwrap()
        };
        save("/before");
        assert!(restored().contains_key(Path::new("/before")));
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", sqlite_store::SQLITE_FORMAT - 1)
            .unwrap();
        assert!(restored().is_empty());

        save("/again");
        let restored = restored();
        assert_eq!(restored.len(), 1);
        assert!(restored.contains_key(Path::new("/again")));
    }

    /// A catalog from before tasks were kept says "New chat" of an agent
    /// another session started, and would go on to while its transcript
    /// doesn't change.
    #[test]
    fn a_catalog_from_before_tasks_is_read_again_for_an_agents_title() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("resume-catalog");
        let id = "f0e49307-af96-4edd-b23f-60b185fe4fea";
        let path = directory.path().join(format!("{id}.jsonl"));
        let task = "[cagents message from session 1a2b3c4d \"coordinator\"; it started you as its agent]\nPort the config parser\n[Your final answer this turn is the result they read]";
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                json!({"type":"user","sessionId":id,"cwd":directory.path(),"message":{"content":task}}),
                json!({"type":"assistant","sessionId":id,"cwd":directory.path(),"message":{"content":[{"type":"text","text":"Ported."}]}}),
            ),
        )
        .unwrap();
        let cache = Cache::default();
        let found = cache.find(Provider::Claude, &candidate(0, &path)).unwrap();
        assert_eq!(found.title, "Port the config parser");
        assert!(found.titled && !found.named);
        cache.save(&store, None).unwrap();

        // The scan as version 7 kept it: without its last field, the task.
        let db = rusqlite::Connection::open(&store).unwrap();
        let mut scan: Vec<u8> = db
            .query_row("SELECT scan FROM entries", [], |row| row.get(0))
            .unwrap();
        let task = postcard::to_stdvec(&found.summary.task).unwrap();
        scan.truncate(scan.strip_suffix(task.as_slice()).unwrap().len());
        db.execute("UPDATE entries SET scan = ?1", [scan]).unwrap();
        db.pragma_update(None, "user_version", 7).unwrap();
        drop(db);

        let cache = Cache::default();
        cache.restore(&store);
        assert!(cache.entries.lock().unwrap().is_empty());
        let found = cache.find(Provider::Claude, &candidate(0, &path)).unwrap();
        assert_eq!(found.title, "Port the config parser");
        cache.save(&store, None).unwrap();
        let again = Cache::default();
        again.restore(&store);
        assert_eq!(again.entries.lock().unwrap().len(), 1);
    }

    #[test]
    fn sqlite_catalog_upgrades_preexisting_auto_vacuum_none_and_handles_tiny_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy-auto-vacuum");
        // Seed a pre-existing SQLite catalog with auto_vacuum = NONE (0).
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA auto_vacuum = NONE;
                 PRAGMA journal_mode = WAL;
                 CREATE TABLE entries (
                     path BLOB PRIMARY KEY,
                     inode INTEGER NOT NULL,
                     len INTEGER NOT NULL,
                     mtime_sec INTEGER NOT NULL,
                     mtime_nsec INTEGER NOT NULL,
                     ctime_sec INTEGER NOT NULL,
                     ctime_nsec INTEGER NOT NULL,
                     scan BLOB NOT NULL
                 ) WITHOUT ROWID;
                 CREATE INDEX entries_mtime
                     ON entries (mtime_sec DESC, mtime_nsec DESC, path ASC);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", sqlite_store::SQLITE_FORMAT)
                .unwrap();
        }
        let file_limit = 48 * 1024_u64;
        let rows: Vec<_> = (1..=120)
            .map(|idx| {
                (
                    PathBuf::from(format!("/legacy/transcript-{idx:04}.jsonl")),
                    Entry {
                        version: FileVersion {
                            inode: idx as u64,
                            len: 1024,
                            modified: (idx, 0),
                            changed: (idx, 0),
                        },
                        scan: Arc::new(Scan::for_test_with_title(format!(
                            "legacy-{idx:04}-{}",
                            "y".repeat(380)
                        ))),
                    },
                )
            })
            .collect();
        sqlite_store::save_incremental(&path, &rows, &[], CACHE_LIMIT, file_limit, file_limit)
            .unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= file_limit);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let auto_vacuum: i64 = conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .unwrap();
        assert_eq!(
            auto_vacuum, 2,
            "full VACUUM should permanently upgrade pre-existing DBs to INCREMENTAL"
        );
        drop(conn);

        // Even an impossible limit smaller than an empty SQLite header must
        // terminate cleanly without looping.
        sqlite_store::save_incremental(&path, &[], &[], CACHE_LIMIT, 1024, 1024).unwrap();
    }

    #[test]
    fn sqlite_catalog_reader_blocked_checkpoint_does_not_wipe_live_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reader-blocked");
        let file_limit = 48 * 1024_u64;
        let make_row = |idx: i64| {
            (
                PathBuf::from(format!("/blocked/transcript-{idx:04}.jsonl")),
                Entry {
                    version: FileVersion {
                        inode: idx as u64,
                        len: 1024,
                        modified: (idx, 0),
                        changed: (idx, 0),
                    },
                    scan: Arc::new(Scan::for_test_with_title(format!(
                        "blocked-{idx:04}-{}",
                        "z".repeat(380)
                    ))),
                },
            )
        };
        // First grow the main DB file above `file_limit` using a generous limit.
        let initial: Vec<_> = (1..=140).map(make_row).collect();
        sqlite_store::save_incremental(&path, &initial, &[], CACHE_LIMIT, STORE_LIMIT, STORE_LIMIT)
            .unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > file_limit);

        // Hold an active read transaction so PRAGMA wal_checkpoint(TRUNCATE)
        // reports busy=1 and cannot truncate the main DB file on disk.
        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM entries;")
            .unwrap();

        // Delete most rows so logical_bytes fits within file_limit, while
        // disk_bytes remains oversized due to the active reader.
        let deletes: Vec<_> = (1..=130)
            .map(|idx| PathBuf::from(format!("/blocked/transcript-{idx:04}.jsonl")))
            .collect();
        // The reader never lets go, so waiting longer for it proves nothing.
        let err = sqlite_store::save_waiting(
            &path,
            &[],
            &deletes,
            CACHE_LIMIT,
            file_limit,
            file_limit,
            std::time::Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(reader);

        // The 10 newest live rows must NOT have been wiped by the blocked checkpoint.
        let reloaded = Cache::default();
        reloaded.restore(&path);
        let entries = reloaded.entries.lock().unwrap();
        assert_eq!(entries.len(), 10);
        assert!(entries.contains_key(Path::new("/blocked/transcript-0140.jsonl")));
    }

    #[test]
    fn incremental_save_is_noop_when_clean_and_evict_oldest_preserves_newest() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("cache/resume-catalog");
        let cache = Cache::default();
        // Clean save creates no catalog file.
        cache.save(&store, None).unwrap();
        assert!(!store.exists());

        let mut map = HashMap::new();
        for (name, modified) in [("a", 10), ("b", 20), ("c", 30), ("d", 40)] {
            map.insert(
                PathBuf::from(name),
                Entry {
                    version: FileVersion {
                        inode: 0,
                        len: 0,
                        modified: (modified, 0),
                        changed: (modified, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            );
        }
        evict_oldest(&mut map, 2);
        assert_eq!(map.len(), 2);
        assert!(map.contains_key(Path::new("c")));
        assert!(map.contains_key(Path::new("d")));
    }

    #[test]
    fn sqlite_catalog_trim_fast_path_and_single_open_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trim-and-recover");
        let make_row = |idx: i64| {
            (
                PathBuf::from(format!("/trim/transcript-{idx:04}.jsonl")),
                Entry {
                    version: FileVersion {
                        inode: idx as u64,
                        len: 2048,
                        modified: (idx, 0),
                        changed: (idx, 0),
                    },
                    scan: Arc::new(Scan::for_test_with_title(format!(
                        "entry-{idx:04}-{}",
                        "p".repeat(320)
                    ))),
                },
            )
        };
        // Generous payload limit exercises the O(1) `db_logical_bytes` skip
        // and preserves every row.
        let initial: Vec<_> = (1..=30).map(make_row).collect();
        sqlite_store::save_incremental(&path, &initial, &[], CACHE_LIMIT, STORE_LIMIT, STORE_LIMIT)
            .unwrap();
        let restored = Cache::default();
        restored.restore(&path);
        assert_eq!(restored.entries.lock().unwrap().len(), 30);

        // Tight payload limit below `db_logical_bytes` exercises the full trim
        // path and keeps only the newest rows that fit the budget.
        sqlite_store::save_incremental(&path, &[], &[], CACHE_LIMIT, 2_000, STORE_LIMIT).unwrap();
        let trimmed = Cache::default();
        trimmed.restore(&path);
        let trimmed_entries = trimmed.entries.lock().unwrap();
        assert!(
            trimmed_entries.len() < 10 && !trimmed_entries.is_empty(),
            "expected tight payload limit to trim older entries, got {}",
            trimmed_entries.len()
        );
        assert!(trimmed_entries.contains_key(Path::new("/trim/transcript-0030.jsonl")));
        assert!(!trimmed_entries.contains_key(Path::new("/trim/transcript-0001.jsonl")));
        drop(trimmed_entries);

        // Corrupt SQLite file (valid header magic, damaged body) is cleanly
        // detected and rebuilt by the single-connection `open_writable` path.
        let mut damaged = b"SQLite format 3\0".to_vec();
        damaged.extend(std::iter::repeat_n(0xFF_u8, 4096));
        std::fs::write(&path, damaged).unwrap();
        let fresh = make_row(99);
        sqlite_store::save_incremental(&path, &[fresh], &[], CACHE_LIMIT, STORE_LIMIT, STORE_LIMIT)
            .unwrap();
        let recovered = Cache::default();
        recovered.restore(&path);
        let recovered_entries = recovered.entries.lock().unwrap();
        assert_eq!(recovered_entries.len(), 1);
        assert!(recovered_entries.contains_key(Path::new("/trim/transcript-0099.jsonl")));
    }

    /// Another connection may be between creating the file and writing its
    /// tables, or hold a lock: its file is neither refused nor removed.
    #[test]
    fn sqlite_catalog_in_use_by_another_connection_is_never_replaced() {
        use std::os::unix::fs::MetadataExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("in-use");
        let save = |name: &str| {
            let row = (
                PathBuf::from(name),
                Entry {
                    version: FileVersion {
                        inode: 1,
                        len: 1,
                        modified: (1, 0),
                        changed: (1, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            );
            sqlite_store::save_waiting(
                &path,
                &[row],
                &[],
                CACHE_LIMIT,
                STORE_LIMIT,
                STORE_LIMIT,
                std::time::Duration::from_millis(20),
            )
        };
        let inode = || std::fs::metadata(&path).unwrap().ino();

        // Created, and nothing written to it yet.
        std::fs::write(&path, b"").unwrap();
        let created = inode();
        save("first").unwrap();
        assert_eq!(inode(), created);

        // Its first page is written, its tables and version are not.
        std::fs::remove_file(&path).unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL;")
            .unwrap();
        let count = || -> i64 {
            other
                .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
                .unwrap()
        };
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
        let created = inode();
        save("first").unwrap();
        assert_eq!(inode(), created);
        assert_eq!(count(), 1);

        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(save("second").is_err());
        assert_eq!(inode(), created);
        other.execute_batch("COMMIT").unwrap();
        save("second").unwrap();
        assert_eq!(inode(), created);
        assert_eq!(count(), 2);

        // A format this version doesn't know is still made again.
        other
            .pragma_update(None, "user_version", sqlite_store::SQLITE_FORMAT + 1)
            .unwrap();
        drop(other);
        save("third").unwrap();
        let replaced = rusqlite::Connection::open(&path).unwrap();
        let paths: Vec<u8> = replaced
            .query_row("SELECT path FROM entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(paths, b"third");
    }

    /// What a deleted conversation left in the catalog is not kept because one
    /// save failed.
    #[test]
    fn a_row_a_failed_save_could_not_delete_goes_with_the_next() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("failed-delete");
        let (kept, deleted) = (Path::new("/kept.jsonl"), Path::new("/deleted.jsonl"));
        let cache = Cache::default();
        for transcript in [kept, deleted] {
            cache.entries.lock().unwrap().insert(
                transcript.to_owned(),
                Entry {
                    version: FileVersion {
                        inode: 1,
                        len: 1,
                        modified: (1, 0),
                        changed: (1, 0),
                    },
                    scan: Arc::new(Scan::default()),
                },
            );
            cache.dirty.lock().unwrap().insert(transcript.to_owned());
        }
        cache.save(&path, None).unwrap();
        let rows = || {
            let restored = Cache::default();
            restored.restore(&path);
            let entries = restored.entries.lock().unwrap();
            let mut paths: Vec<_> = entries.keys().cloned().collect();
            paths.sort();
            paths
        };
        assert_eq!(rows(), [deleted, kept]);

        let aside = directory.path().join("aside");
        std::fs::rename(&path, &aside).unwrap();
        std::fs::create_dir(&path).unwrap();
        let live = HashSet::from([kept]);
        assert!(cache.save(&path, Some(&live)).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
        cache.save(&path, Some(&live)).unwrap();
        assert_eq!(rows(), [kept]);
    }
}
