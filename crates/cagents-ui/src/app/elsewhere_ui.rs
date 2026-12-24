//! The sidebar's rows for the person's other computers, and going to one
//! (#5592).
//!
//! A row names its computer, and pressing it opens the channel there: in
//! that computer's own window, opened if need be. Nothing is started, sent
//! or changed here on another computer's behalf.

use std::collections::HashMap;

use crate::{
    device::DeviceEndpoint,
    model::ChannelId,
    sidebar::{ElsewhereChannel, ElsewhereProject},
    workspace_model::{NavigationItem, WorkspaceModel},
};

use super::*;
use super::{
    device_activity::ChannelActivity,
    device_ui::OpenFailure,
    notices::{NoticeKey, Raised, TransientNotice},
};

/// What the sidebar calls the computer it runs on, in a window whose own
/// projects are another's.
const THIS_COMPUTER: &str = "This computer";
/// The name that opens this computer's window.
const LOCAL: &str = "local";
/// How long a window looks for the channel it was opened for: its own
/// projects load meanwhile.
const AWAIT_CHANNEL: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
pub(super) struct State {
    /// The channel to show in each computer's window that is opening, by
    /// the name that opens it. Another row pressed meanwhile takes over.
    opening: HashMap<String, ChannelId>,
    /// The channel another window sent the person here for, until it loads.
    awaited: Option<ChannelId>,
    /// Tells a wait's expiry from a later wait.
    wait: u64,
}

/// A computer's window is open, in the slot it names, or why it isn't.
#[derive(Debug, Clone)]
pub struct Opened {
    target: String,
    slot: Result<String, OpenFailure>,
}

/// What the list calls `target`'s computer.
fn named(target: &str) -> &str {
    if target == LOCAL {
        THIS_COMPUTER
    } else {
        target
    }
}

/// A device's projects in the order its own sidebar lists them.
fn projects(
    target: &str,
    model: &WorkspaceModel,
    activity: &std::collections::BTreeMap<ChannelId, ChannelActivity>,
    away: Option<String>,
) -> Vec<ElsewhereProject> {
    model
        .projects_in_order()
        .into_iter()
        .filter(|project| !model.closed_projects.contains(&project.repository))
        .map(|project| ElsewhereProject {
            device: named(target).to_owned(),
            target: target.to_owned(),
            repository: project.repository.clone(),
            name: project.name.clone(),
            channels: model
                .sidebar_navigation(&project.repository)
                .into_iter()
                .filter_map(|item| match item {
                    NavigationItem::Channel(id) => model.channel(id),
                    _ => None,
                })
                .map(|channel| {
                    let ChannelActivity { open, attention } =
                        activity.get(&channel.id).copied().unwrap_or_default();
                    ElsewhereChannel {
                        id: channel.id,
                        title: channel.title.clone(),
                        open,
                        attention,
                    }
                })
                .collect(),
            away: away.clone(),
        })
        .collect()
}

impl Cagents {
    /// Lists the other computers' projects as last observed. The list keeps
    /// its revision, and so its rows, when nothing they show changed.
    pub(super) fn sync_elsewhere(&mut self) {
        let elsewhere = self.elsewhere();
        if *self.sidebar_model.elsewhere != elsewhere {
            sidebar::SharedRevisioned::set(&mut self.sidebar_model.elsewhere, elsewhere);
        }
    }

    fn elsewhere(&self) -> Vec<ElsewhereProject> {
        if !self.watches_devices() {
            return Vec::new();
        }
        self.device_mirrors
            .observed()
            .into_iter()
            .filter_map(|endpoint| {
                let model = self.device_registry(endpoint)?;
                let target = target(endpoint);
                let activity = self.device_activity(endpoint);
                let away = (self.device_known_unavailable(endpoint)
                    || activity.is_some_and(device_activity::Activity::lost))
                .then(|| {
                    format!(
                        "{} isn’t answering. This is what it had last.",
                        named(target)
                    )
                });
                let channels = activity
                    .map(device_activity::Activity::channels)
                    .unwrap_or_default();
                Some(projects(target, model, &channels, away))
            })
            .flatten()
            .collect()
    }

