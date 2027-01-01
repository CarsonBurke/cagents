//! What the inspector beside a bot's pane says of the bot: what starts it, its
//! switch, and the way to its page, which has the rest. Turning a bot on or
//! off, pinning it and giving up what it found are done here for the sidebar
//! and the page too.

use super::automation_ui::{failure_cause, transport};
use super::context_sections;
use super::*;
use crate::agent_execution::Origin;
use crate::automation_ui::BotAction;
use crate::automations::{Automation, Request, Response, Summary};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct State {
    pub(super) cache: HashMap<Uuid, Automation>,
    loading: HashSet<Uuid>,
    mutating: HashSet<Uuid>,
    /// What a switch was just turned to, until the daemon answers.
    turning: HashMap<Uuid, bool>,
    pub(super) errors: HashMap<Uuid, String>,
}

impl State {
    /// Takes `bot` as its page has it, unless it was changed here since. The
    /// page doesn't read it again while a form is open there.
    pub(super) fn shown_on_page(&mut self, bot: &Automation) {
        if (self.cache.get(&bot.id)).is_none_or(|known| known.revision <= bot.revision) {
            self.cache.insert(bot.id, bot.clone());
        }
    }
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
    /// Its switch was turned.
    Turn {
        id: Uuid,
        on: bool,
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
        /// It changed since they last turned it on.
        changed: bool,
    },
    /// It can't be run without the person reading its page, which they saw at
    /// `seen` elsewhere.
    ReviewBeforeRunning {
        id: Uuid,
        seen: Option<u64>,
    },
    /// Gives up what a trigger command found and no run took up.
    DiscardFound {
        id: Uuid,
        found: String,
    },
    MutationFinished {
        id: Uuid,
        result: Arc<Result<Option<Automation>, String>>,
    },
    /// It was run as it is, and this is how it then stood.
    RunStarted {
        id: Uuid,
        result: Arc<Result<Automation, String>>,
    },
}

/// What came of turning a bot on or running it away from its page.
#[derive(Debug, PartialEq)]
enum Started {
    Done(Box<Automation>),
    /// Its page, which has all of its instructions, has to be read first.
    ReadFirst {
        /// It changed since the person last turned it on.
        changed: bool,
    },
}

/// Turns on bot `id` if it does what the person last `agreed` to in this window,
/// or, where nothing is remembered of it, if they saw it at `revision` and by the
/// daemon's record turned on just that before.
fn enable_agreed(
    mut send: impl FnMut(Request) -> Result<Response, String>,
    id: Uuid,
    revision: u64,
    agreed: Option<&str>,
) -> Result<Started, String> {
    let automation = shown_bot(id, send(Request::Show { id })?)?;
    if !crate::automation_ui::enables_as_agreed(&automation, agreed) {
        let events = match send(Request::Audit {
            id,
            before: None,
            limit: crate::automation_ui::AGREEMENT_EVENTS,
        }) {
            Ok(Response::Audit(page)) => page.events,
            // A record that can't be read says nothing, so the page is.
            _ => Vec::new(),
        };
        // The record doesn't say who turned it on, which what is remembered
        // here does.
        if agreed.is_some() || !crate::automation_ui::enables_unread(&automation, revision, &events)
        {
            let changed = crate::automation_ui::changed_since_on(&automation, agreed, &events);
            return Ok(Started::ReadFirst { changed });
        }
    }
    match send(Request::SetEnabled {
        id,
        revision: automation.revision,
        enabled: true,
        confirmed: true,
        shown_command: automation
            .definition
            .command
            .as_ref()
            .and_then(|command| command.revision),
    })? {
        Response::Automation(updated) => Ok(Started::Done(updated)),
        other => {
            tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while enabling bot");
            Err("Couldn't turn on the bot.".into())
        }
    }
}

