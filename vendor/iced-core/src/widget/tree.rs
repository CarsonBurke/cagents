//! Store internal widget state in a state tree to ensure continuity.
use crate::Widget;
use crate::id::{Id, Internal};
use rustc_hash::{FxHashMap, FxHashSet};
use std::any::{self, Any};
use std::borrow::{Borrow, BorrowMut, Cow};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::{fmt, mem};

thread_local! {
    /// A map of named widget states.
pub static NAMED: std::cell::RefCell<HashMap<Cow<'static, str>, (State, Vec<(usize, Tree)>)>> = std::cell::RefCell::new(HashMap::new());

    /// Tracks widget numeric IDs across the active outermost [`Tree::diff`]
    /// pass so positional reconciliation never stamps an ID already owned or
    /// reserved by another widget in the same frame.
    static DIFF_IDS: std::cell::RefCell<Option<DiffIds>> = const { std::cell::RefCell::new(None) };
}

#[derive(Default)]
struct DiffIds {
    /// Numeric `Unique` IDs present in the non-isolated old tree (and extracted
    /// `NAMED` subtrees) before the active diff pass started.
    old_unique: FxHashSet<u64>,
    /// Numeric IDs (`Unique` or `Custom`) already assigned to a widget in the
    /// current frame.
    claimed: FxHashSet<u64>,
    /// Numeric IDs (`Unique` or `Custom`) owned by newly constructed subtrees
    /// or shifted direct children awaiting their `diff` in this pass.
    reserved: FxHashMap<u64, usize>,
}

impl DiffIds {
    fn reserve(&mut self, id: u64) {
        *self.reserved.entry(id).or_insert(0) += 1;
    }

    fn unreserve(&mut self, id: u64) {
        if self.reserved.is_empty() {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.reserved.entry(id)
        {
            if *entry.get() <= 1 {
                let _ = entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }

    fn is_taken(&self, id: u64) -> bool {
        self.claimed.contains(&id)
            || (!self.reserved.is_empty() && self.reserved.contains_key(&id))
    }

    fn alloc_unique(&mut self) -> Internal {
        loop {
            let Id(Internal::Unique(fresh)) = Id::unique() else {
                unreachable!();
            };
            if !self.is_taken(fresh) {
                let _ = self.claimed.insert(fresh);
                return Internal::Unique(fresh);
            }
        }
    }

    fn alloc_custom(&mut self, name: Cow<'static, str>) -> Internal {
        loop {
            let Id(Internal::Custom(fresh, name_owned)) = Id::new(name.clone())
            else {
                unreachable!();
            };
            if !self.is_taken(fresh) {
                let _ = self.claimed.insert(fresh);
                return Internal::Custom(fresh, name_owned);
            }
        }
    }

    fn claim_internal(&mut self, new: &Internal) -> (Internal, bool) {
        match new {
            Internal::Unique(new_u) => {
                self.unreserve(*new_u);
                if self.claimed.insert(*new_u) {
                    (Internal::Unique(*new_u), false)
                } else {
                    (self.alloc_unique(), true)
                }
            }
            Internal::Custom(new_n, name) => {
                self.unreserve(*new_n);
                if self.claimed.insert(*new_n) {
                    (Internal::Custom(*new_n, name.clone()), false)
                } else {
                    (self.alloc_custom(name.clone()), true)
                }
            }
            Internal::Set(items) => {
                let mut changed = false;
                let resolved = items
                    .iter()
                    .map(|item| {
                        let (r, c) = self.claim_internal(item);
                        changed |= c;
                        r
                    })
                    .collect();
                (Internal::Set(resolved), changed)
            }
        }
    }

    fn reconcile_internal(
        &mut self,
        old: &Internal,
        new: &Internal,
    ) -> (Internal, bool) {
        match (old, new) {
            (Internal::Unique(old_u), Internal::Unique(new_u)) => {
                self.unreserve(*new_u);
                if old_u == new_u || self.old_unique.contains(new_u) {
                    // Explicit/stored Unique ID (or freshly built Tree::new):
                    // preserve the widget's own ID instead of overwriting it
                    // with an unrelated slot's previous ID.
                    if self.claimed.insert(*new_u) {
                        (Internal::Unique(*new_u), false)
                    } else {
                        (self.alloc_unique(), true)
                    }
                } else if !self.is_taken(*old_u) {
                    // Anonymous widget keeping its slot: preserve the stable
                    // previous ID when no other widget owns or reserved it.
                    let _ = self.claimed.insert(*old_u);
                    (Internal::Unique(*old_u), true)
                } else if self.claimed.insert(*new_u) {
                    (Internal::Unique(*new_u), false)
                } else {
                    (self.alloc_unique(), true)
                }
            }
            (
                Internal::Custom(old_n, old_name),
                Internal::Custom(new_n, new_name),
            ) if old_name == new_name => {
                self.unreserve(*new_n);
                if old_n == new_n {
                    if self.claimed.insert(*new_n) {
                        (Internal::Custom(*new_n, new_name.clone()), false)
                    } else {
                        (self.alloc_custom(new_name.clone()), true)
                    }
                } else if !self.is_taken(*old_n) {
                    let _ = self.claimed.insert(*old_n);
                    (Internal::Custom(*old_n, old_name.clone()), true)
                } else if self.claimed.insert(*new_n) {
                    (Internal::Custom(*new_n, new_name.clone()), false)
                } else {
                    (self.alloc_custom(new_name.clone()), true)
                }
            }
            (Internal::Set(old_items), Internal::Set(new_items))
                if old_items.len() == new_items.len() =>
            {
                let mut changed = false;
                let resolved = old_items
                    .iter()
                    .zip(new_items.iter())
                    .map(|(o, n)| {
                        let (r, c) = self.reconcile_internal(o, n);
                        changed |= c;
                        r
                    })
                    .collect();
                (Internal::Set(resolved), changed)
            }
            _ => self.claim_internal(new),
        }
    }
}

/// Panic-safe guard that scopes [`DIFF_IDS`] to the outermost [`Tree::diff`].
struct DiffIdsGuard {
    active: bool,
}

impl DiffIdsGuard {
    fn enter(root: &Tree) -> Self {
        let needs_init = DIFF_IDS.with(|cell| cell.borrow().is_none());
        if !needs_init {
            return Self { active: false };
        }
        let mut state = DiffIds::default();
        collect_old_unique(root, true, &mut state.old_unique);
        NAMED.with(|named| {
            for (_, children) in named.borrow().values() {
                for (_, child) in children {
                    collect_old_unique(child, false, &mut state.old_unique);
                }
            }
        });
        DIFF_IDS.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });
        Self { active: true }
    }
}

impl Drop for DiffIdsGuard {
    fn drop(&mut self) {
        if self.active {
            DIFF_IDS.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
}

fn for_each_unique_id(internal: &Internal, f: &mut impl FnMut(u64)) {
    match internal {
        Internal::Unique(id) => f(*id),
        Internal::Custom(_, _) => {}
        Internal::Set(items) => {
            for item in items {
                for_each_unique_id(item, f);
            }
        }
    }
}

fn for_each_numeric_id(internal: &Internal, f: &mut impl FnMut(u64)) {
    match internal {
        Internal::Unique(id) | Internal::Custom(id, _) => f(*id),
        Internal::Set(items) => {
            for item in items {
                for_each_numeric_id(item, f);
            }
        }
    }
}

fn contains_custom(internal: &Internal) -> bool {
    match internal {
        Internal::Unique(_) => false,
        Internal::Custom(_, _) => true,
        Internal::Set(items) => items.iter().any(contains_custom),
    }
}

fn has_mismatched_custom(old: &Internal, new: &Internal) -> bool {
    match (old, new) {
        (Internal::Custom(_, old_name), Internal::Custom(_, new_name)) => {
            old_name != new_name
        }
        (Internal::Custom(_, _), _) | (_, Internal::Custom(_, _)) => true,
        (Internal::Set(old_items), Internal::Set(new_items)) => {
            if old_items.len() != new_items.len() {
                old_items.iter().any(contains_custom)
                    || new_items.iter().any(contains_custom)
            } else {
                old_items
                    .iter()
                    .zip(new_items.iter())
                    .any(|(o, n)| has_mismatched_custom(o, n))
            }
        }
        _ => false,
    }
}

fn collect_old_unique(root: &Tree, is_root: bool, out: &mut FxHashSet<u64>) {
    let mut stack = vec![(root, is_root)];
    while let Some((tree, root_node)) = stack.pop() {
        if !root_node && tree.isolated_named {
            continue;
        }
        if let Some(id) = &tree.id {
            for_each_unique_id(&id.0, &mut |u| {
                let _ = out.insert(u);
            });
        }
        stack.extend(tree.children.iter().map(|child| (child, false)));
    }
}

fn collect_old_unique_into_active(root: &Tree) {
    DIFF_IDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        collect_old_unique(root, true, &mut state.old_unique);
        NAMED.with(|named| {
            for (_, children) in named.borrow().values() {
                for (_, child) in children {
                    collect_old_unique(child, false, &mut state.old_unique);
                }
            }
        });
    });
}

fn reserve_tree(root: &Tree) {
    reserve_trees(std::slice::from_ref(root));
}

fn reserve_trees(roots: &[Tree]) {
    if roots.is_empty() {
        return;
    }
    DIFF_IDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        let mut stack: Vec<&Tree> = roots.iter().collect();
        while let Some(tree) = stack.pop() {
            if let Some(id) = &tree.id {
                for_each_numeric_id(&id.0, &mut |n| state.reserve(n));
            }
            stack.extend(tree.children.iter());
        }
    });
}

