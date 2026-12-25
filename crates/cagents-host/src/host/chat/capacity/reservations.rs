//! The chats a transition under way holds, and what each holds them for.
use crate::{chat::Session, model::TerminalId};
use std::collections::BTreeMap;

/// What a transition reserves a chat for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Holder {
    /// A start, close, release or account move. It may run or stop the
    /// conversation's provider, so it holds a slot, and no other owner may
    /// take the conversation until it ends.
    Owner,
    /// A read-only view of the saved conversation being opened or released. It
    /// never runs or writes to the conversation, so it takes no slot and keeps
    /// out no chat but one under its own ID. It does read the conversation's
    /// files, so until it ends an update and the removal of its account or
    /// worktree are refused, and a plain stop asks for confirmation.
    Reader,
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    session: Session,
    holder: Holder,
}

/// Each reserved chat's exact descriptor, by its ID.
///
/// A lookup by ID finds either holder, since neither may share an ID. A scan
/// has no neutral form: judging another chat's conversation or slot asks for
/// [`Self::owners`], and what keeps files or the daemon for every chat in
/// transition asks for [`Self::all`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::host) struct Reservations(BTreeMap<TerminalId, Entry>);

impl Reservations {
    /// Reserves `id` for an owner.
    pub(in crate::host) fn insert(&mut self, id: TerminalId, session: Session) {
        self.hold(id, session, Holder::Owner);
    }

    pub(in crate::host) fn hold(&mut self, id: TerminalId, session: Session, holder: Holder) {
        self.0.insert(id, Entry { session, holder });
    }

    pub(in crate::host) fn remove(&mut self, id: &TerminalId) -> Option<Session> {
        self.0.remove(id).map(|entry| entry.session)
    }

    pub(in crate::host) fn contains_key(&self, id: &TerminalId) -> bool {
        self.0.contains_key(id)
    }

    pub(in crate::host) fn get(&self, id: &TerminalId) -> Option<&Session> {
        self.0.get(id).map(|entry| &entry.session)
    }

    /// The descriptor reserved under `id`, unless a reader holds it.
    pub(in crate::host) fn owner(&self, id: &TerminalId) -> Option<&Session> {
        self.0
            .get(id)
            .filter(|entry| entry.holder == Holder::Owner)
            .map(|entry| &entry.session)
    }

    /// Every chat reserved by something other than a reader.
    pub(in crate::host) fn owners(&self) -> impl Iterator<Item = &Session> {
        self.0
            .values()
            .filter(|entry| entry.holder == Holder::Owner)
            .map(|entry| &entry.session)
    }

    /// Every reserved chat, readers included.
    pub(in crate::host) fn all(&self) -> impl Iterator<Item = &Session> {
        self.0.values().map(|entry| &entry.session)
    }

    pub(in crate::host) fn len(&self) -> usize {
        self.0.len()
    }

    pub(in crate::host) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(test)]
    pub(in crate::host) fn clear(&mut self) {
        self.0.clear();
    }
}
