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
use cagents_window_store::{Carried, CarriedKey, CarriedState, StateStore};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::{rc::Rc, sync::Weak};

mod typed;

/// Every facet this version keeps up to date. A facet that isn't listed is
/// marked as missed when this version opens the window.
const FACETS: &[&str] = &[typed::UNSENT, typed::UNSENT_ASIDE];

/// How much of a text that gave way is kept.
const ASIDE_BYTES: usize = 1 << 20;

/// What a person typed and never sent, and that gave way to something written
/// later although nothing else has it. Nothing shows it, but it isn't gone
/// before it is as old as a closed chat's draft may get.
#[derive(Serialize, Deserialize)]
struct Aside<T> {
    /// See [`cagents_window_store::Carried`].
    draft: bool,
    gave_way_at_unix_ms: i64,
    text: T,
}

#[derive(Default)]
pub(super) struct State {
    /// `None` in a window that keeps no state, and where the file can't be
    /// used: the window's own store then has what it had before.
    store: Option<Rc<Carried>>,
    /// What each snapshot says instead where the file could be read and nothing
    /// more.
    later: Option<u64>,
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
            later: found.later().filter(|_| opened.is_err()),
            store: opened.ok().map(Rc::new),
            found,
            ..Self::default()
        }
    }

    /// Hands `value` over, or that there is none any more.
    fn set<T: Serialize>(&self, key: CarriedKey, facet: &'static str, value: Option<&T>) {
        if let Some(store) = &self.store {
            match value {
                Some(value) => store.keep(key, facet, value),
                None => store.forget(key, facet),
            }
        }
    }

    /// Keeps `text` under `facet` in place of what gave way there before. The
    /// log gets to know that it did, but not what it says.
    fn set_aside<T: Serialize>(&self, key: CarriedKey, facet: &'static str, text: &T) {
        let aside = Aside {
            draft: true,
            gave_way_at_unix_ms: unix_millis(),
            text,
        };
        let bytes = serde_json::to_vec(&aside).map_or(0, |json| json.len());
        let kept = bytes <= ASIDE_BYTES && self.store.is_some();
        tracing::warn!(facet, bytes, kept, "unsent text gave way to later text");
        if kept {
            self.set(key, facet, Some(&aside));
        }
    }

    /// Drops what gave way under `facet` too long ago.
    fn forget_old_aside(&mut self, key: CarriedKey, facet: &'static str) {
        if let Some((aside, _)) = self.found.take::<Aside<IgnoredAny>>(key, facet)
            && unix_millis().saturating_sub(aside.gave_way_at_unix_ms)
                > crate::model::KeptChatDraft::RETENTION_MS
        {
            self.set::<()>(key, facet, None);
        }
    }

    /// Has `snapshot`, about to be saved, say which changes it has: all that
    /// were handed over. One that nothing changed keeps what it said, as
    /// saying more would only copy it.
    pub(super) fn mark(&mut self, snapshot: &mut Arc<WorkspaceState>) {
        let changes = (self.store.as_ref())
            .map(|store| store.changes())
            .or(self.later);
        if let Some(changes) = changes
            && !self.marked.ptr_eq(&Arc::downgrade(snapshot))
        {
            Arc::make_mut(snapshot).carried = Some(changes);
            self.marked = Arc::downgrade(snapshot);
        }
    }

    #[cfg(test)]
    fn flush(&self) -> bool {
        (self.store.as_ref()).is_some_and(|store| store.flush(Duration::from_secs(5)))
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
        store.release();
    }
}
