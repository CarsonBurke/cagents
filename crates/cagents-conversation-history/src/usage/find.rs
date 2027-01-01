//! Finds the transcripts to count, and the order to count them in.
use crate::agent::Provider;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

/// Directory entries walked per root, which bounds one that holds no
/// provider's records, such as a home directory configured by mistake.
const ENTRY_LIMIT: usize = 1 << 20;
/// Deeper than any provider nests its helpers' transcripts.
const DEPTH: usize = 12;

/// Where one account's provider keeps its records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub provider: Provider,
    /// See [`crate::account::Account::cache_key`].
    pub account: Arc<str>,
    pub path: PathBuf,
}

/// A transcript, a conversation's own or one of its helpers'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub provider: Provider,
    pub account: Arc<str>,
    pub path: PathBuf,
    /// When its file was made, or last written where that isn't known.
    pub created_ms: i64,
    pub modified_ms: i64,
    pub len: u64,
}

impl Transcript {
    /// Since when it is known to have been there. A file last written before
    /// it was made is a copy or was restored, and what it holds is older.
    fn there_ms(&self) -> i64 {
        self.created_ms.min(self.modified_ms)
    }
}

/// The folders in which `root` keeps its transcripts, without links, so that
/// a transcript has one path however it is reached.
fn folders(root: &Root) -> impl Iterator<Item = PathBuf> {
    let names: &[&str] = match root.provider {
        Provider::Claude => &["projects"],
        Provider::Codex => &["sessions", "archived_sessions"],
        Provider::Omp => &["sessions"],
        Provider::Muse => &["sessions"],
        // Other ACP providers keep no transcript with figures in it.
        _ => &[],
    };
    names.iter().map(move |name| {
        let folder = root.path.join(name);
        folder.canonicalize().unwrap_or(folder)
    })
}

/// Every transcript under `roots`. It reads no transcript, only its size and
/// when it was last written.
pub fn transcripts(roots: &[Root], cancel: &AtomicBool) -> Vec<Transcript> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for root in roots {
        for folder in folders(root) {
            if seen.insert(folder.clone()) {
                let mut left = ENTRY_LIMIT;
                collect(root, &folder, DEPTH, &mut left, cancel, &mut found);
            }
        }
    }
    found
}

/// The transcripts of the `provider`'s conversation whose own is at `path`:
/// that one and those of the helpers kept beside it, on every account that
/// has it. One that moved to another account is in the same place there.
pub fn of_conversation(
    roots: &[Root],
    provider: Provider,
    path: &Path,
    cancel: &AtomicBool,
) -> Vec<Transcript> {
    let mut found = Vec::new();
    let Ok(path) = path.canonicalize() else {
        return found;
    };
    let folders: Vec<(&Root, PathBuf)> = roots
        .iter()
        .filter(|root| root.provider == provider)
        .flat_map(|root| folders(root).map(move |folder| (root, folder)))
        .collect();
    let Some(place) = folders
        .iter()
        .find_map(|(_, folder)| path.strip_prefix(folder).ok())
    else {
        return found;
    };
    let mut seen = HashSet::new();
    for (root, folder) in &folders {
        // One that accounts share is the first's, as in `transcripts`.
        if !seen.insert(folder) {
            continue;
        }
        let Some(path) = folder
            .join(place)
            .canonicalize()
            .ok()
            .filter(|path| path.starts_with(folder))
        else {
            continue;
        };
        if let Ok(metadata) = std::fs::metadata(&path) {
            found.push(transcript(root, path.clone(), &metadata));
        }
        // A link isn't followed, as in `transcripts`: it can lead to the
        // helpers of another account.
        let helpers = path.with_extension("");
        if helpers.symlink_metadata().is_ok_and(|kept| kept.is_dir()) {
            collect(
                root,
                &helpers,
                DEPTH,
                &mut { ENTRY_LIMIT },
                cancel,
                &mut found,
            );
        }
    }
    found
}

fn collect(
    root: &Root,
    folder: &Path,
    depth: usize,
    left: &mut usize,
    cancel: &AtomicBool,
    found: &mut Vec<Transcript>,
) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if *left == 0 || cancel.load(Ordering::Relaxed) {
            return;
        }
        *left -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                collect(root, &entry.path(), depth - 1, left, cancel, found);
            }
        } else if kind.is_file()
            && match root.provider {
                Provider::Muse => entry.file_name() == "session.jsonl",
                _ => Path::new(&entry.file_name())
                    .extension()
                    .is_some_and(|extension| extension == "jsonl"),
            }
            && let Ok(metadata) = entry.metadata()
        {
            found.push(transcript(root, entry.path(), &metadata));
        }
    }
}

fn transcript(root: &Root, path: PathBuf, metadata: &std::fs::Metadata) -> Transcript {
    let modified_ms = metadata.mtime() * 1_000 + metadata.mtime_nsec() / 1_000_000;
    let created_ms = metadata
        .created()
        .ok()
        .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
        .and_then(|created| i64::try_from(created.as_millis()).ok());
    Transcript {
        provider: root.provider,
        account: Arc::clone(&root.account),
        path,
        created_ms: created_ms.unwrap_or(modified_ms),
        modified_ms,
        len: metadata.len(),
    }
}

/// Puts `transcripts` in the order to read them: the latest first, so that
/// recent days are complete soonest, but the copies of one conversation in
/// the order they are known to have been there.
///
/// Continuing a conversation on another account copies its transcript there,
/// and a response counts for the transcript that is read first, which has to
/// be the one of the account that used it. A helper's copy keeps the time its
/// original was written, so that alone doesn't tell them apart.
pub fn order(mut transcripts: Vec<Transcript>) -> VecDeque<Transcript> {
    transcripts.sort_by_key(|transcript| std::cmp::Reverse(transcript.modified_ms));
    let mut copies: HashMap<(Provider, PathBuf), Vec<Transcript>> = HashMap::new();
    let mut names = Vec::with_capacity(transcripts.len());
    for transcript in transcripts {
        let key = match transcript.provider {
            Provider::Muse => muse_conversation(&transcript.path)
                .map(PathBuf::from)
                .unwrap_or_else(|| transcript.path.clone()),
            _ => PathBuf::from(transcript.path.file_name().unwrap_or_default()),
        };
        let group = (transcript.provider, key);
        copies.entry(group.clone()).or_default().push(transcript);
        names.push(group);
    }
    let mut ordered = VecDeque::with_capacity(names.len());
    for group in names {
        // The latest takes its earlier copies with it.
        if let Some(mut copies) = copies.remove(&group) {
            copies.sort_by_key(|copy| (copy.there_ms(), copy.created_ms, copy.modified_ms));
            ordered.extend(copies);
        }
    }
    ordered
}

/// The conversation a Muse `session.jsonl` belongs to, by its parent folder
/// name (`sessions/YYYY/MM/DD/<uuid>/session.jsonl`).
pub fn muse_conversation(path: &Path) -> Option<&str> {
    if path.file_name().and_then(|name| name.to_str()) != Some("session.jsonl") {
        return None;
    }
    let id = path.parent()?.file_name()?.to_str()?;
    (id.len() == 36 && uuid::Uuid::try_parse(id).is_ok()).then_some(id)
}

/// The conversation a Claude transcript belongs to, by its path: its own is
/// named for it, and a helper's is in a folder named for it.
pub fn claude_conversation(path: &Path) -> Option<&str> {
    let mut folders = path.components().rev();
    let own = path.file_stem()?.to_str();
    while let Some(folder) = folders.next() {
        if folder.as_os_str() == "subagents" {
            return folders.next()?.as_os_str().to_str();
        }
    }
    own
}
