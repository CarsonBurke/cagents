//! The device's side: its daemon reads its own histories for a device window.
//!
//! A window opens a listing, reads it page by page and closes it. The daemon
//! keeps a few listings, each for a while after it was last read, so a
//! window that went away without closing its own leaves nothing behind for
//! long. A listing it no longer has is answered with [`wire::EXPIRED`].
use crate::wire::{self, Reply, Request};
use crate::{Cache, Listing};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Listings kept at once; opening another drops the least recently read.
const LISTINGS: usize = 4;
/// How long a listing is kept after it was last read.
const IDLE: Duration = Duration::from_secs(300);
/// How long one request may go on starting checks of saved histories. The
/// client gives up after five seconds, and loses every answer with it.
const CHECKING: Duration = Duration::from_secs(3);

struct Kept {
    id: String,
    used: Instant,
    listing: Arc<Mutex<Listing>>,
    /// Set when the window closes the listing, which stops a page being read.
    cancel: Arc<AtomicBool>,
}

fn kept() -> &'static Mutex<Vec<Kept>> {
    static KEPT: OnceLock<Mutex<Vec<Kept>>> = OnceLock::new();
    KEPT.get_or_init(Default::default)
}

/// What every listing has read, shared, as a window's picker shares it
/// between openings. The listings hold it, so the daemon lets it go once it
/// keeps none, and the next listing reads it back from the store.
pub(crate) fn cache() -> Arc<Cache> {
    static CACHE: Mutex<Weak<Cache>> = Mutex::new(Weak::new());
    let mut cache = CACHE.lock().unwrap_or_else(|poison| poison.into_inner());
    cache.upgrade().unwrap_or_else(|| {
        let shared = Arc::<Cache>::default();
        *cache = Arc::downgrade(&shared);
        shared
    })
}

/// Where the daemon keeps what its listings read. It is apart from the
/// device's own windows' [`crate::store_path`]: neither then saves over
/// what the other read since, and it holds only what device windows asked for.
pub fn store_path() -> Option<PathBuf> {
    crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join("resume-catalog-device"))
}

/// Answers `request`, a [`Request`] as JSON, with a [`Reply`] as JSON.
/// `admit` is called once before anything is read, with the account whose
/// agent would be asked, if any, and may refuse it; what it returns is held
/// until the answer is ready. What a listing reads is kept in `store`,
/// normally [`store_path`], for the next.
pub fn execute<Admitted>(
    request: &str,
    store: Option<PathBuf>,
    admit: impl FnOnce(Option<&crate::account::Account>) -> Result<Admitted, String>,
) -> Result<String, String> {
    let request: Request = serde_json::from_str(request).map_err(|error| {
        tracing::warn!(%error, "a conversation history request could not be read");
        "This computer asked for conversations in a way the device doesn't understand. Update \
         cagents on both, then open Resume again."
            .to_owned()
    })?;
    let _admitted = admit(match &request {
        Request::Agent { account, .. } => Some(account),
        _ => None,
    })?;
    let reply = match request {
        Request::Open {
            seeds,
            mut check,
            mut resolve,
        } => {
            check.truncate(wire::MAX_PATHS);
            resolve.truncate(wire::MAX_PATHS);
            open(seeds, store, &check, &resolve)
        }
        Request::Read {
            listing,
            from,
            limit,
        } => read(&listing, from, limit)?,
        Request::Close { listing } => {
            close(&listing);
            Reply::Closed
        }
        Request::Agent {
            account,
            home,
            list,
            mut known,
        } => {
            known.truncate(wire::MAX_PATHS);
            agent(account, home, list, known)?
        }
        Request::OpeningName { launch } => Reply::OpeningName(crate::opening_name(&launch)),
        Request::Delivered {
            session,
            anchors,
            prompt,
        } => Reply::Delivered(crate::update::held_prompt_history::delivered(
            &session, &anchors, &prompt,
        )),
        Request::Advanced { mut checks } => {
            checks.truncate(wire::MAX_CHECKS);
            Reply::Advanced(advanced(&checks, CHECKING))
        }
        Request::DraftPermission { launch, remembered } => {
            use crate::chat::draft_permission::{chosen_or_stricter, draft};
            match remembered {
                Some(mode) => {
                    let mode = chosen_or_stricter(&launch.recipe, launch.provider, &mode);
                    Reply::DraftPermissionResolved(wire::DraftPermissionResolution {
                        apply_remembered: mode.is_some(),
                        mode,
                    })
                }
                None => Reply::DraftPermission(draft(&launch.recipe, launch.provider)),
            }
        }
        Request::DraftModel { launch } => Reply::DraftModel(crate::chat::draft_model::configured(
            &launch.recipe,
            launch.provider,
        )),
        Request::TranscriptMissing { path } => {
            Reply::TranscriptMissing(crate::transcript_missing(&path))
        }
        Request::Messages { query } => {
            Reply::Messages(crate::messages::installation(&query, store.as_deref())?)
        }
        Request::Search(search) => Reply::Search(crate::search::installation(search, store)?),
    };
    serde_json::to_string(&reply).map_err(|error| {
        tracing::warn!(%error, "a conversation history reply could not be written");
        "The device couldn't send its conversations. Open Resume again.".to_owned()
    })
}

