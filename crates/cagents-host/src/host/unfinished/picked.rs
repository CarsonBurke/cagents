//! The permission mode somebody picked for each conversation: the person in
//! any window, on a phone or in the CLI, or an agent that may. What a provider
//! reports says nothing about where a mode came from, so a project that is off
//! leaves only one that was picked as it is.
//!
//! Picking alone puts a mode here. It stays through whatever ends the process,
//! and goes once the provider is seen in another mode. Planning is the
//! exception: it is left again for a mode, and only that one tells.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    agent::Provider,
    chat::{
        Session,
        permission_mode::{PLAN, meaning},
    },
    model::TerminalId,
};

/// What was picked for one conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::host) struct Pick {
    /// The mode it was seen in since.
    had: Option<String>,
    /// One picked after that, which it wasn't seen in yet.
    asked: Option<String>,
    /// The process it was seen in `had` in. Another may start in the mode the
    /// conversation was launched with, which tells nothing. Not saved.
    had_in: Option<uuid::Uuid>,
    /// Whether it was seen without `asked` before: its provider can refuse
    /// one. Not saved.
    waited: bool,
    /// Tells it from an earlier pick of the same mode. Not saved.
    number: u64,
}

impl Pick {
    pub(super) fn saved(had: Option<String>, asked: Option<String>) -> Self {
        Self {
            had,
            asked,
            ..Self::default()
        }
    }

    /// What is saved of it.
    pub(super) fn to_save(&self) -> (Option<&str>, Option<&str>) {
        (self.had.as_deref(), self.asked.as_deref())
    }
}

/// By the ID the conversation has with its provider, and by its chat's until
/// it has one.
#[derive(Debug, Default)]
pub(super) struct Modes {
    picks: BTreeMap<String, Pick>,
    unwritten: BTreeSet<String>,
    /// The [number](Pick::number) of the last one.
    picked: u64,
}

/// The names `session`'s conversation can have here, the lasting one first.
fn names(session: &Session) -> impl Iterator<Item = String> {
    let conversation = session.launch.session_id.clone();
    conversation.into_iter().chain([session.id.to_string()])
}

fn same(provider: Provider, picked: Option<&str>, mode: &str) -> bool {
    picked.is_some_and(|picked| meaning(provider, picked) == meaning(provider, mode))
}

impl Modes {
    pub(super) fn restored(picks: BTreeMap<String, Pick>) -> Self {
        Self {
            picks,
            ..Self::default()
        }
    }

    pub(super) fn is_written(&self) -> bool {
        self.unwritten.is_empty()
    }

    pub(super) fn take_unwritten(&mut self) -> Vec<(String, Option<Pick>)> {
        std::mem::take(&mut self.unwritten)
            .into_iter()
            .map(|conversation| {
                let pick = self.picks.get(&conversation).cloned();
                (conversation, pick)
            })
            .collect()
    }

    pub(super) fn write_again(&mut self, conversations: impl Iterator<Item = String>) {
        self.unwritten.extend(conversations);
    }

    fn put(&mut self, conversation: &str, pick: Option<Pick>) {
        let before = self.picks.get(conversation);
        if before.map(Pick::to_save) != pick.as_ref().map(Pick::to_save) {
            self.unwritten.insert(conversation.to_owned());
        }
        match pick {
            Some(pick) => self.picks.insert(conversation.to_owned(), pick),
            None => self.picks.remove(conversation),
        };
    }

    /// What was picked for `chat` before its provider named the conversation
    /// goes on under that name, unless another was picked there since.
    fn named(&mut self, chat: TerminalId, conversation: &str) {
        let chat = chat.to_string();
        if conversation != chat
            && let Some(pick) = self.picks.get(&chat).cloned()
        {
            self.put(&chat, None);
            let since = self.picks.get(conversation);
            if since.is_none_or(|since| since.number < pick.number) {
                self.put(conversation, Some(pick));
            }
        }
    }

    /// Returns what it takes the place of.
    fn pick(&mut self, conversation: &str, mode: &str) -> Option<Pick> {
        let before = self.picks.get(conversation).cloned();
        // The one it had before planning is what it can go back to.
        if mode != PLAN {
            self.picked += 1;
            let pick = Pick {
                asked: Some(mode.to_owned()),
                waited: false,
                number: self.picked,
                ..before.clone().unwrap_or_default()
            };
            self.put(conversation, Some(pick));
        }
        before
    }

    fn of(&self, session: &Session) -> Option<&Pick> {
        names(session).find_map(|name| self.picks.get(&name))
    }

    fn seen(&mut self, session: &Session, instance: uuid::Uuid, mode: &str) {
        let chat = session.id.to_string();
        let conversation = session.launch.session_id.as_ref().unwrap_or(&chat);
        self.named(session.id, conversation);
        let Some(mut pick) = self.picks.get(conversation).cloned() else {
            return;
        };
        let provider = session.launch.provider;
        if same(provider, pick.asked.as_deref(), mode) {
            pick.had = pick.asked.take();
            pick.had_in = Some(instance);
        } else if mode != PLAN {
            if pick.asked.is_some() && std::mem::replace(&mut pick.waited, true) {
                pick.asked = None;
            }
            if same(provider, pick.had.as_deref(), mode) {
                pick.had_in = Some(instance);
            } else if pick.had_in == Some(instance) || provider == Provider::Codex {
                // A Codex thread keeps its own mode from process to process.
                pick.had = None;
            }
        }
        let picked = pick.had.is_some() || pick.asked.is_some();
        self.put(conversation, picked.then_some(pick));
    }

