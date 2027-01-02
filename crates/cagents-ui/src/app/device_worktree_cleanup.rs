//! Automatic finished-worktree deletion settings for another computer (in a
//! device window) and on-demand across other saved computers (in a local
//! window).

use super::*;
use cagents::{
    device::DeviceEndpoint,
    device_service::{
        Unanswered,
        worktree_cleanup::{Policy, Reply, Request, ask_device, ask_endpoint},
    },
};
use cagents_ui_settings::{
    DeviceWorktreeCleanup, OtherComputerCleanup, OtherComputerStatus, OtherComputers,
    WorktreeCleanup,
};

/// How long a single computer request may take, with the connection it's made on.
const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug)]
pub enum Action {
    Answered {
        number: u64,
        result: Result<Reply, Unanswered>,
    },
    Retry,
    SavedCountLoaded {
        generation: u64,
        count: usize,
    },
    CheckOtherComputers,
    OtherComputersListed {
        generation: u64,
        computers: Vec<(String, DeviceEndpoint)>,
    },
    OtherComputerAnswered {
        generation: u64,
        device: String,
        number: u64,
        result: Result<Reply, Unanswered>,
    },
    SetOtherComputerEnabled {
        device: String,
        enabled: bool,
    },
    SetOtherComputerAfterHours {
        device: String,
        after_hours: u16,
    },
    ApplyToAllComputers,
}

/// Device-window state for the remote computer's finished-worktree deletion
/// policy. Mirrors `device_project_trust::State`.
pub(super) struct State {
    device: String,
    shown: Shown,
    number: u64,
    pending: Option<(Request, CancellationToken)>,
    failed: Option<Failed>,
}

struct Failed {
    message: String,
    seen: bool,
}

enum Shown {
    Closed,
    Lost,
    Reading,
    Known(Policy),
    Unreached,
    Outdated(String),
    Refused(String),
    Unusable,
}

impl State {
    pub(super) fn new(device: String) -> Self {
        Self {
            device,
            shown: Shown::Closed,
            number: 0,
            pending: None,
            failed: None,
        }
    }

    fn ask(&mut self, request: Request) -> Task<Message> {
        self.abandon();
        self.number += 1;
        let number = self.number;
        let cancel = CancellationToken::new();
        self.pending = Some((request.clone(), cancel.clone()));
        cosmic::task::future(async move {
            let asking = {
                let cancel = cancel.clone();
                tokio::task::spawn_blocking(move || ask_device(request, &cancel))
            };
            let result = match tokio::time::timeout(WAIT, asking).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(Unanswered::Unreached(error.to_string())),
                Err(elapsed) => {
                    cancel.cancel();
                    Err(Unanswered::Unreached(elapsed.to_string()))
                }
            };
            Message::DeviceWorktreeCleanup(Action::Answered { number, result })
        })
    }

    fn read(&mut self) -> Task<Message> {
        self.shown = Shown::Reading;
        self.ask(Request::Read)
    }

    fn change(&mut self, request: Request) -> Task<Message> {
        if self.pending.is_some()
            || !matches!(
                self.shown,
                Shown::Known(Policy {
                    supported: true,
                    ..
                })
            )
        {
            return Task::none();
        }
        self.failed = None;
        self.ask(request)
    }

    fn answered(&mut self, number: u64, result: Result<Reply, Unanswered>) -> Task<Message> {
        if number != self.number {
            return Task::none();
        }
        let Some((request, _)) = self.pending.take() else {
            return Task::none();
        };
        let change = request != Request::Read;
        if let Err(error) = &result {
            tracing::warn!(
                %error,
                ?request,
                "The device didn't answer about finished-worktree deletion"
            );
        }
        self.shown = match result {
            Ok(Reply::Policy(policy)) => Shown::Known(policy),
            Ok(Reply::Unusable) => Shown::Unusable,
            Err(Unanswered::Outdated(outdated)) => Shown::Outdated(outdated),
            Err(Unanswered::Unreached(_)) if change => {
                self.unconfirmed();
                return self.ask(Request::Read);
            }
            Err(Unanswered::Refused(refusal)) if change => {
                self.fail(refusal);
                return Task::none();
            }
            Err(Unanswered::Unreached(_)) => Shown::Unreached,
            Err(Unanswered::Refused(refusal)) => Shown::Refused(refusal),
        };
        Task::none()
    }

    fn fail(&mut self, message: String) {
        self.failed = Some(Failed {
            message,
            seen: false,
        });
    }

    fn unconfirmed(&mut self) {
        self.fail(format!(
            "{} didn’t confirm this change. It may or may not have been saved.",
            self.device
        ));
    }

    fn abandon(&mut self) {
        if let Some((_, cancel)) = self.pending.take() {
            cancel.cancel();
        }
    }

    fn changing(&self) -> bool {
        matches!(&self.pending, Some((request, _)) if *request != Request::Read)
    }

    fn settle(&mut self, visible: bool, out_of_reach: bool) -> Task<Message> {
        if out_of_reach {
            if self.changing()
                && let Some((_, cancel)) = self.pending.take()
            {
                cancel.cancel();
                self.unconfirmed();
            }
            self.abandon();
            self.shown = Shown::Lost;
        } else if !visible {
            if !self.changing() {
                self.abandon();
                self.shown = Shown::Closed;
                self.failed.take_if(|failed| failed.seen);
            }
        } else {
            match (&self.shown, &mut self.failed) {
                (Shown::Closed | Shown::Lost, _) => return self.read(),
                (Shown::Known(_), Some(failed)) => failed.seen = true,
                _ => {}
            }
        }
        Task::none()
    }

    pub(super) fn reconnected(&mut self) {
        if !self.changing() {
            self.abandon();
            self.shown = Shown::Closed;
        }
    }
}

