//! What this window hands to its next process, whatever ends this one: an
//! update that replaces it, a crash or a kill. See
//! [`Carried`](cagents_window_store::Carried) for how it is kept.
//!
//! Each kind of state is a facet with one owner in the code, a struct whose
//! fields are named and optional, because the process that reads it can be an
//! older or a newer version. An owner hands its value over whenever it may
//! have changed, from [`Cagents::carry_changes`]; the same value again costs
//! no write, but making it does cost the UI thread, so an owner looks first at
//! whether anything of its own moved. Everything one update hands over reaches
//! the disk together.

use super::*;
use cagents_window_store::{Carried, CarriedBarrier, CarriedKey, CarriedState, StateStore};
use std::{rc::Rc, sync::Weak};

mod looks;
mod typed;

/// Every facet this version keeps up to date. A facet that isn't listed is
/// marked as missed when this version opens the window.
const FACETS: &[&str] = &[typed::DRAFT, typed::PANE, typed::KEPT, typed::UNSENT];

#[derive(Default)]
pub(super) struct State {
    /// `None` in a window that keeps no state, and where the file can't be
    /// used: the window's own store then has what it had before.
    store: Option<Rc<Carried>>,
    /// What the process before this one left, until its owner takes it.
    found: CarriedState,
    /// The last snapshot of the window that says which changes it has.
    marked: Weak<WorkspaceState>,
    typed: typed::Typed,
}

impl State {
    /// Opens what the window that saves `workspace` in `store` carries.
    pub(super) fn open(store: &StateStore, workspace: crate::model::WorkspaceId) -> Self {
        let (opened, found) = Carried::open(store, workspace, FACETS);
        if let Err(error) = &opened {
            tracing::error!(%error, "this window can't keep its latest changes apart");
        }
        Self {
            store: opened.ok().map(Rc::new),
            found,
            ..Self::default()
        }
    }

    /// Has `snapshot`, about to be saved, say which changes it has: all that
    /// were handed over. One that nothing changed keeps what it said, as
    /// saying more would only copy it.
    pub(super) fn mark(&mut self, snapshot: &mut Arc<WorkspaceState>) {
        if let Some(store) = &self.store
            && !self.marked.ptr_eq(&Arc::downgrade(snapshot))
        {
            Arc::make_mut(snapshot).carried = Some(store.changes());
            self.marked = Arc::downgrade(snapshot);
        }
    }

    /// What a task waits with for what was handed over by then to be on disk.
    /// A task that an update returns starts after its
    /// [`Cagents::carry_changes`].
    pub(super) fn barrier(&self) -> Option<CarriedBarrier> {
        self.store.as_ref().map(|store| store.barrier())
    }
}

impl Cagents {
    /// Hands over what the update just made may have changed. Runs after every
    /// update, so it must cost nothing when nothing of it moved.
    pub(super) fn carry_changes(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        store.hold();
        self.carry_typed();
        self.carry_looks();
        store.release();
    }
}
