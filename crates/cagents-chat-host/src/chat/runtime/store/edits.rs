//! Which items changed since a reader read a window of its own, so that one
//! that left out the newest messages is built again only when its rows can
//! differ.
use std::collections::HashMap;

/// The most items it tells apart. Past that, everything counts as changed.
const MOST: usize = 256;

pub(super) struct Edits {
    /// Goes up with every change.
    revision: u64,
    /// The last change that any row may have been part of.
    all: u64,
    /// Each item changed since then, and its last change.
    items: HashMap<String, u64>,
}

impl Edits {
    pub(super) fn new() -> Self {
        // Starts elsewhere for each store, so a reader's revision of one is
        // not taken for a revision of another. The daemon and its helpers
        // exchange it as JSON too.
        let revision = (uuid::Uuid::new_v4().as_u64_pair().0 >> 2) + 1;
        Self {
            revision,
            all: revision,
            items: HashMap::new(),
        }
    }
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }
    /// The item `id` was written, or added.
    pub(super) fn changed(&mut self, id: &str) {
        if self.items.len() == MOST && !self.items.contains_key(id) {
            return self.all();
        }
        self.revision += 1;
        self.items.insert(id.into(), self.revision);
    }
    /// Items went, moved, or changed in a way that names none.
    pub(super) fn all(&mut self) {
        self.revision += 1;
        self.all = self.revision;
        self.items.clear();
    }
    /// The items changed since `revision`, unless any row may have.
    pub(super) fn since(&self, revision: u64) -> Option<impl Iterator<Item = &str>> {
        (self.all..=self.revision).contains(&revision).then(|| {
            self.items
                .iter()
                .filter(move |(_, at)| **at > revision)
                .map(|(id, _)| id.as_str())
        })
    }
}