/// On-demand state for checking and updating other saved computers from a
/// local window. Zero SSH traffic happens until the person clicks
/// "Check other computers".
#[derive(Default)]
pub(super) struct FleetState {
    generation: u64,
    count_generation: u64,
    saved_count: Option<usize>,
    loading_count: bool,
    was_visible: bool,
    phase: FleetPhase,
    applying_all: bool,
}

#[derive(Default)]
enum FleetPhase {
    #[default]
    NotChecked,
    Listing,
    Active(Vec<ComputerEntry>),
}

struct ComputerEntry {
    name: String,
    endpoint: DeviceEndpoint,
    status: ComputerStatus,
    number: u64,
    pending: Option<(Request, CancellationToken)>,
    error: Option<String>,
    /// A change that didn't go through, which Settings has yet to show.
    unseen_failure: bool,
}

enum ComputerStatus {
    Reading,
    Known(Policy),
    Unreached(String),
    Outdated(String),
    Refused(String),
    Unusable,
}

impl FleetState {
    fn has_pending_writes(&self) -> bool {
        matches!(
            &self.phase,
            FleetPhase::Active(computers)
                if computers.iter().any(|entry| {
                    matches!(&entry.pending, Some((request, _)) if *request != Request::Read)
                })
        )
    }

    fn has_unseen_failures(&self) -> bool {
        matches!(
            &self.phase,
            FleetPhase::Active(computers) if computers.iter().any(|entry| entry.unseen_failure)
        )
    }

