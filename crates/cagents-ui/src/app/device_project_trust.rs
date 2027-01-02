//! Which projects chats on this window's device trust. They're in the
//! device's settings, so its daemon is asked for them and to change them, and
//! this computer's own answers are neither shown nor written.

use super::{
    device_asking::{Asking, Question, Shown},
    *,
};
use cagents::device_service::{
    Unanswered,
    project_trust::{Answers, Reply, Request, ask_device},
};
use cagents_project_trust as project_trust;
use cagents_ui_settings::{DeviceAnswers, Trust};

#[derive(Clone, Debug)]
pub enum Action {
    Answered {
        number: u64,
        result: Result<Reply, Unanswered>,
    },
    Retry,
}

pub(super) type State = Asking<Request>;

impl Question for Request {
    type Reply = Reply;
    type Known = Answers;

    const READ: Self = Self::Read;
    const ABOUT: &'static str = "trusted projects";

    fn ask(self, cancel: &CancellationToken) -> Result<Reply, Unanswered> {
        ask_device(self, cancel)
    }

    fn known(reply: Reply) -> Option<Answers> {
        match reply {
            Reply::Answers(answers) => Some(answers),
            Reply::Unusable => None,
        }
    }

    fn answered(number: u64, result: Result<Reply, Unanswered>) -> Message {
        Message::DeviceProjectTrust(Action::Answered { number, result })
    }

    fn refused(device: &str, _refusal: String) -> String {
        format!("Couldn’t save this on {device}.")
    }
}

impl Cagents {
    pub(super) fn update_device_project_trust(&mut self, action: Action) -> Task<Message> {
        let Some(state) = &mut self.settings_ui.device_trust else {
            return Task::none();
        };
        match action {
            Action::Answered { number, result } => {
                let task = state.answered(number, result);
                let picker = &mut self.settings_ui.trusted_projects;
                if state.failed.is_none() || !picker.is_open() {
                    return task;
                }
                // What went wrong is said under the picker, where its open
                // list would cover it.
                picker.close();
                let keyboard = crate::ui_controls::return_focus(
                    crate::ui_controls::multi_select::trigger_id("settings.trusted_projects"),
                );
                Task::batch([task, keyboard.map(cosmic::Action::App)])
            }
            Action::Retry => state.retry(),
        }
    }

    pub(super) fn sync_device_project_trust(&mut self) -> Task<Message> {
        if self.settings_ui.device_trust.is_none() {
            return Task::none();
        }
        let visible = (self.settings_ui.category == SettingsCategory::Projects
            || !self.settings_ui.search.trim().is_empty())
            && self.settings_visible()
            || self.project_page.project().is_some() && self.settings_pane_visible();
        let out_of_reach = self.daemon_out_of_reach();
        let Some(state) = &mut self.settings_ui.device_trust else {
            return Task::none();
        };
        let task = state.settle(visible, out_of_reach);
        // The picker goes with the answers, and isn't to come back open.
        if !matches!(state.shown, Shown::Known(_)) {
            self.settings_ui.trusted_projects.close();
        }
        task
    }

    /// Answers whether chats trust projects nobody answered for. `None` when
    /// this computer's settings hold that.
    pub(super) fn trust_projects_on_device(&mut self, automatic: bool) -> Option<Task<Message>> {
        let state = self.settings_ui.device_trust.as_mut()?;
        Some(state.change(Request::SetAutomatic(automatic)))
    }

    pub(super) fn trust_project(&mut self, project: String, trusted: bool) -> Task<Message> {
        if let Some(state) = &mut self.settings_ui.device_trust {
            return state.change(Request::SetProject { project, trusted });
        }
        self.settings.project_trust.insert(project, trusted);
        let save = self.save_settings_task(false);
        self.refresh_settings_feedback();
        save
    }

    /// Whether this computer's settings file can't say which projects chats
    /// here trust.
    pub(super) fn trust_unreadable(&self) -> bool {
        self.settings_persistence
            .file_problem
            .as_ref()
            .is_some_and(crate::settings::FileProblem::hides_trust)
    }

    /// The projects as the device answered for them. One it said nothing of
    /// isn't listed: neither its settings nor this computer's files tell what
    /// chats there go by.
    fn device_project_answers(&self, answers: &Answers) -> Vec<cagents_ui_settings::ProjectAnswer> {
        let mut projects: Vec<_> = answers
            .projects
            .iter()
            .map(|(project, answer)| cagents_ui_settings::ProjectAnswer {
                project: project.clone(),
                name: self.trust_row_name(Path::new(project)),
                trusted: answer.trusted,
                off_with: answer
                    .off_with
                    .as_deref()
                    .map(|folder| project_trust::shown(Path::new(folder))),
            })
            .collect();
        projects.sort_by_cached_key(|answer| (answer.name.to_lowercase(), answer.project.clone()));
        projects
    }

    /// The trust the Settings pane shows.
    pub(super) fn project_trust(&self) -> Trust<'_> {
        let Some(state) = &self.settings_ui.device_trust else {
            return Trust::Here(self.project_trust_answers().to_vec());
        };
        let answers = match &state.shown {
            Shown::Closed | Shown::Reading => DeviceAnswers::Reading,
            Shown::Lost => DeviceAnswers::Unreached { again: false },
            Shown::Unreached => DeviceAnswers::Unreached { again: true },
            Shown::Outdated(outdated) => DeviceAnswers::Outdated(outdated),
            Shown::Refused(refusal) => DeviceAnswers::Refused(refusal),
            Shown::Unusable => DeviceAnswers::Unusable,
            Shown::Known(answers) => {
                let error = state.failed.as_ref().map(|failed| failed.message.as_str());
                let of_project = state
                    .failed
                    .as_ref()
                    .is_some_and(|failed| matches!(failed.request, Request::SetProject { .. }));
                let (automatic_error, projects_error) = if of_project {
                    (None, error)
                } else {
                    (error, None)
                };
                DeviceAnswers::Known {
                    automatic: answers.automatic,
                    projects: self.device_project_answers(answers),
                    saving: state.pending.is_some(),
                    automatic_error,
                    projects_error,
                }
            }
        };
        Trust::Device {
            device: state.device(),
            answers,
        }
    }
}

#[cfg(test)]
mod tests;
