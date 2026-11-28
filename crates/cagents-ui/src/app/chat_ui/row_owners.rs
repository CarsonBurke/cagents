//! Exact row ownership across publications that only record an observation time.

use crate::chat::Item;
use std::collections::HashMap;
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct Owners {
    // Keeping both allocations weak makes their addresses safe to compare
    // without holding the text of any retired item in memory.
    aliases: HashMap<usize, Alias>,
}

struct Alias {
    current: Weak<Item>,
    anchor: Weak<Item>,
}

impl Owners {
    pub(super) fn clear(&mut self) {
        self.aliases.clear();
    }

    pub(super) fn anchor(&self, item: &Item) -> Option<&Weak<Item>> {
        let address = std::ptr::from_ref(item);
        self.aliases
            .get(&(address as usize))
            .filter(|alias| std::ptr::eq(alias.current.as_ptr(), address))
            .map(|alias| &alias.anchor)
    }

    pub(super) fn identity(&self, item: &Item) -> *const Item {
        self.anchor(item)
            .map_or_else(|| std::ptr::from_ref(item), Weak::as_ptr)
    }

    pub(super) fn is_live(&self, owner: &Weak<Item>) -> bool {
        owner.strong_count() != 0
            || self
                .aliases
                .values()
                .any(|alias| owner.ptr_eq(&alias.anchor))
    }

    /// The caller supplies the two windows of one conversation with the same
    /// ordered IDs. A changed window discards its aliases before consulting this.
    pub(super) fn observe(
        &mut self,
        previous: &[Arc<Item>],
        current: &[Arc<Item>],
        same_copy_source: impl Fn(usize) -> bool,
        known_timestamp_update: impl Fn(&Arc<Item>, &Arc<Item>) -> bool,
    ) {
        for (index, (old, next)) in previous.iter().zip(current).enumerate() {
            let old_address = Arc::as_ptr(old) as usize;
            if Arc::ptr_eq(old, next) {
                if self.aliases.contains_key(&old_address) && !same_copy_source(index) {
                    self.aliases.remove(&old_address);
                }
                continue;
            }
            let alias = self.aliases.remove(&old_address);
            // A source-only publication can reuse the old allocation and
            // be coalesced before this window sees it. Check installed
            // endpoints as well as the reader's edge proof.
            if same_copy_source(index) && known_timestamp_update(old, next) {
                self.aliases.insert(
                    Arc::as_ptr(next) as usize,
                    Alias {
                        current: Arc::downgrade(next),
                        anchor: alias.map_or_else(|| Arc::downgrade(old), |alias| alias.anchor),
                    },
                );
            }
        }
    }
}
