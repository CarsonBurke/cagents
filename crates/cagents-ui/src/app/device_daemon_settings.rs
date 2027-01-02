//! What the background service of this window's device goes by. It's in the
//! device's settings, so its daemon is asked for it and to change it, and
//! this computer's own settings are neither shown nor written.

use super::{
    device_asking::{Asking, Question, Shown},
    *,
};
use cagents::device_service::{
    Unanswered,
    daemon_settings::{Change, Reply, Request, Settings, ask_device},
};
use cagents_ui_settings::{DaemonSettings, DeviceDaemonSettings};

#[derive(Clone, Debug)]
pub enum Action {
    Answered {
        number: u64,
        result: Result<Reply, Unanswered>,
    },
    Retry,
}

impl Question for Request {
    type Reply = Reply;
    type Known = Settings;

    const READ: Self = Self::Read;
    const ABOUT: &'static str = "what its background service goes by";

    fn ask(self, cancel: &CancellationToken) -> Result<Reply, Unanswered> {
        ask_device(self, cancel)
    }

    fn known(reply: Reply) -> Option<Settings> {
        match reply {
            Reply::Settings(settings) => Some(settings),
            Reply::Unusable => None,
        }
    }

    fn replaces(&self, earlier: &Self) -> bool {
        field_of(self) == field_of(earlier)
    }

    fn answered(number: u64, result: Result<Reply, Unanswered>) -> Message {
        Message::DeviceDaemonSettings(Action::Answered { number, result })
    }
}

pub(super) struct State {
    pub(super) asking: Asking<Request>,
    /// What the page shows: the device's settings with the changes it is still
    /// making, and text that is being typed.
    pub(super) draft: SettingsDraft,
}

impl State {
    pub(super) fn new(device: String) -> Self {
        Self {
            asking: Asking::new(device),
            draft: SettingsDraft::from_settings(&AppSettings::default()),
        }
    }

    /// What is said of text that the device was never asked to save.
    fn not_saved(&self) -> String {
        format!(
            "This wasn’t saved on {}. Enter it again.",
            self.asking.device()
        )
    }

    /// The device's settings once it has made the changes it was asked for.
    /// The rest of them are of no interest and stand as they come.
    fn wanted(&self) -> Option<AppSettings> {
        let Shown::Known(known) = &self.asking.shown else {
            return None;
        };
        let mut wanted = AppSettings {
            notify_merged_worktrees: known.notify_merged_worktrees,
            managed_worktree_directory: known.managed_worktree_directory.clone(),
            work_stale_after_days: known.work_stale_after_days,
            credit_cagents_in_commits: known.credit_cagents_in_commits,
            send_problems_back: known.send_problems_back,
            resume_sessions_after_reboot: known.resume_sessions_after_reboot,
            ..AppSettings::default()
        };
        for request in self.asking.unconfirmed_changes() {
            let Request::Change(change) = request else {
                continue;
            };
            match change.clone() {
                Change::NotifyMergedWorktrees(on) => wanted.notify_merged_worktrees = on,
                Change::ManagedWorktreeDirectory(directory) => {
                    wanted.managed_worktree_directory = directory;
                }
                Change::WorkStaleAfterDays(days) => wanted.work_stale_after_days = days,
                Change::CreditCagentsInCommits(on) => wanted.credit_cagents_in_commits = on,
                Change::SendProblemsBack(on) => wanted.send_problems_back = on,
                Change::ResumeSessionsAfterReboot(on) => wanted.resume_sessions_after_reboot = on,
            }
        }
        Some(wanted)
    }
}

