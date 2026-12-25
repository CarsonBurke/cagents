//! What this window hands to its next process, whatever ends this one: an
//! update that replaces it, a crash or a kill. See
//! [`Carried`](cagents_window_store::Carried) for how it is kept.
//!
//! Each kind of state is a facet with one owner in the code, a struct whose
//! fields are named and optional, because the process that reads it can be an
//! older or a newer version. An owner hands its value over whenever it may
//! have changed, from [`Cagents::carry_changes`]; the same value again costs
//! no write, but making it does cost the UI thread, so an owner looks first at
//! whether anything of its own moved.

use super::*;
use cagents_window_store::{Carried, CarriedKey, CarriedState};

mod looks;
mod typed;

/// Every facet this version keeps up to date. A facet that isn't listed is
/// marked as missed when this version opens the window.
const FACETS: &[&str] = &[];

#[derive(Default)]
pub(super) struct State {
    /// `None` in a window that keeps no state, and where the file can't be
    /// used: the window's own store then has what it had before.
    store: Option<Carried>,
    /// What the process before this one left, until its owner takes it.
    found: CarriedState,
}

impl State {
    /// Opens what the window of `database` carries.
    pub(super) fn open(database: &Path) -> Self {
        match Carried::open(database, FACETS) {
            Ok((store, found)) => Self {
                store: Some(store),
                found,
            },
            Err(error) => {
                tracing::error!(%error, "this window can't keep its latest changes apart");
                Self::default()
            }
        }
    }

    /// Hands `value` over, or that there is none any more.
    fn set<T: serde::Serialize>(&self, key: CarriedKey, facet: &'static str, value: Option<&T>) {
        if let Some(store) = &self.store {
            match value {
                Some(value) => store.keep(key, facet, value),
                None => store.forget(key, facet),
            }
        }
    }

    /// Whether everything handed over so far is on disk, waiting for it at
    /// most `limit`.
    pub(super) fn flush(&self, limit: Duration) -> bool {
        self.store.as_ref().is_none_or(|store| store.flush(limit))
    }
}

impl Cagents {
    /// Puts back what the process before this one left, once the window's own
    /// store has been restored: it is the same or newer.
    pub(super) fn restore_carried(&mut self) -> Task<Message> {
        self.restore_typed();
        self.restore_looks()
    }

    /// Hands over what the update just made may have changed. Runs after every
    /// update, so it must cost nothing when nothing of it moved.
    pub(super) fn carry_changes(&mut self) {
        if self.carried.store.is_none() {
            return;
        }
        self.carry_typed();
        self.carry_looks();
    }
}
