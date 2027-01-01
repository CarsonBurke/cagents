//! The conversations kept in providers' histories, as the Resume conversation
//! picker lists them.
//!
//! A window reads this computer's histories itself. A device window asks the
//! device's daemon, which reads its own with the same code and answers in
//! bounded pages ([`wire`]), so both list the same rows.
#![cfg(any(feature = "host", feature = "ui"))]

// The modules name the shared library's modules from this crate's root, as
// they did when they were the application's.
use cagents::*;

pub mod catalog;
#[cfg(feature = "host")]
pub mod device;
#[cfg(feature = "host")]
mod messages;
#[cfg(feature = "ui")]
pub mod remote;
pub mod scan;
pub mod search;
#[cfg(feature = "host")]
pub mod usage;
pub mod wire;

pub use catalog::{Cache, Found};
pub use scan::{HEAD_BYTES, Summary, first_prompt};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Transcripts read for one page at most, and for the first, which lists the
/// newest conversations at once.
pub const PAGE: usize = 512;
pub const FIRST_PAGE: usize = 64;

/// Where a run keeps what it read for the next, beside the app's other caches.
pub fn store_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join("resume-catalog"))
}

/// The title the conversation `launch` resumes takes from its requests: the
/// first in its transcript's head that names a task, else the first with
/// words. `None` for a provider whose history this cannot locate by
/// conversation, a missing, unreadable or linked transcript, or one with no
/// request within [`HEAD_BYTES`].
/// A device's daemon answers it for a device window
/// ([`wire::Request::OpeningName`]).
pub fn opening_name(launch: &chat::Launch) -> Option<String> {
    if launch.provider == crate::agent::Provider::Muse {
        return crate::agent::muse::request_title(launch);
    }
    let path = crate::agent::native_history_path(launch)?;
    let mut title = None;
    scan::first_prompt_with_images(
        launch.provider,
        &path,
        HEAD_BYTES,
        &AtomicBool::new(false),
        |prompt, has_image| {
            crate::workspace_model::title_from_next_request(&mut title, prompt, has_image);
            title
                .as_deref()
                .is_some_and(crate::workspace_model::names_task)
                .then_some(())
        },
    );
    title
}

/// How much of a transcript's head [`fallback_titles`] reads when a catalog
/// has no cached entry for it.
#[cfg(feature = "host")]
const FALLBACK_TITLE_HEAD_BYTES: u64 = 256 << 10;