/// The change that gives `field` the value it has in `settings`.
fn change_of(field: SettingsField, settings: AppSettings) -> Option<Change> {
    Some(match field {
        SettingsField::NotifyMergedWorktrees => {
            Change::NotifyMergedWorktrees(settings.notify_merged_worktrees)
        }
        SettingsField::ManagedWorktreeDirectory => {
            Change::ManagedWorktreeDirectory(settings.managed_worktree_directory)
        }
        SettingsField::WorkStaleAfterDays => {
            Change::WorkStaleAfterDays(settings.work_stale_after_days)
        }
        SettingsField::CreditCagentsInCommits => {
            Change::CreditCagentsInCommits(settings.credit_cagents_in_commits)
        }
        SettingsField::SendProblemsBack => Change::SendProblemsBack(settings.send_problems_back),
        SettingsField::ResumeSessionsAfterReboot => {
            Change::ResumeSessionsAfterReboot(settings.resume_sessions_after_reboot)
        }
        _ => return None,
    })
}

/// The setting a request changes.
fn field_of(request: &Request) -> Option<SettingsField> {
    let Request::Change(change) = request else {
        return None;
    };
    Some(match change {
        Change::NotifyMergedWorktrees(_) => SettingsField::NotifyMergedWorktrees,
        Change::ManagedWorktreeDirectory(_) => SettingsField::ManagedWorktreeDirectory,
        Change::WorkStaleAfterDays(_) => SettingsField::WorkStaleAfterDays,
        Change::CreditCagentsInCommits(_) => SettingsField::CreditCagentsInCommits,
        Change::SendProblemsBack(_) => SettingsField::SendProblemsBack,
        Change::ResumeSessionsAfterReboot(_) => SettingsField::ResumeSessionsAfterReboot,
    })
}

impl Cagents {
    pub(super) fn update_device_daemon_settings(&mut self, action: Action) -> Task<Message> {
        let Some(state) = &mut self.settings_ui.device_daemon_settings else {
            return Task::none();
        };
        let task = match action {
            Action::Answered { number, result } => state.asking.answered(number, result),
            Action::Retry => state.asking.retry(),
        };
        let saved = state.asking.failed.is_none() && matches!(state.asking.shown, Shown::Known(_));
        self.keep_dropped_text();
        self.redraft_device_daemon_settings();
        self.refresh_settings_feedback();
        if !saved {
            // Its row says what became of the change.
            self.settings_ui.dismiss_saved();
        }
        task
    }

    pub(super) fn sync_device_daemon_settings(&mut self) -> Task<Message> {
        if self.settings_ui.device_daemon_settings.is_none() {
            return Task::none();
        }
        // Text that waits to be taken is still for the page it was typed on.
        let typing = self
            .settings_ui
            .pending
            .keys()
            .any(|field| SettingsField::OF_THE_DAEMON.contains(field));
        let visible = typing
            || (matches!(
                self.settings_ui.category,
                SettingsCategory::General
                    | SettingsCategory::Notifications
                    | SettingsCategory::Projects
            ) || !self.settings_ui.search.trim().is_empty())
                && self.settings_visible();
        let out_of_reach = self.daemon_out_of_reach();
        let Some(state) = &mut self.settings_ui.device_daemon_settings else {
            return Task::none();
        };
        let changing = state.asking.changing();
        let task = state.asking.settle(visible, out_of_reach);
        let lost = changing && !state.asking.changing();
        self.keep_dropped_text();
        if lost {
            // The device went out of reach with the change.
            self.refresh_settings_feedback();
            self.settings_ui.dismiss_saved();
        }
        task
    }

    /// Keeps text that was to be saved after another change, when the device
    /// could no longer be asked, and says so on its row.
    fn keep_dropped_text(&mut self) {
        let Some(state) = &mut self.settings_ui.device_daemon_settings else {
            return;
        };
        for request in state.asking.take_dropped() {
            if let Some(field) = field_of(&request)
                // What is typed since is still to be saved.
                && !self.settings_ui.pending.contains_key(&field)
            {
                self.settings_ui.invalid.insert(field, state.not_saved());
                // What became of an earlier value would be read as this one's.
                state
                    .asking
                    .failed
                    .take_if(|failed| field_of(&failed.request) == Some(field));
            }
        }
    }

    /// Whether the device this window works with holds `field`, which is then
    /// neither read from this computer's settings nor saved there.
    pub(super) fn held_by_device(&self, field: SettingsField) -> bool {
        self.settings_ui.device_daemon_settings.is_some()
            && SettingsField::OF_THE_DAEMON.contains(&field)
    }

