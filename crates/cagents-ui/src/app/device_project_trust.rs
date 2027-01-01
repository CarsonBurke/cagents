//! Which projects chats on this window's device trust. They're in the
//! device's settings, so its daemon is asked for them and to change them, and
//! this computer's own answers are neither shown nor written.

use super::*;
use cagents::device_service::{
    Unanswered,
    project_trust::{Answers, Reply, Request, ask_device},
};
use cagents_project_trust as project_trust;
use cagents_ui_settings::{DeviceAnswers, Trust};

/// How long a request may take, with the connection it's made on.
const WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug)]
pub enum Action {
    Answered {
        number: u64,
        result: Result<Reply, Unanswered>,
    },
    Retry,
}

pub(super) struct State {
    device: String,
    shown: Shown,
    /// Counts requests, so an answer to an abandoned one is told apart.
    number: u64,
    pending: Option<(Request, CancellationToken)>,
    failed: Option<Failed>,
}

/// The last change, if the device didn't confirm it.
struct Failed {
    request: Request,
    message: String,
    /// It was on screen, so leaving the page is done with it.
    seen: bool,
}

enum Shown {
    /// Nobody looks at them. They're read anew when someone does.
    Closed,
    /// The device is out of reach. They're read once it's back.
    Lost,
    Reading,
    /// What the device last confirmed.
    Known(Answers),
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

    /// What the person calls the device.
    pub(super) fn device(&self) -> &str {
        &self.device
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
            Message::DeviceProjectTrust(Action::Answered { number, result })
        })
    }

    fn read(&mut self) -> Task<Message> {
        self.shown = Shown::Reading;
        self.ask(Request::Read)
    }

    /// Asks the device for a change. The switches keep what it last confirmed
    /// until it answers, and take no other change meanwhile.
    fn change(&mut self, request: Request) -> Task<Message> {
        if self.pending.is_some() || !matches!(self.shown, Shown::Known(_)) {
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
            tracing::warn!(%error, ?request, "The device didn't answer about trusted projects");
        }
        self.shown = match result {
            Ok(Reply::Answers(answers)) => Shown::Known(answers),
            Ok(Reply::Unusable) => Shown::Unusable,
            Err(Unanswered::Outdated(outdated)) => Shown::Outdated(outdated),
            Err(Unanswered::Unreached(_)) if change => {
                self.unconfirmed(request);
                // The last answers stay, without a change to make, until the
                // device says what it has now.
                return self.ask(Request::Read);
            }
            Err(Unanswered::Refused(_)) if change => {
                self.fail(request, format!("Couldn’t save this on {}.", self.device));
                return Task::none();
            }
            Err(Unanswered::Unreached(_)) => Shown::Unreached,
            Err(Unanswered::Refused(refusal)) => Shown::Refused(refusal),
        };
        Task::none()
    }

    fn fail(&mut self, request: Request, message: String) {
        self.failed = Some(Failed {
            request,
            message,
            seen: false,
        });
    }

    /// The device may have made the change and not got to say so.
    fn unconfirmed(&mut self, request: Request) {
        let message = format!(
            "{} didn’t confirm this change. It may or may not have been saved.",
            self.device
        );
        self.fail(request, message);
    }

    fn abandon(&mut self) {
        if let Some((_, cancel)) = self.pending.take() {
            cancel.cancel();
        }
    }

    fn changing(&self) -> bool {
        matches!(&self.pending, Some((request, _)) if *request != Request::Read)
    }

    /// Reads the answers when they come into view, and drops them when they
    /// can no longer be vouched for.
    fn settle(&mut self, visible: bool, out_of_reach: bool) -> Task<Message> {
        if out_of_reach {
            if self.changing()
                && let Some((request, cancel)) = self.pending.take()
            {
                cancel.cancel();
                self.unconfirmed(request);
            }
            self.abandon();
            self.shown = Shown::Lost;
        } else if !visible {
            // Leaving the page doesn't take a change back.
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

    /// The window connected anew, maybe to a newer daemon.
    pub(super) fn reconnected(&mut self) {
        if !self.changing() {
            self.abandon();
            self.shown = Shown::Closed;
        }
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
            Action::Retry => match state.shown {
                Shown::Unreached | Shown::Unusable => state.read(),
                _ => Task::none(),
            },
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
            device: &state.device,
            answers,
        }
    }
}

#[cfg(test)]
mod tests;
