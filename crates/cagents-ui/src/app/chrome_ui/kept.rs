//! The name being typed for a pane, channel or project, as the window's next process
//! shows it again.

use super::*;
use crate::model::{ChannelId, ProjectId};

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(in crate::app) struct KeptRename {
    pane: Option<CardId>,
    channel: Option<ChannelId>,
    project: Option<ProjectId>,
    name: String,
}

impl Cagents {
    /// The open rename, for the window's next process.
    pub(in crate::app) fn kept_rename(&self) -> Option<KeptRename> {
        let (target, name) = self.chrome_ui.rename.as_ref()?;
        let mut kept = KeptRename {
            name: name.clone(),
            ..KeptRename::default()
        };
        match *target {
            RenameTarget::Pane(card) => kept.pane = Some(card),
            RenameTarget::Channel(channel) => kept.channel = Some(channel),
            RenameTarget::Project(project) => kept.project = Some(project),
        }
        Some(kept)
    }

    pub(in crate::app) fn hash_kept_rename(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        let Some((target, name)) = self.chrome_ui.rename.as_ref() else {
            false.hash(state);
            return;
        };
        true.hash(state);
        match *target {
            RenameTarget::Pane(card) => {
                0u8.hash(state);
                card.hash(state);
            }
            RenameTarget::Channel(channel) => {
                1u8.hash(state);
                channel.hash(state);
            }
            RenameTarget::Project(project) => {
                2u8.hash(state);
                project.hash(state);
            }
        }
        name.hash(state);
    }

    /// Shows it again, not selected as when it is new: that name is the one
    /// the person is typing.
    pub(in crate::app) fn reopen_rename(&mut self, kept: KeptRename) -> Task<Message> {
        if self.inputs_blocked_over_quick_chat() {
            return Task::none();
        }
        let pane = (kept.pane)
            .filter(|card| {
                self.card_state(*card)
                    .is_some_and(|state| state.existence.is_open())
            })
            .map(RenameTarget::Pane);
        let channel = (kept.channel)
            .filter(|id| {
                let mut channels = self.durable.channels.iter();
                channels.any(|channel| channel.id == *id)
            })
            .map(RenameTarget::Channel);
        let project = (kept.project)
            .filter(|id| self.sidebar_model.project(*id).is_some())
            .map(RenameTarget::Project);
        let Some(target) = pane.or(channel).or(project) else {
            return Task::none();
        };
        self.chrome_ui.rename = Some((target, kept.name));
        #[cfg(target_os = "linux")]
        self.keep_overlay_draft();
        self.enter_window_overlay(widget::Id::new(RENAME_INPUT))
    }
}