fn open(
    seeds: Vec<crate::chat::Launch>,
    store: Option<PathBuf>,
    check: &[PathBuf],
    resolve: &[PathBuf],
) -> Reply {
    let cancel = Arc::new(AtomicBool::new(false));
    let (listing, mut missing) = Listing::open(seeds, cache(), store, check, &cancel);
    // Windows share the cache, each reading its own accounts' histories.
    let listing = listing.shared();
    let total = listing.total();
    missing.retain(|path| path.to_str().is_some());
    let resolved = resolve
        .iter()
        .filter_map(|path| {
            let resolved = path.canonicalize().ok()?;
            // A reply carries only paths it can spell.
            resolved.to_str()?;
            (resolved != *path).then(|| (path.clone(), resolved))
        })
        .collect();
    let id = uuid::Uuid::new_v4().to_string();
    let dropped = {
        let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
        let mut dropped = expire(&mut kept);
        if kept.len() >= LISTINGS
            && let Some(oldest) = kept
                .iter()
                .enumerate()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(index, _)| index)
        {
            dropped.push(kept.remove(oldest));
        }
        kept.push(Kept {
            id: id.clone(),
            used: Instant::now(),
            listing: Arc::new(Mutex::new(listing)),
            cancel,
        });
        dropped
    };
    dropped.into_iter().for_each(drop_listing);
    Reply::Opened {
        listing: id,
        total,
        missing,
        resolved,
    }
}

fn read(id: &str, from: usize, limit: usize) -> Result<Reply, String> {
    let (found, dropped) = {
        let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
        let dropped = expire(&mut kept);
        let found = kept.iter_mut().find(|kept| kept.id == id).map(|found| {
            found.used = Instant::now();
            (found.listing.clone(), found.cancel.clone())
        });
        (found, dropped)
    };
    dropped.into_iter().for_each(drop_listing);
    let (listing, cancel) = found.ok_or(wire::EXPIRED)?;
    let mut listing = listing.lock().unwrap_or_else(|poison| poison.into_inner());
    let page = listing.read(from, limit, Some(wire::PAGE_BYTES), &cancel);
    Ok(Reply::Read(page))
}

fn close(id: &str) {
    let closed = {
        let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
        kept.iter()
            .position(|kept| kept.id == id)
            .map(|index| kept.remove(index))
    };
    closed.into_iter().for_each(drop_listing);
}

/// Takes out the listings idle too long, for [`drop_listing`] once the
/// registry is free again: finishing one writes to disk.
#[must_use]
fn expire(kept: &mut Vec<Kept>) -> Vec<Kept> {
    let (stale, fresh) = std::mem::take(kept)
        .into_iter()
        .partition::<Vec<_>, _>(|kept| kept.used.elapsed() > IDLE);
    *kept = fresh;
    stale
}

/// Stops a page being read from it, then keeps what it read for the next
/// run. Called without the registry held: the page it stops ends soon, but
/// saving reads and writes the store.
fn drop_listing(kept: Kept) {
    kept.cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    kept.listing
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .finish();
}

fn agent(
    account: crate::account::Account,
    home: Option<PathBuf>,
    list: bool,
    known: Vec<(String, PathBuf)>,
) -> Result<Reply, String> {
    use crate::account::probe::{self, conversations};
    let mut listed = if list {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                tracing::warn!(%error, "no runtime to ask an agent for its conversations");
                "The device couldn't ask its agent for its conversations. Open Resume again."
                    .to_owned()
            })?;
        Some(runtime.block_on(async {
            let search_path = probe::search_path().await;
            conversations::list(&account, search_path.as_deref()).await
        }))
    } else {
        None
    };
    // What it listed now, or else what it listed before, which still
    // needs saying which are held and gone now.
    // A reply carries only paths it can spell.
    if let Some(Ok(Some(listed))) = &mut listed {
        listed.retain(|it| it.directory.to_str().is_some());
    }
    let listing = match &listed {
        Some(Ok(Some(listed))) => listed
            .iter()
            .map(|it| (it.id.as_str(), it.directory.as_path()))
            .collect(),
        Some(Ok(None)) => Vec::new(),
        None | Some(Err(_)) => known
            .iter()
            .map(|(id, directory)| (id.as_str(), directory.as_path()))
            .collect::<Vec<_>>(),
    };
    let held = home.map_or_else(Vec::new, |root| {
        conversations::held(account.provider, &root, listing.iter().map(|(id, _)| *id))
            .into_iter()
            .collect()
    });
    let missing = crate::missing_directories(
        listing
            .iter()
            .map(|(_, directory)| *directory)
            .filter(|directory| directory.to_str().is_some()),
        &mut Default::default(),
    );
    Ok(Reply::Agent {
        listed,
        held,
        missing,
    })
}

/// Whether each conversation moved on past its turn, in order. The shortest
/// histories are read first, so a very long one costs only its own answer;
/// one not reached in `time` stays on offer.
fn advanced(
    checks: &[(crate::chat::Launch, crate::update::in_flight::ResumePoint)],
    time: Duration,
) -> Vec<bool> {
    let started = Instant::now();
    let mut shortest_first: Vec<_> = (0..checks.len()).collect();
    shortest_first.sort_by_cached_key(|&index| {
        crate::agent::native_history_path(&checks[index].0)
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |file| file.len())
    });
    let mut answers = vec![false; checks.len()];
    for index in shortest_first {
        if started.elapsed() >= time {
            break;
        }
        let (launch, point) = &checks[index];
        answers[index] = point.advanced_on_disk(launch);
    }
    answers
}

#[cfg(test)]
mod tests;