/// Runs bot `id`, which the person saw at `revision`, if it is on and so starts
/// by itself as it is. `request` is the same when this is asked for again.
fn run_agreed(
    mut send: impl FnMut(Request) -> Result<Response, String>,
    id: Uuid,
    revision: u64,
    agreed: Option<&str>,
    request: Uuid,
) -> Result<Started, String> {
    let automation = shown_bot(id, send(Request::Show { id })?)?;
    if !crate::automation_ui::runs_as_agreed(&automation, revision, agreed) {
        return Ok(Started::ReadFirst { changed: false });
    }
    match send(Request::RunNow {
        id,
        execution_revision: automation.execution_revision,
        request,
        confirmed: true,
        shown_command: automation
            .definition
            .command
            .as_ref()
            .and_then(|command| command.revision),
        external: None,
    })? {
        Response::Firing(_) | Response::PromptAnswering(_) => {}
        other => {
            tracing::warn!(bot_id = %id, response = ?other, "unexpected daemon response while running bot");
            return Err("Couldn't run the bot.".into());
        }
    }
    // The run started, however reading the bot goes.
    let now = send(Request::Show { id })
        .and_then(|shown| shown_bot(id, shown))
        .unwrap_or(automation);
    Ok(Started::Done(Box::new(now)))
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
    /// Inspector says what starts it and can turn it on.
    pub(super) fn ensure_bot_loaded(&mut self, id: Uuid) -> Task<Message> {
        if self.bot_inspector.loading.contains(&id) {
            return Task::none();
        }
        if let Some(selected) = self.automation_ui.selected_automation()
            && selected.id == id
        {
            self.bot_inspector.shown_on_page(selected);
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

    /// Bot `id` as its inspector shows it.
    fn drawn_bot(&self, id: Uuid) -> Option<&Automation> {
        self.bot_inspector.cache.get(&id).or_else(|| {
            self.automation_ui
                .selected_automation()
                .filter(|selected| selected.id == id)
        })
    }

    /// Opens bot `id`'s page with the keyboard on its switch, beside what
    /// turning it on would run and why that is to be read.
    fn review_before_enabling(&mut self, id: Uuid, changed: bool) -> Task<Message> {
        let open = self.read_automation(id);
        self.automation_ui
            .say_read_first(id, BotAction::Enable, changed);
        self.automation_ui.do_once_read(id, BotAction::Enable, None);
        open
    }

    /// Turns on bot `id`, wherever the person is, if they saw it at `revision`
    /// and agreed to that before; otherwise its page shows what that would run.
    pub(super) fn enable_bot(&mut self, id: Uuid, revision: u64) -> Task<Message> {
        if self.refuse_workspace_write() || !self.bot_inspector.mutating.insert(id) {
            return Task::none();
        }
        self.bot_inspector.errors.remove(&id);
        self.bot_inspector.turning.insert(id, true);
        let context = transport::Context::capture();
        let agreed = self.automation_ui.read_or_agreed(id).map(str::to_owned);
        iced::Task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                enable_agreed(
                    |request| context.clone().request(request),
                    id,
                    revision,
                    agreed.as_deref(),
                )
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(match result {
                Ok(Started::ReadFirst { changed }) => Action::ReviewBeforeEnabling { id, changed },
                Ok(Started::Done(on)) => Action::MutationFinished {
                    id,
                    result: Arc::new(Ok(Some(*on))),
                },
                Err(error) => Action::MutationFinished {
                    id,
                    result: Arc::new(Err(error)),
                },
            })
        })
        .map(cosmic::Action::App)
    }

    /// Runs bot `id`, which is on, as the person saw it at `revision`.
    fn run_bot(&mut self, id: Uuid, revision: u64, execution_revision: u64) -> Task<Message> {
        if !self.bot_inspector.mutating.insert(id) {
            return Task::none();
        }
        self.bot_inspector.errors.remove(&id);
        self.expect_bot_chat(id);
        let context = transport::Context::capture();
        let agreed = self.automation_ui.read_or_agreed(id).map(str::to_owned);
        let request = self.automation_ui.manual_request(id, execution_revision);
        iced::Task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                run_agreed(
                    |request| context.clone().request(request),
                    id,
                    revision,
                    agreed.as_deref(),
                    request,
                )
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(match result {
                Ok(Started::ReadFirst { .. }) => Action::ReviewBeforeRunning {
                    id,
                    seen: Some(revision),
                },
                Ok(Started::Done(now)) => Action::RunStarted {
                    id,
                    result: Arc::new(Ok(*now)),
                },
                Err(error) => Action::RunStarted {
                    id,
                    result: Arc::new(Err(error)),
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
        self.bot_inspector.turning.insert(id, false);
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
                        Err("Couldn't turn off the bot.".into())
                    }
                }
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::BotInspector(Action::MutationFinished {
                id,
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
                    | Action::RunStarted { .. }
                    | Action::ReviewBeforeEnabling { .. }
                    | Action::ReviewBeforeRunning { .. }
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
                        self.read_answered_devices(automation)
                    }
                    Err(error) => {
                        self.bot_inspector.errors.insert(id, error.clone());
                        Task::none()
                    }
                }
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
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::Turn { id, on: false } => self.pause_bot(id),
            Action::Turn { id, on: true } => match self.drawn_bot(id).map(|bot| bot.revision) {
                Some(revision) => self.enable_bot(id, revision),
                None => self.review_before_enabling(id, false),
            },
            Action::RunNow { id } => {
                if self.refuse_workspace_write() {
                    return Task::none();
                }
                let drawn = self.drawn_bot(id);
                let agreed = self.automation_ui.read_or_agreed(id);
                let seen = drawn.map(|bot| bot.revision);
                if let Some(bot) = drawn
                    .filter(|bot| crate::automation_ui::runs_as_agreed(bot, bot.revision, agreed))
                {
                    let (revision, execution_revision) = (bot.revision, bot.execution_revision);
                    return self.run_bot(id, revision, execution_revision);
                }
                // One that is off runs on its page, once that was read.
                if let Some(revision) = seen
                    && agreed.is_some()
                {
                    return self.act_on_bots(crate::sidebar::BotsAction::Do {
                        id,
                        revision,
                        action: BotAction::Run,
                    });
                }
                self.handle_bot_inspector(Action::ReviewBeforeRunning { id, seen })
            }
            Action::ReviewBeforeRunning { id, seen } => {
                self.bot_inspector.mutating.remove(&id);
                self.no_bot_chat_comes(id);
                // What it runs with is reviewed where every run by hand is.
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
            Action::ReviewBeforeEnabling { id, changed } => {
                self.bot_inspector.mutating.remove(&id);
                self.bot_inspector.turning.remove(&id);
                self.review_before_enabling(id, changed)
            }
            Action::DiscardFound { id, found } => {
                if self.refuse_workspace_write() || self.bot_inspector.mutating.contains(&id) {
                    return Task::none();
                }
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
                        result: Arc::new(result),
                    })
                })
                .map(cosmic::Action::App)
            }
            Action::RunStarted { id, result } => {
                if result.is_ok() {
                    self.automation_ui.manual_request_answered(id);
                } else {
                    self.no_bot_chat_comes(id);
                }
                let result = result.as_ref().clone().map(Some);
                self.handle_bot_inspector(Action::MutationFinished {
                    id,
                    result: Arc::new(result),
                })
            }
            Action::MutationFinished { id, result } => {
                self.bot_inspector.mutating.remove(&id);
                let turned = self.bot_inspector.turning.remove(&id);
                match result.as_ref() {
                    Ok(Some(updated)) => {
                        if turned == Some(true) {
                            self.automation_ui.agree_to(updated);
                            self.save_unsent_text();
                        }
                        self.bot_inspector.cache.insert(id, updated.clone());
                        self.bot_inspector.errors.remove(&id);
                        self.automation_ui.changed_to(updated);
                        // The rest is read behind whatever the pane is on, so
                        // a form or question open there stays as it is.
                        self.automations_changed(true);
                        self.sync_sidebar_bots();
                        return self.read_answered_devices(updated);
                    }
                    Ok(None) => {
                        self.bot_inspector.errors.remove(&id);
                        self.automations_changed(true);
                    }
                    Err(error) => {
                        self.bot_inspector.errors.insert(id, error.clone());
                        // Its inspector says so beneath the switch.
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
        let press = |action| (!self.modal_is_open()).then_some(Message::BotInspector(action));

        // One that only the app's own events start isn't run by hand.
        let runs = cached.and_then(|bot| crate::automation_ui::run_by_hand(bot, None));
        let mut controls: Vec<Element<'_, Message>> = Vec::with_capacity(3);
        if let Some(runs) = runs {
            let run =
                crate::ui_controls::icon_button(BotAction::Run.icon(), BotAction::Run.label())
                    .compact()
                    .on_press_maybe(
                        press(Action::RunNow { id: bot_id })
                            .filter(|_| runs.is_ok() && !self.is_changing_bot(bot_id)),
                    );
            controls.push(match runs {
                Ok(()) => run.into(),
                Err(reason) => run.disabled_reason(reason).into(),
            });
        }
        controls.push(
            crate::ui_controls::icon_button(BotAction::Edit.icon(), BotAction::Edit.label())
                .compact()
                .on_press_maybe(press(Action::OpenEditor { id: bot_id }))
                .into(),
        );
        controls.push(
            crate::ui_controls::icon_button(Icon::Open, "Open the bot's page")
                .compact()
                .on_press_maybe(press(Action::OpenHistory { id: bot_id }))
                .into(),
        );

        let name = self.bot_display_name(card, bot_id);
        let (title, spoken) = match name.as_deref() {
            Some(name) => (
                std::borrow::Cow::Owned(name.to_owned()),
                Some(format!("Bot, {name}")),
            ),
            None => (std::borrow::Cow::Borrowed("Bot"), Some("Bot".into())),
        };
        Some(context_sections::Pane {
            section: context_sections::Section::Bot,
            title,
            tip: name,
            spoken,
            count: summary
                .filter(|_| !open)
                .and_then(|row| cagents_ui_kit::bot::End::of(row)?.off_label())
                .map(|off| (off.into(), crate::ui_controls::CountTone::Neutral)),
            scope: None,
            description: None,
            controls,
            revealed: None,
            head: None,
            body: open.then(|| {
                context_sections::Body::Text(self.bot_inspector_body(card, bot_id, cached, summary))
            }),
        })
    }

    fn is_changing_bot(&self, id: Uuid) -> bool {
        self.bot_inspector.mutating.contains(&id)
    }

    /// What starts the bot beside its switch, with what turning it on lets it do
    /// while it is off, over what went wrong.
    fn bot_inspector_body<'a>(
        &'a self,
        card: CardId,
        bot_id: Uuid,
        cached: Option<&'a Automation>,
        summary: Option<&'a Summary>,
    ) -> Element<'a, Message> {
        let mut column = widget::column::with_capacity(3)
            .spacing(space::XS)
            .width(Length::Fill);

        if let Some(automation) = cached {
            // What is agreed to by turning it on is read beside the switch,
            // until it is on.
            let allows = (!automation.enabled)
                .then(|| self.automation_ui.allows(automation))
                .flatten();
            // What answering permission prompts allows says what starts it.
            let answers = automation.definition.has_permission_prompt();
            let (says, about): (Element<'_, Message>, _) =
                if let Some(allows) = allows.as_ref().filter(|_| answers) {
                    let follows = automation.definition.command.as_ref().map(|command| {
                        let name = crate::hidden_text::shown_line(&command.name);
                        format!("Follows the command “{name}”")
                    });
                    (
                        design::body(allows.clone()).width(Length::Fill).into(),
                        follows,
                    )
                } else {
                    let calendar = crate::ui_controls::Calendar::now();
                    let glance = self.automation_ui.glance(automation, &calendar);
                    let more = (!glance.others.is_empty()).then(|| {
                        crate::interaction::tooltip(
                            design::body(format!("+{}", glance.others.len()))
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                            glance.others.join("\n"),
                        )
                    });
                    let starts = widget::row::with_capacity(2)
                        .spacing(space::XS)
                        .width(Length::Fill)
                        .push(design::body(glance.starts))
                        .push_maybe(more)
                        .wrap();
                    (starts.into(), Some(glance.about))
                };
            let on = self.bot_inspector.turning.get(&bot_id).copied();
            let refused = cagents_ui_kit::bot::held_reason(
                automation.blocked.is_some(),
                false,
                cagents_ui_kit::bot::interrupted(automation.paused_because.as_deref()),
            )
            .filter(|_| !automation.enabled);
            let switch = cagents_ui_kit::bot::switch(
                &crate::hidden_text::shown_line(&automation.definition.name),
                on.unwrap_or(automation.enabled),
                refused,
                switch_id(card),
                (!self.modal_is_open())
                    .then_some(move |on| Message::BotInspector(Action::Turn { id: bot_id, on })),
            );
            // Named, so that what comes and goes beside it leaves the keyboard
            // on it.
            let switch = widget::id_container(switch, widget::Id::new("bot.inspector.switch.cell"));
            let line = widget::row::with_children([says, switch.into()])
                .spacing(space::S)
                .align_y(iced::Alignment::Center)
                .width(Length::Fill);
            column = column.push(
                widget::column::with_capacity(3)
                    .push(line)
                    .push_maybe(about.map(design::caption))
                    .push_maybe(allows.filter(|_| !answers).map(design::caption)),
            );
        } else if !self.bot_inspector.errors.contains_key(&bot_id) {
            column = column.push(design::caption("Loading the bot…"));
        }

        if let Some(error) = self.bot_inspector.errors.get(&bot_id) {
            column = column.push(design::failure(error));
        }
        let held = cached
            .and_then(|bot| bot.paused_because.as_deref().or(bot.blocked.as_deref()))
            .or_else(|| summary.and_then(|row| row.paused_because.as_deref()))
            .or_else(|| summary.and_then(|row| row.blocked.as_deref()));
        // One the person paused reads as paused, however its last run went.
        let failed = || {
            let row = summary.filter(|row| row.enabled)?;
            Some(match failure_cause(row)? {
                Some(why) => format!("Last run: {why}"),
                None => "Last run failed".into(),
            })
        };
        if let Some(why) = held.map(str::to_owned).or_else(failed) {
            column = column.push(crate::ui_controls::leading(
                Some(
                    Icon::Error
                        .handle()
                        .icon()
                        .size(design::LEADING_ICON_SIZE)
                        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                            iced::widget::svg::Style {
                                color: Some(design::destructive_color(theme)),
                            }
                        })))
                        .into(),
                ),
                design::body(why).width(Length::Fill),
            ));
        }
        column.into()
    }
}

