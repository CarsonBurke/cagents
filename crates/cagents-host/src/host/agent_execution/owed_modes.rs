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

use super::SharedHost;
use crate::host::model::Registry;
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

/// Modes by the ID each conversation has with its provider, which every
/// process of it shares.
type Modes = BTreeMap<String, String>;

#[derive(Default)]
pub(in crate::host) struct OwedModes(Mutex<State>);

#[derive(Default)]
struct State {
    owed: Modes,
    saved: Modes,
}

impl OwedModes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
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

    pub(super) fn get(&self, conversation: &str) -> Option<String> {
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
pub(super) fn owe(
    host: &SharedHost,
    conversation: &str,
    mode: Option<&str>,
) -> Result<(), String> {
    host.services().owed_modes().note(conversation, mode);
    save(host)
}

pub(super) fn save(host: &SharedHost) -> Result<(), String> {
    let registry = super::registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    host.services().owed_modes().save(&mut registry)
}
