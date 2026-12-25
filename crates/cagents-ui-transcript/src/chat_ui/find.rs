//! Temporary search disclosure ownership, beside the matcher the daemon
//! shares.
use super::revised::Revised;
use std::collections::{HashMap, HashSet};

pub use crate::chat::find::{
    Author, Excerpt, HIGHLIGHT_LIMIT, Passage, Query, Reading, Seen, terms,
};
#[cfg(any(test, feature = "test-support"))]
pub use crate::chat::find::{contains, first, ranges};

/// Save only choices changed by search. A manual toggle relinquishes search
/// ownership before editing the visible choice, so closing search preserves it.
///
/// Item and group choices are [`Revised`], and each is edited only when its
/// content actually changes, so a search that reveals or restores nothing
/// leaves their stamps, and whatever is derived from them, as they were.
#[derive(Default)]
pub struct Disclosure {
    items: HashSet<String>,
    /// Coordination card parts unfolded, by their `unfolded` keys.
    parts: HashSet<String>,
    turns: HashMap<String, Option<bool>>,
}
impl Disclosure {
    pub fn item(&mut self, id: &str, expanded: &mut Revised<HashSet<String>>) -> bool {
        if expanded.contains(id) {
            return false;
        }
        expanded.edit().insert(id.to_owned());
        self.items.insert(id.to_owned());
        true
    }
    pub fn part(&mut self, key: &str, unfolded: &mut Revised<HashSet<String>>) {
        if !unfolded.contains(key) {
            unfolded.edit().insert(key.to_owned());
            self.parts.insert(key.to_owned());
        }
    }
    pub fn turn(&mut self, key: &str, opened: &mut Revised<HashMap<String, bool>>) {
        if opened.get(key) != Some(&true) {
            self.turns
                .entry(key.to_owned())
                .or_insert_with(|| opened.get(key).copied());
            opened.edit().insert(key.to_owned(), true);
        }
    }
    /// Read the reader's choice beneath any temporary search disclosure.
    pub fn reader_turn(&self, key: &str, opened: &HashMap<String, bool>) -> Option<bool> {
        self.turns
            .get(key)
            .copied()
            .unwrap_or_else(|| opened.get(key).copied())
    }
    /// Regrouping inherits the reader's choice without taking ownership away
    /// from an active search that temporarily opened the destination group.
    pub fn inherit_turn(
        &mut self,
        key: &str,
        choice: bool,
        opened: &mut Revised<HashMap<String, bool>>,
    ) {
        if let Some(previous) = self.turns.get_mut(key) {
            *previous = Some(choice);
        } else if opened.get(key) != Some(&choice) {
            opened.edit().insert(key.to_owned(), choice);
        }
    }
    /// Whether this search, not the reader, opened item `id`.
    pub fn opened_item(&self, id: &str) -> bool {
        self.items.contains(id)
    }
    /// Whether this search, not the reader, unfolded part `key`.
    pub fn opened_part(&self, key: &str) -> bool {
        self.parts.contains(key)
    }
    pub fn manual_item(&mut self, id: &str) {
        self.items.remove(id);
    }
    pub fn manual_part(&mut self, key: &str) {
        self.parts.remove(key);
    }
    pub fn manual_turn(&mut self, key: &str) {
        self.turns.remove(key);
    }
    /// Choice pruning retires the corresponding temporary search ownership.
    /// Keeping an evicted ID here would retain it for the whole query and could
    /// later undo a new choice made under the same opaque identity.
    pub fn retain(
        &mut self,
        expanded: &HashSet<String>,
        unfolded: &HashSet<String>,
        opened: &HashMap<String, bool>,
    ) {
        self.items.retain(|id| expanded.contains(id));
        self.parts.retain(|key| unfolded.contains(key));
        self.turns.retain(|key, _| opened.contains_key(key));
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn owned_count(&self) -> usize {
        self.items.len() + self.parts.len() + self.turns.len()
    }
    /// Gives back every disclosure this search opened, and returns the items
    /// it collapsed, whose temporarily prepared bodies the caller may drop.
    pub fn restore(
        &mut self,
        expanded: &mut Revised<HashSet<String>>,
        unfolded: &mut Revised<HashSet<String>>,
        opened: &mut Revised<HashMap<String, bool>>,
    ) -> Vec<String> {
        let collapsed: Vec<String> = self
            .items
            .drain()
            .filter(|id| expanded.contains(id))
            .collect();
        if !collapsed.is_empty() {
            let expanded = expanded.edit();
            for id in &collapsed {
                expanded.remove(id);
            }
        }
        for key in self.parts.drain() {
            if unfolded.contains(&key) {
                unfolded.edit().remove(&key);
            }
        }
        for (key, previous) in self.turns.drain() {
            if opened.get(&key) == previous.as_ref() {
                continue;
            }
            match previous {
                Some(previous) => opened.edit().insert(key, previous),
                None => opened.edit().remove(&key),
            };
        }
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pruning_choices_retires_search_owners_without_undoing_live_manual_choices() {
        let mut disclosure = Disclosure::default();
        let mut expanded = Revised::new(HashSet::from(["manual".to_owned()]));
        let mut unfolded = Revised::new(HashSet::new());
        let mut opened = Revised::new(HashMap::from([("live-turn".to_owned(), false)]));
        for item in ["retired", "live"] {
            disclosure.item(item, &mut expanded);
            disclosure.part(&format!("{item}#body"), &mut unfolded);
            disclosure.turn(&format!("{item}-turn"), &mut opened);
        }
        expanded.edit().remove("retired");
        unfolded.edit().remove("retired#body");
        opened.edit().remove("retired-turn");
        disclosure.retain(&expanded, &unfolded, &opened);
        assert_eq!(disclosure.owned_count(), 3);
        disclosure.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(expanded, HashSet::from(["manual".to_owned()]));
        assert!(unfolded.is_empty());
        assert_eq!(opened, HashMap::from([("live-turn".to_owned(), false)]));
    }

    #[test]
    fn search_restores_only_its_disclosures_and_preserves_manual_changes() {
        let mut expanded = Revised::new(HashSet::from(["manual".to_owned()]));
        let mut opened = Revised::new(HashMap::from([("closed".to_owned(), false)]));
        let mut unfolded = Revised::new(HashSet::from(["card#manual".to_owned()]));
        let mut search = Disclosure::default();
        search.part("card#manual", &mut unfolded);
        search.part("card#body", &mut unfolded);
        search.part("card#prompt-0", &mut unfolded);
        search.manual_part("card#prompt-0");
        assert!(!search.item("manual", &mut expanded));
        assert!(search.item("automatic", &mut expanded));
        assert!(search.item("changed", &mut expanded));
        search.turn("closed", &mut opened);
        search.turn("default", &mut opened);
        search.turn("changed", &mut opened);
        search.manual_item("changed");
        // Explicitly choosing to leave this visible is now a manual choice.
        search.manual_turn("changed");
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(expanded, HashSet::from(["manual".into(), "changed".into()]));
        assert_eq!(
            unfolded,
            HashSet::from(["card#manual".into(), "card#prompt-0".into()])
        );
        assert_eq!(
            opened,
            HashMap::from([("closed".into(), false), ("changed".into(), true)])
        );
        assert!(search.item("automatic", &mut expanded));
        search.manual_item("automatic");
        expanded.edit().remove("automatic");
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert!(!expanded.contains("automatic"));
    }

    #[test]
    fn disclosure_stamps_move_only_when_search_changes_a_choice() {
        let mut expanded = Revised::new(HashSet::from(["open".to_owned()]));
        let mut opened = Revised::new(HashMap::from([("open".to_owned(), true)]));
        let mut unfolded = Revised::new(HashSet::new());
        let mut search = Disclosure::default();
        let stamps = |expanded: &Revised<HashSet<String>>,
                      opened: &Revised<HashMap<String, bool>>| {
            (expanded.stamp(), opened.stamp())
        };
        let before = stamps(&expanded, &opened);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(
            stamps(&expanded, &opened),
            before,
            "nothing owned, nothing restored"
        );
        assert!(!search.item("open", &mut expanded));
        search.turn("open", &mut opened);
        search.inherit_turn("open", true, &mut opened);
        assert_eq!(stamps(&expanded, &opened), before, "already open");
        assert!(search.item("closed", &mut expanded));
        search.turn("closed", &mut opened);
        let revealed = stamps(&expanded, &opened);
        assert!(revealed.0 != before.0 && revealed.1 != before.1);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        let restored = stamps(&expanded, &opened);
        assert!(restored.0 != revealed.0 && restored.1 != revealed.1);
        search.restore(&mut expanded, &mut unfolded, &mut opened);
        assert_eq!(
            stamps(&expanded, &opened),
            restored,
            "a second restore owns nothing"
        );
    }
}
