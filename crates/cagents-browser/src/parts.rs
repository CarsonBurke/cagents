//! What the person's page loads besides itself, by address, so that a server
//! that asks for a password on opening a page is told from one that asks for
//! an image. CEF names only the address that asks, and not what loads it.
//!
//! Nothing says when a load ends, short of handling it, which has CEF send
//! cookies where a page asked for none. So a page can't have loaded something
//! at the very address it leaves for: that is taken for the part.

use std::{
    collections::{HashSet, hash_map::RandomState},
    hash::BuildHasher,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The most addresses remembered. A page that loads more is taken to have
/// loaded any.
const MAX_ADDRESSES: usize = 16 * 1024;

/// Shared by the threads that hear of loads and of the page's arrival.
#[derive(Clone, Default)]
pub struct Parts(Arc<Mutex<Loads>>);

#[derive(Default)]
struct Loads {
    hashes: RandomState,
    /// Loaded before the latest navigation set out, by a page that is gone
    /// once that arrives.
    before: Addresses,
    /// Loaded since: by the page it leaves, or by the one it opened.
    since: Addresses,
}

#[derive(Default)]
struct Addresses {
    hashed: HashSet<u64>,
    any: bool,
}

impl Addresses {
    fn insert(&mut self, hash: u64) {
        if self.hashed.len() < MAX_ADDRESSES {
            self.hashed.insert(hash);
        } else {
            self.any = true;
        }
    }

    fn contains(&self, hash: u64) -> bool {
        self.any || self.hashed.contains(&hash)
    }
}

/// `url` as a server is asked for it.
pub fn without_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(url, _)| url)
}

impl Parts {
    fn loads(&self) -> MutexGuard<'_, Loads> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The page loads a part from `url`, or is redirected there for one.
    pub fn load(&self, url: &str) {
        // Only a server asks who the person is.
        if url.starts_with("http") {
            let mut loads = self.loads();
            let hash = loads.hashes.hash_one(without_fragment(url));
            loads.since.insert(hash);
        }
    }

    /// The person or the page sets out for another page, which may never open.
    pub fn leave(&self) {
        let mut loads = self.loads();
        let since = std::mem::take(&mut loads.since);
        loads.before.any |= since.any;
        for hash in since.hashed {
            loads.before.insert(hash);
        }
    }

    /// The page set out for has opened, and may have loaded parts already.
    pub fn arrive(&self) {
        self.loads().before = Addresses::default();
    }

    /// Whether a part may be what `url` is asked for.
    pub fn at(&self, url: &str) -> bool {
        let loads = self.loads();
        let hash = loads.hashes.hash_one(without_fragment(url));
        loads.before.contains(hash) || loads.since.contains(hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_counts_until_a_page_after_its_own_opens() {
        let parts = Parts::default();
        parts.leave();
        parts.load("https://example.test/image#a");
        assert!(parts.at("https://example.test/image"));
        assert!(!parts.at("https://example.test/"));
        // Its page has opened, sets out for another, which fails, and again.
        parts.arrive();
        parts.leave();
        parts.load("https://example.test/late");
        parts.leave();
        for url in ["https://example.test/image", "https://example.test/late#b"] {
            assert!(parts.at(url), "{url}");
        }
        // The next opens, whose own parts may have been heard of first.
        parts.load("https://example.test/next");
        parts.arrive();
        assert!(!parts.at("https://example.test/image"));
        assert!(!parts.at("https://example.test/late"));
        assert!(parts.at("https://example.test/next"));
    }

    #[test]
    fn a_page_that_loads_too_much_to_remember_may_have_loaded_anything() {
        let parts = Parts::default();
        for part in 0..=MAX_ADDRESSES {
            parts.load(&format!("https://example.test/{part}"));
        }
        assert!(parts.at("https://example.test/"));
        parts.leave();
        assert!(parts.at("https://example.test/"));
        parts.arrive();
        assert!(!parts.at("https://example.test/"));
    }
}