/// The switch of the bot whose pane `card` is.
fn switch_id(card: CardId) -> widget::Id {
    widget::Id::new(format!("bot.inspector.switch.{card}"))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::automations::When;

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

    /// A terminal pane, and a project-agnostic bot Bots lists with a folder of
    /// its own, which the pane is not in.
    fn listed_bot(paused_because: Option<&str>) -> (Cagents, CardId, Uuid, PathBuf) {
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
            paused_because: paused_because.map(str::to_owned),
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
            repository: None,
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
        (app, card, bot_id, bot_dir)
    }

    fn work_in(app: &mut Cagents, card: CardId, directory: PathBuf) {
        if let Some(CardKind::Terminal(session)) = app.card_state_mut(card).map(|c| &mut c.kind) {
            session.launch.working_directory = directory;
        }
    }

    /// A bot's own pane, whose inspector says why the bot is paused.
    pub(in crate::app) fn paused_bot() -> (Cagents, CardId) {
        let (mut app, card, _, folder) = listed_bot(Some("It reached its limit for today"));
        work_in(&mut app, card, folder);
        (app, card)
    }

    #[test]
    fn card_bot_id_resolves_project_agnostic_bot_from_session_dir_and_never_card_scopes() {
        let (mut app, card, bot_id, bot_dir) = listed_bot(None);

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
        work_in(&mut app, card, bot_dir);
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
            repository: None,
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

        app.bot_inspector.turning.insert(bot_b, true);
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
            result: Arc::new(Ok(Some(updated_a))),
        }));

        assert!(!app.bot_inspector.errors.contains_key(&bot_a));
        assert_eq!(
            app.bot_inspector.errors.get(&bot_b).map(String::as_str),
            Some("Bot B failed earlier")
        );
        assert_eq!(app.bot_inspector.turning.get(&bot_b), Some(&true));
    }

    /// Run now opens the bot's own page, which starts it at once only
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

    /// A turn of the switch leaves the pane alone and shows at once. One that
    /// fails goes back, and says why.
    #[test]
    fn a_switch_that_fails_goes_back_and_says_why() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        let id = bot.id;
        app.bot_inspector.cache.insert(id, bot.clone());
        drop(app.handle_bot_inspector(Action::Turn { id, on: true }));
        assert!(app.is_changing_bot(id));
        assert_eq!(app.bot_inspector.turning.get(&id), Some(&true));
        assert!(!app.automation_ui.showing_for_test());

        drop(app.handle_bot_inspector(Action::MutationFinished {
            id,
            result: Arc::new(Err("Couldn't reach the daemon".into())),
        }));
        assert!(!app.is_changing_bot(id) && app.bot_inspector.turning.is_empty());
        assert!(!app.bot_inspector.cache[&id].enabled);
        let error = |app: &Cagents| app.bot_inspector.errors.get(&id).cloned();
        assert_eq!(error(&app).unwrap(), "Couldn't reach the daemon");

        // What wasn't agreed to before is read on its page.
        drop(app.handle_bot_inspector(Action::Turn { id, on: true }));
        drop(app.handle_bot_inspector(Action::ReviewBeforeEnabling { id, changed: true }));
        assert!(!app.is_changing_bot(id) && app.bot_inspector.turning.is_empty());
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
        let ask = |saw: u64,
                   agreed: Option<&str>,
                   record: Option<LifecycleEvent>,
                   turned: Result<(), &str>| {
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
                agreed,
            );
            (asked, result)
        };

        let (asked, on) = ask(bot.revision, None, Some(agreed.clone()), Ok(()));
        assert!(matches!(on, Ok(Started::Done(bot)) if bot.enabled));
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
        // Its page is read first where nothing says it was agreed to, or where it
        // does something else than was agreed to here, whoever turned that on.
        let on = Some(agreed.clone());
        for (saw, here, record, changed) in [
            (bot.revision, None, None, false),
            (bot.revision, None, Some(edited), false),
            (bot.revision.wrapping_sub(1), None, on.clone(), false),
            (bot.revision, Some("something else"), on, true),
        ] {
            let (asked, on) = ask(saw, here, record, Ok(()));
            assert_eq!(on, Ok(Started::ReadFirst { changed }));
            assert!(
                matches!(
                    asked.as_slice(),
                    [Request::Show { .. }, Request::Audit { .. }]
                ),
                "{asked:?}"
            );
        }
        let (_, refused) = ask(bot.revision, None, Some(agreed), Err("It changed"));
        assert_eq!(refused, Err("It changed".to_owned()));
    }

    /// Play beside a chat starts a bot that is on where the person is, as they
    /// saw it, and once however often its answer is lost.
    #[test]
    fn a_bot_that_is_on_runs_without_its_page() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = true;
        let id = bot.id;
        app.bot_inspector.cache.insert(id, bot.clone());
        drop(app.handle_bot_inspector(Action::RunNow { id }));
        assert!(app.is_changing_bot(id) && !app.automation_ui.showing_for_test());
        let request =
            |app: &mut Cagents| app.automation_ui.manual_request(id, bot.execution_revision);
        let first = request(&mut app);
        drop(app.handle_bot_inspector(Action::RunStarted {
            id,
            result: Arc::new(Err("Couldn't reach the daemon".into())),
        }));
        assert!(app.bot_inspector.errors.contains_key(&id));
        assert_eq!(request(&mut app), first, "it may be under way");
        drop(app.handle_bot_inspector(Action::RunStarted {
            id,
            result: Arc::new(Ok(bot.clone())),
        }));
        assert!(!app.is_changing_bot(id) && app.bot_inspector.errors.is_empty());
        assert_ne!(request(&mut app), first);

        let run = |bot: &Automation, saw: u64| {
            let mut asked = Vec::new();
            let result = run_agreed(
                |request| {
                    let answer = match &request {
                        Request::Show { .. } => Ok(Response::Automation(Box::new(bot.clone()))),
                        Request::RunNow { .. } => Err("It is busy".to_owned()),
                        other => panic!("{other:?}"),
                    };
                    asked.push(request);
                    answer
                },
                id,
                saw,
                None,
                first,
            );
            (asked, result)
        };
        let (asked, refused) = run(&bot, bot.revision);
        assert!(
            matches!(
                asked.as_slice(),
                [
                    Request::Show { .. },
                    Request::RunNow {
                        request,
                        confirmed: true,
                        shown_command: None,
                        external: None,
                        ..
                    },
                ] if *request == first
            ),
            "{asked:?}"
        );
        assert_eq!(refused, Err("It is busy".to_owned()));
        // Its page says what is new about it, or that it was turned off.
        let mut off = bot.clone();
        off.enabled = false;
        for (now, saw) in [(&bot, bot.revision.wrapping_sub(1)), (&off, bot.revision)] {
            let (asked, read) = run(now, saw);
            assert!(matches!(asked.as_slice(), [Request::Show { .. }]));
            assert_eq!(read, Ok(Started::ReadFirst { changed: false }));
        }
        drop(app.handle_bot_inspector(Action::ReviewBeforeRunning {
            id,
            seen: Some(bot.revision),
        }));
        assert!(app.automation_ui.showing_for_test());
    }

    /// What the person last made of a bot in this window is turned on without
    /// asking what the daemon recorded, at the command they read.
    #[test]
    fn a_bot_that_does_what_was_agreed_to_here_is_enabled_at_once() {
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        bot.definition.command = Some(crate::automations::CommandChoice {
            id: Uuid::new_v4(),
            name: "Release check".into(),
            revision: Some(7),
            input: None,
            question: None,
        });
        let mut app = crate::app::tests::context_inspector_test_app(true);
        app.bot_inspector.turning.insert(bot.id, true);
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: bot.id,
            result: Arc::new(Ok(Some(bot.clone()))),
        }));
        // It is there when the window comes back, and keeps none open.
        let left = app.unsent_text();
        assert!(left.is_empty() && left.agreed_bots.contains_key(&bot.id));
        app.automation_ui.restore_agreed(Default::default());
        app.restore_unsent_text(left);

        // An edit elsewhere isn't agreed to by pinning the bot here.
        let mut edited = bot.clone();
        edited.definition.prompt = "Do something else".into();
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: bot.id,
            result: Arc::new(Ok(Some(edited.clone()))),
        }));
        for (now, turns_on) in [(&bot, true), (&edited, false)] {
            let mut commands = Vec::new();
            let on = enable_agreed(
                |request| match request {
                    Request::Show { .. } => Ok(Response::Automation(Box::new(now.clone()))),
                    Request::Audit { .. } => Err("The record can't be read".into()),
                    Request::SetEnabled { shown_command, .. } => {
                        commands.push(shown_command);
                        Ok(Response::Automation(Box::new(now.clone())))
                    }
                    other => panic!("{other:?}"),
                },
                bot.id,
                bot.revision,
                app.automation_ui.agreed_to(bot.id),
            );
            assert_eq!(matches!(on, Ok(Started::Done(_))), turns_on);
            assert_eq!(commands, if turns_on { vec![Some(7)] } else { vec![] });
        }
    }

    /// Once its page has said that it changed, its switch elsewhere turns it on
    /// as it is there, but not as it was changed since.
    #[test]
    fn a_switch_turns_on_what_the_page_had_the_person_read() {
        use crate::automation_ui::test_support;
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut changed = test_support::automation();
        changed.enabled = false;
        let does = |prompt: &str| {
            let mut other = changed.clone();
            other.definition.prompt = prompt.into();
            other
        };
        app.automation_ui.agree_to(&does("What it did before"));
        let again = does("What it does since");
        let press = |app: &Cagents, now: &Automation| {
            enable_agreed(
                |request| match request {
                    Request::Show { .. } | Request::SetEnabled { .. } => {
                        Ok(Response::Automation(Box::new(now.clone())))
                    }
                    Request::Audit { .. } => Err("The record can't be read".into()),
                    other => panic!("{other:?}"),
                },
                now.id,
                now.revision,
                app.automation_ui.read_or_agreed(now.id),
            )
        };
        let first = Ok(Started::ReadFirst { changed: false });
        assert_eq!(press(&app, &changed), first);
        drop(app.handle_bot_inspector(Action::ReviewBeforeEnabling {
            id: changed.id,
            changed: true,
        }));
        assert_eq!(press(&app, &changed), first, "its page isn't there yet");
        let shown = test_support::shown(&app.automation_ui, changed.id);
        app.automation_ui.update(shown);
        assert!(matches!(press(&app, &changed), Ok(Started::Done(_))));
        assert_eq!(press(&app, &again), first);
    }

    /// Play goes by what the page had the person read as well, rather than
    /// opening it at every press.
    #[test]
    fn play_runs_a_bot_once_its_page_was_read() {
        use crate::automation_ui::test_support;
        for enabled in [false, true] {
            let mut app = crate::app::tests::context_inspector_test_app(true);
            let mut bot = test_support::automation();
            bot.enabled = enabled;
            if enabled {
                // The daemon's record doesn't say how a command read.
                bot.definition.command = Some(crate::automations::CommandChoice {
                    id: Uuid::new_v4(),
                    name: "Release check".into(),
                    revision: Some(7),
                    input: None,
                    question: None,
                });
            }
            let id = bot.id;
            app.bot_inspector.cache.insert(id, bot.clone());
            drop(app.handle_bot_inspector(Action::RunNow { id }));
            assert!(app.automation_ui.showing_for_test() && !app.is_changing_bot(id));
            app.automation_ui
                .update(test_support::shown_as(&app.automation_ui, bot));
            app.automation_ui.say_read_first(id, BotAction::Run, false);
            drop(app.handle_bot_inspector(Action::RunNow { id }));
            assert!(!app.automation_ui.showing_for_test());
            assert_eq!(app.is_changing_bot(id), enabled, "it runs in place");
            assert_eq!(app.automation_ui.can_open_run(), enabled, "or on its page");
        }
    }

    /// It says what starts the bot, where, and what went wrong; while it is
    /// off, also what turning it on lets it do. The rest is on its page.
    #[test]
    fn the_inspector_says_what_starts_a_bot_or_what_turning_it_on_allows() {
        use crate::automations::{FiringState, PromptScope::Everywhere};
        let app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let texts = |bot: &Automation, row: Option<&Summary>| {
            let body = app.bot_inspector_body(card, bot.id, Some(bot), row);
            crate::app::chat_ui::tests::texts(body, iced::Size::new(400.0, 1200.0))
        };
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = true;
        bot.next = None;
        bot.definition.when = When::PermissionPrompt { scope: Everywhere };
        let starts = "When an agent asks for permission";
        assert_eq!(texts(&bot, None), [starts, "Every project"]);
        bot.definition.bot.extra_triggers = vec![When::StewardQueue {
            scope: Everywhere,
            at_once: 1,
        }];
        assert_eq!(texts(&bot, None), [starts, "+1", "Every project"]);
        bot.definition.bot.extra_triggers.clear();

        let mut row = bot.summary(Some(FiringState::Failed));
        row.failed_because = Some("Couldn't reach GitHub\nmore".into());
        let failed = [starts, "Every project", "Last run: Couldn't reach GitHub"];
        assert_eq!(texts(&bot, Some(&row)), failed);

        bot.enabled = false;
        row.enabled = false;
        let allows = "Allows or denies what agents ask permission for, in every project.";
        assert_eq!(texts(&bot, Some(&row)), [allows]);

        // One that something else starts still says what does.
        bot.definition.when = When::ShellCommand {
            command: "true".into(),
            interval_seconds: 60,
            timeout_seconds: 30,
        };
        let off = texts(&bot, Some(&row));
        assert_eq!(off.len(), 3, "{off:?}");
        assert_eq!(off[2], "Runs a command on your computer without asking.");
        bot.enabled = true;
        assert_eq!(texts(&bot, None), off[..2]);
    }

    /// What comes and goes around the switch leaves the keyboard on it, and it
    /// is turned from there.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_switch_is_turned_from_the_keyboard_and_keeps_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.workspace.resize_viewport(1600.0));
        let card = app.workspace.focused().unwrap();
        let mut bot = crate::automation_ui::test_support::automation();
        bot.enabled = false;
        bot.definition.when = When::PermissionPrompt {
            scope: crate::automations::PromptScope::Everywhere,
        };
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
        let mut window = crate::app::tests::Keyboard::new(&mut app);
        let switch = switch_id(card);
        window.focus(&switch);
        let (messages, _) = window.deliver(cosmic::iced::keyboard::key::Named::Enter);
        for message in messages {
            // Without the daemon's answer, which comes below.
            drop(window.app.update(message));
        }
        assert_eq!(window.app.bot_inspector.turning.get(&bot.id), Some(&true));
        assert_eq!(window.focused().as_ref(), Some(&switch));
        for result in [Err("Couldn't reach the daemon".into()), Ok(true)] {
            let result = result.map(|on| {
                bot.enabled = on;
                Some(bot.clone())
            });
            drop(window.app.handle_bot_inspector(Action::MutationFinished {
                id: bot.id,
                result: Arc::new(result),
            }));
            assert_eq!(window.focused().as_ref(), Some(&switch));
        }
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
            result: Arc::new(Ok(Some(paused))),
        }));
        assert_eq!(app.automation_ui.in_flight_for_test(), None);
        assert!(app.automation_ui.draft_dirty());
    }

    /// The page doesn't read a bot again while its form is open, and what it
    /// has of the bot says how that was before.
    #[test]
    fn a_switch_stays_as_it_was_turned_while_the_form_is_open() {
        use crate::automation_ui::{Action as Pane, Field, test_support};
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let mut bot = test_support::automation();
        bot.enabled = true;
        let id = bot.id;
        drop(app.open_automation(id));
        let shown = test_support::shown_as(&app.automation_ui, bot.clone());
        drop(app.update_automation_ui(shown));
        drop(app.update_automation_ui(Pane::Edit));
        assert!(app.automation_ui.has_draft());

        bot.enabled = false;
        bot.revision += 1;
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id,
            result: Arc::new(Ok(Some(bot))),
        }));
        drop(app.update_automation_ui(Pane::Field(Field::Name, "Triage".into())));
        drop(app.ensure_bot_loaded(id));
        assert!(!app.drawn_bot(id).unwrap().enabled);
    }

    /// Only the bot's own inspector says it otherwise.
    #[test]
    fn a_change_that_failed_is_said_unless_its_inspector_does() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let bot = crate::automation_ui::test_support::automation();
        drop(app.open_automation(bot.id));
        drop(app.handle_bot_inspector(Action::MutationFinished {
            id: bot.id,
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

    #[test]
    fn bot_pane_uses_bot_display_name_and_falls_back_to_bot_while_loading() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let bot_id = Uuid::new_v4();
        let agent_id = crate::model::AgentId::from_uuid(card.as_uuid());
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

        let loading = app.bot_pane(card).expect("bot pane is shown while loading");
        assert_eq!(loading.title, "Bot");
        drop(loading);

        let mut bot = crate::automation_ui::test_support::automation();
        bot.id = bot_id;
        bot.definition.name = "Release Scout".into();
        app.bot_inspector.cache.insert(bot_id, bot);
        let loaded = app.bot_pane(card).expect("bot pane is shown when loaded");
        assert_eq!(loaded.title, "Release Scout");
        assert_eq!(loaded.spoken.as_deref(), Some("Bot, Release Scout"));
    }
}