fn reserve_moved_old_children(children: &[Tree], new_ids: &[Option<Id>]) {
    if children.len() <= 1 || new_ids.len() <= 1 {
        return;
    }
    DIFF_IDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.old_unique.is_empty() {
            return;
        }
        for (child, new_id) in children.iter().zip(new_ids.iter()) {
            if let Some(id) = new_id
                && child.id.as_ref() != Some(id)
            {
                for_each_unique_id(&id.0, &mut |u| {
                    if state.old_unique.contains(&u) {
                        state.reserve(u);
                    }
                });
            }
        }
    });
}

fn claim_fresh_id(id: &Id) -> (Id, bool) {
    DIFF_IDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return (id.clone(), false);
        };
        let (resolved, changed) = state.claim_internal(&id.0);
        (Id(resolved), changed)
    })
}

fn reconcile_id(old: &Id, new: &Id) -> (Id, bool) {
    DIFF_IDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return (new.clone(), false);
        };
        let (resolved, changed) = state.reconcile_internal(&old.0, &new.0);
        (Id(resolved), changed)
    })
}

/// A persistent state widget tree.
///
/// A [`Tree`] is normally associated with a specific widget in the widget tree.
#[derive(Debug)]
pub struct Tree {
    /// The tag of the [`Tree`].
    pub tag: Tag,

    /// the Id of the [`Tree`]
    pub id: Option<Id>,

    /// The [`State`] of the [`Tree`].
    pub state: State,

    /// The children of the root widget of the [`Tree`].
    pub children: Vec<Tree>,

    /// Whether this node marks the root of an isolated named-state scope.
    ///
    /// Enclosing [`Tree::take_all_named`] and
    /// [`Tree::restore_cached_named_states`] traversals stop before any
    /// descendant with this flag set.
    pub isolated_named: bool,
}

/// Panic-safe guard that swaps [`NAMED`] for the duration of an isolated diff.
struct NamedGuard {
    previous: Option<HashMap<Cow<'static, str>, (State, Vec<(usize, Tree)>)>>,
}

impl NamedGuard {
    fn swap(next: HashMap<Cow<'static, str>, (State, Vec<(usize, Tree)>)>) -> Self {
        let previous = NAMED.with(|cell| mem::replace(&mut *cell.borrow_mut(), next));
        Self {
            previous: Some(previous),
        }
    }
}

impl Drop for NamedGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            NAMED.with(|cell| *cell.borrow_mut() = previous);
        }
    }
}

impl Tree {
    /// Creates an empty, stateless [`Tree`] with no children.
    pub fn empty() -> Self {
        Self {
            id: None,
            tag: Tag::stateless(),
            state: State::None,
            children: Vec::new(),
            isolated_named: false,
        }
    }

