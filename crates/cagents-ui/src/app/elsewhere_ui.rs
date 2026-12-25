//! The sidebar's rows for the person's other computers, and going to one
//! (#5592).
//!
//! A row names its computer, and pressing it opens the channel there: in
//! that computer's own window, opened if need be. Nothing is started, sent
//! or changed here on another computer's behalf.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use crate::{
    device::{DeviceEndpoint, DeviceId},
    instance::WindowAnswer,
    model::ChannelId,
    sidebar::{ElsewhereChannel, ElsewhereComputer, ElsewhereProject},
    workspace_model::WorkspaceModel,
};

use super::*;
use super::{
    device_activity::{ChannelActivity, Loss},
    device_ui::{Counterpart, CounterpartFailure, OpenFailure},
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

/// How long a window that was opened has to take requests.
const WINDOW_LISTENS: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
pub(super) struct State {
    /// The channel to show in each computer's window that is opening.
    /// Another row pressed meanwhile on the same computer takes over; one of
    /// another computer that has the name now doesn't.
    opening: HashMap<ElsewhereComputer, ChannelId>,
    /// The channel another window sent the person here for, until it loads.
    awaited: Option<ChannelId>,
    /// Tells a wait's expiry from a later wait.
    wait: u64,
}

/// A computer's window is open, or why it isn't.
#[derive(Debug, Clone)]
pub struct Opened {
    computer: ElsewhereComputer,
    window: Result<Counterpart, CounterpartFailure>,
}

/// What the list calls `target`'s computer.
fn named(target: &str) -> &str {
    if target == LOCAL {
        THIS_COMPUTER
    } else {
        target
    }
}

/// [`named`], inside a sentence.
pub(super) fn mentioned(target: &str) -> &str {
    if target == LOCAL {
        "this computer"
    } else {
        target
    }
}

fn opening_notice(target: &str) -> TransientNotice {
    TransientNotice::progress(
        Raised::Asked,
        NoticeKey::Elsewhere,
        format!("Opening {}…", mentioned(target)),
    )
}

/// What a device's agents are doing, as its rows show it.
#[derive(Default)]
struct Shown {
    channels: BTreeMap<ChannelId, ChannelActivity>,
    away: Option<String>,
}

impl Shown {
    fn of(&self, channel: ChannelId) -> ChannelActivity {
        self.channels.get(&channel).copied().unwrap_or_default()
    }

    /// `project` with this shown on it, unless it already is.
    fn apply(&self, project: &ElsewhereProject) -> Option<ElsewhereProject> {
        let same = project.away == self.away
            && project.channels.iter().all(|channel| {
                self.of(channel.id)
                    == ChannelActivity {
                        open: channel.open,
                        attention: channel.attention,
                    }
            });
        if same {
            return None;
        }
        let mut project = project.clone();
        project.away.clone_from(&self.away);
        for channel in &mut project.channels {
            ChannelActivity {
                open: channel.open,
                attention: channel.attention,
            } = self.of(channel.id);
        }
        Some(project)
    }
}

/// A device's projects in the order its own sidebar lists them. `link` is
/// the ID they are linked by.
fn projects(
    computer: &ElsewhereComputer,
    link: Option<DeviceId>,
    model: &WorkspaceModel,
    shown: &Shown,
) -> Vec<ElsewhereProject> {
    model
        .projects_in_order()
        .into_iter()
        .filter(|project| !model.closed_projects.contains(&project.repository))
        .map(|project| ElsewhereProject {
            device: named(&computer.target).to_owned(),
            computer: computer.clone(),
            repository: project.repository.clone(),
            name: project.name.clone(),
            channels: model
                .sidebar_channels(&project.repository)
                .into_iter()
                .map(|channel| {
                    let ChannelActivity { open, attention } = shown.of(channel.id);
                    ElsewhereChannel {
                        id: channel.id,
                        title: channel.title.clone(),
                        open,
                        attention,
                    }
                })
                .collect(),
            away: shown.away.clone(),
            link,
            joined: None,
        })
        .collect()
}

impl Cagents {
    /// Lists every other computer's projects as last observed.
    pub(super) fn sync_elsewhere(&mut self) {
        self.relist_elsewhere(|_| true);
    }

    /// Lists the other computers' projects again: those of the devices whose
    /// registry `changed` anew, the others' as they are, and none of a
    /// device no longer observed. A device's rows are also listed again once
    /// its ID is another, so that a press on one goes to the computer it
    /// shows. The list keeps its revision, and so its rows, when nothing they
    /// show changed.
    pub(super) fn relist_elsewhere(&mut self, changed: impl Fn(DeviceEndpoint) -> bool) {
        let listed = &self.sidebar_model.elsewhere;
        let mut elsewhere = Vec::with_capacity(listed.len());
        if self.watches_devices() {
            for endpoint in self.device_mirrors.observed() {
                let (computer, link) = (computer(endpoint), self.link_id(endpoint));
                let mut kept = listed
                    .iter()
                    .filter(|project| project.computer.target == computer.target)
                    .peekable();
                let same = kept
                    .peek()
                    .is_none_or(|project| project.computer == computer && project.link == link);
                if !changed(endpoint) && same {
                    elsewhere.extend(kept.cloned());
                } else if let Some(model) = self.device_registry(endpoint) {
                    let shown = self.shown_elsewhere(endpoint);
                    let mut projects = projects(&computer, link, model, &shown);
                    // Each stays where it is listed until the links are looked
                    // at again, which the pointer over the list puts off.
                    for project in &mut projects {
                        project.joined = listed
                            .iter()
                            .find(|before| before.link == link && before.key() == project.key())
                            .and_then(|before| before.joined.clone());
                    }
                    elsewhere.extend(projects.into_iter().map(Arc::new));
                }
            }
        }
        if **listed != elsewhere {
            sidebar::SharedRevisioned::set(&mut self.sidebar_model.elsewhere, elsewhere);
            self.elsewhere_links.owed = true;
            self.follow_sidebar_list();
        }
    }

    /// Shows what the agents on `only`, or on every device, were last heard
    /// doing on the rows already listed. Agents say far more often than
    /// registries change, so this reads no registry.
    pub(super) fn sync_elsewhere_state(&mut self, only: Option<DeviceEndpoint>) {
        if self.sidebar_model.elsewhere.is_empty() {
            return;
        }
        let observed = self.device_mirrors.observed();
        // Learning whose daemon answered can show that two were one, or give
        // a computer the ID its rows go by.
        let computers: Vec<_> = observed
            .iter()
            .map(|&one| (computer(one), self.link_id(one)))
            .collect();
        if self.sidebar_model.elsewhere.iter().any(|project| {
            !computers
                .iter()
                .any(|(computer, link)| *computer == project.computer && *link == project.link)
        }) {
            self.relist_elsewhere(|_| false);
        }
        let mut changed = Vec::new();
        for endpoint in observed {
            if only.is_some_and(|only| only != endpoint) {
                continue;
            }
            let (target, shown) = (target(endpoint), self.shown_elsewhere(endpoint));
            changed.extend(
                self.sidebar_model
                    .elsewhere
                    .iter()
                    .enumerate()
                    .filter(|(_, project)| project.computer.target == target)
                    .filter_map(|(index, project)| Some((index, shown.apply(project)?))),
            );
        }
        self.show_elsewhere(changed);
    }

    /// Puts each project on the row at its index. A request that arrives while
    /// the pointer is over the list joins the rows it holds at once: news of
    /// another computer is a background update, which may not rebind.
    fn show_elsewhere(&mut self, changed: Vec<(usize, ElsewhereProject)>) {
        if changed.is_empty() {
            return;
        }
        let elsewhere: &mut Vec<_> = &mut self.sidebar_model.elsewhere;
        for (index, project) in changed {
            elsewhere[index] = Arc::new(project);
        }
        self.follow_sidebar_list();
    }

    /// The ID `endpoint`'s projects are linked by, once this window's computer
    /// has one too: a link names both.
    fn link_id(&self, endpoint: DeviceEndpoint) -> Option<DeviceId> {
        self.elsewhere_links.here.and_then(|_| endpoint.device_id())
    }

    /// The computers with projects in the list that can be linked, but for
    /// those that aren't answering.
    pub(super) fn answering_elsewhere(&self) -> Vec<DeviceEndpoint> {
        let mut endpoints = self.device_mirrors.observed();
        endpoints.retain(|&endpoint| {
            let (computer, link) = (computer(endpoint), self.link_id(endpoint));
            link.is_some()
                && self.sidebar_model.elsewhere.iter().any(|project| {
                    project.computer == computer && project.link == link && project.away.is_none()
                })
        });
        endpoints
    }

    fn shown_elsewhere(&self, endpoint: DeviceEndpoint) -> Shown {
        let activity = self.device_activity(endpoint);
        let loss = activity
            .and_then(device_activity::Activity::lost)
            .or_else(|| {
                self.device_known_unavailable(endpoint)
                    .then_some(Loss::Silent)
            });
        Shown {
            channels: activity
                .map(device_activity::Activity::channels)
                .unwrap_or_default(),
            away: loss.map(|loss| {
                let device = named(target(endpoint));
                match loss {
                    Loss::Silent => {
                        format!("{device} isn’t answering. This is what it had last.")
                    }
                    Loss::Incompatible => format!(
                        "{device} runs another version of cagents, so what its agents do can’t be shown."
                    ),
                }
            }),
        }
    }

    /// Goes to a channel on `computer`, if its name still opens it.
    pub(super) fn open_channel_elsewhere(
        &mut self,
        computer: ElsewhereComputer,
        channel: ChannelId,
    ) -> Task<Message> {
        // Its window is already opening: it shows the row pressed last.
        if self
            .elsewhere_ui
            .opening
            .insert(computer.clone(), channel)
            .is_some()
        {
            return Task::none();
        }
        self.status = Some(opening_notice(&computer.target));
        cosmic::task::future(async move {
            let asked = computer.clone();
            let window =
                tokio::task::spawn_blocking(move || device_ui::open_counterpart_of(&asked))
                    .await
                    .unwrap_or_else(|error| {
                        Err(CounterpartFailure::Open(OpenFailure::Other(
                            error.to_string(),
                        )))
                    });
            Message::ElsewhereOpened(Opened { computer, window })
        })
    }

    /// The computer's window is up, so it is asked to show the channel.
    pub(super) fn elsewhere_opened(&mut self, opened: Opened) -> Task<Message> {
        let Opened { computer, window } = opened;
        let Some(channel) = self.elsewhere_ui.opening.remove(&computer) else {
            return Task::none();
        };
        let target = computer.target.clone();
        match self.elsewhere_ui.opening.keys().next() {
            // Another is still on its way, which the notice says instead.
            Some(other) => self.status = Some(opening_notice(&other.target)),
            None => self.resolve_notice(NoticeKey::Elsewhere),
        }
        let Counterpart { slot, device_id } = match window {
            Ok(window) => window,
            Err(CounterpartFailure::Moved(reason)) => {
                self.status = Some(TransientNotice::warning(Raised::Asked, reason));
                // The rows of a computer that lost its name go.
                self.device_mirrors.relist();
                return Task::none();
            }
            Err(CounterpartFailure::Open(OpenFailure::Needs { need, blocked })) => {
                return self.update_device_update(device_update_ui::Action::Offer {
                    device: target,
                    need,
                    blocked,
                    replace: false,
                    computer: Some(computer),
                });
            }
            Err(CounterpartFailure::Open(OpenFailure::Other(reason))) => {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!("Couldn’t open {}.", mentioned(&target)),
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
                    show_in_window(&slot, device_id, channel, token.as_deref())
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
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

    /// The person went somewhere themselves, so nothing takes them away.
    pub(super) fn stop_awaiting_channel(&mut self) {
        self.elsewhere_ui.awaited = None;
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
        // One that loaded was held by what the person is doing. They stay
        // there, and nothing takes them away later.
        if self.elsewhere_ui.wait == wait
            && let Some(channel) = self.elsewhere_ui.awaited.take()
            && self.channel_directory(channel).is_none()
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "That channel isn’t here any more.",
            ));
        }
    }
}

/// Asks the window at `slot` to show `channel`, if it is `device`'s when that
/// is known. A window that just started may not take requests yet, so it has a
/// moment to.
fn show_in_window(
    slot: &str,
    device: Option<crate::device::DeviceId>,
    channel: ChannelId,
    token: Option<&str>,
) -> Result<(), String> {
    let deadline = Instant::now() + WINDOW_LISTENS;
    loop {
        match instance::activate_window_channel(slot, device, channel, token)
            .map_err(|error| error.to_string())?
        {
            Some(WindowAnswer::Taken) => return Ok(()),
            Some(WindowAnswer::OtherComputer) => {
                return Err("Its window shows another computer.".to_owned());
            }
            Some(WindowAnswer::Refused) => return Err("Its window is an older one.".to_owned()),
            None if Instant::now() >= deadline => {
                return Err("Its window did not finish opening.".to_owned());
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `endpoint`'s computer, as its rows go to it. This one's ID isn't kept: its
/// name is always its own, and its daemon may report another ID after a fresh
/// install.
fn computer(endpoint: DeviceEndpoint) -> ElsewhereComputer {
    ElsewhereComputer {
        target: target(endpoint).to_owned(),
        device_id: endpoint.is_remote().then(|| endpoint.device_id()).flatten(),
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
