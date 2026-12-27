//! What is noted of each conversation, with which of it can differ from what
//! was last saved or read.
//!
//! Every look at the open chats asks whether there is something to save, while
//! what is kept only grows, and nearly all of it is of conversations that
//! aren't open. So a change marks its conversation, and only those are looked
//! at. It can't be made without that: the notes are read as a map, and changed
//! only through here.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
};

pub(super) struct Noted<T> {
    of: BTreeMap<String, T>,
    /// Those whose note can have changed since that was last saved.
    unsaved: BTreeSet<String>,
    /// Those whose note isn't only what an earlier daemon saved.
    ours: BTreeSet<String>,
}

impl<T> Default for Noted<T> {
    fn default() -> Self {
        Self {
            of: BTreeMap::new(),
            unsaved: BTreeSet::new(),
            ours: BTreeSet::new(),
        }
    }
}

impl<T> Deref for Noted<T> {
    type Target = BTreeMap<String, T>;

    fn deref(&self) -> &Self::Target {
        &self.of
    }
}

impl<T> Noted<T> {
    /// Takes up what is saved of `conversation`, unless something is noted of
    /// it already, which is newer.
    pub(super) fn load(&mut self, conversation: &str, saved: impl FnOnce() -> T) {
        if !self.of.contains_key(conversation) {
            self.of.insert(conversation.to_owned(), saved());
        }
    }

    pub(super) fn insert(&mut self, conversation: String, note: T) -> Option<T> {
        self.mark(&conversation);
        self.of.insert(conversation, note)
    }

    pub(super) fn remove(&mut self, conversation: &str) -> Option<T> {
        let removed = self.of.remove(conversation)?;
        self.ours.remove(conversation);
        if !self.unsaved.contains(conversation) {
            self.unsaved.insert(conversation.to_owned());
        }
        Some(removed)
    }

    pub(super) fn get_mut(&mut self, conversation: &str) -> Option<&mut T> {
        if self.of.contains_key(conversation) {
            self.mark(conversation);
        }
        self.of.get_mut(conversation)
    }

    /// The conversations whose note isn't only what an earlier daemon saved.
    pub(super) fn ours(&self) -> impl Iterator<Item = (&String, &T)> {
        self.ours
            .iter()
            .filter_map(|name| self.of.get_key_value(name))
    }

    pub(super) fn unsaved(&self) -> impl Iterator<Item = &String> {
        self.unsaved.iter()
    }

    pub(super) fn saved(&mut self) {
        self.unsaved.clear();
    }

    fn mark(&mut self, conversation: &str) {
        for marked in [&mut self.unsaved, &mut self.ours] {
            if !marked.contains(conversation) {
                marked.insert(conversation.to_owned());
            }
        }
    }
}