    /// Goes to a channel on the computer `target` opens.
    pub(super) fn open_channel_elsewhere(
        &mut self,
        target: String,
        channel: ChannelId,
    ) -> Task<Message> {
        // Its window is already opening: it shows the row pressed last.
        if self
            .elsewhere_ui
            .opening
            .insert(target.clone(), channel)
            .is_some()
        {
            return Task::none();
        }
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::Elsewhere,
            format!("Opening {}…", named(&target)),
        ));
        cosmic::task::future(async move {
            let name = target.clone();
            let slot = tokio::task::spawn_blocking(move || device_ui::open_counterpart(&name))
                .await
                .unwrap_or_else(|error| Err(OpenFailure::Other(error.to_string())));
            Message::ElsewhereOpened(Opened { target, slot })
        })
    }

    /// The computer's window is up, so it is asked to show the channel.
    pub(super) fn elsewhere_opened(&mut self, opened: Opened) -> Task<Message> {
        let Opened { target, slot } = opened;
        let Some(channel) = self.elsewhere_ui.opening.remove(&target) else {
            return Task::none();
        };
        if self.elsewhere_ui.opening.is_empty() {
            self.resolve_notice(NoticeKey::Elsewhere);
        }
        let slot = match slot {
            Ok(slot) => slot,
            Err(OpenFailure::Needs { need, blocked }) => {
                return self.update_device_update(device_update_ui::Action::Offer {
                    device: target,
                    need,
                    blocked,
                    replace: false,
                });
            }
            Err(OpenFailure::Other(reason)) => {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!("Couldn’t open {}.", named(&target)),
                    )
                    .with_details(crate::ui_controls::sentence(&reason)),
                );
                return Task::none();
            }
        };
        Self::switch_activation_token(self.core.main_window_id()).then(move |token| {
            let (slot, target) = (slot.clone(), target.clone());
            cosmic::task::future(async move {
                let shown = tokio::task::spawn_blocking(move || {
                    instance::activate_window_channel(&slot, channel, token.as_deref())
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|answer| answer.map_err(|error| error.to_string()))
                .and_then(|shown| {
                    shown
                        .then_some(())
                        .ok_or_else(|| "Its window is an older one.".to_owned())
                });
                Message::ElsewhereShown {
                    device: target,
                    shown,
                }
            })
        })
    }

    pub(super) fn elsewhere_shown(&mut self, target: &str, shown: Result<(), String>) {
        if let Err(error) = shown {
            self.status = Some(
                TransientNotice::warning(
                    Raised::Asked,
                    format!(
                        "{} is open, but couldn’t be taken to the channel.",
                        named(target)
                    ),
                )
                .with_cause(error),
            );
        }
    }

    /// Shows `channel` once this window has it, for the person another
    /// window sent here.
    pub(super) fn await_channel(&mut self, channel: ChannelId) -> Task<Message> {
        self.elsewhere_ui.awaited = Some(channel);
        self.elsewhere_ui.wait = self.elsewhere_ui.wait.wrapping_add(1);
        let wait = self.elsewhere_ui.wait;
        let shown = self.show_awaited_channel();
        if self.elsewhere_ui.awaited.is_none() {
            return shown;
        }
        let expiry = cosmic::task::future(async move {
            tokio::time::sleep(AWAIT_CHANNEL).await;
            Message::ChannelActivationExpired(wait)
        });
        Task::batch([shown, expiry])
    }

    /// Goes to the awaited channel if it has loaded and nothing the person
    /// is doing holds the window where it is.
    pub(super) fn show_awaited_channel(&mut self) -> Task<Message> {
        let Some(channel) = self.elsewhere_ui.awaited else {
            return Task::none();
        };
        if self.window_exit.exit.is_some()
            || self.workspace_inputs_blocked()
            || self.focused_repository_is_saving()
            || self.window_exit.update_prepared
            || self.channel_directory(channel).is_none()
        {
            return Task::none();
        }
        self.elsewhere_ui.awaited = None;
        self.navigate_to_channel(channel)
    }

    pub(super) fn channel_activation_expired(&mut self, wait: u64) {
        if self.elsewhere_ui.wait == wait && self.elsewhere_ui.awaited.take().is_some() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That channel isn’t here any more.",
            ));
        }
    }
}

/// The name that opens `endpoint`'s computer.
fn target(endpoint: DeviceEndpoint) -> &'static str {
    endpoint
        .profile()
        .map_or(LOCAL, |device| device.name.as_str())
}

#[cfg(test)]
mod tests;
