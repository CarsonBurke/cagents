//! Asks whether to trust a project before a chat starts in it, where the
//! person turned off trusting projects on their own (#9056). The first message
//! stays in the composer until they answer, and is sent once the answer is
//! saved: the daemon that starts the chat reads it from the settings.

use super::*;
use cagents::project_trust::{self, Decision, Place};

/// A project's trust a draft waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Question {
    /// The project, by the path its answer is kept under.
    project: PathBuf,
    /// Where the draft would start, and with what. A draft moved elsewhere
    /// no longer asks this.
    directory: PathBuf,
    provider: Provider,
    /// What trusting the project turns on, each in a few words.
    brings: Vec<String>,
    /// The save that carries the answer, and what the settings held before.
    saving: Option<(u64, Option<bool>)>,
}

impl Question {
    /// The question a chat `launch` starts has to ask, if any.
    fn of(
        launch: &chat::Launch,
        projects: &[crate::workspace_model::ModelProject],
        settings: &AppSettings,
    ) -> Option<Self> {
        let recipe = &launch.recipe;
        let home = recipe.environment.get("HOME").map(Path::new);
        let place = Place::of(&recipe.working_directory, projects, home)?;
        if project_trust::decide(launch.provider, recipe, &place, settings) != Decision::Ask {
            return None;
        }
        let brings = project_trust::brings(launch.provider, recipe, &place);
        (!brings.is_empty()).then(|| Self {
            project: place.project,
            directory: recipe.working_directory.clone(),
            provider: launch.provider,
            brings,
            saving: None,
        })
    }

    fn asks_about(&self, launch: &chat::Launch) -> bool {
        self.provider == launch.provider && self.directory == launch.recipe.working_directory
    }

    fn key(&self) -> String {
        self.project.to_string_lossy().into_owned()
    }
}

/// A draft whose project was looked at, off the UI thread.
#[derive(Clone)]
pub struct Checked {
    checkpoint: DraftStartCheckpoint,
    question: Option<Question>,
}

impl Cagents {
    /// Looks at what the project of `pending` brings, when the person is to be
    /// asked about it. Hands `pending` back when there is nothing to look at:
    /// a device's own daemon decides there.
    pub(super) fn check_project_trust(
        &mut self,
        pending: DraftStartCheckpoint,
    ) -> Result<Task<Message>, DraftStartCheckpoint> {
        if self.settings.trust_projects_in_chats
            || pending.backend.is_some()
            || !matches!(
                pending.candidate.launch.provider,
                Provider::Claude | Provider::Codex | Provider::Muse
            )
        {
            return Err(pending);
        }
        let projects = self.workspace_model.projects.clone();
        let settings = self.settings.clone();
        let Some(runtime) = self.chat_card_runtime_mut(pending.target) else {
            return Ok(Task::none());
        };
        runtime.draft_permission.checking_start = Some(pending.attempt);
        Ok(cosmic::task::future(async move {
            let launch = pending.candidate.launch.clone();
            let question =
                tokio::task::spawn_blocking(move || Question::of(&launch, &projects, &settings))
                    .await
                    // The chat still says what is off once it started.
                    .unwrap_or_default();
            action(Action::ProjectTrustChecked(Box::new(Checked {
                checkpoint: pending,
                question,
            })))
        }))
    }

    pub(super) fn project_trust_checked(&mut self, checked: Checked) -> Task<Message> {
        let Checked {
            checkpoint,
            question,
        } = checked;
        let target = checkpoint.target;
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.draft_permission.checking_start != Some(checkpoint.attempt) {
            return Task::none();
        }
        runtime.draft_permission.checking_start = None;
        runtime.project_trust = question;
        let asks = runtime.project_trust.is_some();
        if let Some((reason, note)) = self.draft_start_held(target).or_else(|| {
            self.draft_start_changed(
                &checkpoint,
                "The draft changed while checking its project. Review it and send again.",
            )
        }) {
            return self.decline_send(target, reason, note);
        }
        if asks {
            return self.decline_send(
                target,
                SendRefusal::ProjectTrust,
                "Your message is sent once you choose whether to trust this project.",
            );
        }
        self.save_draft_start(checkpoint)
    }

