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
use std::sync::Arc;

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

/// Copy-on-write, `Arc`-backed counterpart to [`Revisioned`].
///
/// Cloning is O(1) (`Arc::clone`) and keeps the same revision, so retained
/// widget props can snapshot large collections on every frame without deep
/// copies. Any mutable borrow calls `Arc::make_mut` and advances the revision.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub struct SharedRevisioned<T> {
    value: Arc<T>,
    #[serde(skip, default = "next_revision")]
    revision: u64,
}

impl<T> SharedRevisioned<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: Arc::new(value),
            revision: next_revision(),
        }
    }

    pub fn from_arc(value: Arc<T>) -> Self {
        Self {
            value,
            revision: next_revision(),
        }
    }

    /// Replaces the backing allocation directly without copying the previous
    /// value via `Arc::make_mut`, and advances the revision.
    pub fn set(this: &mut Self, value: T) {
        this.value = Arc::new(value);
        this.revision = next_revision();
    }

    pub fn into_inner(self) -> T
    where
        T: Clone,
    {
        Arc::unwrap_or_clone(self.value)
    }

    /// Equal for two values only while both hold the contents one of them
    /// was last given or changed to.
    pub fn revision(this: &Self) -> u64 {
        this.revision
    }

    /// Whether both values share the same revision or backing allocation.
    pub fn same_revision_or_ptr(a: &Self, b: &Self) -> bool {
        a.revision == b.revision || Arc::ptr_eq(&a.value, &b.value)
    }

    /// O(1) when both share a revision or allocation; falls back to content
    /// equality when a mutable borrow or fresh construction advanced the
    /// revision.
    pub fn same_revision_or_eq(a: &Self, b: &Self) -> bool
    where
        T: Eq,
    {
        Self::same_revision_or_ptr(a, b) || *a.value == *b.value
    }
}

impl<T> Clone for SharedRevisioned<T> {
    fn clone(&self) -> Self {
        Self {
            value: Arc::clone(&self.value),
            revision: self.revision,
        }
    }
}

impl<T> Deref for SharedRevisioned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Clone> DerefMut for SharedRevisioned<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.revision = next_revision();
        Arc::make_mut(&mut self.value)
    }
}

impl<T: Default> Default for SharedRevisioned<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for SharedRevisioned<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for SharedRevisioned<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(formatter)
    }
}

impl<T: PartialEq> PartialEq for SharedRevisioned<T> {
    fn eq(&self, other: &Self) -> bool {
        *self.value == *other.value
    }
}

impl<T: Eq> Eq for SharedRevisioned<T> {}

impl<'a, T> IntoIterator for &'a SharedRevisioned<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&**self).into_iter()
    }
}

impl<'a, T: Clone> IntoIterator for &'a mut SharedRevisioned<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&mut **self).into_iter()
    }
}

impl<Item, T: FromIterator<Item>> FromIterator<Item> for SharedRevisioned<T> {
    fn from_iter<I: IntoIterator<Item = Item>>(items: I) -> Self {
        Self::new(items.into_iter().collect())
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::{Revisioned, SharedRevisioned};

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

    #[test]
    fn shared_revisioned_clones_in_o1_and_copies_on_write() {
        let mut value = SharedRevisioned::new(vec![1, 2, 3]);
        let first = SharedRevisioned::revision(&value);

        let snapshot = value.clone();
        assert!(SharedRevisioned::same_revision_or_ptr(&value, &snapshot));
        assert_eq!(SharedRevisioned::revision(&snapshot), first);

        // Mutating detaches via copy-on-write and advances only the mutated copy's revision.
        value.push(4);
        assert!(!SharedRevisioned::same_revision_or_ptr(&value, &snapshot));
        assert_ne!(SharedRevisioned::revision(&value), first);
        assert_eq!(*snapshot, vec![1, 2, 3]);
        assert_eq!(*value, vec![1, 2, 3, 4]);
        assert!(!SharedRevisioned::same_revision_or_eq(&value, &snapshot));

        // Fresh equal value has a new revision but compares equal by content.
        let fresh = SharedRevisioned::new(vec![1, 2, 3]);
        assert!(!SharedRevisioned::same_revision_or_ptr(&fresh, &snapshot));
        assert!(SharedRevisioned::same_revision_or_eq(&fresh, &snapshot));

        // `set` replaces the allocation directly without cloning the old Arc.
        let before_set = value.clone();
        let before_set_rev = SharedRevisioned::revision(&before_set);
        SharedRevisioned::set(&mut value, vec![9]);
        assert_ne!(SharedRevisioned::revision(&value), before_set_rev);
        assert_eq!(*value, vec![9]);
        assert_eq!(*before_set, vec![1, 2, 3, 4]);

        // `from_arc` shares the allocation while issuing a fresh revision.
        let arc = std::sync::Arc::new(vec![7, 8]);
        let from_arc = SharedRevisioned::from_arc(std::sync::Arc::clone(&arc));
        let from_arc_other = SharedRevisioned::from_arc(arc);
        assert_ne!(
            SharedRevisioned::revision(&from_arc),
            SharedRevisioned::revision(&from_arc_other)
        );
        assert!(SharedRevisioned::same_revision_or_ptr(
            &from_arc,
            &from_arc_other
        ));

        // Serialization preserves payload but assigns a fresh revision on deserialize.
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(json, "[1,2,3]");
        let restored = serde_json::from_str::<SharedRevisioned<Vec<i32>>>(&json).unwrap();
        assert_eq!(restored, snapshot);
        assert_ne!(
            SharedRevisioned::revision(&restored),
            SharedRevisioned::revision(&snapshot)
        );
    }
}
