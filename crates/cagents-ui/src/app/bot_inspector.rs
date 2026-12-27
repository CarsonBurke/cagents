//! Bot Inspector section and quick bot actions (pin, pause/resume, run now,
//! and inline trigger management) rendered inside a Bot pane's docked
//! Inspector card instead of adding a bulky top bar.

use super::automation_ui::transport;
use super::context_sections;
use super::*;
use crate::agent_execution::Origin;
use crate::automations::{
    Automation, MAX_COMMAND_TRIGGER_INTERVAL_SECONDS, MIN_COMMAND_TRIGGER_INTERVAL_SECONDS,
    Request, Response, Schedule, SchedulePattern, When,
};
use crate::ui_controls::CountTone;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    ShellCommand,
    External,
    Schedule,
}

impl TriggerKind {
    const ALL: [Self; 3] = [Self::ShellCommand, Self::External, Self::Schedule];

    const fn label(self) -> &'static str {
        match self {
            Self::ShellCommand => "Shell command",
            Self::External => "CLI / External push",
            Self::Schedule => "Schedule (cron)",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct AddTriggerDraft {
    pub(super) bot_id: Uuid,
    pub(super) kind: TriggerKind,
    pub(super) command: String,
    pub(super) interval: String,
    pub(super) timeout: String,
    pub(super) label: String,
    pub(super) cron: String,
    pub(super) error: Option<String>,
}

impl AddTriggerDraft {
    fn new(bot_id: Uuid) -> Self {
        Self {
            bot_id,
            kind: TriggerKind::ShellCommand,
            command: String::new(),
            interval: "60".into(),
            timeout: "30".into(),
            label: String::new(),
            cron: "0 9 * * 1-5".into(),
            error: None,
        }
    }

    fn build_when(&self) -> Result<When, String> {
        match self.kind {
            TriggerKind::ShellCommand => {
                let command = self.command.trim();
                if command.is_empty() {
                    return Err("Enter a shell command to run as the trigger.".into());
                }
                let interval_seconds = self
                    .interval
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|s| {
                        (MIN_COMMAND_TRIGGER_INTERVAL_SECONDS
                            ..=MAX_COMMAND_TRIGGER_INTERVAL_SECONDS)
                            .contains(s)
                    })
                    .ok_or_else(|| {
                        format!(
                            "Interval must be between {MIN_COMMAND_TRIGGER_INTERVAL_SECONDS} and {MAX_COMMAND_TRIGGER_INTERVAL_SECONDS} seconds."
                        )
                    })?;
                let timeout_seconds = self
                    .timeout
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|s| (1..=300).contains(s))
                    .ok_or_else(|| "Timeout must be between 1 and 300 seconds.".to_owned())?;
                Ok(When::ShellCommand {
                    command: command.to_owned(),
                    interval_seconds,
                    timeout_seconds,
                })
            }
            TriggerKind::External => {
                let label = self.label.trim();
                Ok(When::External {
                    label: (!label.is_empty()).then(|| label.to_owned()),
                })
            }
            TriggerKind::Schedule => {
                let expression = self.cron.trim();
                let pattern = SchedulePattern::Cron {
                    expression: expression.to_owned(),
                };
                pattern.expression()?;
                let timezone =
                    crate::automations::schedule::system_timezone().unwrap_or_else(|| "UTC".into());
                Ok(When::Schedule(Schedule { pattern, timezone }))
            }
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) cache: HashMap<Uuid, Automation>,
    loading: HashSet<Uuid>,
    mutating: HashSet<Uuid>,
    instructions_open: HashSet<Uuid>,
    adding_trigger: Option<AddTriggerDraft>,
    error: Option<(Uuid, String)>,
}

#[derive(Debug, Clone)]
pub enum Action {
    Load(Uuid),
    Loaded {
        id: Uuid,
        result: Arc<Result<Automation, String>>,
    },
    TogglePin {
        id: Uuid,
        pinned: bool,
    },
    ToggleEnabled {
        id: Uuid,
    },
    RunNow {
        id: Uuid,
    },
    OpenEditor {
        id: Uuid,
    },
    OpenHistory {
        id: Uuid,
    },
    ToggleInstructions(Uuid),
    CopyCliCommand(Uuid),
    StartAddTrigger(Uuid),
    CancelAddTrigger,
    SetTriggerKind(usize),
    SetTriggerCommand(String),
    SetTriggerInterval(String),
    SetTriggerTimeout(String),
    SetTriggerLabel(String),
    SetTriggerCron(String),
    SubmitAddTrigger,
    RemoveExtraTrigger {
        id: Uuid,
        expected_revision: u64,
        extra_index: usize,
    },
    MutationFinished {
        id: Uuid,
        was_enabled: bool,
        changed_triggers: bool,
        result: Arc<Result<Option<Automation>, String>>,
    },
}

fn trigger_icon(when: &When) -> Icon {
    match when {
        When::Schedule(_) => Icon::Alarm,
        When::PermissionPrompt { .. } => Icon::Permission,
        When::PullRequestMerged { .. } => Icon::MergedPullRequest,
        When::StewardQueue { .. } => Icon::List,
        When::External { .. } => Icon::Send,
        When::ShellCommand { .. } => Icon::Terminal,
    }
}

fn send_show_request(context: transport::Context, id: Uuid) -> Result<Automation, String> {
    let request = Request::Show { id };
    let activity = super::request_failure::Activity::automation(&request);
    let scoped = context.is_scoped();
    let failed = |error| super::request_failure::message(error, activity, scoped);
    let mut client = context.connect(activity)?;
    match client.request_with_visibility(request).map_err(failed)? {
        Response::Automation(automation) => Ok(*automation),
        other => Err(format!("Unexpected response while loading bot: {other:?}")),
    }
}

fn edit_bot_on_client(
    context: transport::Context,
    id: Uuid,
    mutate: impl FnOnce(&mut Automation) -> Result<(), String>,
) -> Result<Option<Automation>, String> {
    let mut automation = send_show_request(context.clone(), id)?;
    mutate(&mut automation)?;
    let request = Request::Edit {
        id,
        revision: automation.revision,
        definition: automation.definition,
    };
    let activity = super::request_failure::Activity::automation(&request);
    let scoped = context.is_scoped();
    let failed = |error| super::request_failure::message(error, activity, scoped);
    let mut client = context.connect(activity)?;
    match client.request_with_visibility(request).map_err(failed)? {
        Response::Automation(updated) => Ok(Some(*updated)),
        other => Err(format!("Unexpected response while saving bot: {other:?}")),
    }
}

impl Cagents {
    /// Returns the Bot (automation) ID that owns `card`, if `card` is a Bot's
    /// live chat or terminal pane.
    pub(super) fn card_bot_id(&self, card: CardId) -> Option<Uuid> {
        if let Some(agent) = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.id.as_uuid() == card.as_uuid())
            .or_else(|| self.withdrawn_automation_agent(card))
            && let Origin::Automation { id } = agent.origin
        {
            return Some(id);
        }
        if let Some(summary) = self.automation_ui.summaries().iter().find(|summary| {
            summary
                .reuse_agent
                .is_some_and(|agent_id| agent_id.as_uuid() == card.as_uuid())
        }) {
            return Some(summary.id);
        }
        if let Some(runtime) = self.inspected_chat(card)
            && let Some(related) = runtime
                .related_automations()
                .iter()
                .find(|row| row.relation == crate::automations::Relation::RunsHere)
        {
            return Some(related.id);
        }
        if let Some(scope) = self.durable.card_scopes.get(&card)
            && let Some(summary) = self.automation_ui.summaries().iter().find(|summary| {
                summary.project_agnostic
                    && !summary.directory.as_os_str().is_empty()
                    && summary.directory == *scope
            })
        {
            return Some(summary.id);
        }
        None
    }