    /// Keeps the person's answer for the project draft `target` asks about.
    /// Its message is sent once the answer is saved.
    pub(super) fn answer_project_trust(&mut self, target: Target, trusted: bool) -> Task<Message> {
        let Some(key) = self
            .chat_card_runtime_mut(target)
            .and_then(|runtime| runtime.project_trust.as_ref())
            .filter(|question| question.saving.is_none())
            .map(Question::key)
        else {
            return Task::none();
        };
        let before = self.settings.project_trust.insert(key, trusted);
        let save = self.save_settings_task(false);
        let generation = self.settings_persistence.save_generation;
        if let Some(question) = self
            .chat_card_runtime_mut(target)
            .and_then(|runtime| runtime.project_trust.as_mut())
        {
            question.saving = Some((generation, before));
        }
        save
    }

    /// Sends the drafts whose answer a settings save of `generation` carried,
    /// or gives back the question when it failed.
    pub(in crate::app) fn project_trust_saved(
        &mut self,
        generation: u64,
        saved: bool,
    ) -> Task<Message> {
        let waiting: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => {
                    let question = runtime.project_trust.as_ref()?;
                    let (save, before) = question.saving?;
                    // A failed save settles only its own answer; one that
                    // succeeded holds every answer before it too.
                    (save == generation || (saved && save < generation))
                        .then(|| (runtime.target, question.key(), before))
                }
                _ => None,
            })
            .collect();
        let mut tasks = Vec::new();
        for (target, key, before) in waiting {
            let Some(runtime) = self.chat_card_runtime_mut(target) else {
                continue;
            };
            if saved {
                let asked = runtime.project_trust.take();
                if runtime.choosing()
                    && asked.is_some_and(|question| question.asks_about(&runtime.session.launch))
                {
                    tasks.push(self.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
                }
                continue;
            }
            if let Some(question) = runtime.project_trust.as_mut() {
                question.saving = None;
            }
            match before {
                Some(answer) => self.settings.project_trust.insert(key, answer),
                None => self.settings.project_trust.remove(&key),
            };
            tasks.push(self.decline_send(
                target,
                SendRefusal::ProjectTrust,
                "Couldn't save your answer, so your message wasn't sent. Choose again to retry.",
            ));
        }
        Task::batch(tasks)
    }

    /// The card that asks draft `runtime`'s question, where its agent's other
    /// requests are shown.
    pub(super) fn project_trust_card<'a>(&self, runtime: &Runtime) -> Option<Element<'a, Message>> {
        let question = runtime.project_trust.as_ref().filter(|question| {
            runtime.choosing() && question.asks_about(&runtime.session.launch)
        })?;
        Some(question.view(runtime.target, self.project_trust_name(&question.project)))
    }

    /// What the sidebar calls the project recorded under `project`.
    pub(in crate::app) fn project_trust_name(&self, project: &Path) -> String {
        let listed = self
            .workspace_model
            .projects
            .iter()
            .find(|listed| listed.repository == project)
            .map(|listed| listed.name.clone());
        listed.unwrap_or_else(|| {
            crate::workspace_model::primary_checkout(project)
                .display()
                .to_string()
        })
    }
}

impl Question {
    fn view<'a>(&self, target: Target, project: String) -> Element<'a, Message> {
        let answer = |trusted| {
            self.saving
                .is_none()
                .then_some(Message::ChatUi(Action::AnswerProjectTrust(target, trusted)))
        };
        let heading = widget::row::with_children(vec![
            crate::sidebar::attention_mark(
                crate::sidebar::AttentionState::Approval,
                design::ROW_ICON_SIZE,
            ),
            design::heading(format!("Trust {project}?"))
                .live(iced_accessibility::accesskit::Live::Polite)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        let buttons = widget::row::with_children(vec![
            crate::ui_controls::button::primary("Trust project")
                .on_press_maybe(answer(true))
                .into(),
            crate::ui_controls::button::secondary("Don’t trust")
                .on_press_maybe(answer(false))
                .into(),
        ])
        .spacing(space::S);
        widget::container(
            widget::column::with_children(vec![
                heading.into(),
                design::body(format!(
                    "It brings its own {}. Trust it only if you trust who wrote it.",
                    listed(&self.brings)
                ))
                .into(),
                design::caption(format!(
                    "Without trust, {} starts and leaves them off. You can change your answer in Settings, under Projects.",
                    self.provider.label()
                ))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
                buttons.into(),
            ])
            .spacing(space::S)
            .width(Length::Fill),
        )
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            true,
        ))
        .padding(space::M)
        .width(Length::Fill)
        .into()
    }
}

/// "a", "a and b", "a, b and c".
fn listed(items: &[String]) -> String {
    match items {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        items => items.concat(),
    }
}

#[cfg(test)]
mod tests;