    fn settle(&mut self, visible: bool) -> Task<Message> {
        if !visible {
            self.was_visible = false;
            // What failed after Settings closed is kept for when it opens.
            let kept = self.has_pending_writes() || self.has_unseen_failures();
            match &mut self.phase {
                FleetPhase::NotChecked => {}
                FleetPhase::Listing => {
                    self.generation += 1;
                    self.phase = FleetPhase::NotChecked;
                }
                FleetPhase::Active(computers) => {
                    if !kept {
                        for entry in computers.iter_mut() {
                            if let Some((_, cancel)) = entry.pending.take() {
                                cancel.cancel();
                            }
                        }
                        self.generation += 1;
                        self.phase = FleetPhase::NotChecked;
                    } else {
                        for entry in computers.iter_mut() {
                            if matches!(&entry.pending, Some((Request::Read, _)))
                                && let Some((_, cancel)) = entry.pending.take()
                            {
                                cancel.cancel();
                                if matches!(entry.status, ComputerStatus::Reading) {
                                    entry.status = ComputerStatus::Unreached(
                                        "Stopped reading when Settings closed.".into(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            return Task::none();
        }
        let reopened = !self.was_visible;
        self.was_visible = true;
        if let FleetPhase::Active(computers) = &mut self.phase {
            for entry in computers {
                entry.unseen_failure = false;
            }
        }
        if (reopened || self.saved_count.is_none())
            && !self.loading_count
            && matches!(self.phase, FleetPhase::NotChecked)
        {
            self.loading_count = true;
            self.count_generation += 1;
            let generation = self.count_generation;
            return cosmic::task::future(async move {
                let count = tokio::task::spawn_blocking(count_saved_computers)
                    .await
                    .unwrap_or(0);
                Message::DeviceWorktreeCleanup(Action::SavedCountLoaded { generation, count })
            });
        }
        Task::none()
    }

    fn check(&mut self) -> Task<Message> {
        self.abandon_all();
        self.generation += 1;
        let generation = self.generation;
        self.applying_all = false;
        self.phase = FleetPhase::Listing;
        cosmic::task::future(async move {
            let computers = tokio::task::spawn_blocking(list_other_computers)
                .await
                .unwrap_or_default();
            Message::DeviceWorktreeCleanup(Action::OtherComputersListed {
                generation,
                computers,
            })
        })
    }

    fn abandon_all(&mut self) {
        if let FleetPhase::Active(computers) = &mut self.phase {
            for entry in computers {
                if let Some((_, cancel)) = entry.pending.take() {
                    cancel.cancel();
                }
            }
        }
    }

    fn ask_entry(generation: u64, entry: &mut ComputerEntry, request: Request) -> Task<Message> {
        if let Some((_, cancel)) = entry.pending.take() {
            cancel.cancel();
        }
        entry.number += 1;
        let number = entry.number;
        let cancel = CancellationToken::new();
        entry.pending = Some((request.clone(), cancel.clone()));
        let endpoint = entry.endpoint;
        let device = entry.name.clone();
        cosmic::task::future(async move {
            let device_for_call = device.clone();
            let asking = {
                let cancel = cancel.clone();
                tokio::task::spawn_blocking(move || {
                    ask_endpoint(endpoint, &device_for_call, request, &cancel)
                })
            };
            let result = match tokio::time::timeout(WAIT, asking).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(Unanswered::Unreached(error.to_string())),
                Err(elapsed) => {
                    cancel.cancel();
                    Err(Unanswered::Unreached(elapsed.to_string()))
                }
            };
            Message::DeviceWorktreeCleanup(Action::OtherComputerAnswered {
                generation,
                device,
                number,
                result,
            })
        })
    }

    fn listed(
        &mut self,
        generation: u64,
        computers: Vec<(String, DeviceEndpoint)>,
    ) -> Task<Message> {
        if generation != self.generation || !matches!(self.phase, FleetPhase::Listing) {
            return Task::none();
        }
        self.saved_count = Some(computers.len());
        if computers.is_empty() {
            self.phase = FleetPhase::NotChecked;
            return Task::none();
        }
        let mut entries: Vec<ComputerEntry> = computers
            .into_iter()
            .map(|(name, endpoint)| ComputerEntry {
                name,
                endpoint,
                status: ComputerStatus::Reading,
                number: 0,
                pending: None,
                error: None,
                unseen_failure: false,
            })
            .collect();
        let tasks: Vec<_> = entries
            .iter_mut()
            .map(|entry| Self::ask_entry(generation, entry, Request::Read))
            .collect();
        self.phase = FleetPhase::Active(entries);
        Task::batch(tasks)
    }

    fn answered(
        &mut self,
        generation: u64,
        device: &str,
        number: u64,
        result: Result<Reply, Unanswered>,
    ) -> Task<Message> {
        if generation != self.generation {
            return Task::none();
        }
        let FleetPhase::Active(computers) = &mut self.phase else {
            return Task::none();
        };
        let Some(entry) = computers.iter_mut().find(|entry| entry.name == device) else {
            return Task::none();
        };
        if entry.number != number {
            return Task::none();
        }
        let Some((request, _)) = entry.pending.take() else {
            return Task::none();
        };
        let change = request != Request::Read;
        entry.unseen_failure = change && !matches!(result, Ok(Reply::Policy(_)));
        match result {
            Ok(Reply::Policy(policy)) => {
                entry.status = ComputerStatus::Known(policy);
                entry.error = None;
            }
            Ok(Reply::Unusable) => {
                entry.status = ComputerStatus::Unusable;
                entry.error = None;
            }
            Err(Unanswered::Outdated(message)) => {
                entry.status = ComputerStatus::Outdated(message);
                entry.error = None;
            }
            Err(Unanswered::Refused(message)) if change => {
                entry.error = Some(message);
            }
            Err(Unanswered::Unreached(_)) if change => {
                entry.error = Some(format!(
                    "{} didn’t confirm this change. It may or may not have been saved.",
                    entry.name
                ));
            }
            Err(Unanswered::Refused(message)) => {
                entry.status = ComputerStatus::Refused(message);
                entry.error = None;
            }
            Err(Unanswered::Unreached(_)) => {
                entry.status = ComputerStatus::Unreached(
                    "Couldn’t reach or background service isn’t running.".into(),
                );
                entry.error = None;
            }
        }
        if self.applying_all && computers.iter().all(|entry| entry.pending.is_none()) {
            self.applying_all = false;
        }
        Task::none()
    }

    fn change_one(&mut self, device: &str, request: Request) -> Task<Message> {
        if self.applying_all {
            return Task::none();
        }
        let generation = self.generation;
        let FleetPhase::Active(computers) = &mut self.phase else {
            return Task::none();
        };
        let Some(entry) = computers.iter_mut().find(|entry| entry.name == device) else {
            return Task::none();
        };
        if entry.pending.is_some()
            || !matches!(
                entry.status,
                ComputerStatus::Known(Policy {
                    supported: true,
                    ..
                })
            )
        {
            return Task::none();
        }
        entry.error = None;
        Self::ask_entry(generation, entry, request)
    }

    fn apply_all(&mut self, enabled: bool, after_hours: u16) -> Task<Message> {
        if self.applying_all {
            return Task::none();
        }
        let generation = self.generation;
        let FleetPhase::Active(computers) = &mut self.phase else {
            return Task::none();
        };
        let mut tasks = Vec::new();
        for entry in computers.iter_mut() {
            if entry.pending.is_none()
                && matches!(
                    entry.status,
                    ComputerStatus::Known(Policy {
                        supported: true,
                        ..
                    })
                )
            {
                entry.error = None;
                tasks.push(Self::ask_entry(
                    generation,
                    entry,
                    Request::Apply {
                        enabled,
                        after_hours,
                    },
                ));
            }
        }
        if !tasks.is_empty() {
            self.applying_all = true;
        }
        Task::batch(tasks)
    }

    fn view(&self) -> OtherComputers<'_> {
        match &self.phase {
            FleetPhase::NotChecked => match self.saved_count {
                Some(count) if count > 0 => OtherComputers::NotChecked { count },
                _ => OtherComputers::None,
            },
            FleetPhase::Listing => OtherComputers::Checking {
                computers: Vec::new(),
            },
            FleetPhase::Active(computers) => {
                let any_reading = computers
                    .iter()
                    .any(|entry| matches!(entry.status, ComputerStatus::Reading));
                let views = computers
                    .iter()
                    .map(|entry| OtherComputerCleanup {
                        name: &entry.name,
                        status: match &entry.status {
                            ComputerStatus::Reading => OtherComputerStatus::Reading,
                            ComputerStatus::Known(policy) => OtherComputerStatus::Known {
                                supported: policy.supported,
                                enabled: policy.enabled,
                                after_hours: policy.after_hours,
                                saving: entry.pending.is_some(),
                                error: entry.error.as_deref(),
                            },
                            ComputerStatus::Unreached(detail) => {
                                OtherComputerStatus::Unreached(detail)
                            }
                            ComputerStatus::Outdated(detail) => {
                                OtherComputerStatus::Outdated(detail)
                            }
                            ComputerStatus::Refused(detail) => OtherComputerStatus::Refused(detail),
                            ComputerStatus::Unusable => OtherComputerStatus::Unusable,
                        },
                    })
                    .collect();
                if any_reading {
                    OtherComputers::Checking { computers: views }
                } else {
                    OtherComputers::Checked {
                        computers: views,
                        applying_all: self.applying_all,
                    }
                }
            }
        }
    }
}

/// Counts other saved computers without starting SSH or resolving connections.
fn count_saved_computers() -> usize {
    let _ = crate::device::resolve_local_device_id();
    let primary_id = crate::device::registry().primary().device_id();
    let known_by_name: std::collections::HashMap<String, crate::device::DeviceId> =
        crate::device::known()
            .unwrap_or_default()
            .into_iter()
            .map(|(id, device)| (device.name, id))
            .collect();
    let Ok(devices) = crate::device::list() else {
        return 0;
    };
    let mut seen_ids = std::collections::BTreeSet::new();
    if let Some(id) = primary_id {
        seen_ids.insert(id);
    }
    let mut count = 0;
    for device in devices {
        if let Some(id) = known_by_name.get(&device.name).copied()
            && !seen_ids.insert(id)
        {
            continue;
        }
        count += 1;
    }
    count
}

/// Resolves distinct saved computers into endpoints without starting their
/// daemons.
fn list_other_computers() -> Vec<(String, DeviceEndpoint)> {
    let _ = crate::device::resolve_local_device_id();
    let registry = crate::device::registry();
    let primary_id = registry.primary().device_id();
    let Ok(devices) = crate::device::list() else {
        return Vec::new();
    };
    let mut seen_ids = std::collections::BTreeSet::new();
    if let Some(id) = primary_id {
        seen_ids.insert(id);
    }
    let mut result = Vec::new();
    for device in devices {
        if let Ok(endpoint) = registry.connect_saved(&device.name) {
            if let Some(id) = endpoint.device_id()
                && !seen_ids.insert(id)
            {
                continue;
            }
            result.push((device.name, endpoint));
        }
    }
    result
}

impl Cagents {
    pub(super) fn update_device_worktree_cleanup(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Answered { number, result } => {
                if let Some(state) = &mut self.settings_ui.device_worktree_cleanup {
                    return state.answered(number, result);
                }
                Task::none()
            }
            Action::Retry => {
                if let Some(state) = &mut self.settings_ui.device_worktree_cleanup {
                    return match state.shown {
                        Shown::Unreached | Shown::Unusable => state.read(),
                        _ => Task::none(),
                    };
                }
                Task::none()
            }
            Action::SavedCountLoaded { generation, count } => {
                if generation == self.settings_ui.fleet_worktree_cleanup.count_generation {
                    self.settings_ui.fleet_worktree_cleanup.loading_count = false;
                    self.settings_ui.fleet_worktree_cleanup.saved_count = Some(count);
                }
                Task::none()
            }
            Action::CheckOtherComputers => self.settings_ui.fleet_worktree_cleanup.check(),
            Action::OtherComputersListed {
                generation,
                computers,
            } => self
                .settings_ui
                .fleet_worktree_cleanup
                .listed(generation, computers),
            Action::OtherComputerAnswered {
                generation,
                device,
                number,
                result,
            } => self
                .settings_ui
                .fleet_worktree_cleanup
                .answered(generation, &device, number, result),
            Action::SetOtherComputerEnabled { device, enabled } => self
                .settings_ui
                .fleet_worktree_cleanup
                .change_one(&device, Request::SetEnabled(enabled)),
            Action::SetOtherComputerAfterHours {
                device,
                after_hours,
            } => self
                .settings_ui
                .fleet_worktree_cleanup
                .change_one(&device, Request::SetAfterHours(after_hours)),
            Action::ApplyToAllComputers => {
                if !cfg!(target_os = "linux")
                    || self
                        .settings_persistence
                        .file_problem
                        .as_ref()
                        .is_some_and(crate::settings::FileProblem::hides_worktree_cleanup)
                {
                    return Task::none();
                }
                self.settings_ui.fleet_worktree_cleanup.apply_all(
                    self.settings.delete_finished_worktrees,
                    self.settings.delete_finished_worktrees_after_hours,
                )
            }
        }
    }

    pub(super) fn sync_device_worktree_cleanup(&mut self) -> Task<Message> {
        let visible = (self.settings_ui.category == SettingsCategory::Projects
            || !self.settings_ui.search.trim().is_empty())
            && self.settings_visible();
        let out_of_reach = self.daemon_out_of_reach();
        if let Some(state) = &mut self.settings_ui.device_worktree_cleanup {
            return state.settle(visible, out_of_reach);
        }
        self.settings_ui.fleet_worktree_cleanup.settle(visible)
    }

    /// Routes finished-worktree deletion edits in a device window to that
    /// device's daemon. Returns `None` in a local window.
    pub(super) fn worktree_cleanup_on_device(
        &mut self,
        field: SettingsField,
        value: &str,
    ) -> Option<Task<Message>> {
        let state = self.settings_ui.device_worktree_cleanup.as_mut()?;
        let request = match field {
            SettingsField::DeleteFinishedWorktrees => Request::SetEnabled(value == "true"),
            SettingsField::DeleteFinishedWorktreesAfterHours => {
                let Ok(hours) = value.trim().parse::<u16>() else {
                    return Some(Task::none());
                };
                Request::SetAfterHours(hours)
            }
            _ => return None,
        };
        Some(state.change(request))
    }

    pub(super) fn worktree_cleanup_settings(&self) -> WorktreeCleanup<'_> {
        let Some(state) = &self.settings_ui.device_worktree_cleanup else {
            return WorktreeCleanup::Here {
                other_computers: self.settings_ui.fleet_worktree_cleanup.view(),
            };
        };
        let status = match &state.shown {
            Shown::Closed | Shown::Reading => DeviceWorktreeCleanup::Reading,
            Shown::Lost => DeviceWorktreeCleanup::Unreached { again: false },
            Shown::Unreached => DeviceWorktreeCleanup::Unreached { again: true },
            Shown::Outdated(outdated) => DeviceWorktreeCleanup::Outdated(outdated),
            Shown::Refused(refusal) => DeviceWorktreeCleanup::Refused(refusal),
            Shown::Unusable => DeviceWorktreeCleanup::Unusable,
            Shown::Known(policy) => DeviceWorktreeCleanup::Known {
                supported: policy.supported,
                enabled: policy.enabled,
                after_hours: policy.after_hours,
                saving: state.pending.is_some(),
                error: state.failed.as_ref().map(|failed| failed.message.as_str()),
            },
        };
        WorktreeCleanup::Device {
            device: &state.device,
            status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux_policy(enabled: bool, after_hours: u16) -> Reply {
        Reply::Policy(Policy {
            supported: true,
            enabled,
            after_hours,
        })
    }

    #[test]
    fn device_state_handles_known_unsupported_and_unconfirmed_edits() {
        let mut state = State::new("amd".into());
        let _ = state.settle(true, false);
        assert!(matches!(state.shown, Shown::Reading));
        let number = state.number;
        let _ = state.answered(number, Ok(linux_policy(false, 24)));
        assert!(matches!(
            state.shown,
            Shown::Known(Policy {
                supported: true,
                enabled: false,
                after_hours: 24,
            })
        ));

        // Disconnecting mid-edit marks the change unconfirmed and drops to Lost.
        let _ = state.change(Request::SetEnabled(true));
        assert!(state.changing());
        let _ = state.settle(true, true);
        assert!(matches!(state.shown, Shown::Lost));
        assert!(
            state
                .failed
                .as_ref()
                .is_some_and(|failed| failed.message.contains("may or may not have been saved"))
        );

        // Unsupported (non-Linux) refuses change attempts locally without sending.
        let _ = state.settle(true, false);
        let number = state.number;
        let _ = state.answered(
            number,
            Ok(Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: 24,
            })),
        );
        let before = state.number;
        let _ = state.change(Request::SetEnabled(true));
        assert_eq!(state.number, before);
    }

    #[test]
    fn fleet_state_tracks_per_computer_edits_and_apply_all() {
        let mut fleet = FleetState::default();
        assert!(matches!(fleet.view(), OtherComputers::None));
        fleet.saved_count = Some(2);
        assert!(matches!(
            fleet.view(),
            OtherComputers::NotChecked { count: 2 }
        ));

        fleet.generation = 1;
        fleet.phase = FleetPhase::Listing;
        assert!(matches!(fleet.view(), OtherComputers::Checking { .. }));
        let _ = fleet.listed(
            1,
            vec![
                ("amd".into(), DeviceEndpoint::LOCAL),
                ("macbook".into(), DeviceEndpoint::LOCAL),
            ],
        );
        assert!(matches!(fleet.view(), OtherComputers::Checking { .. }));

        let FleetPhase::Active(computers) = &fleet.phase else {
            panic!("expected active fleet phase");
        };
        let amd_num = computers[0].number;
        let mac_num = computers[1].number;
        let _ = fleet.answered(1, "amd", amd_num, Ok(linux_policy(false, 24)));
        let _ = fleet.answered(
            1,
            "macbook",
            mac_num,
            Ok(Reply::Policy(Policy {
                supported: false,
                enabled: false,
                after_hours: 24,
            })),
        );
        assert!(matches!(
            fleet.view(),
            OtherComputers::Checked {
                applying_all: false,
                ..
            }
        ));

        // Apply all sends only to supported Linux computers.
        let _ = fleet.apply_all(true, 12);
        assert!(fleet.applying_all);
        let FleetPhase::Active(computers) = &fleet.phase else {
            panic!("expected active fleet phase");
        };
        let amd_entry = &computers[0];
        let mac_entry = &computers[1];
        assert!(matches!(
            &amd_entry.pending,
            Some((
                Request::Apply {
                    enabled: true,
                    after_hours: 12
                },
                _
            ))
        ));
        assert!(mac_entry.pending.is_none());

        let amd_apply_num = amd_entry.number;
        let _ = fleet.answered(1, "amd", amd_apply_num, Ok(linux_policy(true, 12)));
        assert!(!fleet.applying_all);
    }

    #[test]
    fn fleet_state_resets_cleanly_when_settings_closes_mid_check_or_listing() {
        let mut fleet = FleetState {
            saved_count: Some(2),
            was_visible: true,
            generation: 1,
            phase: FleetPhase::Listing,
            ..Default::default()
        };
        // Closing while listing cancels it so late listed() cannot start SSH reads.
        let _ = fleet.settle(false);
        assert!(matches!(fleet.phase, FleetPhase::NotChecked));
        assert!(matches!(
            fleet.view(),
            OtherComputers::NotChecked { count: 2 }
        ));
        let _ = fleet.listed(1, vec![("amd".into(), DeviceEndpoint::LOCAL)]);
        assert!(matches!(fleet.phase, FleetPhase::NotChecked));

        // Closing while reading resets back to NotChecked instead of sticking on Reading.
        fleet.generation = 2;
        fleet.phase = FleetPhase::Listing;
        let _ = fleet.listed(2, vec![("amd".into(), DeviceEndpoint::LOCAL)]);
        assert!(matches!(fleet.view(), OtherComputers::Checking { .. }));
        let _ = fleet.settle(false);
        assert!(matches!(fleet.phase, FleetPhase::NotChecked));
        assert!(matches!(
            fleet.view(),
            OtherComputers::NotChecked { count: 1 }
        ));
    }

    /// A change that fails after Settings closed is shown when it opens
    /// again. Once it was shown, closing Settings forgets the computers.
    #[test]
    fn a_change_that_fails_with_settings_closed_is_shown_when_it_opens() {
        let mut fleet = FleetState {
            generation: 1,
            phase: FleetPhase::Listing,
            ..Default::default()
        };
        let _ = fleet.listed(
            1,
            vec![
                ("amd".into(), DeviceEndpoint::LOCAL),
                ("box".into(), DeviceEndpoint::LOCAL),
            ],
        );
        for device in ["amd", "box"] {
            let _ = fleet.answered(1, device, 1, Ok(linux_policy(false, 24)));
        }
        let _ = fleet.settle(true);
        for device in ["amd", "box"] {
            let _ = fleet.change_one(device, Request::SetEnabled(true));
        }
        let _ = fleet.settle(false);
        let _ = fleet.answered(1, "amd", 2, Err(Unanswered::Unreached("reset".into())));
        let _ = fleet.settle(false);
        let _ = fleet.answered(1, "box", 2, Ok(linux_policy(true, 24)));
        let _ = fleet.settle(false);

        let _ = fleet.settle(true);
        let OtherComputers::Checked { computers, .. } = fleet.view() else {
            panic!("expected Checked");
        };
        let [amd, other] = &computers[..] else {
            panic!("expected two computers");
        };
        assert!(matches!(
            amd.status,
            OtherComputerStatus::Known {
                enabled: false,
                saving: false,
                error: Some(error),
                ..
            } if error.contains("may or may not have been saved")
        ));
        assert!(matches!(
            other.status,
            OtherComputerStatus::Known {
                enabled: true,
                error: None,
                ..
            }
        ));

        let _ = fleet.settle(false);
        assert!(matches!(
            fleet.view(),
            OtherComputers::NotChecked { count: 2 }
        ));
    }

    #[test]
    fn fleet_state_maps_outdated_refused_unreached_and_unusable() {
        let mut fleet = FleetState {
            generation: 1,
            phase: FleetPhase::Listing,
            ..Default::default()
        };
        let _ = fleet.listed(
            1,
            vec![
                ("old".into(), DeviceEndpoint::LOCAL),
                ("refused".into(), DeviceEndpoint::LOCAL),
                ("down".into(), DeviceEndpoint::LOCAL),
                ("broken".into(), DeviceEndpoint::LOCAL),
            ],
        );
        let nums: Vec<u64> = match &fleet.phase {
            FleetPhase::Active(entries) => entries.iter().map(|entry| entry.number).collect(),
            _ => unreachable!(),
        };
        let _ = fleet.answered(
            1,
            "old",
            nums[0],
            Err(Unanswered::Outdated("update".into())),
        );
        let _ = fleet.answered(1, "refused", nums[1], Err(Unanswered::Refused("no".into())));
        let _ = fleet.answered(
            1,
            "down",
            nums[2],
            Err(Unanswered::Unreached("timeout".into())),
        );
        let _ = fleet.answered(1, "broken", nums[3], Ok(Reply::Unusable));

        let OtherComputers::Checked { computers, .. } = fleet.view() else {
            panic!("expected Checked");
        };
        assert!(matches!(
            computers[0].status,
            OtherComputerStatus::Outdated("update")
        ));
        assert!(matches!(
            computers[1].status,
            OtherComputerStatus::Refused("no")
        ));
        assert!(matches!(
            computers[2].status,
            OtherComputerStatus::Unreached(_)
        ));
        assert!(matches!(computers[3].status, OtherComputerStatus::Unusable));
    }
}