    fn unsure(&mut self, session: &Session) {
        for name in names(session) {
            if let Some(mut pick) = self.picks.get(&name).cloned()
                && pick.asked.is_none()
            {
                pick.asked = pick.had.take();
                pick.waited = false;
                self.put(&name, Some(pick));
            }
        }
    }
}

impl super::Handle {
    fn change_modes<T>(&self, change: impl FnOnce(&mut Modes) -> T) -> T {
        let mut inner = self.lock();
        let changed = change(&mut inner.modes);
        if !inner.modes.is_written() {
            (inner.pending, inner.at_once) = (true, true);
            drop(inner);
            self.0.changed.notify_one();
        }
        changed
    }

    /// The provider named the conversation of `chat`. What was picked before
    /// goes on under that name at once: reopened or moved to another account,
    /// the conversation has another chat's ID.
    pub(super) fn conversation_named(&self, chat: TerminalId, conversation: &str) {
        self.change_modes(|modes| modes.named(chat, conversation));
    }

    /// Somebody picks `mode` for `conversation`, which `chat` shows. Returns
    /// what to [put back](Self::unpick_mode) where its process doesn't take it.
    pub(in crate::host) fn pick_mode(
        &self,
        chat: TerminalId,
        conversation: &str,
        mode: &str,
    ) -> Option<Pick> {
        self.change_modes(|modes| {
            modes.named(chat, conversation);
            modes.pick(conversation, mode)
        })
    }

    pub(in crate::host) fn unpick_mode(&self, conversation: &str, before: Option<Pick>) {
        self.change_modes(|modes| modes.put(conversation, before));
    }

    /// `session`, in the process `instance`, is in `mode`.
    #[cfg(test)]
    pub(in crate::host) fn mode_seen(&self, session: &Session, instance: uuid::Uuid, mode: &str) {
        self.change_modes(|modes| modes.seen(session, instance, mode));
    }

    /// `session`, in the process `instance`, has got the `mode` that was picked
    /// for it. Where another was picked since, this one tells nothing.
    pub(in crate::host) fn picked_mode_came(
        &self,
        session: &Session,
        instance: uuid::Uuid,
        mode: &str,
    ) {
        let provider = session.launch.provider;
        self.change_modes(|modes| {
            if modes
                .of(session)
                .is_some_and(|pick| same(provider, pick.asked.as_deref(), mode))
            {
                modes.seen(session, instance, mode);
            }
        });
    }

    /// `session`, in the process `instance`, was in `mode` when that was read,
    /// and `before` was what was [picked](Self::pick_of) by then. Once that has
    /// changed, the mode can be older than the one the conversation was seen in
    /// since, and tells nothing.
    pub(in crate::host) fn mode_read(
        &self,
        session: &Session,
        instance: uuid::Uuid,
        mode: &str,
        before: &Pick,
    ) {
        self.change_modes(|modes| {
            if modes.of(session) == Some(before) {
                modes.seen(session, instance, mode);
            }
        });
    }

    /// `session` goes on in a terminal, where its mode can change unseen.
    pub(in crate::host) fn mode_unsure(&self, session: &Session) {
        self.change_modes(|modes| modes.unsure(session));
    }

    /// What was picked for `session`.
    pub(in crate::host) fn pick_of(&self, session: &Session) -> Option<Pick> {
        self.lock().modes.of(session).cloned()
    }

    /// Whether anything was picked for `session`.
    pub(in crate::host) fn has_pick(&self, session: &Session) -> bool {
        self.lock().modes.of(session).is_some()
    }

    /// Whether somebody picked `mode` for `session`.
    pub(in crate::host) fn is_picked(&self, session: &Session, mode: &str) -> bool {
        let provider = session.launch.provider;
        self.lock().modes.of(session).is_some_and(|pick| {
            same(provider, pick.had.as_deref(), mode) || same(provider, pick.asked.as_deref(), mode)
        })
    }

    /// Whether `session`, seen in `mode`, is still to get the one picked for it.
    pub(in crate::host) fn awaits_pick(&self, session: &Session, mode: &str) -> bool {
        let provider = session.launch.provider;
        self.lock().modes.of(session).is_some_and(|pick| {
            pick.asked.is_some() && !same(provider, pick.asked.as_deref(), mode)
        })
    }

    /// The mode `session` is known to be in because somebody picked it. None
    /// while another one is on its way.
    pub(in crate::host) fn picked_mode(&self, session: &Session) -> Option<String> {
        let inner = self.lock();
        let pick = inner.modes.of(session)?;
        pick.had.clone().filter(|_| pick.asked.is_none())
    }
}