/// Resolves fallback titles for specific transcripts by first checking any
/// existing SQLite resume catalogs (O(1) by path) and then reading only the
/// opening [`FALLBACK_TITLE_HEAD_BYTES`] of any remaining transcript.
#[cfg(feature = "host")]
pub fn fallback_titles<'a>(
    catalog_stores: &[PathBuf],
    targets: impl IntoIterator<Item = (crate::agent::Provider, &'a Path)>,
) -> HashMap<PathBuf, String> {
    let targets: Vec<(crate::agent::Provider, &'a Path)> = targets.into_iter().collect();
    let mut found = HashMap::new();
    if targets.is_empty() {
        return found;
    }
    for store in catalog_stores {
        let missing: Vec<&Path> = targets
            .iter()
            .map(|(_, path)| *path)
            .filter(|path| !found.contains_key(*path))
            .collect();
        if missing.is_empty() {
            break;
        }
        found.extend(catalog::lookup_titles(store, &missing));
    }
    let cancel = AtomicBool::new(false);
    for (provider, path) in targets {
        if found.contains_key(path) {
            continue;
        }
        if let Some(title) =
            transcript_opening_title(provider, path, FALLBACK_TITLE_HEAD_BYTES, &cancel)
        {
            found.insert(path.to_path_buf(), title);
        }
    }
    found
}

#[cfg(feature = "host")]
fn transcript_opening_title(
    provider: crate::agent::Provider,
    path: &Path,
    limit: u64,
    cancel: &AtomicBool,
) -> Option<String> {
    let mut title = None;
    scan::first_prompt_with_images(provider, path, limit, cancel, |prompt, has_image| {
        crate::workspace_model::title_from_next_request(&mut title, prompt, has_image);
        title
            .as_deref()
            .is_some_and(crate::workspace_model::names_task)
            .then_some(())
    });
    title
}

/// Which of `directories` no longer exist, each looked at once.
pub fn missing_directories<'a>(
    directories: impl IntoIterator<Item = &'a Path>,
    checked: &mut HashSet<PathBuf>,
) -> Vec<PathBuf> {
    directories
        .into_iter()
        .filter(|directory| checked.insert(directory.to_path_buf()))
        .filter(|directory| {
            matches!(std::fs::metadata(directory), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        })
        .map(Path::to_path_buf)
        .collect()
}

/// Each of `directories` that resolves elsewhere, as through a symbolic link,
/// with the path a provider that ran there would have recorded.
pub fn resolved_directories(directories: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut asked = HashSet::new();
    directories
        .iter()
        .filter(|directory| asked.insert(directory.as_path()))
        .filter_map(|directory| {
            let resolved = directory.canonicalize().ok()?;
            (resolved != *directory).then(|| (directory.clone(), resolved))
        })
        .collect()
}

/// Verify the absence of a discovered transcript without following its leaf.
/// An unreadable file or a dangling link still needs the normal open path.
pub fn transcript_missing(path: &Path) -> bool {
    path.is_absolute()
        && path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        && matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// What one page of a listing read: the conversations among its
/// transcripts, newest first, how far into the listing it read, and the
/// directories those conversations ran in that no longer exist.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Page {
    pub conversations: Vec<Found>,
    pub read: usize,
    pub missing: Vec<PathBuf>,
}

/// One reading of every transcript the seeds' providers keep on this
/// computer, newest first, page by page. What it reads is kept in `cache`,
/// and saved to `store` once every transcript has been read.
pub struct Listing {
    seeds: Vec<chat::Launch>,
    candidates: Vec<catalog::Candidate>,
    names: Vec<Arc<HashMap<String, String>>>,
    cache: Arc<Cache>,
    store: Option<PathBuf>,
    checked: HashSet<PathBuf>,
    saved: bool,
    /// Whether a full reading drops from the cache what it didn't find.
    prune: bool,
}

impl Listing {
    /// Finds every transcript, without reading any, and which of `check`
    /// no longer exist.
    pub fn open(
        seeds: Vec<chat::Launch>,
        cache: Arc<Cache>,
        store: Option<PathBuf>,
        check: &[PathBuf],
        cancel: &AtomicBool,
    ) -> (Self, Vec<PathBuf>) {
        if let Some(store) = &store {
            cache.restore(store);
        }
        let mut checked = HashSet::new();
        let missing = missing_directories(check.iter().map(PathBuf::as_path), &mut checked);
        let candidates = catalog::candidates(&seeds, cancel);
        let names = catalog::names(&seeds);
        let listing = Self {
            seeds,
            candidates,
            names,
            cache,
            store,
            checked,
            saved: false,
            prune: true,
        };
        (listing, missing)
    }

    /// Keeps in the cache what it didn't find, unless it was deleted, for a
    /// cache other listings, of other accounts' histories, share.
    pub fn shared(mut self) -> Self {
        self.prune = false;
        if self.candidates.is_empty() {
            // Nothing will be read, and the last ones may have been deleted.
            self.save();
        }
        self
    }

    /// How many transcripts it holds.
    pub fn total(&self) -> usize {
        self.candidates.len()
    }

    /// Reads up to `limit` transcripts from `from`, and fewer when the
    /// conversations found would take more than `budget` bytes to send.
    pub fn read(
        &mut self,
        from: usize,
        limit: usize,
        budget: Option<usize>,
        cancel: &AtomicBool,
    ) -> Page {
        let from = from.min(self.candidates.len());
        let end = self.candidates.len().min(from + limit.min(PAGE));
        // Transcripts are many small reads, which a cold disk answers faster
        // side by side.
        let workers = std::thread::available_parallelism()
            .map_or(4, std::num::NonZero::get)
            .min(8);
        let found = catalog::find_all(
            &self.cache,
            &self.seeds,
            &self.candidates[from..end],
            workers,
            cancel,
        );
        let mut read = end;
        let mut spent = 0;
        let mut conversations = Vec::with_capacity(found.len());
        for (index, mut found) in found {
            if let Some(name) = self
                .names
                .get(found.seed)
                .and_then(|names| names.get(found.id()))
            {
                found.title = name.clone();
                found.titled = true;
                found.named = true;
            }
            if let Some(budget) = budget {
                // One that can't be sent, such as one in a directory whose
                // name isn't UTF-8, is left out rather than failing the page.
                let Ok(bytes) = serde_json::to_vec(&found) else {
                    continue;
                };
                spent += bytes.len();
                // Always one, so a listing moves on whatever the budget.
                if spent > budget && !conversations.is_empty() {
                    read = from + index;
                    break;
                }
            }
            conversations.push(found);
        }
        if cancel.load(Ordering::Relaxed) {
            read = from;
            conversations.clear();
        }
        let missing = missing_directories(
            conversations.iter().map(Found::directory),
            &mut self.checked,
        );
        if read == self.candidates.len() {
            self.save();
        }
        Page {
            conversations,
            read,
            missing,
        }
    }

    /// Saves what was read for the next run, once, without the transcripts
    /// that are gone: those this listing didn't find or, where others share
    /// the cache, those of them that were deleted.
    fn save(&mut self) {
        let Some(store) = self.store.as_deref().filter(|_| !self.saved) else {
            return;
        };
        self.saved = true;
        let found: HashSet<&Path> = self
            .candidates
            .iter()
            .map(|candidate| candidate.path.as_path())
            .collect();
        let others = if self.prune {
            Vec::new()
        } else {
            self.cache.existing_beside(&found)
        };
        let live = found
            .iter()
            .copied()
            .chain(others.iter().map(PathBuf::as_path))
            .collect();
        if let Err(error) = self.cache.save(store, Some(&live)) {
            tracing::warn!(%error, path = %store.display(), "Could not save the conversation catalog");
        }
    }

    /// Saves what a listing that stopped early read, for the next run.
    pub fn finish(&mut self) {
        if let Some(store) = self.store.as_deref().filter(|_| !self.saved)
            && let Err(error) = self.cache.save(store, None)
        {
            tracing::warn!(%error, path = %store.display(), "Could not save the conversation catalog");
        }
        self.saved = true;
    }
}

/// Lets everything else on the computer go before this thread, on the
/// processor and the disk.
#[cfg(feature = "host")]
pub fn give_way() {
    #[cfg(target_os = "linux")]
    // SAFETY: both calls take only numbers, and 0 names the calling thread.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        // IOPRIO_WHO_PROCESS, and the idle class.
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: it takes only numbers and applies to the calling thread. The
    // background class also gives way on the disk.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0);
    }
}

cagents::test_binary_setup!();