    /// Creates a new [`Tree`] for the provided [`Widget`].
    pub fn new<'a, Message, Theme, Renderer>(
        widget: impl Borrow<dyn Widget<Message, Theme, Renderer> + 'a>,
    ) -> Self
    where
        Renderer: crate::Renderer,
    {
        let widget = widget.borrow();

        Self {
            id: widget.id(),
            tag: widget.tag(),
            state: widget.state(),
            children: widget.children(),
            isolated_named: false,
        }
    }

    /// Creates a new [`Tree`] whose root marks an isolated named-state scope.
    ///
    /// Enclosing [`Tree::take_all_named`] and
    /// [`Tree::restore_cached_named_states`] traversals stop before this node,
    /// leaving its state and descendants private to [`Tree::diff_isolated`]
    /// and [`Tree::diff_in_place_isolated`].
    pub fn new_isolated<'a, Message, Theme, Renderer>(
        widget: impl Borrow<dyn Widget<Message, Theme, Renderer> + 'a>,
    ) -> Self
    where
        Renderer: crate::Renderer,
    {
        let mut tree = Self::new(widget);
        tree.isolated_named = true;
        tree
    }

    /// Takes all named widgets from the tree, stopping before any descendant
    /// with [`Tree::isolated_named`] set.
    pub fn take_all_named(
        &mut self,
    ) -> HashMap<Cow<'static, str>, (State, Vec<(usize, Tree)>)> {
        let mut named: HashMap<Cow<'static, str>, (State, Vec<(usize, Tree)>)> =
            HashMap::new();
        struct Visit {
            parent: Cow<'static, str>,
            index: usize,
            visited: bool,
        }
        // tree traversal to find all named widgets
        // and keep their state and children
        let mut stack = vec![(self, None::<Visit>, true)];
        while let Some((tree, visit, is_root)) = stack.pop() {
            if !is_root && tree.isolated_named {
                if let Some(visit) = visit {
                    named.get_mut(&visit.parent).unwrap().1.push((
                        visit.index,
                        mem::replace(
                            tree,
                            Tree {
                                id: tree.id.clone(),
                                tag: tree.tag,
                                isolated_named: true,
                                ..Tree::empty()
                            },
                        ),
                    ));
                }
                continue;
            }
            if let Some(Id(Internal::Custom(_, n))) = tree.id.clone() {
                debug_assert!(
                    !named.contains_key(&n),
                    "duplicate widget ID {n:?} in the state tree"
                );
                let state = mem::replace(&mut tree.state, State::None);
                let children_count = tree.children.len();
                let children =
                    tree.children.iter_mut().enumerate().rev().map(|(i, c)| {
                        if !c.isolated_named
                            && matches!(c.id, Some(Id(Internal::Custom(_, _))))
                        {
                            (c, None, false)
                        } else {
                            (
                                c,
                                Some(Visit {
                                    index: i,
                                    parent: n.clone(),
                                    visited: false,
                                }),
                                false,
                            )
                        }
                    });
                _ = named.insert(
                    n.clone(),
                    (state, Vec::with_capacity(children_count)),
                );
                stack.extend(children);
            } else if let Some(visit) = visit {
                if visit.visited {
                    named.get_mut(&visit.parent).unwrap().1.push((
                        visit.index,
                        mem::replace(
                            tree,
                            Tree {
                                id: tree.id.clone(),
                                tag: tree.tag,
                                ..Tree::empty()
                            },
                        ),
                    ));
                } else {
                    let ptr = tree as *mut Tree;

                    stack.push((
                        // TODO remove this unsafe block
                        #[allow(unsafe_code)]
                        // SAFETY: when the reference is finally accessed, all the children references will have been processed first.
                        unsafe {
                            ptr.as_mut().unwrap()
                        },
                        Some(Visit {
                            visited: true,
                            ..visit
                        }),
                        false,
                    ));
                    stack.extend(
                        tree.children.iter_mut().map(|c| (c, None, false)),
                    );
                }
            } else {
                stack.extend(tree.children.iter_mut().map(|s| (s, None, false)));
            }
        }

        named
    }

    /// Restores extracted named states in retained cached widget subtrees,
    /// stopping before any descendant with [`Tree::isolated_named`] set.
    pub fn restore_cached_named_states(&mut self) {
        self.restore_cached_named_states_inner(true);
    }

    fn restore_cached_named_states_inner(&mut self, is_root: bool) {
        if !is_root && self.isolated_named {
            return;
        }
        if matches!(self.state, State::None)
            && let Some(Id(Internal::Custom(_, name))) = &self.id
            && let Some((state, children)) =
                NAMED.with(|named| named.borrow_mut().remove(name))
        {
            // A rebuilt stateless widget may reuse a removed stateful widget's
            // name. Its State::None is fresh rather than an extracted placeholder.
            // Do not install the old widget's state or child shape into it.
            if self.tag != Tag::stateless() || matches!(state, State::None) {
                self.state = state;
                for (index, child) in children {
                    if let Some(slot) = self.children.get_mut(index) {
                        *slot = child;
                    }
                }
            }
        }
        for child in &mut self.children {
            child.restore_cached_named_states_inner(false);
        }
    }

    /// Reconciles this subtree with `new` using a private named-state scope:
    /// named states are extracted from `self`, swapped into [`NAMED`],
    /// reconciled, and any surviving cached named states are restored before
    /// the enclosing window's [`NAMED`] map is put back.
    pub fn diff_isolated<'a, Message, Theme, Renderer>(
        &mut self,
        new: impl BorrowMut<dyn Widget<Message, Theme, Renderer> + 'a>,
    ) where
        Renderer: crate::Renderer,
    {
        let was_isolated = self.isolated_named;
        let named = self.take_all_named();
        let _guard = NamedGuard::swap(named);
        collect_old_unique_into_active(self);
        self.diff(new);
        self.isolated_named = was_isolated;
        self.restore_cached_named_states();
    }

    /// Reconciles a structurally stable subtree with `new` against an empty
    /// [`NAMED`] map, isolating it from the enclosing window's named states
    /// without sweeping its descendants through [`Tree::take_all_named`].
    pub fn diff_in_place_isolated<'a, Message, Theme, Renderer>(
        &mut self,
        new: impl BorrowMut<dyn Widget<Message, Theme, Renderer> + 'a>,
    ) where
        Renderer: crate::Renderer,
    {
        let was_isolated = self.isolated_named;
        let _guard = NamedGuard::swap(HashMap::new());
        collect_old_unique_into_active(self);
        self.diff(new);
        self.isolated_named = was_isolated;
    }

    /// Finds a widget state in the tree by its id.
    pub fn find<'a>(&'a self, id: &Id) -> Option<&'a Tree> {
        if self.id == Some(id.clone()) {
            return Some(self);
        }

        for child in self.children.iter() {
            if let Some(tree) = child.find(id) {
                return Some(tree);
            }
        }

        None
    }
    /// Reconciliates the current tree with the provided [`Widget`].
    ///
    /// If the tag of the [`Widget`] matches the tag of the [`Tree`], then the
    /// [`Widget`] proceeds with the reconciliation (i.e. [`Widget::diff`] is called).
    ///
    /// Otherwise, the whole [`Tree`] is recreated.
    ///
    /// [`Widget::diff`]: crate::Widget::diff
    pub fn diff<'a, Message, Theme, Renderer>(
        &mut self,
        mut new: impl BorrowMut<dyn Widget<Message, Theme, Renderer> + 'a>,
    ) where
        Renderer: crate::Renderer,
    {
        let _diff_ids = DiffIdsGuard::enter(self);
        let borrowed: &mut dyn Widget<Message, Theme, Renderer> =
            new.borrow_mut();

        let mut tag_match = self.tag == borrowed.tag();

        if tag_match {
            let new_id = borrowed.id();
            match new_id {
                Some(new_id) if matches!(new_id.0, Internal::Custom(_, _)) => {
                    let Id(Internal::Custom(_, ref n)) = new_id else {
                        unreachable!();
                    };
                    if let Some((mut state, children)) = NAMED
                        .with(|named| named.borrow_mut().remove(n))
                        .or_else(|| {
                            //check self.id
                            if let Some(Id(Internal::Custom(_, ref name))) =
                                self.id
                            {
                                if name == n {
                                    Some((
                                        mem::replace(
                                            &mut self.state,
                                            State::None,
                                        ),
                                        self.children
                                            .iter_mut()
                                            .map(|s| {
                                                // take the data
                                                mem::replace(
                                                    s,
                                                    Tree {
                                                        id: s.id.clone(),
                                                        tag: s.tag,
                                                        isolated_named: s
                                                            .isolated_named,
                                                        ..Tree::empty()
                                                    },
                                                )
                                            })
                                            .enumerate()
                                            .collect(),
                                    ))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        })
                    {
                        // The retained state still belongs to this named widget.
                        // Keep its native numeric ID too when unclaimed: a
                        // queued accessibility action cannot carry the custom
                        // name across the backend.
                        let kept_same_name = matches!(
                            &self.id,
                            Some(Id(Internal::Custom(_, name))) if name == n
                        );
                        let (resolved, changed) = if kept_same_name
                            && let Some(old_id) = self.id.as_ref()
                        {
                            reconcile_id(old_id, &new_id)
                        } else {
                            claim_fresh_id(&new_id)
                        };
                        if changed {
                            borrowed.set_id(resolved.clone());
                        }
                        self.id = Some(resolved);
                        std::mem::swap(&mut self.state, &mut state);
                        // The tag already matches. Restore existing children;
                        // Widget::diff below reconciles them without constructing
                        // and discarding a fresh subtree.
                        for (old_i, mut old) in children {
                            let Some(my_state) = self.children.get_mut(old_i)
                            else {
                                continue;
                            };
                            if my_state.tag != old.tag || {
                                !match (&old.id, &my_state.id) {
                                    (
                                        Some(Id(Internal::Custom(_, old_name))),
                                        Some(Id(Internal::Custom(_, my_name))),
                                    ) => old_name == my_name,
                                    (
                                        Some(Id(Internal::Set(a))),
                                        Some(Id(Internal::Set(b))),
                                    ) => a.len() == b.len(),
                                    (
                                        Some(Id(Internal::Unique(_))),
                                        Some(Id(Internal::Unique(_))),
                                    ) => true,
                                    (None, None) => true,
                                    _ => false,
                                }
                            } {
                                continue;
                            }

                            mem::swap(my_state, &mut old);
                        }
                    } else {
                        tag_match = false;
                    }
                }
                _ if matches!(self.id, Some(Id(Internal::Custom(_, _)))) => {
                    // Never stamp a departed named widget's Custom ID (or keep
                    // its state/children) onto an anonymous widget that shifted
                    // into this slot.
                    tag_match = false;
                }
                Some(new_id) => {
                    if let Some(old_id) = self.id.as_ref() {
                        if has_mismatched_custom(&old_id.0, &new_id.0) {
                            tag_match = false;
                        } else {
                            let (resolved, changed) =
                                reconcile_id(old_id, &new_id);
                            if changed {
                                borrowed.set_id(resolved.clone());
                            }
                            self.id = Some(resolved);
                        }
                    } else {
                        let (resolved, changed) = claim_fresh_id(&new_id);
                        if changed {
                            borrowed.set_id(resolved.clone());
                        }
                        self.id = Some(resolved);
                    }
                }
                None => {
                    if self
                        .id
                        .as_ref()
                        .is_some_and(|id| contains_custom(&id.0))
                    {
                        tag_match = false;
                    } else {
                        self.id = None;
                    }
                }
            }
        }
        if tag_match {
            // Another widget with the same custom ID can have taken this
            // one's state, as repeated IDs do in a release build. Start it
            // afresh: diffing it without state would end the application.
            if matches!(self.state, State::None)
                && self.tag != Tag::stateless()
                && let state @ State::Some(_) = borrowed.state()
            {
                self.state = state;
                self.children = borrowed.children();
            }
            borrowed.diff(self);
        } else {
            *self = Self::new(borrowed);
            let borrowed = new.borrow_mut();
            if let Some((resolved, true)) = self.id.as_ref().map(claim_fresh_id)
            {
                borrowed.set_id(resolved.clone());
                self.id = Some(resolved);
            }
            reserve_trees(&self.children);
            borrowed.diff(self);
        }
    }

    /// Reconciles the children of the tree with the provided list of widgets.
    pub fn diff_children<'a, Message, Theme, Renderer>(
        &mut self,
        new_children: &mut [impl BorrowMut<
            dyn Widget<Message, Theme, Renderer> + 'a,
        >],
    ) where
        Renderer: crate::Renderer,
    {
        let _diff_ids = DiffIdsGuard::enter(self);
        let new_ids: Vec<Option<Id>> =
            new_children.iter().map(|c| c.borrow().id()).collect();
        let is_named =
            |id: &Option<Id>| matches!(id, Some(Id(Internal::Custom(_, _))));
        for ((child, new), new_id) in self
            .children
            .iter_mut()
            .zip(new_children.iter())
            .zip(new_ids.iter())
        {
            if !is_named(&child.id)
                && !is_named(new_id)
                && child.tag != new.borrow().tag()
            {
                *child = Self::new(new.borrow());
                reserve_tree(child);
            }
        }
        self.diff_children_custom(
            new_children,
            new_ids,
            |tree, widget| {
                let borrowed: &mut dyn Widget<_, _, _> = widget.borrow_mut();

                tree.diff(borrowed);
            },
            |widget| {
                let borrowed: &dyn Widget<_, _, _> = widget.borrow();
                Self::new(borrowed)
            },
        );
    }

    /// Reconciles the children of the tree with the provided list of widgets using custom
    /// logic both for diffing and creating new widget state.
    pub fn diff_children_custom<T>(
        &mut self,
        new_children: &mut [T],
        new_ids: Vec<Option<Id>>,
        diff: impl Fn(&mut Tree, &mut T),
        new_state: impl Fn(&T) -> Self,
    ) {
        let _diff_ids = DiffIdsGuard::enter(self);
        // Most rows/columns have no named children. Preserve their vector
        // allocation and positional reconciliation without building an index.
        let is_named =
            |id: &Option<Id>| matches!(id, Some(Id(Internal::Custom(_, _))));
        if !new_ids.iter().any(is_named)
            && !self.children.iter().any(|child| is_named(&child.id))
        {
            self.children.truncate(new_children.len());
            let existing_len = self.children.len();
            self.children.extend(
                new_children[existing_len..].iter().map(&new_state),
            );
            reserve_trees(&self.children[existing_len..]);
            if existing_len > 1 && new_children.len() > 1 {
                reserve_moved_old_children(
                    &self.children[..existing_len],
                    &new_ids,
                );
            }
            for (child, new) in self.children.iter_mut().zip(new_children) {
                diff(child, new);
            }
            return;
        }

        // Match by identity, then assemble in the new widget order. Keeping
        // matched children at their old indices can hand a widget its sibling's
        // state after a reorder; truncating first also loses surviving names.
        let mut named: HashMap<String, VecDeque<Tree>> = HashMap::new();
        let mut positional = Vec::with_capacity(self.children.len());
        for child in mem::take(&mut self.children) {
            if let Some(Id(Internal::Custom(_, name))) = &child.id {
                named.entry(name.to_string()).or_default().push_back(child);
                positional.push(None);
            } else {
                positional.push(Some(child));
            }
        }

        self.children = new_children
            .iter()
            .enumerate()
            .map(|(index, new)| {
                let new_id = new_ids.get(index).and_then(Option::as_ref);
                let previous = match new_id {
                    Some(Id(Internal::Custom(_, name))) => named
                        .get_mut(name.as_ref())
                        .and_then(VecDeque::pop_front),
                    _ => positional.get_mut(index).and_then(Option::take),
                };
                match previous {
                    Some(child) => child,
                    None => {
                        let child = new_state(new);
                        reserve_tree(&child);
                        child
                    }
                }
            })
            .collect();

        if new_children.len() > 1 {
            reserve_moved_old_children(&self.children, &new_ids);
        }

        for (child, new) in self.children.iter_mut().zip(new_children) {
            diff(child, new);
        }
    }
}