    /// Human-readable display name for `bot_id` on `card`, if known from the
    /// cached definition, sidebar summaries, or conversation activity.
    pub(super) fn bot_display_name(&self, card: CardId, bot_id: Uuid) -> Option<String> {
        if let Some(automation) = self.bot_inspector.cache.get(&bot_id).or_else(|| {
            self.automation_ui
                .selected_automation()
                .filter(|selected| selected.id == bot_id)
        }) {
            let name = crate::hidden_text::shown_line(&automation.definition.name);
            if !name.is_empty() {
                return Some(name.into_owned());
            }
        }
        if let Some(summary) = self
            .automation_ui
            .summaries()
            .iter()
            .find(|row| row.id == bot_id)
        {
            let name = crate::hidden_text::shown_line(&summary.name);
            if !name.is_empty() {
                return Some(name.into_owned());
            }
        }
        if let Some(runtime) = self.inspected_chat(card)
            && let Some(related) = runtime
                .related_automations()
                .iter()
                .find(|row| row.id == bot_id)
        {
            let name = crate::hidden_text::shown_line(&related.name);
            if !name.is_empty() {
                return Some(name.into_owned());
            }
        }
        None
    }

    /// Returns the Bot ID currently focused in the workspace, if any.
    pub(super) fn focused_bot_id(&self) -> Option<Uuid> {
        let focused = self.workspace.focused()?;
        if let Some(bot_id) = self.card_bot_id(focused) {
            return Some(bot_id);
        }
        if self
            .card_state(focused)
            .is_some_and(|card| card.kind == CardKind::Automations)
        {
            return self.automation_ui.selected_automation().map(|a| a.id);
        }
        None
    }

