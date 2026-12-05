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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Listings kept at once; opening another drops the least recently read.
const LISTINGS: usize = 4;
/// How long a listing is kept after it was last read.
const IDLE: Duration = Duration::from_secs(300);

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
/// between openings.
fn cache() -> Arc<Cache> {
    static CACHE: OnceLock<Arc<Cache>> = OnceLock::new();
    CACHE.get_or_init(Default::default).clone()
}

/// Answers `request`, a [`Request`] as JSON, with a [`Reply`] as JSON.
/// `admit` is called once before anything is read, with the account whose
/// agent would be asked, if any, and may refuse it.
pub fn execute(
    request: &str,
    admit: impl FnOnce(Option<&crate::account::Account>) -> Result<(), String>,
) -> Result<String, String> {
    let request: Request = serde_json::from_str(request)
        .map_err(|error| format!("The conversation request could not be read: {error}"))?;
    admit(match &request {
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
            open(seeds, &check, &resolve)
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
        Request::Agent { account, home } => agent(account, home)?,
    };
    serde_json::to_string(&reply).map_err(|error| error.to_string())
}

fn open(seeds: Vec<crate::chat::Launch>, check: &[PathBuf], resolve: &[PathBuf]) -> Reply {
    let cancel = Arc::new(AtomicBool::new(false));
    // A test keeps nothing beside the app's real caches.
    let store = (!cfg!(test)).then(crate::store_path).flatten();
    let (listing, missing) = Listing::open(seeds, cache(), store, check, &cancel);
    let total = listing.total();
    let resolved = resolve
        .iter()
        .filter_map(|path| {
            let resolved = path.canonicalize().ok()?;
            (resolved != *path).then(|| (path.clone(), resolved))
        })
        .collect();
    let id = uuid::Uuid::new_v4().to_string();
    let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
    expire(&mut kept);
    if kept.len() >= LISTINGS
        && let Some(oldest) = kept
            .iter()
            .enumerate()
            .min_by_key(|(_, kept)| kept.used)
            .map(|(index, _)| index)
    {
        drop_listing(kept.remove(oldest));
    }
    kept.push(Kept {
        id: id.clone(),
        used: Instant::now(),
        listing: Arc::new(Mutex::new(listing)),
        cancel,
    });
    Reply::Opened {
        listing: id,
        total,
        missing,
        resolved,
    }
}

fn read(id: &str, from: usize, limit: usize) -> Result<Reply, String> {
    let (listing, cancel) = {
        let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
        expire(&mut kept);
        let found = kept
            .iter_mut()
            .find(|kept| kept.id == id)
            .ok_or(wire::EXPIRED)?;
        found.used = Instant::now();
        (found.listing.clone(), found.cancel.clone())
    };
    let mut listing = listing.lock().unwrap_or_else(|poison| poison.into_inner());
    let page = listing.read(from, limit, Some(wire::PAGE_BYTES), &cancel);
    Ok(Reply::Read(page))
}

fn close(id: &str) {
    let mut kept = kept().lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(index) = kept.iter().position(|kept| kept.id == id) {
        drop_listing(kept.remove(index));
    }
}

fn expire(kept: &mut Vec<Kept>) {
    let (stale, fresh) = std::mem::take(kept)
        .into_iter()
        .partition::<Vec<_>, _>(|kept| kept.used.elapsed() > IDLE);
    *kept = fresh;
    stale.into_iter().for_each(drop_listing);
}

/// Stops a page being read from it, and keeps what it read for the next run
/// once nothing reads it.
fn drop_listing(kept: Kept) {
    kept.cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut listing) = kept.listing.try_lock() {
        listing.finish();
    }
}

fn agent(account: crate::account::Account, home: Option<PathBuf>) -> Result<Reply, String> {
    use crate::account::probe::{self, conversations};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let listed = runtime.block_on(async {
        let search_path = probe::search_path().await;
        conversations::list(&account, search_path.as_deref()).await
    });
    let listing = match &listed {
        Ok(Some(listed)) => listed
            .iter()
            .map(|it| (it.id.as_str(), it.directory.as_path()))
            .collect(),
        _ => Vec::new(),
    };
    let held = home.map_or_else(Vec::new, |root| {
        conversations::held(account.provider, &root, listing.iter().map(|(id, _)| *id))
            .into_iter()
            .collect()
    });
    let missing = crate::missing_directories(
        listing.iter().map(|(_, directory)| *directory),
        &mut Default::default(),
    );
    Ok(Reply::Agent {
        listed,
        held,
        missing,
    })
}

#[cfg(test)]
mod tests;