/// Reconciles the `current_children` with the provided list of widgets using
/// custom logic both for diffing and creating new widget state.
///
/// The algorithm will try to minimize the impact of diffing by querying the
/// `maybe_changed` closure.
pub fn diff_children_custom_with_search<T>(
    current_children: &mut Vec<Tree>,
    new_children: &mut [T],
    diff: impl Fn(&mut Tree, &mut T),
    maybe_changed: impl Fn(usize) -> bool,
    new_state: impl Fn(&T) -> Tree,
) {
    if new_children.is_empty() {
        current_children.clear();
        return;
    }

    if current_children.is_empty() {
        current_children.extend(new_children.iter().map(new_state));
        reserve_trees(current_children);
        return;
    }

    let first_maybe_changed = maybe_changed(0);
    let last_maybe_changed = maybe_changed(current_children.len() - 1);

    if current_children.len() > new_children.len() {
        if !first_maybe_changed && last_maybe_changed {
            current_children.truncate(new_children.len());
        } else {
            let difference_index = if first_maybe_changed {
                0
            } else {
                (1..current_children.len())
                    .find(|&i| maybe_changed(i))
                    .unwrap_or(0)
            };

            let _ = current_children.splice(
                difference_index
                    ..difference_index
                        + (current_children.len() - new_children.len()),
                std::iter::empty(),
            );
        }
    }

    if current_children.len() < new_children.len() {
        let first_maybe_changed = maybe_changed(0);
        let last_maybe_changed = maybe_changed(current_children.len() - 1);

        if !first_maybe_changed && last_maybe_changed {
            let existing_len = current_children.len();
            current_children.extend(
                new_children[existing_len..].iter().map(new_state),
            );
            reserve_trees(&current_children[existing_len..]);
        } else {
            let difference_index = if first_maybe_changed {
                0
            } else {
                (1..current_children.len())
                    .find(|&i| maybe_changed(i))
                    .unwrap_or(0)
            };
            let inserted_len = new_children.len() - current_children.len();

            let _ = current_children.splice(
                difference_index..difference_index,
                new_children[difference_index..difference_index + inserted_len]
                    .iter()
                    .map(new_state),
            );
            reserve_trees(
                &current_children
                    [difference_index..difference_index + inserted_len],
            );
        }
    }

    // TODO: Merge loop with extend logic (?)
    for (child_state, new) in
        current_children.iter_mut().zip(new_children.iter_mut())
    {
        diff(child_state, new);
    }
}

