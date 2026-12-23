//! Tells apart rows that would otherwise read the same: two chats opened with
//! one request, or two new ones, side by side.
//!
//! Only names that are alike in one place are numbered, as "New chat (2)": on
//! a name that is the only one of its kind a number reads as a count. A row
//! keeps its number while it and another keep the name, so closing the first
//! of three renumbers nobody.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

/// The names of the rows `K` in the places `S`, and the numbers of those
/// alike.
#[derive(Debug)]
pub(super) struct SameNames<S, K> {
    names: HashMap<K, (S, String)>,
    numbered: HashMap<K, Numbered>,
}

#[derive(Debug)]
struct Numbered {
    number: u32,
    /// How much of `shown` is the name.
    name: usize,
    shown: String,
}

impl<S, K> Default for SameNames<S, K> {
    fn default() -> Self {
        Self {
            names: HashMap::new(),
            numbered: HashMap::new(),
        }
    }
}

impl<S: Eq + Hash, K: Copy + Eq + Hash> SameNames<S, K> {
    /// Records what row `id` is named, or that it has no name to number.
    /// Whether that changed.
    pub(super) fn set(&mut self, id: K, name: Option<(S, String)>) -> bool {
        if self.names.get(&id) == name.as_ref() {
            return false;
        }
        match name {
            Some(name) => self.names.insert(id, name),
            None => self.names.remove(&id),
        };
        true
    }

    pub(super) fn replace(&mut self, names: HashMap<K, (S, String)>) {
        self.names = names;
    }

    /// Numbers the rows alike, new ones in the order of `position`. Whether
    /// any row now reads differently.
    pub(super) fn renumber(&mut self, position: impl Fn(&K) -> usize) -> bool {
        let mut alike = HashMap::<(&S, &str), Vec<K>>::new();
        for (id, (place, name)) in &self.names {
            alike.entry((place, name)).or_default().push(*id);
        }
        let mut numbered = HashMap::new();
        let mut changed = false;
        for ((_, name), mut rows) in alike {
            if rows.len() < 2 {
                continue;
            }
            rows.sort_unstable_by_key(&position);
            let mut taken = HashSet::new();
            let mut new = Vec::new();
            for id in rows {
                match self.numbered.remove(&id) {
                    Some(kept) if kept.shown[..kept.name] == *name && taken.insert(kept.number) => {
                        numbered.insert(id, kept);
                    }
                    _ => new.push(id),
                }
            }
            changed |= !new.is_empty();
            let mut free = (1..).filter(|number| !taken.contains(number));
            for id in new {
                let number = free.next().expect("numbers do not run out");
                numbered.insert(
                    id,
                    Numbered {
                        number,
                        name: name.len(),
                        shown: format!("{name} ({number})"),
                    },
                );
            }
        }
        // What is left was numbered and is no longer like another. A row that
        // is gone changes nothing for those that stay.
        changed |= self.numbered.keys().any(|id| self.names.contains_key(id));
        self.numbered = numbered;
        changed
    }

    /// `name` as row `id` shows it.
    pub(super) fn shown<'a>(&'a self, id: K, name: &'a str) -> &'a str {
        self.of(id, name)
            .map_or(name, |numbered| numbered.shown.as_str())
    }

    /// What [`Self::shown`] adds to `name`.
    pub(super) fn suffix(&self, id: K, name: &str) -> Option<&str> {
        self.of(id, name)
            .map(|numbered| &numbered.shown[numbered.name..])
    }

    fn of(&self, id: K, name: &str) -> Option<&Numbered> {
        self.numbered
            .get(&id)
            .filter(|numbered| numbered.shown[..numbered.name] == *name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(rows: &[(usize, char, &str)]) -> HashMap<usize, (char, String)> {
        rows.iter()
            .map(|(id, place, name)| (*id, (*place, (*name).to_owned())))
            .collect()
    }

    fn shown(names: &SameNames<char, usize>, rows: &[(usize, char, &str)]) -> Vec<String> {
        rows.iter()
            .map(|(id, _, name)| names.shown(*id, name).to_owned())
            .collect()
    }

    #[test]
    fn only_names_alike_in_one_place_are_numbered() {
        let rows = [
            (0, 'a', "New chat"),
            (1, 'a', "Fix the build"),
            (2, 'a', "New chat"),
            (3, 'b', "New chat"),
        ];
        let mut names = SameNames::default();
        names.replace(named(&rows));
        assert!(names.renumber(|id| *id));
        assert_eq!(
            shown(&names, &rows),
            ["New chat (1)", "Fix the build", "New chat (2)", "New chat"]
        );
        assert_eq!(names.suffix(2, "New chat"), Some(" (2)"));
        assert_eq!(names.suffix(1, "Fix the build"), None);
        assert!(!names.renumber(|id| *id), "numbered already");
    }

    #[test]
    fn a_row_keeps_its_number_while_another_shares_its_name() {
        let mut names = SameNames::default();
        names.replace(named(&[(0, 'a', "x"), (1, 'a', "x"), (2, 'a', "x")]));
        assert!(names.renumber(|id| *id));
        assert!(names.set(0, None));
        assert!(!names.renumber(|id| *id), "the others keep theirs");
        assert_eq!(names.shown(1, "x"), "x (2)");
        assert_eq!(names.shown(2, "x"), "x (3)");
        // The next takes the number that is free.
        assert!(names.set(4, Some(('a', "x".into()))));
        assert!(names.renumber(|id| *id));
        assert_eq!(names.shown(4, "x"), "x (1)");
    }

    #[test]
    fn a_renamed_row_leaves_the_last_of_its_name_plain() {
        let mut names = SameNames::default();
        names.replace(named(&[(0, 'a', "x"), (1, 'a', "x")]));
        assert!(names.renumber(|id| *id));
        assert!(names.set(1, Some(('a', "y".into()))));
        assert!(!names.set(1, Some(('a', "y".into()))));
        assert_eq!(names.shown(1, "y"), "y", "a number belongs to its name");
        assert!(names.renumber(|id| *id));
        assert_eq!(names.shown(0, "x"), "x");
        assert_eq!(names.shown(1, "y"), "y");
    }
}
