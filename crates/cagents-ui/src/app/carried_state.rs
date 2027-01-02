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
use serde::{Deserialize, Serialize};
use std::{rc::Rc, sync::Weak};

mod attachments;
mod chats;
mod editors;
mod last_runs;
mod looks;
mod open;
mod places;
mod terminals;
mod typed;
mod window;

pub(super) use chats::kept_draft_prompt;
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
    last_runs::LAST_RUN,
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
    open::PROJECT_PAGE,
];

/// Those of them that hold what a person typed and hasn't sent.
const UNSENT: &[&str] = &[chats::DRAFT, chats::KEPT, typed::UNSENT];
/// Those of them that hold what the window saves separately as its view.
const VIEW_FACETS: &[&str] = &[window::VIEW, window::STRIP];
/// Those of them that only say how things stood on screen: what was scrolled
/// where, unfolded or searched for, what had the keyboard, and what the agents
/// ran with. Each message that arrives and each scroll can change them. A power
/// cut may take the last half minute of them.
///
/// [`editors::PLACE`] isn't one: the window's store has it too, so a save has to
/// count it, or an older one here would win over the one that was saved.
const PLACES: &[&str] = &[
    window::STRIP,
    places::PLACES,
    looks::PLACES,
    looks::LOOK,
    looks::ROWS,
    last_runs::LAST_RUN,
    terminals::LOOK,
];

/// How much of a text that gave way is kept.
const ASIDE_BYTES: usize = 1 << 20;