/// The identifier of some widget state.
#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Hash)]
pub struct Tag(any::TypeId);

impl Tag {
    /// Creates a [`Tag`] for a state of type `T`.
    pub fn of<T>() -> Self
    where
        T: 'static,
    {
        Self(any::TypeId::of::<T>())
    }

    /// Creates a [`Tag`] for a stateless widget.
    pub fn stateless() -> Self {
        Self::of::<()>()
    }
}

/// The internal [`State`] of a widget.
pub enum State {
    /// No meaningful internal state.
    None,

    /// Some meaningful internal state.
    Some(Box<dyn Any>),
}

impl State {
    /// Creates a new [`State`].
    pub fn new<T>(state: T) -> Self
    where
        T: 'static,
    {
        State::Some(Box::new(state))
    }

    /// Downcasts the [`State`] to `T` and returns a reference to it.
    ///
    /// # Panics
    /// This method will panic if the downcast fails or the [`State`] is [`State::None`].
    pub fn downcast_ref<T>(&self) -> &T
    where
        T: 'static,
    {
        match self {
            State::None => panic!("Downcast on stateless state"),
            State::Some(state) => {
                state.downcast_ref().expect("Downcast widget state")
            }
        }
    }

    /// Downcasts the [`State`] to `T` and returns a mutable reference to it.
    ///
    /// # Panics
    /// This method will panic if the downcast fails or the [`State`] is [`State::None`].
    pub fn downcast_mut<T>(&mut self) -> &mut T
    where
        T: 'static,
    {
        match self {
            State::None => panic!("Downcast on stateless state"),
            State::Some(state) => {
                state.downcast_mut().expect("Downcast widget state")
            }
        }
    }
}

impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "State::None"),
            Self::Some(_) => write!(f, "State::Some"),
        }
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::*;

    fn reconcile(tree: &mut Tree, entries: &[(Option<&str>, u32)]) {
        let mut entries = entries.to_vec();
        let ids = entries
            .iter()
            .map(|(name, _)| name.map(|name| Id::new(name.to_owned())))
            .collect();
        tree.diff_children_custom(
            &mut entries,
            ids,
            |_, _| {},
            |(name, value)| Tree {
                id: name.map(|name| Id::new(name.to_owned())),
                tag: Tag::of::<u32>(),
                state: State::new(*value),
                ..Tree::empty()
            },
        );
    }

    fn values(tree: &Tree) -> Vec<u32> {
        tree.children
            .iter()
            .map(|child| *child.state.downcast_ref::<u32>())
            .collect()
    }

    #[test]
    fn named_and_positional_children_reassemble_in_widget_order() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(Some("button"), 1), (None, 2)]);
        reconcile(&mut tree, &[(None, 3), (Some("button"), 4)]);
        assert_eq!(values(&tree), [3, 1]);
        reconcile(&mut tree, &[(Some("button"), 5), (None, 6)]);
        assert_eq!(values(&tree), [1, 6]);
    }

    #[test]
    fn removal_keeps_surviving_names_beyond_the_new_length() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(Some("first"), 1), (Some("last"), 2)]);
        reconcile(&mut tree, &[(Some("last"), 3)]);
        assert_eq!(values(&tree), [2]);
    }

    #[test]
    fn insertion_and_reordering_keep_each_named_state() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(Some("first"), 1), (Some("last"), 2)]);
        reconcile(
            &mut tree,
            &[(Some("last"), 3), (Some("new"), 4), (Some("first"), 5)],
        );
        assert_eq!(values(&tree), [2, 4, 1]);
    }

    #[test]
    fn repeated_names_consume_trees_in_order_without_overwriting() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(Some("same"), 1), (Some("same"), 2)]);
        reconcile(
            &mut tree,
            &[(None, 3), (Some("same"), 4), (Some("same"), 5)],
        );
        assert_eq!(values(&tree), [3, 1, 2]);
    }

    #[test]
    fn missing_or_extra_ids_do_not_change_the_number_of_children() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(Some("first"), 1), (None, 2)]);
        let make = |value: &u32| Tree {
            id: None,
            tag: Tag::of::<u32>(),
            state: State::new(*value),
            ..Tree::empty()
        };
        let mut expanded = [10, 20, 30];
        tree.diff_children_custom(
            &mut expanded,
            vec![Some(Id::new("first"))],
            |_, _| {},
            make,
        );
        assert_eq!(values(&tree), [1, 2, 30]);
        let mut shortened = [40];
        tree.diff_children_custom(
            &mut shortened,
            vec![Some(Id::new("first")), Some(Id::new("extra"))],
            |_, _| {},
            make,
        );
        assert_eq!(values(&tree), [1]);
    }

    #[test]
    fn unnamed_fast_path_keeps_storage_and_diffs_new_and_retained_children() {
        let mut tree = Tree::empty();
        tree.children = Vec::with_capacity(8);
        let mut initial = [10_u32, 20];
        let make = |value: &u32| Tree {
            id: None,
            tag: Tag::of::<u32>(),
            state: State::new(*value),
            ..Tree::empty()
        };
        let diff = |child: &mut Tree, _: &mut u32| {
            *child.state.downcast_mut::<u32>() += 1;
        };
        tree.diff_children_custom(&mut initial, vec![None; 2], diff, make);
        assert_eq!(values(&tree), [11, 21]);
        let allocation = tree.children.as_ptr();
        let mut expanded = [100, 200, 30];
        tree.diff_children_custom(&mut expanded, vec![None; 3], diff, make);
        assert_eq!(values(&tree), [12, 22, 31]);
        assert_eq!(tree.children.as_ptr(), allocation);
        let mut shortened = [0];
        tree.diff_children_custom(&mut shortened, vec![None], diff, make);
        assert_eq!(values(&tree), [13]);
        assert_eq!(tree.children.as_ptr(), allocation);
    }

    #[test]
    fn unnamed_children_keep_their_index_and_removed_children_are_dropped() {
        let mut tree = Tree::empty();
        reconcile(&mut tree, &[(None, 1), (None, 2), (Some("gone"), 3)]);
        reconcile(&mut tree, &[(None, 4), (None, 5)]);
        assert_eq!(values(&tree), [1, 2]);
        reconcile(&mut tree, &[]);
        assert!(tree.children.is_empty());
    }

    struct TestRenderer;

    impl crate::Renderer for TestRenderer {
        fn start_layer(&mut self, _bounds: crate::Rectangle) {}
        fn end_layer(&mut self) {}
        fn start_transformation(
            &mut self,
            _transformation: crate::Transformation,
        ) {
        }
        fn end_transformation(&mut self) {}
        fn fill_quad(
            &mut self,
            _quad: crate::renderer::Quad,
            _background: impl Into<crate::Background>,
        ) {
        }
        fn reset(&mut self, _new_bounds: crate::Rectangle) {}
        fn allocate_image(
            &mut self,
            _handle: &crate::image::Handle,
            _callback: impl FnOnce(
                Result<crate::image::Allocation, crate::image::Error>,
            ) + Send
            + 'static,
        ) {
        }
    }

    struct PopoverTag;
    struct TooltipTag;
    struct ButtonTag;
    struct ScrollTag;
    struct RowTag;

    struct TestButton {
        id: Id,
    }

    impl TestButton {
        fn fresh() -> Self {
            Self { id: Id::unique() }
        }

        fn with_id(id: Id) -> Self {
            Self { id }
        }
    }

    impl Widget<(), (), TestRenderer> for TestButton {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<ButtonTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    struct TestTooltip {
        id: Id,
        content: TestButton,
    }

    impl TestTooltip {
        fn new(content: TestButton) -> Self {
            Self {
                id: Id::unique(),
                content,
            }
        }
    }

    impl Widget<(), (), TestRenderer> for TestTooltip {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<TooltipTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn children(&self) -> Vec<Tree> {
            vec![Tree::new(
                &self.content as &dyn Widget<(), (), TestRenderer>,
            )]
        }

        fn diff(&mut self, tree: &mut Tree) {
            let mut children =
                [&mut self.content as &mut dyn Widget<(), (), TestRenderer>];
            tree.diff_children(&mut children);
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    struct TestPopover {
        id: Id,
    }

    impl TestPopover {
        fn fresh() -> Self {
            Self { id: Id::unique() }
        }
    }

    impl Widget<(), (), TestRenderer> for TestPopover {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<PopoverTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(self.id.clone())
        }

        fn set_id(&mut self, id: Id) {
            self.id = id;
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    struct TestScrollable {
        id: Id,
        scrollbar_id: Id,
    }

    impl TestScrollable {
        fn with_id(id: Id) -> Self {
            Self {
                id,
                scrollbar_id: Id::unique(),
            }
        }
    }

    impl Widget<(), (), TestRenderer> for TestScrollable {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<ScrollTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn id(&self) -> Option<Id> {
            Some(Id(Internal::Set(vec![
                self.id.0.clone(),
                self.scrollbar_id.0.clone(),
            ])))
        }

        fn set_id(&mut self, id: Id) {
            if let Id(Internal::Set(list)) = id
                && list.len() == 2
            {
                self.id = Id(list[0].clone());
                self.scrollbar_id = Id(list[1].clone());
            }
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    enum RowItem {
        Popover(TestPopover),
        Tooltip(TestTooltip),
        Scrollable(TestScrollable),
    }

    impl RowItem {
        fn as_widget(&self) -> &dyn Widget<(), (), TestRenderer> {
            match self {
                Self::Popover(popover) => popover,
                Self::Tooltip(tooltip) => tooltip,
                Self::Scrollable(scrollable) => scrollable,
            }
        }

        fn as_widget_mut(&mut self) -> &mut dyn Widget<(), (), TestRenderer> {
            match self {
                Self::Popover(popover) => popover,
                Self::Tooltip(tooltip) => tooltip,
                Self::Scrollable(scrollable) => scrollable,
            }
        }

        fn tooltip_button_id(&self) -> &Id {
            match self {
                Self::Tooltip(tooltip) => &tooltip.content.id,
                _ => panic!("expected tooltip item"),
            }
        }

        fn tooltip_id(&self) -> &Id {
            match self {
                Self::Tooltip(tooltip) => &tooltip.id,
                _ => panic!("expected tooltip item"),
            }
        }

        fn scrollable_id(&self) -> &Id {
            match self {
                Self::Scrollable(scrollable) => &scrollable.id,
                _ => panic!("expected scrollable item"),
            }
        }
    }

    struct TestRow {
        children: Vec<RowItem>,
    }

    impl Widget<(), (), TestRenderer> for TestRow {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<RowTag>()
        }

        fn children(&self) -> Vec<Tree> {
            self.children
                .iter()
                .map(|child| Tree::new(child.as_widget()))
                .collect()
        }

        fn diff(&mut self, tree: &mut Tree) {
            let mut children: Vec<&mut dyn Widget<(), (), TestRenderer>> = self
                .children
                .iter_mut()
                .map(RowItem::as_widget_mut)
                .collect();
            tree.diff_children(&mut children);
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    fn assert_tree_numeric_ids_unique(tree: &Tree) {
        let mut seen = FxHashSet::default();
        let mut stack = vec![tree];
        while let Some(node) = stack.pop() {
            if let Some(id) = &node.id {
                for_each_numeric_id(&id.0, &mut |n| {
                    assert!(
                        seen.insert(n),
                        "duplicate numeric widget ID {n} in state tree"
                    );
                });
            }
            stack.extend(node.children.iter());
        }
    }

    #[test]
    fn removing_leading_sibling_before_stored_unique_does_not_duplicate_ids() {
        let stored = Id::unique();
        let frame1 = TestRow {
            children: vec![
                RowItem::Popover(TestPopover::fresh()),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);

        let neighbor_fresh = Id::unique();
        let mut frame2 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    neighbor_fresh.clone(),
                ))),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);

        assert_eq!(frame2.children[0].tooltip_button_id(), &stored);
        assert_eq!(frame2.children[1].tooltip_button_id(), &neighbor_fresh);
        assert_ne!(
            frame2.children[0].tooltip_button_id(),
            frame2.children[1].tooltip_button_id()
        );
        assert_eq!(tree.children[0].children[0].id, Some(stored));
        assert_eq!(tree.children[1].children[0].id, Some(neighbor_fresh));
        assert_tree_numeric_ids_unique(&tree);
    }

    #[test]
    fn inserting_leading_sibling_before_stored_unique_preserves_owner_without_duplicates()
    {
        let stored = Id::unique();
        let frame1 = TestRow {
            children: vec![RowItem::Tooltip(TestTooltip::new(
                TestButton::with_id(stored.clone()),
            ))],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);

        let inserted_fresh = Id::unique();
        let mut frame2 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    inserted_fresh.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);

        assert_eq!(frame2.children[0].tooltip_button_id(), &inserted_fresh);
        assert_eq!(frame2.children[1].tooltip_button_id(), &stored);
        assert_eq!(tree.children[0].children[0].id, Some(inserted_fresh));
        assert_eq!(tree.children[1].children[0].id, Some(stored));
        assert_tree_numeric_ids_unique(&tree);
    }

    #[test]
    fn shifting_stored_unique_across_same_length_siblings_preserves_owner() {
        let stored = Id::unique();
        // Mismatched-tag later sibling becomes Tooltip(Button(stored)).
        let frame1 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Popover(TestPopover::fresh()),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);
        let fresh = Id::unique();
        let mut frame2 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    fresh.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);
        assert_eq!(frame2.children[0].tooltip_button_id(), &fresh);
        assert_eq!(frame2.children[1].tooltip_button_id(), &stored);
        assert_tree_numeric_ids_unique(&tree);

        // Moving stored left into an existing same-tag slot also keeps stored.
        let fresh2 = Id::unique();
        let mut frame3 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    fresh2.clone(),
                ))),
            ],
        };
        tree.diff(&mut frame3 as &mut dyn Widget<(), (), TestRenderer>);
        assert_eq!(frame3.children[0].tooltip_button_id(), &stored);
        assert_eq!(frame3.children[1].tooltip_button_id(), &fresh2);
        assert_tree_numeric_ids_unique(&tree);
    }

    #[test]
    fn wrapped_custom_widget_moving_out_never_stamps_custom_onto_anonymous_neighbor()
    {
        for extract_named in [false, true] {
            NAMED.with(|named| named.borrow_mut().clear());
            let frame1 = TestRow {
                children: vec![
                    RowItem::Popover(TestPopover::fresh()),
                    RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                        Id::new("wrapped-action"),
                    ))),
                    RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
                ],
            };
            let mut tree =
                Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);
            if extract_named {
                NAMED.with(|named| *named.borrow_mut() = tree.take_all_named());
            }

            let mut frame2 = TestRow {
                children: vec![
                    RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                        Id::new("wrapped-action"),
                    ))),
                    RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
                ],
            };
            tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);
            NAMED.with(|named| named.borrow_mut().clear());

            assert!(matches!(
                frame2.children[0].tooltip_button_id(),
                Id(Internal::Custom(_, name)) if name == "wrapped-action"
            ));
            assert!(matches!(
                frame2.children[1].tooltip_button_id(),
                Id(Internal::Unique(_))
            ));
            assert!(matches!(
                tree.children[1].children[0].id,
                Some(Id(Internal::Unique(_)))
            ));
            assert_tree_numeric_ids_unique(&tree);

            // Subsequent take_all_named must see only one "wrapped-action".
            let extracted = tree.take_all_named();
            assert_eq!(extracted.len(), 1);
            assert!(extracted.contains_key("wrapped-action"));
        }
    }

    #[test]
    fn anonymous_widgets_preserve_stable_unique_ids_across_unchanged_frames() {
        let frame1 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
            ],
        };
        let expected_tip_0 = frame1.children[0].tooltip_id().clone();
        let expected_btn_0 = frame1.children[0].tooltip_button_id().clone();
        let expected_tip_1 = frame1.children[1].tooltip_id().clone();
        let expected_btn_1 = frame1.children[1].tooltip_button_id().clone();

        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);
        let mut frame2 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);

        assert_eq!(frame2.children[0].tooltip_id(), &expected_tip_0);
        assert_eq!(frame2.children[0].tooltip_button_id(), &expected_btn_0);
        assert_eq!(frame2.children[1].tooltip_id(), &expected_tip_1);
        assert_eq!(frame2.children[1].tooltip_button_id(), &expected_btn_1);
        assert_tree_numeric_ids_unique(&tree);
    }

    #[test]
    fn set_ids_do_not_duplicate_stored_unique_or_leak_custom_onto_anonymous_sibling()
    {
        let stored_scroll = Id::unique();
        let frame1 = TestRow {
            children: vec![
                RowItem::Popover(TestPopover::fresh()),
                RowItem::Scrollable(TestScrollable::with_id(
                    stored_scroll.clone(),
                )),
                RowItem::Scrollable(TestScrollable::with_id(Id::new(
                    "named-scroll",
                ))),
                RowItem::Scrollable(TestScrollable::with_id(Id::unique())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);

        let mut frame2 = TestRow {
            children: vec![
                RowItem::Scrollable(TestScrollable::with_id(
                    stored_scroll.clone(),
                )),
                RowItem::Scrollable(TestScrollable::with_id(Id::new(
                    "named-scroll",
                ))),
                RowItem::Scrollable(TestScrollable::with_id(Id::unique())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);

        assert_eq!(frame2.children[0].scrollable_id(), &stored_scroll);
        assert!(matches!(
            frame2.children[1].scrollable_id(),
            Id(Internal::Custom(_, name)) if name == "named-scroll"
        ));
        assert!(matches!(
            frame2.children[2].scrollable_id(),
            Id(Internal::Unique(_))
        ));
        assert_ne!(
            frame2.children[2].scrollable_id(),
            &stored_scroll
        );
        assert_tree_numeric_ids_unique(&tree);
    }

    struct IdlessTooltipTag;

    /// Matches `iced_widget::Tooltip`, which returns `None` from `Widget::id()`
    /// while wrapping a child button carrying an `Id`.
    struct IdlessTooltip {
        content: TestButton,
    }

    impl IdlessTooltip {
        fn new(content: TestButton) -> Self {
            Self { content }
        }
    }

    impl Widget<(), (), TestRenderer> for IdlessTooltip {
        fn size(&self) -> crate::Size<crate::Length> {
            crate::Size::new(crate::Length::Shrink, crate::Length::Shrink)
        }

        fn tag(&self) -> Tag {
            Tag::of::<IdlessTooltipTag>()
        }

        fn state(&self) -> State {
            State::new(0_u32)
        }

        fn children(&self) -> Vec<Tree> {
            vec![Tree::new(
                &self.content as &dyn Widget<(), (), TestRenderer>,
            )]
        }

        fn diff(&mut self, tree: &mut Tree) {
            let mut children =
                [&mut self.content as &mut dyn Widget<(), (), TestRenderer>];
            tree.diff_children(&mut children);
        }

        fn layout(
            &mut self,
            _tree: &mut Tree,
            _renderer: &TestRenderer,
            _limits: &crate::layout::Limits,
        ) -> crate::layout::Node {
            crate::layout::Node::new(crate::Size::ZERO)
        }

        fn draw(
            &self,
            _tree: &Tree,
            _renderer: &mut TestRenderer,
            _theme: &(),
            _style: &crate::renderer::Style,
            _layout: crate::Layout<'_>,
            _cursor: crate::mouse::Cursor,
            _viewport: &crate::Rectangle,
        ) {
        }
    }

    #[test]
    fn prepending_before_two_same_tag_wrapped_siblings_prevents_duplicates() {
        let stored = Id::unique();
        let frame1 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
            ],
        };
        let mut tree = Tree::new(&frame1 as &dyn Widget<(), (), TestRenderer>);

        let mut frame2 = TestRow {
            children: vec![
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
                RowItem::Tooltip(TestTooltip::new(TestButton::with_id(
                    stored.clone(),
                ))),
                RowItem::Tooltip(TestTooltip::new(TestButton::fresh())),
            ],
        };
        tree.diff(&mut frame2 as &mut dyn Widget<(), (), TestRenderer>);

        let ids: FxHashSet<&Id> = frame2
            .children
            .iter()
            .map(RowItem::tooltip_button_id)
            .collect();
        assert_eq!(ids.len(), 3, "every wrapped button must have a distinct ID");
        assert_tree_numeric_ids_unique(&tree);
    }

    #[test]
    fn direct_diff_children_and_idless_wrapper_prevent_duplicate_ids() {
        // Exercises direct `Tree::diff_children` outside an enclosing
        // `Tree::diff` (e.g. widgets that reconcile children in `layout()`)
        // with an ID-less wrapper (`Widget::id() == None`), matching
        // `iced_widget::Tooltip`.
        let stored = Id::unique();
        let mut tree = Tree::empty();
        let mut pop = TestPopover::fresh();
        let mut tip1 = IdlessTooltip::new(TestButton::with_id(stored.clone()));
        let mut tip2 = IdlessTooltip::new(TestButton::fresh());
        let mut frame1: Vec<&mut dyn Widget<(), (), TestRenderer>> =
            vec![&mut pop, &mut tip1, &mut tip2];
        tree.diff_children(&mut frame1);

        // Leading mismatched-tag removal preserves stored owner with no dupes.
        let neighbor = Id::unique();
        let mut next1 = IdlessTooltip::new(TestButton::with_id(stored.clone()));
        let mut next2 =
            IdlessTooltip::new(TestButton::with_id(neighbor.clone()));
        let mut frame2: Vec<&mut dyn Widget<(), (), TestRenderer>> =
            vec![&mut next1, &mut next2];
        tree.diff_children(&mut frame2);

        assert_eq!(next1.content.id, stored);
        assert_eq!(next2.content.id, neighbor);
        assert_tree_numeric_ids_unique(&tree);

        // Prepending before two same-tag ID-less wrappers prevents duplicates.
        let mut p1 = IdlessTooltip::new(TestButton::fresh());
        let mut p2 = IdlessTooltip::new(TestButton::with_id(stored.clone()));
        let mut p3 = IdlessTooltip::new(TestButton::fresh());
        let mut frame3: Vec<&mut dyn Widget<(), (), TestRenderer>> =
            vec![&mut p1, &mut p2, &mut p3];
        tree.diff_children(&mut frame3);

        let ids: FxHashSet<&Id> =
            [&p1.content.id, &p2.content.id, &p3.content.id]
                .into_iter()
                .collect();
        assert_eq!(ids.len(), 3);
        assert_tree_numeric_ids_unique(&tree);
    }
}
