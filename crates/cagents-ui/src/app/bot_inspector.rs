//! Bot Inspector section and quick bot actions (pin, pause/resume, run now,
//! and inline trigger management) rendered inside a Bot pane's docked
//! Inspector card instead of adding a bulky top bar.

use super::automation_ui::transport;
use super::context_sections;
use super::*;
use crate::agent_execution::Origin;
use crate::automation_ui::BotAction;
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
            Self::ShellCommand => crate::automation_ui::BY_A_COMMAND,
            Self::External => crate::automation_ui::BY_A_SCRIPT,
            Self::Schedule => crate::automation_ui::ON_A_SCHEDULE,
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
    pub(super) errors: HashMap<Uuid, String>,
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
    /// It can't be turned on without the person reading its page.
    ReviewBeforeEnabling {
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
    /// Gives up what a trigger command found and no run took up.
    DiscardFound {
        id: Uuid,
        found: String,
    },
    MutationFinished {
        id: Uuid,
        was_enabled: bool,
        changed_triggers: bool,
        result: Arc<Result<Option<Automation>, String>>,
    },
}

/// Where the person pressed Enable, and at which revision that had the bot.
#[derive(Debug, Clone, Copy)]
pub(super) enum Saw {
    /// A row says little of it.
    Row(u64),
    /// The inspector says what they agree to, as its page does.
    Inspector(u64),
}

/// Turns on bot `id` if the person agrees to it by what they `saw`, or did to
/// just that before, and gives it as it then is; nothing where its page has to
/// be read first.
fn enable_agreed(
    mut send: impl FnMut(Request) -> Result<Response, String>,
    id: Uuid,
    saw: Saw,
) -> Result<Option<Automation>, String> {
    let automation = shown_bot(id, send(Request::Show { id })?)?;
    let agreed = match saw {
        Saw::Inspector(revision) => crate::automation_ui::enables_as_shown(&automation, revision),
        Saw::Row(revision) => match send(Request::Audit {
            id,
            before: None,
            limit: crate::automation_ui::AGREEMENT_EVENTS,
        }) {
            Ok(Response::Audit(page)) => {
                crate::automation_ui::enables_unread(&automation, revision, &page.events)
            }
            // A record that can't be read says nothing, so the page is.
            _ => false,
        },
    };
    if !agreed {
        return Ok(None);
    }
    match send(Request::SetEnabled {
        id,
        revision: automation.revision,
        enabled: true,
        confirmed: true,
        shown_command: None,
    })? {
        Response::Automation(updated) => Ok(Some(*updated)),
        other => {
            tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while enabling bot");
            Err("Couldn't enable the bot.".into())
        }
    }
}

fn send_show_request(context: transport::Context, id: Uuid) -> Result<Automation, String> {
    shown_bot(id, context.request(Request::Show { id })?)
}

fn shown_bot(id: Uuid, shown: Response) -> Result<Automation, String> {
    match shown {
        Response::Automation(automation) => Ok(*automation),
        other => {
            tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while loading bot");
            Err("Couldn't load bot details.".into())
        }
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
        other => {
            tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while saving bot");
            Err("Couldn't save bot changes.".into())
        }
    }
}

/// Gives up what a trigger command found, then reads the bot as it is after.
fn discard_found_on_client(
    context: transport::Context,
    id: Uuid,
    found: String,
) -> Result<Option<Automation>, String> {
    let activity = super::request_failure::Activity::ChangeAutomations;
    let scoped = context.is_scoped();
    context
        .clone()
        .connect(activity)?
        .discard_found(id, found)
        .map_err(|error| super::request_failure::message(error, activity, scoped))?;
    send_show_request(context, id).map(Some)
}