/// What a person typed and never sent, and that gave way to something written
/// later although nothing else has it. It stays offered where they typed it
/// until it is used, replaced, or is as old as a closed chat's draft may get.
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
    last_runs: last_runs::LastRuns,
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
        match &opened {
            Ok(carried) => carried.sync_later(PLACES),
            Err(error) => {
                tracing::error!(%error, "this window can't keep its latest changes apart");
            }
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
    /// log gets to know that it did, but not what it says. Returns when it
    /// gave way if it fits within [`ASIDE_BYTES`].
    fn set_aside<T: Serialize>(
        &mut self,
        key: CarriedKey,
        facet: &'static str,
        text: &T,
    ) -> Option<i64> {
        let gave_way_at_unix_ms = unix_millis();
        let aside = Aside {
            draft: true,
            gave_way_at_unix_ms,
            text,
        };
        let bytes = serde_json::to_vec(&aside).map_or(0, |json| json.len());
        let short = bytes <= ASIDE_BYTES;
        let kept = short && self.store.is_some();
        tracing::warn!(facet, bytes, kept, "unsent text gave way to later text");
        if short {
            self.set(key, facet, Some(&aside));
            self.aside = (self.store.as_ref()).map_or(u64::MAX, |store| store.changes());
            Some(gave_way_at_unix_ms)
        } else {
            None
        }
    }

    /// Rewrites an existing aside facet with its remaining items, keeping when
    /// it originally gave way.
    fn rewrite_aside<T: Serialize>(
        &self,
        key: CarriedKey,
        facet: &'static str,
        gave_way_at_unix_ms: i64,
        text: &T,
    ) {
        let aside = Aside {
            draft: true,
            gave_way_at_unix_ms,
            text,
        };
        if serde_json::to_vec(&aside).is_ok_and(|json| json.len() <= ASIDE_BYTES) {
            self.set(key, facet, Some(&aside));
        }
    }

    /// Takes what gave way under `facet`, dropping it if it is too old. A
    /// valid entry stays in the file until it is recovered, replaced, or
    /// expires.
    fn take_aside<T: serde::de::DeserializeOwned>(
        &mut self,
        key: CarriedKey,
        facet: &'static str,
    ) -> Option<Aside<T>> {
        let (aside, _) = self.found.take::<Aside<serde_json::Value>>(key, facet)?;
        if unix_millis().saturating_sub(aside.gave_way_at_unix_ms)
            > crate::model::KeptChatDraft::RETENTION_MS
        {
            self.set::<()>(key, facet, None);
            return None;
        }
        let text = match serde_json::from_value(aside.text) {
            Ok(text) => text,
            Err(error) => {
                let (line, column) = (error.line(), error.column());
                tracing::warn!(facet, line, column, "could not read an aside value");
                return None;
            }
        };
        Some(Aside {
            draft: aside.draft,
            gave_way_at_unix_ms: aside.gave_way_at_unix_ms,
            text,
        })
    }

    fn has_any_aside(&self) -> bool {
        self.has_chat_asides() || self.has_typed_aside()
    }

    /// Has `snapshot`, about to be saved, say which changes it has: all that
    /// were handed over, not counting [`PLACES`]. One that nothing changed
    /// keeps what it said, as saying more would only copy it, unless something
    /// was typed and is gone again since.
    pub(super) fn mark(&mut self, snapshot: &mut Arc<WorkspaceState>) {
        let (changes, typed, kept_aside) = match &self.store {
            Some(store) => (
                Some(store.counted()),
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

    /// Which change to the window's view a save of it made now has, or `None`
    /// when this window carries nothing.
    pub(super) fn view_changes(&self) -> Option<u64> {
        match &self.store {
            Some(store) => Some(store.last_change(VIEW_FACETS)),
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
        self.restore_last_runs();
        self.restore_terminals();
    }

    /// Goes on with what waited for what this update brought: chats that are
    /// shown now, terminals whose grid has arrived, the accounts and projects,
    /// or the daemon.
    pub(super) fn take_up_carried(&mut self) -> Option<Task<Message>> {
        self.take_up_terminals();
        self.take_up_last_runs();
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

    /// Offers older unsent text that gave way to a later save in the places
    /// where the person typed it, without a notice or a question at start.
    pub(in crate::app) fn restore_aside_drafts(&mut self) {
        for (card, prompt) in self.carried.open_draft_asides(&self.durable.cards) {
            self.chat_ui.restore_aside(card, prompt);
        }
        if let Some(aside) = self.carried.unsent_aside() {
            self.quick_chat.restore_aside(aside.chat.clone());
            self.merge_pull_request
                .restore_aside_messages(aside.merges.clone());
        }
    }

    /// Forgets aside entries that the reader has edited or sent from composer
    /// history.
    fn forget_consumed_asides(&mut self) {
        if !self.carried.has_any_aside() {
            return;
        }
        let quick_card = self.quick_chat.draft_card();
        let quick_sent = self.quick_chat.sent_card();
        let mut consumed = Vec::new();
        for (&card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime {
                let prompts = runtime.take_consumed_aside();
                if !prompts.is_empty() {
                    consumed.push((card, runtime.session.clone(), prompts));
                }
            }
        }
        consumed.extend(self.chat_ui.take_parked_consumed_aside());
        for (card, session, prompts) in consumed {
            for prompt in prompts {
                self.carried.forget_consumed_chat_aside(
                    card,
                    &session,
                    &self.durable.cards,
                    &prompt,
                );
                if (quick_card == Some(card) || quick_sent == Some(card))
                    && self.carried.forget_consumed_quick_chat_aside(&prompt)
                {
                    self.quick_chat.clear_aside();
                }
            }
        }
    }

    /// Hands over what the update just made may have changed. Runs after every
    /// update, so it must cost nothing when nothing of it moved.
    pub(super) fn carry_changes(&mut self) {
        let Some(store) = self.carried.store.clone() else {
            self.forget_consumed_asides();
            return;
        };
        store.hold();
        self.forget_consumed_asides();
        self.carry_chats();
        self.carry_attachments();
        self.carry_typed();
        self.carry_editor_places();
        self.carry_view();
        self.carry_looks();
        self.carry_last_runs();
        self.carry_terminals();
        self.carry_open();
        store.release();
    }
}
