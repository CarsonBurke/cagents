//! The permission mode each conversation is still to get back.
//!
//! A conversation opened again, under another account or after its process
//! ended, starts in the mode it was launched with, which can allow more than
//! the one it had since. From before its process ends until the next one has
//! that mode, the mode is owed, and nothing begins a turn there. It is saved,
//! so a daemon that ends in between leaves one that holds to it as well.
//!
//! A caller can hold the registry while it asks what is owed, so a mode found
//! given is only noted here, and saved with the next [`OwedModes::save`].
//!
//! Whoever tells a process its permission mode, or says which one its
//! conversation is to have, [holds](OwedModes::hold) the conversation's mode
//! from before they read or change what is saved of it until they have. So a
//! mode the person chose is never undone by an older one.

use super::SharedHost;
use crate::host::model::Registry;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

/// Modes by the ID each conversation has with its provider, which every
/// process of it shares.
type Modes = BTreeMap<String, String>;

#[derive(Default)]
pub(in crate::host) struct OwedModes {
    state: Mutex<State>,
    released: Condvar,
}

#[derive(Default)]
struct State {
    owed: Modes,
    saved: Modes,
    /// The conversations whose mode someone holds.
    held: BTreeSet<String>,
}

/// One conversation's permission mode, held until this is dropped.
pub(super) struct Held {
    modes: Arc<OwedModes>,
    conversation: String,
}

impl Held {
    /// Notes that the conversation is owed `mode`, or nothing.
    pub(super) fn owe(&self, mode: Option<&str>) {
        self.modes.note(&self.conversation, mode);
    }

    pub(super) fn save(&self, registry: &mut Registry) -> Result<(), String> {
        self.modes.save(registry)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.modes.state().held.remove(&self.conversation);
        self.modes.released.notify_all();
    }
}

impl OwedModes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Holds the mode of `conversation`. `None` where someone else still does
    /// after `patience`. The caller holds neither the registry nor the host.
    pub(super) fn hold(self: &Arc<Self>, conversation: &str, patience: Duration) -> Option<Held> {
        let (mut state, _) = self
            .released
            .wait_timeout_while(self.state(), patience, |state| {
                state.held.contains(conversation)
            })
            .unwrap_or_else(|p| p.into_inner());
        state.held.insert(conversation.to_owned()).then(|| Held {
            modes: Arc::clone(self),
            conversation: conversation.to_owned(),
        })
    }

    /// Whether someone holds the mode of `conversation` now.
    pub(super) fn is_held(&self, conversation: &str) -> bool {
        self.state().held.contains(conversation)
    }

    /// Takes up what an earlier daemon, or an earlier connection, saved in
    /// `registry`.
    pub(in crate::host) fn load(&self, registry: &Registry) -> Result<(), String> {
        let saved = registry.owed_modes()?;
        let mut state = self.state();
        for (conversation, mode) in &saved {
            state
                .owed
                .entry(conversation.clone())
                .or_insert_with(|| mode.clone());
        }
        state.saved = saved;
        Ok(())
    }

    pub(super) fn any(&self) -> bool {
        !self.state().owed.is_empty()
    }

    pub(in crate::host) fn get(&self, conversation: &str) -> Option<String> {
        self.state().owed.get(conversation).cloned()
    }

    /// Notes that `conversation` is owed `mode`, or nothing.
    pub(super) fn note(&self, conversation: &str, mode: Option<&str>) {
        let mut state = self.state();
        match mode {
            Some(mode) => state.owed.insert(conversation.into(), mode.into()),
            None => state.owed.remove(conversation),
        };
    }

    /// `conversation`'s process has `mode`, so that is no longer owed. Returns
    /// whether it was. While someone holds the mode it stays owed, since they
    /// may be about to give the conversation another process.
    pub(super) fn given(&self, conversation: &str, mode: &str) -> bool {
        let mut state = self.state();
        let settles = !state.held.contains(conversation)
            && state
                .owed
                .get(conversation)
                .is_some_and(|owed| owed == mode);
        if settles {
            state.owed.remove(conversation);
        }
        settles
    }

    /// Saves what was noted since the last time.
    pub(super) fn save(&self, registry: &mut Registry) -> Result<(), String> {
        let mut state = self.state();
        if state.owed != state.saved {
            registry.save_owed_modes(&state.owed)?;
            state.saved = state.owed.clone();
        }
        Ok(())
    }
}

/// [Notes](OwedModes::note) and saves that `conversation` is owed `mode`, or
/// nothing. The caller doesn't hold the registry.
pub(super) fn owe(host: &SharedHost, conversation: &str, mode: Option<&str>) -> Result<(), String> {
    host.services().owed_modes().note(conversation, mode);
    save(host)
}

pub(super) fn save(host: &SharedHost) -> Result<(), String> {
    let registry = super::registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    host.services().owed_modes().save(&mut registry)
}
