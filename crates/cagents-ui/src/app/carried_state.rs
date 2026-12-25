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
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::{rc::Rc, sync::Weak};

mod attachments;
mod chats;
mod editors;
mod looks;
mod open;
mod places;
mod terminals;
mod typed;
mod window;

pub(super) use terminals::KeptTerminalFind;

/// Every facet this version keeps up to date. A facet that isn't listed is
/// marked as missed when this version opens the window.
const FACETS: &[&str] = &[
    attachments::ATTACHMENTS,
    attachments::QUICK_CHAT,
    chats::DRAFT,
    chats::DRAFT_ASIDE,
    chats::PANE,
    chats::KEPT,
    chats::KEPT_ASIDE,
    typed::UNSENT,
    typed::UNSENT_ASIDE,
    editors::PLACE,
    window::VIEW,
    window::STRIP,
    places::PLACES,
    looks::PLACES,
    looks::LOOK,
    looks::ROWS,
    terminals::LOOK,
    open::CLONE,
    open::FILES,
    open::WORKTREE,
    open::PULL_REQUEST,
    open::RESUME,
    open::QUICK_CHAT,
    open::RENAME,
    open::PALETTE,
    open::AUTOMATIONS,
];

/// Those of them that hold what a person typed and hasn't sent.
const UNSENT: &[&str] = &[chats::DRAFT, chats::KEPT, typed::UNSENT];
/// Those of them that hold what the window saves separately as its view.
const VIEW_FACETS: &[&str] = &[window::VIEW, window::STRIP];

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
    ///
    /// What is drawn holds on to it weakly, to hand over what moves without a
    /// message.
    store: Option<Rc<Carried>>,
    /// What each snapshot says instead where the file could be read and nothing
    /// more.
    later: Option<u64>,
    /// What a save of the window's view says instead where the file could be
    /// read and nothing more.
    view_later: Option<u64>,
    /// What the process before this one left, until its owner takes it.
    found: CarriedState,
    /// Which change put something [aside](Aside) last, or one that never comes
    /// where it can't be kept. A snapshot saved before that is on disk says
    /// nothing of what it has, so that the next process puts it aside again.
    aside: u64,
    /// The last snapshot of the window that says which changes it has.
    marked: Weak<WorkspaceState>,
    attachments: attachments::Attachments,
    chats: chats::Chats,
    typed: typed::Typed,
    /// Where the editors were when that was last handed over.
    editor_places: HashMap<CardId, crate::model::RepositoryNavigation>,
    looks: looks::Looks,
    terminals: terminals::Terminals,
    /// What [`Cagents::window_view_stamp`] was when the window's view was last
    /// handed over.
    view: Option<u64>,
    strip: Option<window::Strip>,
    /// What [`Cagents::open_state_stamp`] was when what is open in the window
    /// was last handed over.
    open: Option<u64>,
    /// Where the lists and the keyboard were, until they are there again.
    places: crate::interaction::OwedPlaces,
    #[cfg(test)]
    last_view: Option<serde_json::Value>,
    #[cfg(test)]
    last_open: Option<serde_json::Value>,
    #[cfg(test)]
    open_writes: usize,
}

impl State {
    /// Opens what the window that saves `workspace` in `store` carries.
    pub(super) fn open(store: &StateStore, workspace: crate::model::WorkspaceId) -> Self {
        let (opened, found) = Carried::open_with_view_facets(store, workspace, FACETS, VIEW_FACETS);
        if let Err(error) = &opened {
            tracing::error!(%error, "this window can't keep its latest changes apart");
        }
        Self {
            later: found.later().filter(|_| opened.is_err()),
            view_later: found.view_later().filter(|_| opened.is_err()),
            store: opened.ok().map(Rc::new),
            found,
            attachments: attachments::Attachments::beside(store),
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
    fn set_aside<T: Serialize>(&mut self, key: CarriedKey, facet: &'static str, text: &T) {
        let aside = Aside {
            draft: true,
            gave_way_at_unix_ms: unix_millis(),
            text,
        };
        let bytes = serde_json::to_vec(&aside).map_or(0, |json| json.len());
        let short = bytes <= ASIDE_BYTES;
        let kept = short && self.store.is_some();
        tracing::warn!(facet, bytes, kept, "unsent text gave way to later text");
        if short {
            self.set(key, facet, Some(&aside));
            self.aside = (self.store.as_ref()).map_or(u64::MAX, |store| store.changes());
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
    /// saying more would only copy it, unless something was typed and is gone
    /// again since.
    pub(super) fn mark(&mut self, snapshot: &mut Arc<WorkspaceState>) {
        let (changes, typed, kept_aside) = match &self.store {
            Some(store) => (
                Some(store.changes()),
                store.last_change(UNSENT),
                store.has_written(self.aside),
            ),
            None => (self.later, 0, self.aside == 0),
        };
        if let Some(changes) = changes
            && kept_aside
            && (!self.marked.ptr_eq(&Arc::downgrade(snapshot))
                || snapshot.carried.is_none_or(|had| had < typed))
        {
            Arc::make_mut(snapshot).carried = Some(changes);
            self.marked = Arc::downgrade(snapshot);
        }
    }

    /// Which change a save of the window's view made now has, or `None` when
    /// this window carries nothing.
    pub(super) fn view_changes(&self) -> Option<u64> {
        match &self.store {
            Some(store) => Some(store.changes()),
            None => self.view_later,
        }
    }

    /// What a task waits with for what was handed over by then to be on disk.
    /// A task that an update returns starts after its
    /// [`Cagents::carry_changes`].
    pub(super) fn barrier(&self) -> Option<CarriedBarrier> {
        self.store.as_ref().map(|store| store.barrier())
    }

    #[cfg(test)]
    pub(super) fn flush(&self) -> bool {
        (self.store.as_ref()).is_some_and(|store| store.flush(Duration::from_secs(5)))
    }
}

impl Cagents {
    /// Takes over what the process before this one left of how the window
    /// looked, once the window's own store has been restored.
    pub(super) fn restore_carried(&mut self) {
        self.carried.restore_places();
        self.restore_looks();
        self.restore_terminals();
    }

    /// Goes on with what waited for what this update brought: chats that are
    /// shown now, terminals whose grid has arrived, the accounts and projects,
    /// or the daemon.
    pub(super) fn take_up_carried(&mut self) -> Option<Task<Message>> {
        self.take_up_terminals();
        let tasks: Vec<_> = [
            self.take_up_looks(),
            self.relist_resume(),
            self.return_to_automations(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!tasks.is_empty()).then(|| Task::batch(tasks))
    }

    /// Hands over what the update just made may have changed. Runs after every
    /// update, so it must cost nothing when nothing of it moved.
    pub(super) fn carry_changes(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            return;
        };
        store.hold();
        self.carry_chats();
        self.carry_attachments();
        self.carry_typed();
        self.carry_editor_places();
        self.carry_view();
        self.carry_looks();
        self.carry_terminals();
        self.carry_open();
        store.release();
    }
}