    /// Changes `field` on the device that holds it. `None` where this
    /// computer's settings do.
    pub(super) fn change_daemon_setting_on_device(
        &mut self,
        field: SettingsField,
        value: &str,
    ) -> Option<Task<Message>> {
        if !self.held_by_device(field) {
            return None;
        }
        self.settings_ui.pending.remove(&field);
        let state = self.settings_ui.device_daemon_settings.as_mut()?;
        state.draft.set(field, value.to_owned());
        let Some(wanted) = state.wanted() else {
            // The device was lost while this was typed. The text stays, and
            // its row says so once there is one again.
            self.settings_ui.invalid.insert(field, state.not_saved());
            self.refresh_settings_feedback();
            return Some(Task::none());
        };
        // What became of an earlier change to it is of no interest now.
        let forget = |state: &mut State| {
            state
                .asking
                .failed
                .take_if(|failed| field_of(&failed.request) == Some(field));
        };
        let task = match settings_update(&wanted, field, value) {
            SettingsDecision::Invalid(reason) => {
                forget(state);
                self.settings_ui.invalid.insert(field, reason);
                Task::none()
            }
            SettingsDecision::Unchanged => {
                forget(state);
                self.settings_ui.invalid.remove(&field);
                Task::none()
            }
            SettingsDecision::Persist(settings) => {
                self.settings_ui.invalid.remove(&field);
                change_of(field, settings).map_or_else(Task::none, |change| {
                    state.asking.change_after(Request::Change(change))
                })
            }
        };
        self.redraft_device_daemon_settings();
        self.refresh_settings_feedback();
        Some(task)
    }

    /// Shows what the device has or was asked for, except in a field whose
    /// text is still being typed or was refused.
    pub(super) fn redraft_device_daemon_settings(&mut self) {
        let Some(state) = &mut self.settings_ui.device_daemon_settings else {
            return;
        };
        let Some(wanted) = state.wanted() else {
            return;
        };
        let mut draft = SettingsDraft::from_settings(&wanted);
        for field in self
            .settings_ui
            .pending
            .keys()
            .chain(self.settings_ui.invalid.keys())
        {
            draft.keep_typed(*field, &state.draft);
        }
        state.draft = draft;
    }

    /// The version of Git on the computer this window works with, when it is
    /// known to be too old to credit cagents in commits.
    pub(super) fn outdated_git(&self) -> Option<&str> {
        let Some(state) = &self.settings_ui.device_daemon_settings else {
            return self.settings_ui.outdated_git.as_deref();
        };
        match &state.asking.shown {
            Shown::Known(known) => known.outdated_git.as_deref(),
            _ => None,
        }
    }

    /// The daemon's settings as the Settings pane shows them.
    pub(super) fn daemon_settings(&self) -> DaemonSettings<'_> {
        let Some(state) = &self.settings_ui.device_daemon_settings else {
            return DaemonSettings::Here;
        };
        let status = match &state.asking.shown {
            Shown::Closed | Shown::Reading => DeviceDaemonSettings::Reading,
            Shown::Lost => DeviceDaemonSettings::Unreached { again: false },
            Shown::Unreached => DeviceDaemonSettings::Unreached { again: true },
            Shown::Outdated(_) => DeviceDaemonSettings::Outdated,
            Shown::Refused(refusal) => DeviceDaemonSettings::Refused(refusal),
            Shown::Unusable => DeviceDaemonSettings::Unusable,
            Shown::Known(_) => DeviceDaemonSettings::Known {
                draft: &state.draft,
                saving: state.asking.pending.is_some(),
                error: state.asking.failed.as_ref().and_then(|failed| {
                    field_of(&failed.request).map(|field| (field, failed.message.as_str()))
                }),
            },
        };
        DaemonSettings::Device {
            device: state.asking.device(),
            status,
        }
    }
}

#[cfg(test)]
mod tests;