    /// Ensures the full `Automation` definition for `id` is cached so the Bot
    /// Inspector can render all triggers and controls immediately.
    pub(super) fn ensure_bot_loaded(&mut self, id: Uuid) -> Task<Message> {
        if self.bot_inspector.loading.contains(&id) {
            return Task::none();
        }
        if let Some(selected) = self.automation_ui.selected_automation()
            && selected.id == id
        {
            self.bot_inspector.cache.insert(id, selected.clone());
            return Task::none();
        }
        self.bot_inspector.loading.insert(id);
        let context = transport::Context::capture();
        iced::Task::future(async move {
            let result = tokio::task::spawn_blocking(move || send_show_request(context, id))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(Action::Loaded {
                id,
                result: Arc::new(result),
            })
        })
        .map(cosmic::Action::App)
    }

    /// Invalidates cached bot definitions when the daemon reports automations
    /// changed, reloading the currently focused bot if applicable.
    pub(super) fn refresh_focused_bot_inspector(&mut self) -> Task<Message> {
        let Some(id) = self.focused_bot_id() else {
            return Task::none();
        };
        if self.bot_inspector.loading.contains(&id) {
            return Task::none();
        }
        self.bot_inspector.loading.insert(id);
        let context = transport::Context::capture();
        iced::Task::future(async move {
            let result = tokio::task::spawn_blocking(move || send_show_request(context, id))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(Action::Loaded {
                id,
                result: Arc::new(result),
            })
        })
        .map(cosmic::Action::App)
    }