/// Formats a bot's prompt for the collapsible Instructions preview, preserving
/// line breaks while writing out hidden characters and capping very long
/// prompts cleanly.
fn format_instructions_preview(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let revealed = crate::hidden_text::reveal(trimmed);
    let text = revealed.as_deref().unwrap_or(trimmed);
    const MAX_LINES: usize = 12;
    const MAX_CHARS: usize = 600;
    let mut out = String::new();
    let mut chars_used = 0usize;
    let mut truncated = false;
    for (idx, line) in text.lines().enumerate() {
        if idx >= MAX_LINES {
            truncated = true;
            break;
        }
        if idx > 0 {
            if chars_used + 1 >= MAX_CHARS {
                truncated = true;
                break;
            }
            out.push('\n');
            chars_used += 1;
        }
        for ch in line.chars() {
            if chars_used >= MAX_CHARS {
                truncated = true;
                break;
            }
            out.push(ch);
            chars_used += 1;
        }
        if truncated {
            break;
        }
    }
    if truncated {
        out.push('…');
    }
    out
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
        if let Some(&bot) = self.bot_places.runs.get(&card) {
            return Some(bot);
        }
        if let Some(runtime) = self.inspected_chat(card)
            && let Some(related) = runtime
                .related_automations()
                .iter()
                .find(|row| row.relation == crate::automations::Relation::RunsHere)
        {
            return Some(related.id);
        }
        if let Some(state) = self.card_state(card)
            && matches!(state.kind, CardKind::Chat(_) | CardKind::Terminal(_))
            && let Some(dir) = worktree_ui::card_directory(state)
            && !dir.as_os_str().is_empty()
            && let Some(summary) = self.automation_ui.summaries().iter().find(|summary| {
                summary.project_agnostic
                    && !summary.directory.as_os_str().is_empty()
                    && summary.directory == dir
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
            && !self.automation_ui.reviews_import()
        {
            return self.automation_ui.selected_automation().map(|a| a.id);
        }
        None
    }

    fn load_bot_inspector_task(&mut self, id: Uuid) -> Task<Message> {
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
        self.load_bot_inspector_task(id)
    }

    /// Refreshes any cached bot whose summary revision (or runtime status)
    /// advanced after an automation daemon reply, skipping a bot that was
    /// just populated from `Response::Automation`, and loads an uncached
    /// focused bot when its inspector is open.
    pub(super) fn refresh_bot_inspectors_after_receive(
        &mut self,
        populated_id: Option<Uuid>,
    ) -> Task<Message> {
        let mut to_reload: Vec<Uuid> = self
            .automation_ui
            .summaries()
            .iter()
            .filter(|summary| Some(summary.id) != populated_id)
            .filter(|summary| {
                self.bot_inspector
                    .cache
                    .get(&summary.id)
                    .is_some_and(|cached| {
                        summary.revision > cached.revision
                            || summary.enabled != cached.enabled
                            || summary.blocked != cached.blocked
                            || summary.paused_because != cached.paused_because
                            || summary.trigger_notes != cached.trigger_notes
                    })
            })
            .map(|summary| summary.id)
            .collect();

        if let Some(focused_card) = self.workspace.focused()
            && self.pane_inspectors.is_visible(focused_card)
            && let Some(focused_id) = self.card_bot_id(focused_card)
            && Some(focused_id) != populated_id
            && !self.bot_inspector.cache.contains_key(&focused_id)
            && !to_reload.contains(&focused_id)
        {
            to_reload.push(focused_id);
        }

        if to_reload.is_empty() {
            return Task::none();
        }
        Task::batch(
            to_reload
                .into_iter()
                .map(|id| self.load_bot_inspector_task(id)),
        )
    }

    /// The revision of bot `id` that its inspector shows.
    fn drawn_revision(&self, id: Uuid) -> Option<u64> {
        self.drawn_bot(id).map(|bot| bot.revision)
    }

    /// Bot `id` as its inspector shows it.
    fn drawn_bot(&self, id: Uuid) -> Option<&Automation> {
        self.bot_inspector.cache.get(&id).or_else(|| {
            self.automation_ui
                .selected_automation()
                .filter(|selected| selected.id == id)
        })
    }

    /// Opens bot `id`'s page with the keyboard on Enable, beside what that
    /// would run.
    fn review_before_enabling(&mut self, id: Uuid) -> Task<Message> {
        let open = self.read_automation(id);
        self.automation_ui.do_once_read(id, BotAction::Enable, None);
        open
    }

    /// Turns on bot `id`, wherever the person is, if they agree to what it is by
    /// what they `saw` or did before; otherwise its page shows what that would
    /// run.
    pub(super) fn enable_bot(&mut self, id: Uuid, saw: Saw) -> Task<Message> {
        if self.refuse_workspace_write() || !self.bot_inspector.mutating.insert(id) {
            return Task::none();
        }
        self.bot_inspector.errors.remove(&id);
        let context = transport::Context::capture();
        iced::Task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                enable_agreed(|request| context.clone().request(request), id, saw)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(match result {
                Ok(None) => Action::ReviewBeforeEnabling { id },
                result => Action::MutationFinished {
                    id,
                    was_enabled: false,
                    changed_triggers: false,
                    result: Arc::new(result),
                },
            })
        })
        .map(cosmic::Action::App)
    }

    /// Pauses bot `id`, wherever the person is.
    pub(super) fn pause_bot(&mut self, id: Uuid) -> Task<Message> {
        if self.refuse_workspace_write() || !self.bot_inspector.mutating.insert(id) {
            return Task::none();
        }
        self.bot_inspector.errors.remove(&id);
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
                    other => {
                        tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while pausing bot");
                        Err("Couldn't pause the bot.".into())
                    }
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

    pub(super) fn handle_bot_inspector(&mut self, action: Action) -> Task<Message> {
        if self.modal_is_open()
            && !matches!(
                action,
                Action::Loaded { .. }
                    | Action::MutationFinished { .. }
                    | Action::ReviewBeforeEnabling { .. }
            )
        {
            return Task::none();
        }
        match action {
            Action::Load(id) => self.ensure_bot_loaded(id),
            Action::Loaded { id, result } => {
                self.bot_inspector.loading.remove(&id);
                match result.as_ref() {
                    Ok(automation) => {
                        self.bot_inspector.cache.insert(id, automation.clone());
                        self.bot_inspector.errors.remove(&id);
                    }
                    Err(error) => {
                        self.bot_inspector.errors.insert(id, error.clone());
                    }
                }
                Task::none()
            }
            Action::TogglePin { id, pinned } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.errors.remove(&id);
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
                    .drawn_bot(id)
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
                    return match self.drawn_revision(id) {
                        Some(revision) => self.enable_bot(id, Saw::Inspector(revision)),
                        None => self.review_before_enabling(id),
                    };
                }
                self.pause_bot(id)
            }
            Action::RunNow { id } => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                // What it runs with is reviewed where every run by hand is.
                let seen = self.drawn_revision(id);
                let open = self.read_automation(id);
                self.automation_ui.do_once_read(id, BotAction::Run, seen);
                open
            }
            // It is open already, with whatever was written there.
            Action::OpenEditor { id } if self.automation_ui.draft_bot() == Some(id) => {
                self.open_automation(id)
            }
            Action::OpenEditor { id } => {
                if let Some(cached) = self.bot_inspector.cache.get(&id).cloned() {
                    if self.import_is_in_the_way() {
                        return self.open_bots_page(bot_place::BotPlace::Shared);
                    }
                    let open = self.open_bots_page(bot_place::BotPlace::Bot(id));
                    self.refresh_automation_labels();
                    self.refresh_automation_choices();
                    if !self.automation_ui.edit_automation(cached) {
                        self.status = Some(
                            TransientNotice::warning(
                                Raised::Asked,
                                "Finish or discard the open bot draft before editing another bot.",
                            )
                            .with_key(NoticeKey::AutomationDraft),
                        );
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
            Action::ReviewBeforeEnabling { id } => {
                self.bot_inspector.mutating.remove(&id);
                self.review_before_enabling(id)
            }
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
                self.bot_inspector.errors.remove(&id);
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        edit_bot_on_client(context, id, |automation| {
                            automation.definition.add_trigger(when)?;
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
                self.bot_inspector.errors.remove(&id);
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        edit_bot_on_client(context, id, |automation| {
                            if automation.revision != expected_revision {
                                return Err(
                                    "This bot changed while you were viewing it; try again.".into(),
                                );
                            }
                            let shown = automation.definition.triggers().nth(extra_index + 1);
                            if let Some((trigger, _)) = shown {
                                automation.definition.remove_trigger(trigger)?;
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
            Action::DiscardFound { id, found } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
                let was_enabled = self.bot_inspector.cache.get(&id).is_some_and(|a| a.enabled);
                self.bot_inspector.mutating.insert(id);
                self.bot_inspector.errors.remove(&id);
                let context = transport::Context::capture();
                iced::Task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        discard_found_on_client(context, id, found)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::BotInspector(Action::MutationFinished {
                        id,
                        was_enabled,
                        changed_triggers: false,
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
                        self.bot_inspector.errors.remove(&id);
                        self.automation_ui.changed_to(updated);
                        if changed_triggers
                            && self
                                .bot_inspector
                                .adding_trigger
                                .as_ref()
                                .is_some_and(|draft| draft.bot_id == id)
                        {
                            self.bot_inspector.adding_trigger = None;
                        }
                        if changed_triggers && was_enabled && !updated.enabled {
                            self.status = Some(TransientNotice::warning(
                                Raised::Asked,
                                "Triggers updated. Bot paused until you confirm the updated triggers.",
                            ));
                        }
                        // The rest is read behind whatever the pane is on, so
                        // a form or question open there stays as it is.
                        self.automations_changed(true);
                        self.sync_sidebar_bots();
                    }
                    Ok(None) => {
                        self.bot_inspector.errors.remove(&id);
                        self.automations_changed(true);
                    }
                    Err(error) => {
                        self.bot_inspector.errors.insert(id, error.clone());
                        // Its inspector says so beneath the buttons.
                        if !self.inspects_bot(id) {
                            self.status = Some(
                                TransientNotice::warning(
                                    Raised::Asked,
                                    "The bot couldn’t be changed.",
                                )
                                .with_details(design::failure_cause(error)),
                            );
                        }
                    }
                }
                Task::none()
            }
        }
    }

    /// Whether the bot's own section is open in view, beside what is focused.
    fn inspects_bot(&self, id: Uuid) -> bool {
        self.context_sections
            .is_open(context_sections::Section::Bot)
            && self.workspace.focused().is_some_and(|card| {
                self.card_bot_id(card) == Some(id) && self.pane_inspector_layout(card).is_some()
            })
    }

    /// Builds the `Section::Bot` inspector pane for `card` when `card` belongs
    /// to a Bot. Returns `None` for normal project chats, terminals, and editors.
    pub(super) fn bot_pane(&self, card: CardId) -> Option<context_sections::Pane<'_>> {
        let bot_id = self.card_bot_id(card)?;
        let cached = self.drawn_bot(bot_id);
        let summary = self
            .automation_ui
            .summaries()
            .iter()
            .find(|row| row.id == bot_id);
        let open = self
            .context_sections
            .is_open(context_sections::Section::Bot);
        let busy = self.bot_inspector.mutating.contains(&bot_id);
        let modal_open = self.modal_is_open();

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

        let runs = cached.and_then(|bot| crate::automation_ui::run_by_hand(bot, None));

        // What is done with the bot is in the body, as on its page.
        let (pin, pins) = if pinned {
            ("Unpin", Icon::Check)
        } else {
            ("Pin", Icon::Pin)
        };
        let press =
            |action, held: bool| (!modal_open && !held).then_some(Message::BotInspector(action));
        let controls: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::icon_button(pins, pin)
                .compact()
                .on_press_maybe(press(
                    Action::TogglePin {
                        id: bot_id,
                        pinned: !pinned,
                    },
                    busy,
                ))
                .into(),
            crate::ui_controls::icon_button(Icon::Open, "Open the bot's page")
                .compact()
                .on_press_maybe(press(Action::OpenHistory { id: bot_id }, false))
                .into(),
        ];

        let body = open.then(|| {
            self.bot_inspector_body(bot_id, cached, summary, busy, modal_open, enabled, runs)
        });

        Some(context_sections::Pane {
            section: context_sections::Section::Bot,
            title: "Bot".into(),
            tip: cached
                .map(|a| crate::hidden_text::shown_line(&a.definition.name).into_owned())
                .or_else(|| summary.map(|s| crate::hidden_text::shown_line(&s.name).into_owned())),
            spoken: Some("Bot settings and triggers".into()),
            // A number would read as news.
            count: (!enabled).then(|| ("Paused".into(), CountTone::Neutral)),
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
            head: None,
            body,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn bot_inspector_body<'a>(
        &'a self,
        bot_id: Uuid,
        cached: Option<&'a Automation>,
        summary: Option<&'a crate::automations::Summary>,
        busy: bool,
        modal_open: bool,
        enabled: bool,
        runs: Option<Result<(), &'static str>>,
    ) -> Element<'a, Message> {
        let mut column = widget::column::with_capacity(11)
            .spacing(space::S)
            .padding([space::XXS, design::list::GUTTER])
            .width(Length::Fill);

        // What is agreed to by Enable is read before it.
        if let Some(paused) = cached.filter(|automation| !automation.enabled) {
            let definition = &paused.definition;
            if let Some(purpose) = crate::automation_ui::purpose(definition) {
                column = column.push(design::body(purpose));
            }
            if let Some(allows) = crate::automation_ui::consent(definition) {
                column = column.push(design::body(allows));
            }
        }

        let press =
            |action, held: bool| (!modal_open && !held).then_some(Message::BotInspector(action));
        // As its page has them.
        let mut actions: Vec<Element<'_, Message>> = Vec::with_capacity(3);
        if let Some(runs) = runs {
            let run = crate::ui_controls::button::secondary(BotAction::Run.label())
                .on_press_maybe(press(Action::RunNow { id: bot_id }, busy || runs.is_err()));
            actions.push(match runs {
                Ok(()) => run.into(),
                Err(reason) => run.disabled_reason(reason).into(),
            });
        }
        actions.push(
            crate::ui_controls::button::secondary(BotAction::Edit.label())
                .on_press_maybe(press(Action::OpenEditor { id: bot_id }, false))
                .into(),
        );
        let turns = if enabled {
            crate::ui_controls::button::secondary(BotAction::Pause.label())
        } else {
            crate::ui_controls::button::primary(BotAction::Enable.label())
        };
        actions.push(
            turns
                .on_press_maybe(press(Action::ToggleEnabled { id: bot_id }, busy))
                .into(),
        );
        column = column.push(
            widget::row::with_children(actions)
                .spacing(space::XS)
                .wrap(),
        );

        if let Some(error) = self.bot_inspector.errors.get(&bot_id) {
            column = column.push(design::failure(error));
        }
        if let Some(reason) = cached
            .and_then(|a| a.paused_because.as_deref().or(a.blocked.as_deref()))
            .or_else(|| summary.and_then(|s| s.paused_because.as_deref().or(s.blocked.as_deref())))
        {
            column = column.push(design::body(reason));
        }

        if let Some(automation) = cached {
            let calendar = crate::ui_controls::Calendar::now();
            let triggers = self.automation_ui.triggers(automation, &calendar);
            column = column.push(crate::automation_ui::triggers_card("", triggers, |index| {
                let mut controls: Vec<Element<'_, Message>> = Vec::with_capacity(3);
                let found = automation
                    .trigger_notes
                    .iter()
                    .find(|note| note.index == index)
                    .and_then(|note| note.holds.clone());
                if let Some(found) = found {
                    controls.push(
                        crate::ui_controls::button::secondary("Discard what it found")
                            .on_press_maybe(press(Action::DiscardFound { id: bot_id, found }, busy))
                            .into(),
                    );
                }
                let external = automation
                    .definition
                    .all_triggers()
                    .nth(index)
                    .is_some_and(When::is_external);
                if external {
                    controls.push(
                        crate::ui_controls::icon_button(
                            Icon::Copy,
                            "Copy `cagents bot trigger` command",
                        )
                        .compact()
                        .on_press_maybe(press(Action::CopyCliCommand(bot_id), false))
                        .into(),
                    );
                }
                if let Some(extra_index) = index.checked_sub(1) {
                    let remove = Action::RemoveExtraTrigger {
                        id: bot_id,
                        expected_revision: automation.revision,
                        extra_index,
                    };
                    controls.push(
                        crate::ui_controls::icon_button(Icon::Close, "Remove trigger")
                            .compact()
                            .on_press_maybe(press(remove, busy))
                            .into(),
                    );
                }
                controls
            }));
            column = column.push(crate::automation_ui::facts_card(
                self.automation_ui.facts_in_brief(automation),
            ));
        } else {
            column = column.push(
                design::caption("Loading the bot…")
                    .class(cosmic::theme::Text::Custom(design::muted_text)),
            );
        }

        // Inline "Add trigger" builder, up to as many as the daemon allows.
        let takes_another_trigger = cached.is_some_and(|a| {
            a.definition.bot.extra_triggers.len() < crate::automations::MAX_EXTRA_TRIGGERS
        });
        if let Some(draft) = self
            .bot_inspector
            .adding_trigger
            .as_ref()
            .filter(|draft| draft.bot_id == bot_id)
        {
            // Named, so that a row which comes or goes above it leaves the
            // keyboard in the control that has it.
            column = column.push(widget::id_container(
                self.add_trigger_form(draft, busy, modal_open),
                widget::Id::new("bot.inspector.trigger.form"),
            ));
        } else if takes_another_trigger {
            column = column.push(
                crate::ui_controls::button::secondary("Add trigger").on_press_maybe(
                    (!busy && !modal_open)
                        .then_some(Message::BotInspector(Action::StartAddTrigger(bot_id))),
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
                .on_press_maybe(
                    (!modal_open)
                        .then_some(Message::BotInspector(Action::ToggleInstructions(bot_id))),
                ),
            );
            if open_instructions {
                let prompt = format_instructions_preview(&automation.definition.prompt);
                if !prompt.is_empty() {
                    column = column.push(
                        design::caption(prompt)
                            .class(cosmic::theme::Text::Custom(design::muted_text)),
                    );
                }
            }
        }

        column.into()
    }

    fn add_trigger_form<'a>(
        &'a self,
        draft: &'a AddTriggerDraft,
        busy: bool,
        modal_open: bool,
    ) -> Element<'a, Message> {
        let mut form = widget::column::with_capacity(6)
            .spacing(space::XS)
            .width(Length::Fill);
        let selected = TriggerKind::ALL.iter().position(|kind| *kind == draft.kind);
        let kind_control: Element<'_, Message> = if modal_open {
            crate::ui_controls::button::secondary(draft.kind.label())
                .icon(Icon::ChevronDown)
                .name("Trigger kind")
                .into()
        } else {
            crate::ui_controls::field::select(
                TriggerKind::ALL
                    .iter()
                    .map(|k| k.label())
                    .collect::<Vec<_>>(),
                selected,
                |index| Message::BotInspector(Action::SetTriggerKind(index)),
            )
            .name("Trigger kind")
            .into()
        };
        form = form.push(kind_control);
        let wire_field = |mut field: crate::ui_controls::field::TextInput<'a, Message>,
                          id: &'static str,
                          on_input: fn(String) -> Action|
         -> Element<'a, Message> {
            field = field.id(widget::Id::new(id));
            if !modal_open {
                field = field.on_input(move |v| Message::BotInspector(on_input(v)));
                if !busy {
                    field = field.on_submit(|_| Message::BotInspector(Action::SubmitAddTrigger));
                }
            }
            field.into()
        };
        let captioned = |caption: &'static str, field: Element<'a, Message>| {
            widget::column::with_children(vec![design::caption(caption).into(), field])
                .spacing(space::XXS)
                .width(Length::Fill)
                .into()
        };
        match draft.kind {
            TriggerKind::ShellCommand => {
                form = form
                    .push(wire_field(
                        crate::ui_controls::field::text(
                            "Shell command (exit 0 wakes bot)",
                            &draft.command,
                        )
                        .name("Trigger command"),
                        "bot.inspector.trigger.command",
                        Action::SetTriggerCommand,
                    ))
                    .push(
                        widget::row::with_children(vec![
                            captioned(
                                "Check every (seconds)",
                                wire_field(
                                    crate::ui_controls::field::text("60", &draft.interval)
                                        .name("Check every (seconds)"),
                                    "bot.inspector.trigger.interval",
                                    Action::SetTriggerInterval,
                                ),
                            ),
                            captioned(
                                "Timeout (seconds)",
                                wire_field(
                                    crate::ui_controls::field::text("30", &draft.timeout)
                                        .name("Timeout (seconds)"),
                                    "bot.inspector.trigger.timeout",
                                    Action::SetTriggerTimeout,
                                ),
                            ),
                        ])
                        .spacing(space::XS)
                        .width(Length::Fill),
                    );
            }
            TriggerKind::External => {
                form = form
                    .push(wire_field(
                        crate::ui_controls::field::text(
                            "Optional source label (e.g. wacli-ai)",
                            &draft.label,
                        )
                        .name("Trigger label"),
                        "bot.inspector.trigger.label",
                        Action::SetTriggerLabel,
                    ))
                    .push(
                        design::caption(format!(
                            "Trigger via `cagents bot trigger {} --stdin`",
                            draft.bot_id
                        ))
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                    );
            }
            TriggerKind::Schedule => {
                form = form.push(wire_field(
                    crate::ui_controls::field::text("Cron (e.g. 0 9 * * 1-5)", &draft.cron)
                        .name("Cron expression"),
                    "bot.inspector.trigger.cron",
                    Action::SetTriggerCron,
                ));
            }
        }
        if let Some(error) = &draft.error {
            form = form.push(design::failure(error));
        }
        // Named, as the form is, for the error that comes above it.
        form = form.push(widget::id_container(
            widget::row::with_children(vec![
                crate::ui_controls::button::primary("Add")
                    .on_press_maybe(
                        (!busy && !modal_open)
                            .then_some(Message::BotInspector(Action::SubmitAddTrigger)),
                    )
                    .into(),
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe(
                        (!modal_open).then_some(Message::BotInspector(Action::CancelAddTrigger)),
                    )
                    .into(),
            ])
            .spacing(space::XS),
            widget::Id::new("bot.inspector.trigger.actions"),
        ));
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
    fn card_bot_id_resolves_project_agnostic_bot_from_session_dir_and_never_card_scopes() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let bot_id = Uuid::new_v4();
        let bot_dir = PathBuf::from(format!("/tmp/cagents/bots/{bot_id}"));
        let summary = crate::automations::Summary {
            id: bot_id,
            revision: 1,
            name: "WhatsApp Bot".into(),
            provider: crate::agent::Provider::Codex,
            directory: bot_dir.clone(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: Some(crate::automations::FiringState::Succeeded),
            waiting: None,
            blocked: None,
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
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
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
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

        // Setting durable.card_scopes alone on a non-bot pane must NEVER match Section::Bot.
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(card, bot_dir.clone());
        assert_eq!(
            app.card_bot_id(card),
            None,
            "durable.card_scopes must not falsely match a sibling non-bot pane"
        );
        assert!(
            !app.context_section_order(card)
                .contains(&context_sections::Section::Bot),
            "sibling non-bot pane must not render Section::Bot"
        );

        // Once the pane's own session working directory matches the project-agnostic
        // bot workspace, Section::Bot resolves cleanly without card_scopes.
        Arc::make_mut(&mut app.durable).card_scopes.remove(&card);
        if let Some(CardKind::Terminal(session)) = app.card_state_mut(card).map(|c| &mut c.kind) {
            session.launch.working_directory = bot_dir;
        }
        assert_eq!(app.card_bot_id(card), Some(bot_id));
        assert_eq!(
            app.bot_display_name(card, bot_id).as_deref(),
            Some("WhatsApp Bot")
        );
        assert!(
            app.context_section_order(card)
                .contains(&context_sections::Section::Bot),
            "project-agnostic bot pane resolves Bot section from its session directory"
        );
    }

    #[test]
    fn reopening_closed_persistent_bot_pane_from_open_bot_succeeds_without_warning_toast() {
        use super::super::workspace_model_sync::tests::mounted_automation_chat;

        // 1. Project-scoped persistent bot pane closed in this window.
        let (mut app, model, pane, _) = mounted_automation_chat();
        let agent = model.agents[0].clone();
        let Origin::Automation { id: bot_id } = agent.origin else {
            unreachable!("mounted_automation_chat uses an Automation origin");
        };
        app.status = None;
        // Mark the bot pane closed locally (both durable tombstone and shared_views.closed).
        if let Some(card) = app.card_state_mut(pane.id) {
            card.existence = super::super::project_ui::removed_existence("closed");
        }
        app.shared_views.closed.insert(pane.id);
        let _ = app.workspace.remove_cards(&HashSet::from([pane.id]));

        drop(app.open_bot(bot_id));
        assert!(
            app.status.is_none(),
            "reopening closed persistent bot pane must not show a warning toast: {:?}",
            app.status.as_ref().map(|n| &n.message)
        );
        assert!(
            app.card_state(pane.id)
                .is_some_and(|card| card.existence.is_open()),
            "closed persistent bot pane must be reopened cleanly"
        );
        assert!(
            !app.shared_views.closed.contains(&pane.id),
            "closed tombstone must be cleared on explicit reopen"
        );

        // 2. The closed pane of a persistent bot without a project reopens in
        //    the bot's place, without a warning toast.
        let mut home_app = crate::app::tests::context_inspector_test_app(false);
        home_app.workspace.resize_viewport(1100.0);
        let pa_bot_id = Uuid::new_v4();
        let pa_dir = PathBuf::from(format!("/tmp/cagents/bots/{pa_bot_id}"));
        let mut pa_agent = agent;
        pa_agent.origin = Origin::Automation { id: pa_bot_id };
        pa_agent.spec.target.directory = pa_dir.clone();
        pa_agent.spec.target.repository = pa_dir.clone();
        pa_agent.placement = crate::agent_execution::Placement::Worktree {
            repository: pa_dir.clone(),
            path: pa_dir.clone(),
        };
        if let Some(crate::agent_execution::HostedSession::Chat(session)) = &mut pa_agent.session {
            session.launch.recipe.working_directory = pa_dir.clone();
        }
        let pa_card = CardId::from_uuid(pa_agent.id.as_uuid());
        home_app.workspace_model.agents.push(pa_agent);
        let summary = crate::automations::Summary {
            id: pa_bot_id,
            revision: 1,
            name: "WhatsApp Bot".into(),
            provider: crate::agent::Provider::Claude,
            directory: pa_dir.clone(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: None,
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
            visibility: crate::automations::Visibility::Headfull,
            event: Some(When::External { label: None }),
            builtin: None,
            command: None,
            pinned: true,
            project_agnostic: true,
            trigger_label: None,
            trigger_count: 1,
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
            channel: None,
            reuse_agent: Some(crate::model::AgentId::from_uuid(pa_card.as_uuid())),
        };
        let seq = match home_app
            .automation_ui
            .update(crate::automation_ui::Action::Refresh)
        {
            Some(crate::automation_ui::Effect::Request { sequence, .. }) => sequence,
            _ => 0,
        };
        drop(home_app.update(Message::AutomationReceived {
            sequence: seq,
            result: Arc::new(Ok(Response::Listed(vec![summary]))),
            receipt_source: None,
            open_from: None,
        }));

        // It opens in the bot's own place.
        let place = super::super::bot_place::BotPlace::Bot(pa_bot_id);
        drop(home_app.open_bot(pa_bot_id));
        assert!(home_app.status.is_none());
        assert_eq!(home_app.workspace.focused(), Some(pa_card));
        assert_eq!(home_app.shown_bot_place(), Some(place));
        assert_eq!(
            home_app.durable.card_scopes.get(&pa_card),
            Some(&place.strip())
        );

        // Close it and reopen from open_bot.
        if let Some(card) = home_app.card_state_mut(pa_card) {
            card.existence = super::super::project_ui::removed_existence("closed");
        }
        home_app.shared_views.closed.insert(pa_card);
        let _ = home_app.workspace.remove_cards(&HashSet::from([pa_card]));

        drop(home_app.open_bot(pa_bot_id));
        assert!(
            home_app.status.is_none(),
            "reopening closed project-agnostic bot must not warn"
        );
        assert_eq!(home_app.workspace.focused(), Some(pa_card));
        assert_eq!(home_app.shown_bot_place(), Some(place));
    }

    #[test]
    fn open_bot_avoids_stale_worktree_error_when_falling_back_to_automation_view() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace.resize_viewport(1100.0);
        let bot_id = Uuid::new_v4();
        let closed_repo = PathBuf::from("/tmp/unloaded-project");
        app.workspace_model
            .agents
            .push(crate::agent_execution::Agent {
                name: None,
                id: crate::model::AgentId::new(),
                spec: crate::agent_execution::Spec {
                    provider: crate::agent::Provider::Claude,
                    account: None,
                    target: crate::agent_execution::Target {
                        repository: closed_repo.clone(),
                        directory: closed_repo.clone(),
                        placement: None,
                    },
                    surface: crate::agent_execution::Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                origin: Origin::Automation { id: bot_id },
                placement: crate::agent_execution::Placement::Worktree {
                    repository: closed_repo.clone(),
                    path: closed_repo,
                },
                created_ms: 1,
                closed: false,
                session: None,
                console: None,
            });

        drop(app.open_bot(bot_id));
        assert!(
            app.status.is_none(),
            "falling back to open_automation for an unloaded project must not leave WORKTREE_NOT_LOADED: {:?}",
            app.status.as_ref().map(|n| &n.message)
        );
        assert!(
            app.utility_card(&CardKind::Automations).is_some(),
            "fallback opens the Automations view"
        );
    }

    #[test]
    fn bot_inspector_state_is_isolated_across_two_bots() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let bot_a = Uuid::new_v4();
        let bot_b = Uuid::new_v4();

        // User starts adding a trigger on Bot B, and Bot B also has a prior error.
        drop(app.handle_bot_inspector(Action::StartAddTrigger(bot_b)));
        app.bot_inspector
            .errors
            .insert(bot_b, "Bot B failed earlier".into());
        app.bot_inspector
            .errors
            .insert(bot_a, "Bot A failed earlier".into());
        app.bot_inspector.mutating.insert(bot_a);

        let mut updated_a = crate::automation_ui::test_support::automation();
        updated_a.id = bot_a;
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: bot_a,
            was_enabled: false,
            changed_triggers: true,
            result: Arc::new(Ok(Some(updated_a))),
        }));

        // Bot A's completion clears Bot A's error, but preserves Bot B's
        // in-progress trigger draft and Bot B's error.
        assert!(!app.bot_inspector.errors.contains_key(&bot_a));
        assert_eq!(
            app.bot_inspector.errors.get(&bot_b).map(String::as_str),
            Some("Bot B failed earlier")
        );
        assert_eq!(
            app.bot_inspector
                .adding_trigger
                .as_ref()
                .map(|draft| draft.bot_id),
            Some(bot_b),
            "mutation finishing on Bot A must not clobber Bot B's adding_trigger draft"
        );
    }

    /// Resume and Run now open the bot's own page, which starts it at once only
    /// if the person agreed to exactly this before.
    #[test]
    fn starting_a_bot_from_its_inspector_goes_by_what_was_agreed_to() {
        use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
        for agreed in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let mut bot = crate::automation_ui::test_support::automation();
            bot.enabled = false;
            app.bot_inspector.cache.insert(bot.id, bot.clone());
            drop(app.handle_bot_inspector(Action::RunNow { id: bot.id }));
            assert!(app.bot_inspector.mutating.is_empty(), "nothing is sent yet");
            assert!(app.automation_ui.showing_for_test());

            let event = LifecycleEvent {
                sequence: 1,
                automation: bot.id,
                revision: bot.revision,
                occurred_ms: 1,
                cause: if agreed {
                    LifecycleCause::Enabled
                } else {
                    LifecycleCause::Edited
                },
                actor: LifecycleActor::UserManagement,
                enabled: agreed,
                blocked: false,
                firing: None,
            };
            let sequence = app.automation_ui.in_flight_for_test().expect("it is read");
            let receive = |app: &mut Cagents, sequence, response| {
                drop(app.update(Message::AutomationReceived {
                    sequence,
                    result: Arc::new(Ok(response)),
                    receipt_source: None,
                    open_from: None,
                }));
            };
            receive(
                &mut app,
                sequence,
                Response::Automation(Box::new(bot.clone())),
            );
            let record = app
                .automation_ui
                .in_flight_for_test()
                .expect("and its record");
            assert_ne!(record, sequence);
            assert!(!app.automation_ui.starting_for_test());
            let page = LifecyclePage {
                events: vec![event],
                next: None,
                earlier_events_unavailable: false,
            };
            receive(&mut app, record, Response::Audit(page));
            assert_eq!(app.automation_ui.starting_for_test(), agreed);
            assert!(app.automation_ui.question().is_none());
        }
    }

    /// Enable from the inspector or a row leaves the pane alone, unless what it
    /// would run has to be read first.
    #[test]
    fn enabling_a_bot_opens_its_page_only_to_read_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        app.bot_inspector.cache.insert(bot.id, bot.clone());
        drop(app.handle_bot_inspector(Action::ToggleEnabled { id: bot.id }));
        assert!(app.bot_inspector.mutating.contains(&bot.id));
        assert!(!app.automation_ui.showing_for_test());

        drop(app.handle_bot_inspector(Action::ReviewBeforeEnabling { id: bot.id }));
        assert!(app.bot_inspector.mutating.is_empty());
        assert!(app.automation_ui.showing_for_test());
        assert!(!app.automation_ui.starting_for_test(), "nothing is sent");
    }

    /// It is turned on only as the person last agreed to it, and by what the
    /// daemon has now rather than what the window drew.
    #[test]
    fn a_bot_is_enabled_away_from_its_page_only_as_it_was_agreed_to() {
        use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        let event = |cause, enabled| LifecycleEvent {
            sequence: 1,
            automation: bot.id,
            revision: bot.revision,
            occurred_ms: 1,
            cause,
            actor: LifecycleActor::UserManagement,
            enabled,
            blocked: false,
            firing: None,
        };
        let agreed = event(LifecycleCause::Enabled, true);
        let edited = event(LifecycleCause::Edited, false);
        let ask = |saw: Saw, record: Option<LifecycleEvent>, turned: Result<(), &str>| {
            let mut asked = Vec::new();
            let result = enable_agreed(
                |request| {
                    let answer = match &request {
                        Request::Show { .. } => Ok(Response::Automation(Box::new(bot.clone()))),
                        Request::Audit { .. } => record
                            .clone()
                            .map(|event| {
                                Response::Audit(LifecyclePage {
                                    events: vec![event],
                                    next: None,
                                    earlier_events_unavailable: false,
                                })
                            })
                            .ok_or_else(|| "The record can't be read".to_owned()),
                        Request::SetEnabled { .. } => turned.map_err(str::to_owned).map(|()| {
                            let mut on = bot.clone();
                            on.enabled = true;
                            Response::Automation(Box::new(on))
                        }),
                        other => panic!("{other:?}"),
                    };
                    asked.push(request);
                    answer
                },
                bot.id,
                saw,
            );
            (asked, result)
        };

        let (asked, on) = ask(Saw::Row(bot.revision), Some(agreed.clone()), Ok(()));
        assert!(on.unwrap().is_some_and(|bot| bot.enabled));
        assert!(
            matches!(
                asked.as_slice(),
                [
                    Request::Show { .. },
                    Request::Audit { .. },
                    Request::SetEnabled {
                        revision,
                        enabled: true,
                        confirmed: true,
                        shown_command: None,
                        ..
                    },
                ] if *revision == bot.revision
            ),
            "{asked:?}"
        );
        // Its page is read first where nothing says it was agreed to.
        for (saw, record) in [
            (Saw::Row(bot.revision), None),
            (Saw::Row(bot.revision), Some(edited)),
            (Saw::Row(bot.revision.wrapping_sub(1)), Some(agreed.clone())),
        ] {
            let (asked, on) = ask(saw, record, Ok(()));
            assert_eq!(on, Ok(None));
            assert!(
                matches!(
                    asked.as_slice(),
                    [Request::Show { .. }, Request::Audit { .. }]
                ),
                "{asked:?}"
            );
        }
        let (_, refused) = ask(Saw::Row(bot.revision), Some(agreed), Err("It changed"));
        assert_eq!(refused, Err("It changed".to_owned()));

        // The inspector says what is agreed to, so one press there is enough,
        // whatever was agreed to before, unless the bot has changed since.
        let (asked, on) = ask(Saw::Inspector(bot.revision), None, Ok(()));
        assert!(on.unwrap().is_some_and(|bot| bot.enabled));
        assert!(
            matches!(
                asked.as_slice(),
                [
                    Request::Show { .. },
                    Request::SetEnabled {
                        enabled: true,
                        confirmed: true,
                        ..
                    },
                ]
            ),
            "{asked:?}"
        );
        let (asked, on) = ask(Saw::Inspector(bot.revision.wrapping_sub(1)), None, Ok(()));
        assert_eq!(on, Ok(None));
        assert!(matches!(asked.as_slice(), [Request::Show { .. }]));
    }

    /// What pressing Enable agrees to is read before it, and only until then.
    #[test]
    fn the_inspector_says_what_enabling_agrees_to_before_the_button() {
        use crate::automations::PromptScope::Everywhere;
        let app = crate::app::tests::context_inspector_test_app(true);
        let texts = |bot: &Automation| {
            let body =
                app.bot_inspector_body(bot.id, Some(bot), None, false, false, bot.enabled, None);
            crate::app::chat_ui::tests::texts(body, iced::Size::new(400.0, 1200.0))
        };
        let place = |texts: &[String], what: &str| texts.iter().position(|text| text == what);
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        bot.definition.bot.extra_triggers = vec![When::PermissionPrompt { scope: Everywhere }];
        let consent =
            "Once enabled, it reads the chats that ask for permission and answers for you.";
        let paused = texts(&bot);
        assert!(place(&paused, consent).unwrap() < place(&paused, "Enable").unwrap());

        // A built-in's own description says it instead.
        let mut reviewer = bot.clone();
        reviewer.definition.builtin = Some(crate::automations::builtin::Reference {
            key: crate::automations::builtin::PERMISSION_REVIEWER.into(),
            version: 4,
        });
        let paused = texts(&reviewer);
        let purpose = crate::automations::builtin::description(
            crate::automations::builtin::PERMISSION_REVIEWER,
        )
        .unwrap();
        assert!(place(&paused, purpose).unwrap() < place(&paused, "Enable").unwrap());
        assert_eq!(place(&paused, consent), None);

        bot.enabled = true;
        assert_eq!(place(&texts(&bot), consent), None);
    }

    /// Pausing a bot from its row goes on beside a form open for another.
    #[test]
    fn a_change_from_a_row_leaves_an_open_form_alone() {
        use crate::automation_ui::{Action as Pane, Field};
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.update_automation_ui(Pane::New));
        drop(app.update_automation_ui(Pane::Field(Field::Name, "Triage".into())));
        let mut paused = crate::automation_ui::test_support::automation();
        paused.enabled = false;
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: paused.id,
            was_enabled: true,
            changed_triggers: false,
            result: Arc::new(Ok(Some(paused))),
        }));
        assert_eq!(app.automation_ui.in_flight_for_test(), None);
        assert!(app.automation_ui.draft_dirty());
    }

    /// Any bot takes another trigger, whatever starts it, until it has as many
    /// as the daemon allows.
    #[test]
    fn a_trigger_can_be_added_whatever_the_first_is() {
        use crate::automations::PromptScope::Everywhere;
        let app = crate::app::tests::context_inspector_test_app(true);
        let offers = |bot: &Automation| {
            let body = app.bot_inspector_body(bot.id, Some(bot), None, false, false, true, None);
            crate::app::chat_ui::tests::texts(body, iced::Size::new(400.0, 1200.0))
                .iter()
                .any(|text| text == "Add trigger")
        };
        let mut bot = crate::automation_ui::test_support::automation();
        for when in [
            bot.definition.when.clone(),
            When::PermissionPrompt { scope: Everywhere },
            When::StewardQueue {
                scope: Everywhere,
                at_once: 2,
            },
        ] {
            bot.definition.when = when;
            assert!(offers(&bot), "{:?}", bot.definition.when);
        }
        bot.definition.bot.extra_triggers =
            vec![When::External { label: None }; crate::automations::MAX_EXTRA_TRIGGERS];
        assert!(!offers(&bot));
    }

    /// Only the bot's own inspector says it otherwise.
    #[test]
    fn a_change_that_failed_is_said_unless_its_inspector_does() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let bot = crate::automation_ui::test_support::automation();
        drop(app.open_automation(bot.id));
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: bot.id,
            was_enabled: true,
            changed_triggers: false,
            result: Arc::new(Err("It changed".into())),
        }));
        let said = app.status.as_ref().expect("nothing in view says so");
        assert_eq!(said.message, "The bot couldn’t be changed.");
    }

    /// That another bot's draft is in the way is said until it isn't.
    #[test]
    fn what_was_said_of_an_open_draft_goes_with_the_draft() {
        use crate::automation_ui::{Action as Pane, Field};
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let bot = crate::automation_ui::test_support::automation();
        app.bot_inspector.cache.insert(bot.id, bot.clone());
        drop(app.update_automation_ui(Pane::New));
        drop(app.update_automation_ui(Pane::Field(Field::Name, "Unsaved".into())));
        drop(app.handle_bot_inspector(Action::OpenEditor { id: bot.id }));
        let key = Some(NoticeKey::AutomationDraft);
        let said = |app: &Cagents| app.status.as_ref().is_some_and(|said| said.key == key);
        assert!(said(&app));

        drop(app.update_automation_ui(Pane::Field(Field::Name, "Still unsaved".into())));
        assert!(said(&app), "it is still open");
        drop(app.update_automation_ui(Pane::CancelEdit));
        let Some(Pane::KeepDraft(generation)) = app.automation_ui.keep_draft_action() else {
            panic!("it asks whether to discard the changes");
        };
        drop(app.update_automation_ui(Pane::DiscardDraft(generation)));
        assert!(!app.automation_ui.has_draft() && !said(&app));
    }

    /// What the daemon says of a bot arrives above its "Add trigger" form at
    /// any time, and must not take the keyboard off what is being filled in.
    /// Nor must what the form says of itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_appears_above_the_trigger_form_leaves_the_keyboard_in_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.workspace.resize_viewport(1600.0));
        let card = app.workspace.focused().unwrap();
        let bot = crate::automation_ui::test_support::automation();
        app.workspace_model
            .agents
            .push(crate::agent_execution::Agent {
                name: None,
                id: crate::model::AgentId::from_uuid(card.as_uuid()),
                spec: bot.definition.agent.clone(),
                origin: Origin::Automation { id: bot.id },
                placement: crate::agent_execution::Placement::Worktree {
                    repository: "/tmp/bot-ws".into(),
                    path: "/tmp/bot-ws".into(),
                },
                created_ms: 1,
                closed: false,
                session: None,
                console: None,
            });
        app.bot_inspector.cache.insert(bot.id, bot.clone());
        app.open_pane_inspector_now(card);
        app.sync_pane_inspectors();
        drop(app.handle_bot_inspector(Action::StartAddTrigger(bot.id)));

        let fail = |app: &mut Cagents, failed: bool| {
            if failed {
                app.bot_inspector
                    .errors
                    .insert(bot.id, "Couldn't reach the daemon".into());
            } else {
                app.bot_inspector.errors.remove(&bot.id);
            }
        };
        let mut window = crate::app::tests::Keyboard::new(&mut app);
        let command = widget::Id::new("bot.inspector.trigger.command");
        window.focus(&command);
        for (letter, failed) in [("a", true), ("b", false), ("c", false)] {
            let (messages, heard) = window.deliver_letter(letter);
            for message in messages.into_iter().chain([heard]) {
                window.update(message);
            }
            fail(window.app, failed);
        }
        assert_eq!(window.focused().as_ref(), Some(&command));
        let draft = window.app.bot_inspector.adding_trigger.as_ref().unwrap();
        assert_eq!(draft.command, "abc");

        // The choice of kind above the field has no name to be found by.
        window.run(iced::widget::operation::focus_previous());
        let kind = window.focused().expect("the choice of kind");
        assert_ne!(kind, command);
        for failed in [true, false] {
            fail(window.app, failed);
            assert_eq!(window.focused().as_ref(), Some(&kind), "failed: {failed}");
        }

        // Add says what is wrong above itself, and can be pressed again.
        let draft = window.app.bot_inspector.adding_trigger.as_mut().unwrap();
        draft.command.clear();
        window.focus(&command);
        // Past the interval and the timeout.
        for _ in 0..3 {
            window.run(iced::widget::operation::focus_next());
        }
        let add = window.focused().expect("Add");
        window.press(cosmic::iced::keyboard::key::Named::Enter);
        let draft = window.app.bot_inspector.adding_trigger.as_ref().unwrap();
        assert!(draft.error.is_some(), "Add was pressed");
        assert_eq!(window.focused(), Some(add));
    }

    #[test]
    fn instructions_preview_preserves_line_breaks_and_truncates_long_text() {
        let multiline = "Line 1\nLine 2\nLine 3";
        assert_eq!(format_instructions_preview(multiline), multiline);

        let many_lines = (1..=20)
            .map(|n| format!("Step {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = format_instructions_preview(&many_lines);
        assert!(preview.ends_with('…'));
        assert!(preview.contains("Step 1\nStep 2"));
        assert!(!preview.contains("Step 15"));
    }
}
