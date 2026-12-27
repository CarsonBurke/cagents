//! Asks whether to trust a project before a chat starts in it, where the
//! person turned off trusting projects on their own (#9056). The first message
//! stays in the composer until they answer, and is sent once the answer is
//! saved: the daemon that starts the chat reads it from the settings.

use super::*;
use cagents_project_trust::{self as project_trust, Brings, Decision, Place, payer};

/// A project's trust a draft waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Question {
    /// The project, by the path its answer is kept under.
    project: PathBuf,
    /// Where the draft would start, and with what. A draft moved elsewhere
    /// no longer asks this.
    directory: PathBuf,
    provider: Provider,
    /// What trusting the project turns on.
    brings: Brings,
    /// Whether the folder is known to be the project's. The answer for one
    /// that isn't is its own.
    confirmed: bool,
    /// The draft's revision when its message was sent, to send it unchanged
    /// once another chat's answer settles this.
    revision: u64,
    /// The save that carries the answer.
    saving: Option<u64>,
}

impl Question {
    /// The question a chat `launch` starts has to ask, if any.
    fn of(
        launch: &chat::Launch,
        projects: &[crate::workspace_model::ModelProject],
        settings: &AppSettings,
        revision: u64,
    ) -> Option<Self> {
        let recipe = &launch.recipe;
        let home = recipe.environment.get("HOME").map(Path::new);
        let place = Place::of(&recipe.working_directory, projects, home)?;
        if project_trust::decide(launch.provider, recipe, &place, settings) != Decision::Ask {
            return None;
        }
        let brings = project_trust::brings(launch.provider, recipe, &place);
        (!brings.is_nothing()).then(|| Self {
            confirmed: place.confirmed(),
            project: place.project,
            directory: recipe.working_directory.clone(),
            provider: launch.provider,
            brings,
            revision,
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

/// What the settings' list of projects depends on.
#[derive(Clone, PartialEq)]
struct Listed {
    projects: Vec<crate::workspace_model::ModelProject>,
    answers: std::collections::BTreeMap<String, bool>,
    automatic: bool,
    /// Whether the settings file could be read for them.
    known: bool,
}

/// The settings' list of projects, worked out off the UI thread: whether one
/// is off with a folder around it is for the disk to say.
#[derive(Default)]
pub(in crate::app) struct Answers {
    read: Option<Listed>,
    generation: u64,
    listed: Vec<cagents_ui_settings::ProjectAnswer>,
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
    ) -> Result<Task<Message>, Box<DraftStartCheckpoint>> {
        if self.settings.trust_projects_in_chats
            || pending.backend.is_some()
            || !matches!(
                pending.candidate.launch.provider,
                Provider::Claude | Provider::Codex | Provider::Muse
            )
        {
            return Err(Box::new(pending));
        }
        let projects = self.workspace_model.projects.clone();
        let settings = self.settings.clone();
        let Some(runtime) = self.chat_card_runtime_mut(pending.target) else {
            return Ok(Task::none());
        };
        runtime.draft_permission.checking_start = Some(pending.attempt);
        Ok(cosmic::task::future(async move {
            let launch = pending.candidate.launch.clone();
            let revision = pending.revision;
            let question = tokio::task::spawn_blocking(move || {
                Question::of(&launch, &projects, &settings, revision)
            })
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
        self.settings.project_trust.insert(key, trusted);
        let save = self.save_settings_task(false);
        let generation = self.settings_persistence.save_generation;
        if let Some(question) = self
            .chat_card_runtime_mut(target)
            .and_then(|runtime| runtime.project_trust.as_mut())
        {
            question.saving = Some(generation);
        }
        // The pressed button is off from here, and gone once it is kept.
        Task::batch([save, self.key_goes_to_composer(target.card)])
    }

    /// Sends the drafts whose answer a settings save of `generation` carried,
    /// or gives back the question when it failed.
    pub(in crate::app) fn project_trust_saved(
        &mut self,
        generation: u64,
        saved: bool,
    ) -> Task<Message> {
        if saved {
            return self.settle_project_trust(Some(generation));
        }
        let failed: Vec<_> = self
            .project_trust_questions()
            .filter(|(_, question)| question.saving == Some(generation))
            .map(|(target, question)| (target, question.key()))
            .collect();
        let mut tasks = Vec::new();
        for (target, key) in failed {
            if let Some(question) = self
                .chat_card_runtime_mut(target)
                .and_then(|runtime| runtime.project_trust.as_mut())
            {
                question.saving = None;
            }
            // What is on disk, not what an earlier failed answer left here.
            match self.settings_persistence.base.project_trust.get(&key) {
                Some(answer) => self.settings.project_trust.insert(key, *answer),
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

    /// Lets go of every question the settings on disk now answer, given in
    /// this chat, another one, the settings or another window. A message is
    /// sent as it was when the person sent it; one changed since waits for
    /// them. `generation` is the save of this window's that landed, if one
    /// did.
    pub(in crate::app) fn settle_project_trust(
        &mut self,
        generation: Option<u64>,
    ) -> Task<Message> {
        let base = &self.settings_persistence.base;
        let settled: Vec<_> = self
            .project_trust_questions()
            .filter(|(_, question)| {
                question.saving.map_or_else(
                    || base.trusts_project(&question.project).is_some(),
                    // A later save holds every answer before it too.
                    |save| generation.is_some_and(|landed| save <= landed),
                )
            })
            .map(|(target, _)| target)
            .collect();
        let mut tasks = Vec::new();
        for target in settled {
            let Some(runtime) = self.chat_card_runtime_mut(target) else {
                continue;
            };
            let Some(question) = runtime.project_trust.take() else {
                continue;
            };
            if runtime.choosing()
                && question.asks_about(&runtime.session.launch)
                && (question.saving.is_some() || question.revision == runtime.revision)
            {
                tasks.push(self.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            }
        }
        Task::batch(tasks)
    }

    fn project_trust_questions(&self) -> impl Iterator<Item = (Target, &Question)> {
        self.cards.values().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some((runtime.target, runtime.project_trust.as_ref()?)),
            _ => None,
        })
    }

    /// The projects as the settings list them, by the last look at them.
    pub(in crate::app) fn project_trust_answers(&self) -> &[cagents_ui_settings::ProjectAnswer] {
        &self.settings_ui.project_trust.listed
    }

    /// Has the settings' list of projects read again when it is opened.
    pub(in crate::app) fn forget_project_trust_answers(&mut self) {
        self.settings_ui.project_trust.read = None;
    }

    /// Reads the settings' list of projects where it no longer says what the
    /// person chose, while the settings are open. In a device's window they
    /// list the device's.
    pub(in crate::app) fn refresh_project_trust_answers(&mut self) -> Task<Message> {
        if self.settings_ui.device_trust.is_some()
            || self
                .utility_card(&crate::model::CardKind::Settings)
                .is_none()
        {
            return Task::none();
        }
        let known = !self.trust_unreadable();
        let current = self.settings_ui.project_trust.read.as_ref();
        if current.is_some_and(|read| {
            read.projects == self.workspace_model.projects
                && read.answers == self.settings.project_trust
                && read.automatic == self.settings.trust_projects_in_chats
                && read.known == known
        }) {
            return Task::none();
        }
        let projects = self.workspace_model.projects.clone();
        let state = &mut self.settings_ui.project_trust;
        state.read = Some(Listed {
            projects: projects.clone(),
            answers: self.settings.project_trust.clone(),
            automatic: self.settings.trust_projects_in_chats,
            known,
        });
        state.generation += 1;
        let generation = state.generation;
        let settings = self.settings.clone();
        cosmic::task::future(async move {
            let answers =
                tokio::task::spawn_blocking(move || listed_projects(&projects, &settings, known))
                    .await;
            action(Action::ProjectTrustListed(generation, answers.ok()))
        })
    }

    pub(super) fn project_trust_listed(
        &mut self,
        generation: u64,
        answers: Option<Vec<cagents_ui_settings::ProjectAnswer>>,
    ) {
        let state = &mut self.settings_ui.project_trust;
        if state.generation == generation
            && let Some(answers) = answers
        {
            state.listed = answers;
        }
    }

    pub(super) fn project_payer_kept(&mut self, kept: Result<(), String>) {
        self.status = Some(match kept {
            Ok(()) => TransientNotice::success(
                Raised::Asked,
                "Later chats and automations in this project will use it. This chat does from its next start.",
            ),
            Err(error) => TransientNotice::failure(
                Raised::Asked,
                "Couldn’t keep your answer, so the project’s key still isn’t used. Try again.",
                error,
            ),
        });
    }

    /// The card that asks draft `runtime`'s question, where its agent's other
    /// requests are shown.
    pub(super) fn project_trust_card<'a>(&self, runtime: &Runtime) -> Option<Element<'a, Message>> {
        let question = runtime.trust_question()?;
        let project = &question.project;
        Some(match self.listed_project_name(project) {
            Some(name) => question.view(runtime.target, name, name),
            // The whole path tells it from another of the same name, and takes
            // long to hear.
            None => {
                let checkout = crate::workspace_model::primary_checkout(project);
                let folder = checkout.file_name().unwrap_or(checkout.as_os_str());
                question.view(
                    runtime.target,
                    &checkout.to_string_lossy(),
                    &folder.to_string_lossy(),
                )
            }
        })
    }

    /// What the settings call the project recorded under `project`.
    pub(in crate::app) fn trust_row_name(&self, project: &Path) -> String {
        row_name(&self.workspace_model.projects, project)
    }

    /// What the sidebar calls the project recorded under `project`.
    fn listed_project_name(&self, project: &Path) -> Option<&str> {
        self.workspace_model
            .projects
            .iter()
            .find(|listed| listed.repository == project)
            .map(|listed| listed.name.as_str())
    }
}

/// The answer that leaves the project's settings off.
fn refusal_id(card: CardId) -> widget::Id {
    card_control_id(card, "chat-trust-refusal")
}

impl Runtime {
    /// The question the draft waits on, while it is still about where the
    /// draft would start.
    fn trust_question(&self) -> Option<&Question> {
        self.project_trust
            .as_ref()
            .filter(|question| self.choosing() && question.asks_about(&self.session.launch))
    }

    /// Where the keyboard goes to answer it: never onto trusting the project.
    pub(super) fn trust_refusal(&self) -> Option<widget::Id> {
        self.trust_question()
            .filter(|question| question.saving.is_none())
            .map(|_| refusal_id(self.target.card))
    }
}

/// Has chats and automations in `project` use `entry` of its settings from
/// now on, as the chat's row offered.
pub(super) fn use_payer(project: String, entry: String) -> Task<Message> {
    cosmic::task::future(async move {
        let kept = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let store = payer::Store::installation().ok_or("There is no folder for settings")?;
            store
                .agree(&project, &entry)
                .map_err(|error| error.to_string())
        });
        let kept = kept.await.unwrap_or_else(|error| Err(error.to_string()));
        action(Action::ProjectPayerKept(kept))
    })
}

fn listed_name(projects: &[crate::workspace_model::ModelProject], project: &Path) -> String {
    projects
        .iter()
        .find(|listed| listed.repository == project)
        .map_or_else(
            || {
                crate::workspace_model::primary_checkout(project)
                    .display()
                    .to_string()
            },
            |listed| listed.name.clone(),
        )
}

fn row_name(projects: &[crate::workspace_model::ModelProject], project: &Path) -> String {
    let name = listed_name(projects, project);
    // Its main folder, where it has one, isn't trusted along with it:
    // Git's own files don't lead there from the repository.
    let apart = crate::workspace_model::primary_checkout(project) == project
        && projects.iter().any(|listed| {
            listed.repository == project && listed.kind == crate::model::ProjectKind::Git
        });
    if apart {
        format!("{name} (worktrees only)")
    } else {
        name
    }
}

/// `projects`, those the person added, with whether their chats trust each,
/// and the folders they answered for that belong to none of these. Unless the
/// answers are `known`, as where the settings file can't be read, none is said
/// to be missing.
fn listed_projects(
    projects: &[crate::workspace_model::ModelProject],
    settings: &AppSettings,
    known: bool,
) -> Vec<cagents_ui_settings::ProjectAnswer> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let answer = |folder: &Path| {
        let (trusted, off_with) =
            project_trust::listed(folder, projects, home.as_deref(), settings);
        cagents_ui_settings::ProjectAnswer {
            project: folder.to_string_lossy().into_owned(),
            name: row_name(projects, folder),
            trusted: trusted.or((!known).then_some(false)),
            off_with: off_with.map(|folder| project_trust::shown(&folder)),
        }
    };
    let folders = settings
        .project_trust
        .keys()
        .map(Path::new)
        .filter(|folder| !projects.iter().any(|project| project.repository == *folder));
    let mut answers: Vec<_> = projects
        .iter()
        .map(|project| project.repository.as_path())
        .chain(folders)
        .map(answer)
        .collect();
    answers.sort_by(|a, b| {
        (a.name.to_lowercase(), &a.project).cmp(&(b.name.to_lowercase(), &b.project))
    });
    answers
}

impl Question {
    /// What trusting the project would allow, as far as it can be told.
    fn asks(&self) -> String {
        let provider = self.provider.label();
        let mut asks = if self.brings.found.is_empty() {
            format!("What it brings can let {provider} run commands without asking you.")
        } else {
            format!(
                "It brings {}, which can let {provider} run commands without asking you.",
                listed(&self.brings.found)
            )
        };
        for sentence in self
            .brings
            .unread()
            .as_deref()
            .into_iter()
            .chain(["Trust it only if you trust who wrote it."])
        {
            asks.push(' ');
            asks.push_str(sentence);
        }
        asks
    }

    /// What the answer does and which folder it is for.
    fn explains(&self) -> String {
        let folder = if self.confirmed {
            ""
        } else {
            "cagents can’t confirm which project this folder belongs to, so your answer is for this folder only. "
        };
        format!(
            "{folder}Without trust, {} starts and leaves off what it brings. You can change your answer in Settings, under Projects.",
            self.provider.label()
        )
    }

    /// The card that asks about `project`, which is heard as `spoken`.
    fn view<'a>(&self, target: Target, project: &str, spoken: &str) -> Element<'a, Message> {
        let answer = |trusted| {
            self.saving
                .is_none()
                .then_some(Message::ChatUi(Action::AnswerProjectTrust(target, trusted)))
        };
        let title = format!("Trust {project}?");
        // One region, so that what each answer does is heard after the
        // question and never without it.
        let said = crate::interaction::said(
            card_control_id(target.card, "chat-trust-said"),
            Some(format!(
                "Trust {spoken}? {} {}",
                self.asks(),
                self.explains()
            )),
        );
        let heading = widget::row::with_children(vec![
            crate::sidebar::attention_mark(
                crate::sidebar::AttentionState::Approval,
                design::ROW_ICON_SIZE,
            ),
            widget::column::with_children(vec![design::heading(title).into(), said])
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
                .id(refusal_id(target.card))
                .on_press_maybe(answer(false))
                .into(),
        ])
        .spacing(space::S);
        widget::container(
            widget::column::with_children(vec![
                heading.into(),
                design::body(self.asks()).into(),
                design::caption(self.explains())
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