    pub(super) fn handle_bot_inspector(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Load(id) => self.ensure_bot_loaded(id),
            Action::Loaded { id, result } => {
                self.bot_inspector.loading.remove(&id);
                match result.as_ref() {
                    Ok(automation) => {
                        self.bot_inspector.cache.insert(id, automation.clone());
                        if self
                            .bot_inspector
                            .error
                            .as_ref()
                            .is_some_and(|(e, _)| *e == id)
                        {
                            self.bot_inspector.error = None;
                        }
                    }
                    Err(error) => {
                        self.bot_inspector.error = Some((id, error.clone()));
                    }
                }
                Task::none()
            }
            Action::TogglePin { id, pinned } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.error = None;
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        edit_bot_on_client(context, id, |automation| {
                            automation.definition.bot.pinned = pinned;
                            Ok(())
                        })
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled: false,
                        changed_triggers: false,
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::ToggleEnabled { id } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                let currently_enabled = self
                    .bot_inspector
                    .cache
                    .get(&id)
                    .map(|a| a.enabled)
                    .or_else(|| {
                        self.automation_ui
                            .summaries()
                            .iter()
                            .find(|row| row.id == id)
                            .map(|row| row.enabled)
                    })
                    .unwrap_or(false);
                if !currently_enabled {
                    // Enabling a bot requires explicit user confirmation (and
                    // saved-command review when applicable) in the Bots pane.
                    return self.open_automation(id);
                }
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.error = None;
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let automation = send_show_request(context.clone(), id)?;
                        let request = Request::SetEnabled {
                            id,
                            revision: automation.revision,
                            enabled: false,
                            confirmed: false,
                            shown_command: None,
                        };
                        let activity = super::request_failure::Activity::automation(&request);
                        let scoped = context.is_scoped();
                        let failed =
                            |error| super::request_failure::message(error, activity, scoped);
                        let mut client = context.connect(activity)?;
                        match client.request_with_visibility(request).map_err(failed)? {
                            Response::Automation(updated) => Ok(Some(*updated)),
                            other => Err(format!("Unexpected response: {other:?}")),
                        }
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled: true,
                        changed_triggers: false,
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::RunNow { id } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                let Some(cached) = self.bot_inspector.cache.get(&id) else {
                    return self.open_automation(id);
                };
                if cached.definition.command.is_some() {
                    // Saved-command bots require reading the command in the
                    // confirmation prompt before running.
                    return self.open_automation(id);
                }
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.error = None;
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let automation = send_show_request(context.clone(), id)?;
                        if automation.definition.command.is_some() {
                            return Err(
                                "Open the bot to review its saved command before running.".into()
                            );
                        }
                        let request = Request::RunNow {
                            id,
                            execution_revision: automation.execution_revision,
                            request: Uuid::new_v4(),
                            confirmed: true,
                            shown_command: None,
                            external: None,
                        };
                        let activity = super::request_failure::Activity::automation(&request);
                        let scoped = context.is_scoped();
                        let failed =
                            |error| super::request_failure::message(error, activity, scoped);
                        let mut client = context.connect(activity)?;
                        match client.request_with_visibility(request).map_err(failed)? {
                            Response::Firing(_)
                            | Response::PromptAnswering(_)
                            | Response::Automation(_) => Ok(None),
                            other => Err(format!("Unexpected response: {other:?}")),
                        }
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled: false,
                        changed_triggers: false,
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::OpenEditor { id } => {
                if let Some(cached) = self.bot_inspector.cache.get(&id).cloned() {
                    let open = self.open_utility_card(CardKind::Automations);
                    self.refresh_automation_labels();
                    self.refresh_automation_choices();
                    if !self.automation_ui.edit_automation(cached) {
                        self.status = Some(TransientNotice::warning(
                            Raised::Asked,
                            "Finish or discard the open bot draft before editing another bot.",
                        ));
                    }
                    let focus = if !self.modal_is_open() {
                        iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
                            .map(cosmic::Action::App)
                    } else {
                        Task::none()
                    };
                    Task::batch([open, focus])
                } else {
                    self.open_automation(id)
                }
            }
            Action::OpenHistory { id } => self.open_automation(id),
            Action::ToggleInstructions(id) => {
                if !self.bot_inspector.instructions_open.remove(&id) {
                    self.bot_inspector.instructions_open.insert(id);
                }
                Task::none()
            }
            Action::CopyCliCommand(id) => {
                chat_ui::invalidate_copy_intent();
                let cmd = format!("cagents bot trigger {id} --stdin");
                self.status = Some(TransientNotice::success(
                    Raised::Asked,
                    "Copied bot trigger command.",
                ));
                iced::clipboard::write(cmd).map(cosmic::Action::App)
            }
            Action::StartAddTrigger(id) => {
                self.bot_inspector.adding_trigger = Some(AddTriggerDraft::new(id));
                Task::none()
            }
            Action::CancelAddTrigger => {
                self.bot_inspector.adding_trigger = None;
                Task::none()
            }
            Action::SetTriggerKind(index) => {
                if let (Some(draft), Some(kind)) = (
                    &mut self.bot_inspector.adding_trigger,
                    TriggerKind::ALL.get(index),
                ) {
                    draft.kind = *kind;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SetTriggerCommand(value) => {
                if let Some(draft) = &mut self.bot_inspector.adding_trigger {
                    draft.command = value;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SetTriggerInterval(value) => {
                if let Some(draft) = &mut self.bot_inspector.adding_trigger {
                    draft.interval = value;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SetTriggerTimeout(value) => {
                if let Some(draft) = &mut self.bot_inspector.adding_trigger {
                    draft.timeout = value;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SetTriggerLabel(value) => {
                if let Some(draft) = &mut self.bot_inspector.adding_trigger {
                    draft.label = value;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SetTriggerCron(value) => {
                if let Some(draft) = &mut self.bot_inspector.adding_trigger {
                    draft.cron = value;
                    draft.error = None;
                }
                Task::none()
            }
            Action::SubmitAddTrigger => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let Some(draft) = self.bot_inspector.adding_trigger.as_mut() else {
                    return Task::none();
                };
                let id = draft.bot_id;
                let when = match draft.build_when() {
                    Ok(when) => when,
                    Err(error) => {
                        draft.error = Some(error);
                        return Task::none();
                    }
                };
                if self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                let was_enabled = self.bot_inspector.cache.get(&id).is_some_and(|a| a.enabled);
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.error = None;
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        edit_bot_on_client(context, id, |automation| {
                            automation.definition.bot.extra_triggers.push(when);
                            automation.definition.validate()
                        })
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled,
                        changed_triggers: true,
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::RemoveExtraTrigger {
                id,
                expected_revision,
                extra_index,
            } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                let was_enabled = self.bot_inspector.cache.get(&id).is_some_and(|a| a.enabled);
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.error = None;
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        edit_bot_on_client(context, id, |automation| {
                            if automation.revision != expected_revision {
                                return Err(
                                    "This bot changed while you were viewing it; try again.".into(),
                                );
                            }
                            if extra_index < automation.definition.bot.extra_triggers.len() {
                                automation.definition.bot.extra_triggers.remove(extra_index);
                            }
                            automation.definition.validate()
                        })
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled,
                        changed_triggers: true,
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::MutationFinished {
                id,
                was_enabled,
                changed_triggers,
                result,
            } => {
                self.bot_inspector.mutating.remove(&id);
                match result.as_ref() {
                    Ok(Some(updated)) => {
                        self.bot_inspector.cache.insert(id, updated.clone());
                        self.bot_inspector.error = None;
                        if changed_triggers {
                            self.bot_inspector.adding_trigger = None;
                        }
                        if changed_triggers && was_enabled && !updated.enabled {
                            self.status = Some(TransientNotice::warning(
                                Raised::Asked,
                                "Triggers updated. Bot paused until you confirm the updated triggers.",
                            ));
                        }
                        self.automations_changed(true);
                        return self.update_automation_ui(crate::automation_ui::Action::Refresh);
                    }
                    Ok(None) => {
                        self.bot_inspector.error = None;
                        self.automations_changed(true);
                        return self.update_automation_ui(crate::automation_ui::Action::Refresh);
                    }
                    Err(error) => {
                        self.bot_inspector.error = Some((id, error.clone()));
                    }
                }
                Task::none()
            }
        }
    }

    /// Builds the `Section::Bot` inspector pane for `card` when `card` belongs
    /// to a Bot. Returns `None` for normal project chats, terminals, and editors.
    pub(super) fn bot_pane(&self, card: CardId) -> Option<context_sections::Pane<'_>> {
        let bot_id = self.card_bot_id(card)?;
        let cached = self.bot_inspector.cache.get(&bot_id).or_else(|| {
            self.automation_ui
                .selected_automation()
                .filter(|selected| selected.id == bot_id)
        });
        let summary = self
            .automation_ui
            .summaries()
            .iter()
            .find(|row| row.id == bot_id);
        let open = self
            .context_sections
            .is_open(context_sections::Section::Bot);
        let busy = self.bot_inspector.mutating.contains(&bot_id);

        let pinned = cached
            .map(|a| a.definition.bot.pinned)
            .or_else(|| summary.map(|s| s.pinned))
            .unwrap_or(false);
        let enabled = cached
            .map(|a| a.enabled)
            .or_else(|| summary.map(|s| s.enabled))
            .unwrap_or(true);
        let trigger_count = cached
            .map(|a| a.definition.all_triggers().count())
            .or_else(|| summary.map(|s| s.trigger_count.max(1)))
            .unwrap_or(1);

        let can_run_now =
            cached.is_some_and(|a| a.blocked.is_none() && a.definition.can_run_manually());

        let mut controls: Vec<Element<'_, Message>> = Vec::with_capacity(4);
        controls.push(
            crate::ui_controls::icon_button(
                if pinned { Icon::Check } else { Icon::Plus },
                if pinned {
                    "Unpin from sidebar"
                } else {
                    "Pin in sidebar"
                },
            )
            .compact()
            .on_press_maybe((!busy).then_some(Message::BotInspector(Action::TogglePin {
                id: bot_id,
                pinned: !pinned,
            })))
            .into(),
        );
        if can_run_now {
            controls.push(
                crate::ui_controls::icon_button(Icon::Send, "Run bot now")
                    .compact()
                    .on_press_maybe(
                        (!busy).then_some(Message::BotInspector(Action::RunNow { id: bot_id })),
                    )
                    .into(),
            );
        }
        controls.push(
            crate::ui_controls::icon_button(
                if enabled { Icon::Stop } else { Icon::Refresh },
                if enabled { "Pause bot" } else { "Resume bot" },
            )
            .compact()
            .on_press_maybe(
                (!busy).then_some(Message::BotInspector(Action::ToggleEnabled { id: bot_id })),
            )
            .into(),
        );
        controls.push(
            crate::ui_controls::icon_button(Icon::Edit, "Edit bot")
                .compact()
                .on_press(Message::BotInspector(Action::OpenEditor { id: bot_id }))
                .into(),
        );

        let count_tone = if !enabled {
            CountTone::Warning
        } else {
            CountTone::Neutral
        };
        let count_label = if !enabled {
            "Paused".to_owned()
        } else {
            trigger_count.to_string()
        };

        let body = open.then(|| self.bot_inspector_body(bot_id, cached, summary, busy));

        Some(context_sections::Pane {
            section: context_sections::Section::Bot,
            title: "Bot".into(),
            tip: cached
                .map(|a| crate::hidden_text::shown_line(&a.definition.name).into_owned())
                .or_else(|| summary.map(|s| crate::hidden_text::shown_line(&s.name).into_owned())),
            spoken: Some("Bot settings and triggers".into()),
            count: Some((count_label, count_tone)),
            scope: None,
            description: Some(if enabled {
                format!(
                    "{trigger_count} trigger{}",
                    if trigger_count == 1 { "" } else { "s" }
                )
            } else {
                "Paused".into()
            }),
            controls,
            revealed: None,
            wraps: false,
            body,
        })
    }

    fn bot_inspector_body<'a>(
        &'a self,
        bot_id: Uuid,
        cached: Option<&'a Automation>,
        summary: Option<&'a crate::automations::Summary>,
        busy: bool,
    ) -> Element<'a, Message> {
        let mut column = widget::column::with_capacity(8)
            .spacing(space::S)
            .padding([space::XXS, design::list::GUTTER])
            .width(Length::Fill);

        if let Some((_, error)) = self
            .bot_inspector
            .error
            .as_ref()
            .filter(|(id, _)| *id == bot_id)
        {
            column = column.push(design::failure(error));
        }

        // Concise identity & status line (no redundant pill clutter).
        let mut meta = Vec::new();
        let project_agnostic = cached
            .map(|a| a.definition.is_project_agnostic())
            .or_else(|| summary.map(|s| s.project_agnostic))
            .unwrap_or(false);
        if project_agnostic {
            meta.push("Project-agnostic");
        }
        if let Some(automation) = cached
            && automation.definition.session_mode == crate::automations::SessionMode::Reuse
        {
            meta.push("Persistent chat");
        }
        if let Some(reason) = cached
            .and_then(|a| a.paused_because.as_deref().or(a.blocked.as_deref()))
            .or_else(|| summary.and_then(|s| s.paused_because.as_deref().or(s.blocked.as_deref())))
        {
            column = column.push(design::failure(reason));
        }
        if !meta.is_empty() {
            column = column.push(
                design::caption(meta.join(" · "))
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            );
        }

        // Triggers list.
        column = column.push(design::section_heading("Triggers"));
        if let Some(automation) = cached {
            for (index, trigger) in automation.definition.all_triggers().enumerate() {
                let label = trigger.trigger_summary();
                let mut row = widget::row::with_capacity(3)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .push(
                        widget::icon(trigger_icon(trigger).handle())
                            .size(design::ROW_ICON_SIZE)
                            .class(cosmic::theme::Svg::custom(|theme| {
                                cosmic::iced::widget::svg::Style {
                                    color: Some(design::muted_icon_color(theme)),
                                }
                            })),
                    )
                    .push(
                        widget::container(design::body(label))
                            .width(Length::Fill)
                            .align_x(Alignment::Start),
                    );
                if trigger.is_external() {
                    row = row.push(
                        crate::ui_controls::icon_button(
                            Icon::Copy,
                            "Copy `cagents bot trigger` command",
                        )
                        .compact()
                        .on_press(Message::BotInspector(Action::CopyCliCommand(bot_id))),
                    );
                }
                if index > 0 {
                    row = row.push(
                        crate::ui_controls::icon_button(Icon::Close, "Remove trigger")
                            .compact()
                            .on_press_maybe((!busy).then_some(Message::BotInspector(
                                Action::RemoveExtraTrigger {
                                    id: bot_id,
                                    expected_revision: automation.revision,
                                    extra_index: index - 1,
                                },
                            ))),
                    );
                }
                column = column.push(row);
            }
        } else if let Some(summary) = summary {
            let label = summary
                .trigger_label
                .clone()
                .unwrap_or_else(|| "Loading triggers…".into());
            column = column.push(design::caption(label));
        } else {
            column = column.push(
                design::caption("Loading bot details…")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            );
        }

        // Inline "+ Add trigger" builder (only for bots whose primary trigger
        // supports additional composable triggers).
        let supports_extra_triggers = cached
            .is_some_and(|a| !a.definition.when.answers_prompts() && !a.definition.when.stewards());
        if let Some(draft) = self
            .bot_inspector
            .adding_trigger
            .as_ref()
            .filter(|draft| draft.bot_id == bot_id)
        {
            column = column.push(self.add_trigger_form(draft, busy));
        } else if supports_extra_triggers {
            column = column.push(
                crate::ui_controls::button::secondary("+ Add trigger").on_press_maybe(
                    (!busy).then_some(Message::BotInspector(Action::StartAddTrigger(bot_id))),
                ),
            );
        }

        // Collapsible instructions preview & full history link.
        if let Some(automation) = cached {
            let open_instructions = self.bot_inspector.instructions_open.contains(&bot_id);
            column = column.push(
                crate::ui_controls::button::disclosure(
                    "Instructions",
                    "Hide instructions",
                    open_instructions,
                )
                .on_press(Message::BotInspector(Action::ToggleInstructions(bot_id))),
            );
            if open_instructions {
                let prompt = crate::hidden_text::shown_line(&automation.definition.prompt);
                if !prompt.is_empty() {
                    column = column.push(
                        design::caption(prompt.into_owned())
                            .class(cosmic::theme::Text::Custom(design::muted_text)),
                    );
                }
                let dir = &automation.definition.agent.target.directory;
                if !dir.as_os_str().is_empty() {
                    column = column.push(
                        design::caption(format!(
                            "Workspace: {}",
                            crate::ui_controls::display_path(dir)
                        ))
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                    );
                }
            }
        }

        column = column.push(
            crate::ui_controls::button::secondary("View run history")
                .on_press(Message::BotInspector(Action::OpenHistory { id: bot_id })),
        );

        column.into()
    }

    fn add_trigger_form<'a>(
        &'a self,
        draft: &'a AddTriggerDraft,
        busy: bool,
    ) -> Element<'a, Message> {
        let mut form = widget::column::with_capacity(6)
            .spacing(space::XS)
            .width(Length::Fill);
        let selected = TriggerKind::ALL.iter().position(|kind| *kind == draft.kind);
        form = form.push(
            crate::ui_controls::field::select(
                TriggerKind::ALL
                    .iter()
                    .map(|k| k.label())
                    .collect::<Vec<_>>(),
                selected,
                |index| Message::BotInspector(Action::SetTriggerKind(index)),
            )
            .name("Trigger kind"),
        );
        match draft.kind {
            TriggerKind::ShellCommand => {
                form = form
                    .push(
                        crate::ui_controls::field::text(
                            "Shell command (exit 0 wakes bot)",
                            &draft.command,
                        )
                        .name("Trigger command")
                        .on_input(|v| Message::BotInspector(Action::SetTriggerCommand(v))),
                    )
                    .push(
                        widget::row::with_children(vec![
                            crate::ui_controls::field::text("Interval (s)", &draft.interval)
                                .name("Check interval")
                                .on_input(|v| Message::BotInspector(Action::SetTriggerInterval(v)))
                                .into(),
                            crate::ui_controls::field::text("Timeout (s)", &draft.timeout)
                                .name("Command timeout")
                                .on_input(|v| Message::BotInspector(Action::SetTriggerTimeout(v)))
                                .into(),
                        ])
                        .spacing(space::XS)
                        .width(Length::Fill),
                    );
            }
            TriggerKind::External => {
                form = form
                    .push(
                        crate::ui_controls::field::text(
                            "Optional source label (e.g. wacli-ai)",
                            &draft.label,
                        )
                        .name("Trigger label")
                        .on_input(|v| Message::BotInspector(Action::SetTriggerLabel(v))),
                    )
                    .push(
                        design::caption(format!(
                            "Trigger via `cagents bot trigger {} --stdin`",
                            draft.bot_id
                        ))
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                    );
            }
            TriggerKind::Schedule => {
                form = form.push(
                    crate::ui_controls::field::text("Cron (e.g. 0 9 * * 1-5)", &draft.cron)
                        .name("Cron expression")
                        .on_input(|v| Message::BotInspector(Action::SetTriggerCron(v))),
                );
            }
        }
        if let Some(error) = &draft.error {
            form = form.push(design::failure(error));
        }
        form = form.push(
            widget::row::with_children(vec![
                crate::ui_controls::button::primary("Add")
                    .on_press_maybe(
                        (!busy).then_some(Message::BotInspector(Action::SubmitAddTrigger)),
                    )
                    .into(),
                crate::ui_controls::button::secondary("Cancel")
                    .on_press(Message::BotInspector(Action::CancelAddTrigger))
                    .into(),
            ])
            .spacing(space::XS),
        );
        form.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_trigger_draft_validates_arbitrary_trigger_kinds() {
        let bot_id = Uuid::new_v4();
        let mut draft = AddTriggerDraft::new(bot_id);
        assert!(draft.build_when().is_err(), "empty command is rejected");

        draft.command = "wacli-ai poll --unread".into();
        draft.interval = "5".into();
        assert!(draft.build_when().is_err(), "interval below 10s rejected");

        draft.interval = "30".into();
        draft.timeout = "15".into();
        assert_eq!(
            draft.build_when().unwrap(),
            When::ShellCommand {
                command: "wacli-ai poll --unread".into(),
                interval_seconds: 30,
                timeout_seconds: 15,
            }
        );

        draft.kind = TriggerKind::External;
        draft.label = "wacli-ai".into();
        assert_eq!(
            draft.build_when().unwrap(),
            When::External {
                label: Some("wacli-ai".into()),
            }
        );

        draft.kind = TriggerKind::Schedule;
        draft.cron = "0 9 * * 1-5".into();
        assert!(matches!(draft.build_when().unwrap(), When::Schedule(_)));
    }

    #[test]
    fn bot_section_appears_only_on_bot_panes() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let normal_card = app.workspace.focused().unwrap();
        assert!(
            !app.context_section_order(normal_card)
                .contains(&context_sections::Section::Bot),
            "ordinary panes must not show the Bot section"
        );

        let bot_id = Uuid::new_v4();
        let agent_id = crate::model::AgentId::from_uuid(normal_card.as_uuid());
        app.workspace_model
            .agents
            .push(crate::agent_execution::Agent {
                name: None,
                id: agent_id,
                spec: crate::agent_execution::Spec {
                    provider: crate::agent::Provider::Claude,
                    account: None,
                    target: crate::agent_execution::Target {
                        repository: "/tmp/bot-ws".into(),
                        directory: "/tmp/bot-ws".into(),
                        placement: None,
                    },
                    surface: crate::agent_execution::Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                origin: Origin::Automation { id: bot_id },
                placement: crate::agent_execution::Placement::Worktree {
                    repository: "/tmp/bot-ws".into(),
                    path: "/tmp/bot-ws".into(),
                },
                created_ms: 1,
                closed: false,
                session: None,
                console: None,
            });
        assert!(
            app.context_section_order(normal_card)
                .contains(&context_sections::Section::Bot),
            "bot-owned panes must show the Bot inspector section"
        );
    }

    #[test]
    fn card_bot_id_resolves_project_agnostic_bot_from_scope_when_agent_not_in_model() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let bot_id = Uuid::new_v4();
        let bot_dir = PathBuf::from(format!("/tmp/cagents/bots/{bot_id}"));
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(card, bot_dir.clone());
        let summary = crate::automations::Summary {
            id: bot_id,
            revision: 1,
            name: "WhatsApp Bot".into(),
            provider: crate::agent::Provider::Codex,
            directory: bot_dir,
            enabled: true,
            next: None,
            active_firing: None,
            last_state: Some(crate::automations::FiringState::Succeeded),
            waiting: None,
            blocked: None,
            paused_because: None,
            visibility: crate::automations::Visibility::Headfull,
            event: Some(When::External {
                label: Some("wacli-ai".into()),
            }),
            builtin: None,
            command: None,
            pinned: true,
            project_agnostic: true,
            trigger_label: Some("wacli-ai".into()),
            trigger_count: 2,
            channel: None,
            reuse_agent: None,
        };
        let sequence = match app
            .automation_ui
            .update(crate::automation_ui::Action::Refresh)
        {
            Some(crate::automation_ui::Effect::Request { sequence, .. }) => sequence,
            _ => 0,
        };
        drop(app.update(Message::AutomationReceived {
            sequence,
            result: Arc::new(Ok(Response::Listed(vec![summary]))),
            receipt_source: None,
            open_from: None,
        }));

        assert_eq!(app.card_bot_id(card), Some(bot_id));
        assert_eq!(
            app.bot_display_name(card, bot_id).as_deref(),
            Some("WhatsApp Bot")
        );
        assert!(
            app.context_section_order(card)
                .contains(&context_sections::Section::Bot),
            "project-agnostic bot pane resolves Bot section even after agent leaves model"
        );
    }
}
