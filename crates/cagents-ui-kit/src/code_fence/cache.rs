//! Weighted retention of prepared fence palettes. One owner is one
//! publication of a document or discussion.

use std::{
    collections::HashMap,
    mem::size_of,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use super::Fence;

const DOCUMENT_BYTES: usize = 16 << 20;
const TOTAL_BYTES: usize = 48 << 20;

static CACHE: LazyLock<Mutex<Cache>> =
    LazyLock::new(|| Mutex::new(Cache::new(DOCUMENT_BYTES, TOTAL_BYTES)));
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Id(u64);

/// Retires the cached publication when its parsed Markdown goes away.
#[derive(Debug)]
pub(super) struct Owner(Id);

impl Owner {
    pub(super) fn replace(previous: Option<&Self>, retain: impl Fn(&blake3::Hash) -> bool) -> Self {
        let (id, discarded) = CACHE
            .lock()
            .expect("fence cache")
            .replace(previous.map(Self::id), retain);
        if !discarded.is_empty() {
            GENERATION.fetch_add(1, Ordering::Release);
        }
        drop(discarded);
        Self(id)
    }

    pub(super) fn id(&self) -> Id {
        self.0
    }

    pub(super) fn get(&self, key: &blake3::Hash) -> Option<Arc<Fence>> {
        CACHE.lock().expect("fence cache").get(self.0, key)
    }

    pub(super) fn was_evicted(&self) -> bool {
        CACHE
            .lock()
            .expect("fence cache")
            .documents
            .get(&self.0)
            .is_some_and(|document| document.evicted)
    }

    pub(super) fn retain_compact(&self, bytes: usize) -> Option<Self> {
        let mut cache = CACHE.lock().expect("fence cache");
        if !(1..=bytes).contains(&cache.documents.get(&self.0)?.bytes) {
            return None;
        }
        // A new generation keeps the finished entries and rejects any
        // result the old worker was about to publish.
        let (id, discarded) = cache.replace(Some(self.0), |_| true);
        if !discarded.is_empty() {
            GENERATION.fetch_add(1, Ordering::Release);
        }
        Some(Self(id))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let removed = CACHE.lock().expect("fence cache").remove(self.0);
        if removed
            .as_ref()
            .is_some_and(|document| !document.fences.is_empty())
        {
            GENERATION.fetch_add(1, Ordering::Release);
        }
        drop(removed);
    }
}

impl Id {
    /// Publish only while this generation is current and its budget can
    /// hold the fence.
    pub(super) fn insert(self, key: blake3::Hash, fence: Fence) -> bool {
        let fence = Arc::new(fence);
        let bytes = entry_bytes(&fence);
        let evicted = CACHE
            .lock()
            .expect("fence cache")
            .insert(self, key, &fence, bytes);
        let published = evicted.is_some();
        if published {
            GENERATION.fetch_add(1, Ordering::Release);
        }
        // The evicted spans are freed after releasing the cache lock.
        drop(evicted);
        published
    }
}

fn entry_bytes(fence: &Fence) -> usize {
    fence.retained_bytes() + size_of::<blake3::Hash>() + size_of::<Entry>()
}

struct Entry {
    fence: Arc<Fence>,
    bytes: usize,
}

type Highlights = HashMap<blake3::Hash, Entry>;

#[derive(Default)]
struct Document {
    fences: Highlights,
    bytes: usize,
    used: u64,
    evicted: bool,
}

struct Cache {
    documents: HashMap<Id, Document>,
    bytes: usize,
    clock: u64,
    document_limit: usize,
    total_limit: usize,
}

impl Cache {
    fn new(document_limit: usize, total_limit: usize) -> Self {
        assert!(document_limit <= total_limit);
        Self {
            documents: HashMap::new(),
            bytes: 0,
            clock: 0,
            document_limit,
            total_limit,
        }
    }

    fn replace(
        &mut self,
        previous: Option<Id>,
        retain: impl Fn(&blake3::Hash) -> bool,
    ) -> (Id, Vec<Entry>) {
        let mut document = previous
            .and_then(|id| self.documents.remove(&id))
            .unwrap_or_default();
        let mut discarded = Vec::new();
        for (_, entry) in document.fences.extract_if(|key, _| !retain(key)) {
            self.bytes -= entry.bytes;
            document.bytes -= entry.bytes;
            discarded.push(entry);
        }
        self.clock += 1;
        let id = Id(self.clock);
        document.used = self.clock;
        document.evicted = false;
        self.documents.insert(id, document);
        (id, discarded)
    }

    fn remove(&mut self, id: Id) -> Option<Document> {
        let document = self.documents.remove(&id)?;
        self.bytes -= document.bytes;
        Some(document)
    }

    fn get(&mut self, id: Id, key: &blake3::Hash) -> Option<Arc<Fence>> {
        let document = self.documents.get_mut(&id)?;
        let fence = document.fences.get(key)?.fence.clone();
        self.clock += 1;
        document.used = self.clock;
        Some(fence)
    }

    fn insert(
        &mut self,
        id: Id,
        key: blake3::Hash,
        fence: &Arc<Fence>,
        bytes: usize,
    ) -> Option<Vec<Highlights>> {
        let document = self.documents.get_mut(&id)?;
        if document.evicted {
            return None;
        }
        if document.fences.contains_key(&key) {
            self.clock += 1;
            document.used = self.clock;
            return Some(Vec::new());
        }
        if bytes > self.document_limit - document.bytes {
            return None;
        }

        let mut evicted = Vec::new();
        while self.bytes + bytes > self.total_limit {
            let (_, oldest) = self
                .documents
                .iter_mut()
                .filter(|(candidate, document)| **candidate != id && document.bytes != 0)
                .min_by_key(|(_, document)| document.used)
                .expect("the receiving document fits on its own");
            oldest.evicted = true;
            self.bytes -= std::mem::take(&mut oldest.bytes);
            evicted.push(std::mem::take(&mut oldest.fences));
        }

        let document = self.documents.get_mut(&id).expect("current document");
        document.fences.insert(
            key,
            Entry {
                fence: fence.clone(),
                bytes,
            },
        );
        document.bytes += bytes;
        self.bytes += bytes;
        self.clock += 1;
        document.used = self.clock;
        Some(evicted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::widget::text::Span;

    fn fence(text: &str) -> Fence {
        Fence([false, true].map(|_| vec![Span::new(text.to_owned())].into_boxed_slice()))
    }

    #[test]
    fn a_document_can_use_only_its_share_of_the_retained_palette_budget() {
        let short_text = "let n = 1;";
        let long_text = r#"let longer_name = "some text";"#;
        let short = Arc::new(fence(short_text));
        let long = Arc::new(fence(long_text));
        let short_bytes = entry_bytes(&short);
        let long_bytes = entry_bytes(&long);
        assert_eq!(
            long_bytes - short_bytes,
            2 * (long_text.len() - short_text.len()),
            "each palette owns its text"
        );
        let limit = short_bytes + long_bytes;
        let mut cache = Cache::new(limit, 3 * limit);
        let (id, _) = cache.replace(None, |_| false);
        let short_key = blake3::hash(b"short");
        let long_key = blake3::hash(b"long");
        assert!(cache.insert(id, short_key, &short, short_bytes).is_some());
        assert!(cache.insert(id, short_key, &short, short_bytes).is_some());
        assert!(cache.insert(id, long_key, &long, long_bytes).is_some());
        assert_eq!(cache.bytes, limit);
        assert!(
            cache
                .insert(id, blake3::hash(b"extra"), &short, short_bytes)
                .is_none()
        );
        drop(cache.remove(id));
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn the_global_budget_cools_the_least_recently_used_document() {
        let sample = Arc::new(fence("let n = 1;"));
        let bytes = entry_bytes(&sample);
        let mut cache = Cache::new(2 * bytes, 3 * bytes);
        let (first, _) = cache.replace(None, |_| false);
        let (second, _) = cache.replace(None, |_| false);
        let (third, _) = cache.replace(None, |_| false);
        let one = blake3::hash(b"one");
        let two = blake3::hash(b"two");
        assert!(cache.insert(first, one, &sample, bytes).is_some());
        assert!(cache.insert(first, two, &sample, bytes).is_some());
        assert!(cache.insert(second, one, &sample, bytes).is_some());
        assert!(cache.get(first, &one).is_some());
        let evicted = cache.insert(third, one, &sample, bytes).unwrap();
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].len(), 1);
        assert!(cache.get(second, &one).is_none());
        assert!(cache.get(first, &two).is_some());
        assert!(cache.get(third, &one).is_some());
        assert_eq!(cache.bytes, 3 * bytes);

        assert!(cache.documents[&second].evicted);
        assert!(cache.insert(second, two, &sample, bytes).is_none());
        let (reopened, _) = cache.replace(Some(second), |_| true);
        assert!(!cache.documents[&reopened].evicted);
        assert!(cache.insert(reopened, two, &sample, bytes).is_some());
        assert!(cache.get(reopened, &two).is_some());
    }

    #[test]
    fn replacing_or_dropping_an_owner_retires_its_worker_publication() {
        let keep = blake3::hash(b"kept");
        let removed = blake3::hash(b"removed");
        let previous = Owner::replace(None, |_| false);
        assert!(
            previous
                .id()
                .insert(keep, fence("const KEPT: bool = true;"))
        );
        assert!(previous.id().insert(removed, fence("let gone = true;")));
        let original = previous.get(&keep).unwrap();
        let next = Owner::replace(Some(&previous), |key| *key == keep);
        assert!(Arc::ptr_eq(&next.get(&keep).unwrap(), &original));
        assert!(next.get(&removed).is_none());
        assert!(previous.get(&keep).is_none());
        assert!(!previous.id().insert(removed, fence("stale")));
        let next_id = next.id();
        drop(next);
        assert!(!next_id.insert(keep, fence("closed")));
    }

    #[test]
    fn a_closed_preview_keeps_only_compact_completed_colours() {
        let owner = Owner::replace(None, |_| false);
        let sample = fence("const SAMPLE: bool = true;");
        let bytes = entry_bytes(&sample);
        let key = blake3::hash(b"small");
        assert!(owner.id().insert(key, sample));
        assert!(owner.retain_compact(bytes - 1).is_none());
        let hidden = owner.retain_compact(bytes).unwrap();
        assert!(hidden.get(&key).is_some());
        assert!(
            !owner
                .id()
                .insert(blake3::hash(b"later"), fence("old result"))
        );
    }
}
