//! One counter for every cache that tells states apart by a revision.
//!
//! A value that takes a new revision on each change can be recognised as
//! unchanged by one comparison. Drawing every revision from the same counter
//! means two values hold the same revision only if one was copied from the
//! other, whichever kind of value they are.

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

/// A revision no earlier call returned.
pub fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Serialize};

/// A value whose owner can cheaply check whether it may have changed.
///
/// Every mutable borrow advances the revision. Clones keep the revision,
/// while equality and serialization use the contents alone.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revisioned<T> {
    value: T,
    #[serde(skip, default = "next_revision")]
    revision: u64,
}

impl<T> Revisioned<T> {
    pub fn new(value: T) -> Self {
        Self {
            value,
            revision: next_revision(),
        }
    }

    pub fn into_inner(self) -> T {
        self.value
    }

    /// Equal for two values only while both hold the contents one of them
    /// was last given or changed to.
    pub fn revision(this: &Self) -> u64 {
        this.revision
    }
}

impl<T> Deref for Revisioned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Revisioned<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.revision = next_revision();
        &mut self.value
    }
}

impl<T: Default> Default for Revisioned<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Revisioned<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Revisioned<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(formatter)
    }
}

impl<T: PartialEq> PartialEq for Revisioned<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Eq> Eq for Revisioned<T> {}

impl<'a, T> IntoIterator for &'a Revisioned<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&**self).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Revisioned<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&mut **self).into_iter()
    }
}

impl<T: IntoIterator> IntoIterator for Revisioned<T> {
    type Item = T::Item;
    type IntoIter = T::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.value.into_iter()
    }
}

impl<Item, T: FromIterator<Item>> FromIterator<Item> for Revisioned<T> {
    fn from_iter<I: IntoIterator<Item = Item>>(items: I) -> Self {
        Self::new(items.into_iter().collect())
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::Revisioned;

    #[test]
    fn serialization_preserves_the_payload_but_not_its_revision() {
        let original = Revisioned::new(vec![1, 2]);
        let json = serde_json::to_string(&original).unwrap();
        assert_eq!(json, "[1,2]");
        let restored = serde_json::from_str::<Revisioned<Vec<i32>>>(&json).unwrap();
        assert_eq!(restored, original);
        assert_ne!(
            Revisioned::revision(&restored),
            Revisioned::revision(&original)
        );
    }

    #[test]
    fn only_a_mutable_borrow_or_a_new_value_takes_a_new_revision() {
        let mut value = Revisioned::new(vec![1, 2]);
        let first = Revisioned::revision(&value);
        assert_eq!(value.len(), 2);
        assert_eq!(value.iter().sum::<i32>(), 3);
        assert_eq!(Revisioned::revision(&value), first, "reading keeps it");

        let copy = value.clone();
        assert_eq!(Revisioned::revision(&copy), first, "a copy holds the same");

        value.push(3);
        let pushed = Revisioned::revision(&value);
        assert_ne!(pushed, first);
        assert_eq!(Revisioned::revision(&copy), first, "the copy is untouched");

        for entry in &mut value {
            *entry += 0;
        }
        assert_ne!(
            Revisioned::revision(&value),
            pushed,
            "a borrow for writing may have changed it"
        );

        let replaced = Revisioned::new(vec![1, 2]);
        assert_eq!(replaced, copy, "equality compares contents");
        assert_ne!(
            Revisioned::revision(&replaced),
            first,
            "equal contents built anew never reuse a revision"
        );
    }
}
