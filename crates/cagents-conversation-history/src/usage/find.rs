//! Finds the transcripts to count, and the order to count them in.
use crate::agent::Provider;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
    pub modified_ms: i64,
    pub len: u64,
}

/// Every transcript under `roots`. It reads no transcript, only its size and
/// when it was last written.
pub fn transcripts(roots: &[Root], cancel: &AtomicBool) -> Vec<Transcript> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for root in roots {
        let folders: &[&str] = match root.provider {
            Provider::Claude => &["projects"],
            Provider::Codex => &["sessions", "archived_sessions"],
            Provider::Omp => &["sessions"],
            // They keep no transcript with figures in it.
            Provider::Antigravity | Provider::Muse => &[],
        };
        for folder in folders {
            let folder = root.path.join(folder);
            let folder = folder.canonicalize().unwrap_or(folder);
            if seen.insert(folder.clone()) {
                let mut left = ENTRY_LIMIT;
                collect(root, &folder, DEPTH, &mut left, cancel, &mut found);
            }
        }
    }
    found
}

/// The transcripts of the conversation whose own is at `path`: that one and
/// those of the helpers kept beside it.
pub fn of_conversation(root: &Root, path: &Path, cancel: &AtomicBool) -> Vec<Transcript> {
    let mut found = Vec::new();
    if let Ok(metadata) = std::fs::metadata(path) {
        found.push(transcript(root, path.to_owned(), &metadata));
    }
    collect(
        root,
        &path.with_extension(""),
        DEPTH,
        &mut { ENTRY_LIMIT },
        cancel,
        &mut found,
    );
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
            && Path::new(&entry.file_name())
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            && let Ok(metadata) = entry.metadata()
        {
            found.push(transcript(root, entry.path(), &metadata));
        }
    }
}

fn transcript(root: &Root, path: PathBuf, metadata: &std::fs::Metadata) -> Transcript {
    Transcript {
        provider: root.provider,
        account: Arc::clone(&root.account),
        path,
        modified_ms: metadata.mtime() * 1_000 + metadata.mtime_nsec() / 1_000_000,
        len: metadata.len(),
    }
}

/// Puts `transcripts` in the order to read them: the latest first, so that
/// recent days are complete soonest, but the copies of one conversation in
/// the order they were written.
///
/// Continuing a conversation on another account copies its transcript there,
/// and a response counts for the transcript that is read first, which has to
/// be the one of the account that used it.
pub fn order(mut transcripts: Vec<Transcript>) -> VecDeque<Transcript> {
    transcripts.sort_by_key(|transcript| std::cmp::Reverse(transcript.modified_ms));
    let mut copies: HashMap<PathBuf, Vec<Transcript>> = HashMap::new();
    let mut names = Vec::with_capacity(transcripts.len());
    for transcript in transcripts {
        let name = PathBuf::from(transcript.path.file_name().unwrap_or_default());
        copies.entry(name.clone()).or_default().push(transcript);
        names.push(name);
    }
    let mut ordered = VecDeque::with_capacity(names.len());
    for name in names {
        // The latest takes its earlier copies with it.
        if let Some(copies) = copies.remove(&name) {
            ordered.extend(copies.into_iter().rev());
        }
    }
    ordered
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
