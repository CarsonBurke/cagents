use super::bot_place::BotPlace;
use super::*;
use crate::automation_ui::{Action, BotAction, Effect, TargetChoice, openable_run_agent};
use cosmic::iced::futures::SinkExt;

mod kept;
pub(super) mod transport;

#[cfg(test)]
mod tests;

/// Why an agent's pane can't be brought forward here.
pub(super) const PLACE_UNKNOWN: &str =
    "cagents can't tell which channel or worktree this agent's pane is in.";
pub(super) const PROJECT_NOT_LOADED: &str = "The agent's project and channel are not loaded in this window. Open the project, then try again.";
pub(super) const WORKTREE_NOT_LOADED: &str =
    "The agent's worktree view is not loaded in this window. Open its project, then try again.";

/// Why the devices a bot answers couldn't be saved by a daemon from before that.
const DEVICES_NEED_UPDATE: &str = "The background service has to be updated first.";

/// Why a bot needs a look, for its row in the sidebar to be marked with and
/// to say.
fn bot_warning(row: &crate::automations::Summary) -> Option<crate::sidebar::BotWarning> {
    let held_up = row
        .paused_because
        .as_ref()
        .or(row.blocked.as_ref())
        .map(String::as_str)
        .or_else(|| cagents_ui_kit::bot::waits_for_person(row));
    let failed = held_up.is_none();
    // One the person paused reads as paused, however its last run went.
    let reason = held_up
        .map(str::to_owned)
        .or_else(|| last_failure(row).filter(|_| row.enabled))?;
    Some(crate::sidebar::BotWarning { reason, failed })
}

/// That the bot's last run failed, with why.
fn last_failure(row: &crate::automations::Summary) -> Option<String> {
    Some(match failure_cause(row)? {
        Some(why) => format!("Last run failed: {why}"),
        None => "Last run failed".into(),
    })
}

/// Why the bot's last run failed, where it did, as far as that is known.
pub(super) fn failure_cause(row: &crate::automations::Summary) -> Option<Option<String>> {
    const LONGEST: usize = 200;
    if row.last_state != Some(crate::automations::FiringState::Failed) {
        return None;
    }
    let why = row
        .failed_because
        .as_deref()
        .and_then(|why| why.lines().map(str::trim).find(|line| !line.is_empty()));
    Some(why.map(|why| {
        let why = crate::hidden_text::shown_line(why);
        let cut = if why.chars().nth(LONGEST).is_some() {
            "…"
        } else {
            ""
        };
        let why: String = why.chars().take(LONGEST).collect();
        format!("{why}{cut}")
    }))
}

#[derive(Clone, Copy)]
struct HistoryOpen {
    firing: uuid::Uuid,
    card: CardId,
    generation: u64,
}

impl HistoryOpen {
    fn focus(self) -> Task<Message> {
        iced::widget::operation::focus(crate::automation_ui::open_run_agent_id(self.firing))
            .map(cosmic::Action::App)
    }
}

type AheadReply = (crate::automations::Response, HostSessionProof);

pub(super) type AutomationReply = (
    crate::automations::Response,
    Vec<(crate::model::AgentId, String)>,
    Option<crate::workspace_model::WorkspaceModel>,
    HostSessionProof,
);

/// Sends `request` on a fresh automation connection. When `opens_run` is set
/// and the reply carries an openable run agent, a run that has no pane gets a
/// writable one if allowed, which makes it the person's. Reads back the
/// workspace model and the agent labels too, so the pane and its accepted
/// title reach this window before adoption.
pub(super) fn open_run_on_client(
    context: transport::Context,
    request: crate::automations::Request,
    opens_run: bool,
    opens_writable_pane: bool,
) -> Result<AutomationReply, String> {
    let activity = super::request_failure::Activity::automation(&request);
    let scoped = context.is_scoped();
    let failed = |error| super::request_failure::message(error, activity, scoped);
    let mut client = context.connect(activity)?;
    let mut response = client.request_with_visibility(request).map_err(failed)?;
    let mut opened_model = None;
    let mut labels = Vec::new();
    if opens_run
        && let crate::automations::Response::Detail(detail) = &mut response
        && let Some(agent) = openable_run_agent(detail)
    {
        if opens_writable_pane {
            use crate::agent_execution::{HostedSession, Surface};
            let session = match agent.spec.surface {
                Surface::Chat => agent.session.clone(),
                Surface::Terminal => agent.console.clone().map(HostedSession::Terminal),
            };
            let opens_chat = agent.spec.surface == Surface::Chat;
            let model = client.read_workspace_model().map_err(failed)?;
            let card = CardId::from_uuid(agent.id.as_uuid());
            if super::automation_pane::pane_view_revision(&model, card).is_some() {
                // Going to a run that is shown only reads it.
                opened_model = Some(model);
            } else if let Some(session) = session.filter(HostedSession::has_complete_proof)
                && client
                    .open_automation_pane(agent.id, session)
                    .map_err(failed)?
            {
                detail.chat_detached |= opens_chat;
                // This read follows the explicit open on the same host. Its
                // canonical placement and proof can reach this window before
                // the watcher.
                opened_model = Some(client.read_workspace_model().map_err(failed)?);
            }
        }
        // An explicit Open must have its accepted title before adoption, even
        // if it overtook the workspace watcher.
        labels = client.read_agent_labels().map_err(failed)?;
    }
    Ok((response, labels, opened_model, client.proof().clone()))
}

/// Asks the daemon something for `activity`, off the UI thread.
fn on_connection<T: Send + 'static>(
    activity: super::request_failure::Activity,
    ask: impl FnOnce(&mut transport::Connection) -> Result<T, crate::control::ControlError>
    + Send
    + 'static,
) -> iced::Task<Result<T, String>> {
    let context = transport::Context::capture();
    let scoped = context.is_scoped();
    iced::Task::future(async move {
        tokio::task::spawn_blocking(move || {
            ask(&mut context.connect(activity)?)
                .map_err(|error| super::request_failure::message(error, activity, scoped))
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()))
    })
}

/// Reads made along with the pane's own, each expected to be what it asks for
/// next; see [`crate::automation_ui::State::read_with`]. The pane is given a
/// reply only when it asks, by joining the read already on its way.
#[derive(Default)]
pub(super) struct ReadsAhead(
    Vec<(
        crate::automations::Request,
        tokio::sync::oneshot::Receiver<AheadReply>,
    )>,
);

impl ReadsAhead {
    fn take(
        &mut self,
        request: &crate::automations::Request,
    ) -> Option<tokio::sync::oneshot::Receiver<AheadReply>> {
        let index = self.0.iter().position(|(read, _)| read == request)?;
        Some(self.0.swap_remove(index).1)
    }

    /// Makes those of `requests` not already on their way, each on a
    /// connection of its own to a daemon already running. One that fails is
    /// dropped, and asked for by the pane itself.
    fn start(
        &mut self,
        context: &transport::Context,
        requests: Vec<crate::automations::Request>,
    ) -> Task<Message> {
        let mut reads = Vec::new();
        for request in requests {
            if self.0.iter().any(|(read, _)| *read == request) {
                continue;
            }
            let (reply, receiver) = tokio::sync::oneshot::channel();
            let context = context.clone();
            self.0.push((request.clone(), receiver));
            reads.push(
                iced::Task::future(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        let activity = super::request_failure::Activity::automation(&request);
                        let mut client = context.connect_existing_for(activity).ok()?;
                        let response = client.request_with_visibility(request).ok()?;
                        Some((response, client.proof().clone()))
                    });
                    if let Ok(Some(read)) = read.await {
                        let _ = reply.send(read);
                    }
                })
                .discard(),
            );
        }
        Task::batch(reads)
    }
}

fn automation_reply(
    sequence: u64,
    result: Result<crate::automations::Response, String>,
    receipt_source: Option<(CardId, HostSessionProof)>,
    history_open: Option<HistoryOpen>,
) -> Task<Message> {
    let result = Arc::new(result);
    if let Some(open) = history_open {
        let opener = crate::automation_ui::open_run_agent_id(open.firing);
        // The control may have disappeared while the request was pending.
        // Always deliver the receipt so the history leaves its busy state.
        crate::ui_controls::focused_control()
            .map(move |focused| Message::AutomationReceived {
                sequence,
                result: Arc::clone(&result),
                receipt_source: receipt_source.clone(),
                open_from: (focused.as_ref() == Some(&opener))
                    .then_some((open.card, open.generation)),
            })
            .map(cosmic::Action::App)
    } else {
        cosmic::task::message(Message::AutomationReceived {
            sequence,
            result,
            receipt_source,
            open_from: None,
        })
    }
}

/// How long a visible Automations pane waits to read again after `failures`
/// reads in a row failed: two seconds, doubling, at most a minute.
fn automation_retry(failures: u32) -> Duration {
    Duration::from_secs(2)
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(Duration::from_secs(60))
}

/// Reads once, when `reason` first holds.
fn automations_tick(reason: &'static str) -> Subscription<Message> {
    Subscription::run_with(reason, |_| {
        iced::stream::channel(1, async |mut output| {
            let _ = output.send(Action::Tick).await;
            std::future::pending::<()>().await;
        })
    })
    .map(Message::AutomationUi)
}

/// Counts how many non-main directories share each display name.
fn count_non_main_directory_names<'a>(
    directories: &[(&'a Path, &'a str)],
    main: &Path,
) -> HashMap<&'a str, usize> {
    let mut counts = HashMap::with_capacity(directories.len().saturating_sub(1));
    for &(directory, name) in directories {
        if directory != main {
            *counts.entry(name).or_insert(0) += 1;
        }
    }
    counts
}

/// Formats a directory choice label, disambiguating duplicate non-main names
/// with their display path.
fn automation_directory_label(
    directory: &Path,
    name: &str,
    main: &Path,
    name_counts: &HashMap<&str, usize>,
) -> String {
    if directory == main {
        "Main checkout".to_owned()
    } else if name_counts.get(name).copied().unwrap_or(0) > 1 {
        format!("{name} ({})", display_path(directory))
    } else {
        name.to_owned()
    }
}

/// The directories of `project` an automation can run in, each with what the
/// sidebar calls it.
fn automation_directories(
    project: &crate::sidebar::SidebarProject,
) -> impl Iterator<Item = (&Path, &str)> {
    let folder = project.kind == crate::model::ProjectKind::Folder;
    folder
        .then_some((project.repository.as_path(), project.name.as_str()))
        .into_iter()
        .chain(
            project
                .worktrees
                .iter()
                .filter(move |row| !folder && row.deletion.is_none())
                .map(|row| (row.path.as_path(), row.label())),
        )
}

impl Cagents {
    /// A visible Automations pane reads its list, automation, runs and
    /// receipts again when the daemon says they changed, once nothing holds
    /// the read back, rather than every few seconds. A pane out of sight
    /// reads what changed when it comes back into view.
    pub(super) fn automation_subscription(&self) -> Subscription<Message> {
        if self.refresh_ui.is_occluded() {
            return Subscription::none();
        }
        if !self.automations_visible() && !self.sidebar_bots_visible() {
            // The list is read once ahead of the pane, so opening it shows
            // the automations rather than a wait for them.
            return if self.notification_ui.has_bound_host() && self.automation_ui.read_ahead_owed()
            {
                automations_tick("automations-ahead")
            } else {
                Subscription::none()
            };
        }
        if self.modal_is_open() || !self.automation_ui.read_owed() {
            return Subscription::none();
        }
        match self.automation_ui.read_failures() {
            // Starts, and so reads, each time a change is owed and can be read.
            0 => automations_tick("automations-changed"),
            failures => cosmic::iced::time::every(automation_retry(failures))
                .map(|_| Message::AutomationUi(Action::Tick)),
        }
    }

    /// Whether the sidebar's Bots section or an open Bot Inspector is visible,
    /// so daemon-reported changes refresh in the background even when zero bots
    /// are pinned (`automation_subscription()` is already gated by `read_owed()`,
    /// so this never polls while idle).
    fn sidebar_bots_visible(&self) -> bool {
        self.notification_ui.has_bound_host()
            || self.sidebar_state.bot_mode()
            || self.focused_bot_id().is_some()
    }

    /// Projects the loaded automation summaries into `sidebar_model.bots` and
    /// prunes deleted bots from the inspector cache.
    pub(super) fn sync_sidebar_bots(&mut self) {
        // In the workspace, whose panes come from anywhere, the pane in front
        // says which bot the person is with.
        let here = if self.slots_shown() {
            self.focused_bot_id()
        } else {
            match self.shown_bot_place() {
                Some(BotPlace::Bot(id)) => Some(id),
                _ => None,
            }
        };
        let live_ids: std::collections::HashSet<uuid::Uuid> = self
            .automation_ui
            .summaries()
            .iter()
            .map(|row| row.id)
            .collect();
        if self.automation_ui.list_loaded() {
            self.bot_inspector
                .cache
                .retain(|id, _| live_ids.contains(id));
            self.bot_inspector
                .errors
                .retain(|id, _| live_ids.contains(id));
        }
        let calendar = crate::ui_controls::Calendar::now();
        let projects = self.bot_projects();
        let mut bots: Vec<_> = self
            .automation_ui
            .summaries()
            .iter()
            .map(|row| {
                let news = self.bot_places.news(row.id);
                let running = self.bot_places.running(row.id).map(str::to_owned);
                let standing = cagents_ui_kit::bot::Standing::of(row, news, running);
                crate::sidebar::SidebarBot {
                    id: row.id,
                    project: projects.get(&row.id).copied(),
                    revision: row.revision,
                    name: crate::hidden_text::shown_line(&row.name).into_owned(),
                    pinned: row.pinned,
                    enabled: row.enabled,
                    warning: bot_warning(row),
                    notice: self.notification_ui.automation_notice(row.id).cloned(),
                    unread: news.unread > 0,
                    trigger_summary: cagents_ui_kit::bot::trigger_words(row),
                    facts: cagents_ui_kit::bot::facts(row, &standing, &calendar),
                    end: standing.end,
                    doing: standing.doing,
                    states: cagents_ui_kit::bot::states(row, &standing),
                    offers: cagents_ui_kit::bot::Offers::of(row),
                    builtin_key: row.builtin.as_ref().map(|r| r.key.clone()),
                    selected: here == Some(row.id),
                }
            })
            .collect();
        bots.sort_by_cached_key(|bot| (bot.name.to_lowercase(), bot.id));
        self.sidebar_model.bot_list = self.bot_list();
        self.sidebar_state.set_project_bots(&bots);
        self.sidebar_model.set_bots(bots);
        self.automation_ui
            .set_listed_in_projects(projects.into_keys().collect());
    }

    /// Lists the bots under their projects again if that changes, as projects
    /// come, go and are found elsewhere.
    pub(super) fn follow_bot_projects(&mut self) {
        if self.sidebar_model.bots.is_empty() {
            return;
        }
        let projects = self.bot_projects();
        if self
            .sidebar_model
            .bots
            .iter()
            .any(|bot| bot.project.as_ref() != projects.get(&bot.id))
        {
            self.sync_sidebar_bots();
        }
    }

    /// The listed project each bot works in, for those that work in one. Bots
    /// run on the primary, so another device's project has none.
    fn bot_projects(&self) -> std::collections::HashMap<uuid::Uuid, ProjectId> {
        let mut listed = None;
        self.automation_ui
            .summaries()
            .iter()
            .filter(|row| !row.project_agnostic && !row.answers_everywhere())
            .filter_map(|row| {
                let listed = listed.get_or_insert_with(|| {
                    self.automation_projects()
                        .map(|project| (project.repository.as_path(), project.id))
                        .collect::<std::collections::HashMap<_, _>>()
                });
                let project = match &row.repository {
                    Some(repository) => listed.get(repository.as_path()).copied(),
                    // A daemon before this one names only the directory, which
                    // may be one of the project's other checkouts.
                    None => self
                        .project_holding(&row.directory)
                        .map(|project| project.id)
                        .filter(|project| !self.project_elsewhere(*project)),
                }?;
                Some((row.id, project))
            })
            .collect()
    }

    /// Does what is chosen of the sidebar's list of bots.
    pub(super) fn act_on_bots(&mut self, action: crate::sidebar::BotsAction) -> Task<Message> {
        use crate::sidebar::{BotsAction as Bots, BotsPage};
        match action {
            // Pausing starts nothing, so the person stays where they are.
            Bots::Do {
                id,
                action: BotAction::Pause,
                ..
            } => self.pause_bot(id),
            // So do they turning on again what they turned on before.
            Bots::Do {
                id,
                revision,
                action: BotAction::Enable,
            } => {
                // The button that was pressed goes with its state.
                let focus = iced::widget::operation::focus(crate::sidebar::bot_row_focus_id(id))
                    .map(cosmic::Action::App);
                Task::batch([focus, self.enable_bot(id, revision)])
            }
            Bots::Do {
                id,
                action: BotAction::Export,
                ..
            } => self.export_bots(Some(vec![id])),
            // The rest is seen or agreed to on the bot's page.
            Bots::Do {
                id,
                revision,
                action,
            } => {
                self.automation_ui.leave_commands();
                let open = self.open_bots_page(BotPlace::Bot(id));
                let act = self.update_automation_ui(Action::Bot {
                    id,
                    revision,
                    action,
                });
                Task::batch([open, act])
            }
            Bots::Import => self.import_bots(),
            Bots::Export(shown) => self.export_bots(shown),
            Bots::Review(id) => self.update_automation_ui(Action::SelectProposal(id)),
            Bots::More => self.update_automation_ui(Action::More),
            Bots::Retry => self.update_automation_ui(Action::ReadList),
            Bots::Open(BotsPage::Commands) => self.show_commands(),
            Bots::Open(BotsPage::History) => self.open_all_history(),
            Bots::ToggleSearch if self.modal_is_open() => Task::none(),
            // Whichever the search is now under the keyboard.
            Bots::ToggleSearch => {
                iced::widget::operation::focus(if self.sidebar_state.bot_search_open() {
                    crate::sidebar::bot_search_focus_id()
                } else {
                    crate::sidebar::bots_search_toggle_focus_id()
                })
                .map(cosmic::Action::App)
            }
        }
    }

    /// What the sidebar's list of bots says beside its rows.
    fn bot_list(&self) -> crate::sidebar::BotList {
        use crate::sidebar::BotRequest;
        let cause = |error: &str| crate::design::failure_cause(error).to_owned();
        crate::sidebar::BotList {
            loaded: self.automation_ui.list_known(),
            failure: self.automation_ui.list_failure().map(cause),
            more: self.automation_ui.lists_more(),
            more_failure: self.automation_ui.more_failure().map(cause),
            reads_rest: self.automation_ui.reads_every_page(),
            requests: self
                .automation_ui
                .proposals()
                .iter()
                .map(|request| BotRequest {
                    id: request.id,
                    name: crate::hidden_text::shown_line(&request.name).into_owned(),
                    place: crate::ui_controls::display_path(
                        crate::workspace_model::primary_checkout(&request.repository),
                    )
                    .into_owned(),
                })
                .collect(),
            command_requests: self.commands.pane.pending_proposals(),
            takes_builtins: self.automation_ui.has_targets(),
            page: self.focused_bots_page(),
        }
    }

    /// Reads the bots not loaded yet while the sidebar is searched, which
    /// would otherwise find only those that are.
    pub(super) fn load_searched_bots(&mut self) -> Task<Message> {
        if self
            .automation_ui
            .want_every_bot(self.sidebar_state.searches_bots())
        {
            self.update_automation_ui(Action::More)
        } else {
            Task::none()
        }
    }

    /// Which of the pages every bot shares is focused.
    pub(super) fn focused_bots_page(&self) -> Option<crate::sidebar::BotsPage> {
        use crate::sidebar::BotsPage;
        let focused = self.card_state(self.workspace.focused()?)?;
        if focused.kind != CardKind::Automations || self.automation_ui.shows_import() {
            None
        } else if self.automation_ui.shows_commands() {
            Some(BotsPage::Commands)
        } else {
            self.automation_ui
                .shows_all_history()
                .then_some(BotsPage::History)
        }
    }

    /// Goes to the newest chat or terminal of bot `id` that this window knows
    /// of: open here, or live and brought back if it was closed.
    pub(super) fn open_known_bot_chat(&mut self, id: uuid::Uuid) -> Option<Task<Message>> {
        // One in view wins, though its agent may have left the workspace model.
        let shown = self
            .workspace
            .order()
            .find(|&card| self.card_bot_id(card) == Some(id));
        if let Some(card) = shown {
            return Some(self.dispatch(Message::FocusCard(card)));
        }
        let open = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .map(|card| card.id)
            .find(|&card| {
                !self.returned_close_is_hidden(card) && self.card_bot_id(card) == Some(id)
            });
        if let Some(open) = open.and_then(|card| self.reveal_bot_card(card)) {
            return Some(open);
        }
        // Directly, since `reopen_closed_chat` is told not to bring back an
        // automation's.
        let preferred = self
            .automation_ui
            .summaries()
            .iter()
            .find(|row| row.id == id)
            .and_then(|row| row.reuse_agent);
        let agents = &self.workspace_model.agents;
        let live = preferred
            .and_then(|preferred| {
                agents
                    .iter()
                    .find(|agent| !agent.closed && agent.id == preferred)
            })
            .or_else(|| {
                agents.iter().rev().find(|agent| {
                    !agent.closed
                        && matches!(
                            agent.origin,
                            crate::agent_execution::Origin::Automation { id: owner } if owner == id
                        )
                })
            })
            .cloned()?;
        self.open_live_bot_agent(&live)
    }

    /// Goes to `card_id`, a pane of bot `id` that is open here, in view or not.
    pub(super) fn reveal_bot_card(&mut self, card_id: CardId) -> Option<Task<Message>> {
        if self.workspace.order().any(|shown| shown == card_id) {
            return Some(self.dispatch(Message::FocusCard(card_id)));
        }
        if !self
            .card_state(card_id)
            .is_some_and(|card| card.existence.is_open())
            || self.returned_close_is_hidden(card_id)
        {
            return None;
        }

        if let Some(channel_id) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card_id))
            .filter(|channel| self.sidebar_model.project(channel.project_id).is_some())
            .map(|channel| channel.id)
        {
            let selected = self.navigate_to_channel(channel_id);
            let focus = self.dispatch(Message::FocusCard(card_id));
            return Some(Task::batch([selected, focus]));
        }

        if let Some(place) = self
            .durable
            .card_scopes
            .get(&card_id)
            .and_then(|scope| BotPlace::at(scope))
        {
            let shown = self.show_bot_place(place);
            let focus = self.dispatch(Message::FocusCard(card_id));
            return Some(Task::batch([shown, focus]));
        }

        if let Some(scope) = self.durable.card_scopes.get(&card_id).cloned()
            && !self.project_ui.deleting_directory(&scope)
            && self.worktree_view_scope(&scope).is_some()
        {
            let selected = self.navigate_to_worktree(scope, false);
            let focus = self.dispatch(Message::FocusCard(card_id));
            return Some(Task::batch([selected, focus]));
        }

        None
    }

    /// Reopens or mounts a live persistent bot's agent pane directly when
    /// explicitly chosen from the sidebar. Clears any local close tombstone
    /// instead of rejecting automation panes, and returns `None` silently when
    /// a project-scoped bot's project/worktree is closed so `open_bot` can
    /// fall back to `open_automation(id)` without a stale red error toast.
    fn open_live_bot_agent(
        &mut self,
        agent: &crate::agent_execution::Agent,
    ) -> Option<Task<Message>> {
        use crate::agent_execution::{HostedSession, Placement, Surface};

        if self.workspace.pending_close().is_some() {
            return None;
        }
        if self.agent_bot_strip(agent).is_some() {
            return self.open_bot_strip_pane(agent);
        }

        let card = CardId::from_uuid(agent.id.as_uuid());
        let placement = self.workspace_model.agent_view_scope(agent).cloned()?;
        match &placement {
            Placement::Channel(channel_id) => {
                let channel = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == *channel_id)?;
                self.sidebar_model.project(channel.project_id)?;
            }
            Placement::Worktree { path, .. } => {
                if self.project_ui.deleting_directory(path)
                    || self.worktree_view_scope(path).as_ref() != Some(&placement)
                {
                    return None;
                }
            }
        }

        let shown = self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
            && !self.returned_close_is_hidden(card);
        if !shown {
            let has_complete_session = match agent.spec.surface {
                Surface::Chat => agent
                    .session
                    .as_ref()
                    .is_some_and(HostedSession::has_complete_proof),
                Surface::Terminal => agent
                    .console
                    .as_ref()
                    .map(|console| HostedSession::Terminal(console.clone()))
                    .is_some_and(|session| session.has_complete_proof()),
            };
            if !has_complete_session || self.refuse_workspace_write() {
                return None;
            }
            if self.closed_pane(card).is_some() || self.shared_views.closed.contains(&card) {
                self.shared_views.closed.remove(&card);
                self.recently_closed.retain(|(closed, _)| closed.id != card);
                let returning_as_chat = matches!(agent.session, Some(HostedSession::Chat(_)))
                    && agent.console.is_none();
                if returning_as_chat {
                    self.let_closed_card_return(card);
                } else {
                    let durable = Arc::make_mut(&mut self.durable);
                    for channel in &mut durable.channels {
                        channel.cards.retain(|member| *member != card);
                        if channel.focused == Some(card) {
                            channel.focused = channel.cards.first().copied();
                        }
                    }
                    if let Some(pos) = durable
                        .cards
                        .iter()
                        .position(|existing| existing.id == card)
                    {
                        durable.cards.remove(pos);
                    }
                    durable.card_scopes.remove(&card);
                }
            }
        }

        let selected = match &placement {
            Placement::Channel(channel_id) => self.navigate_to_channel(*channel_id),
            Placement::Worktree { path, .. } => self.navigate_to_worktree(path.clone(), false),
        };
        let adopted = self.adopt_execution_agent(agent).unwrap_or_else(Task::none);
        let focus = self.dispatch(Message::FocusCard(card));
        Some(Task::batch([adopted, selected, focus]))
    }

    /// Opens the Bots pane with a new draft preconfigured as a persistent,
    /// pinned bot that works in `project`, or in none. Preserves an existing
    /// unsaved draft if one is already open.
    pub(super) fn open_new_bot(&mut self, project: Option<ProjectId>) -> Task<Message> {
        self.automation_ui.leave_commands();
        if self.import_is_in_the_way() {
            return self.open_bots_page(BotPlace::Shared);
        }
        let open = self.open_page_to_make();
        self.refresh_automation_labels();
        self.refresh_automation_choices();
        if self.automation_ui.draft_close_blocker().is_none() {
            let repository = project
                .and_then(|project| self.sidebar_model.project(project))
                .map(|project| project.repository.as_path());
            self.automation_ui.start_new_bot_draft(repository);
        }
        let focus = if !self.modal_is_open() {
            iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        Task::batch([open, focus])
    }

    /// Opens a built-in bot template from the sidebar's Bot Mode.
    pub(super) fn add_builtin_bot(&mut self, key: &'static str) -> Task<Message> {
        self.automation_ui.leave_commands();
        let open = self.open_page_to_make();
        self.refresh_automation_labels();
        self.refresh_automation_choices();
        let add = self.update_automation_ui(Action::AddBuiltin(key));
        Task::batch([open, add])
    }

    /// Goes to the built-in PR merger, or to adding it where the person removed
    /// it. Until the list is read far enough to know, it shows that, beside the
    /// runs of every bot.
    pub(super) fn open_pr_merger(&mut self) -> Task<Message> {
        use crate::automations::builtin::PR_MERGER;
        let merger =
            self.automation_ui.summaries().iter().find(|row| {
                (row.builtin.as_ref()).is_some_and(|reference| reference.key == PR_MERGER)
            });
        let list = self.bot_list();
        match merger.map(|row| row.id) {
            Some(id) => self.open_automation(id),
            None if list.complete() && list.takes_builtins => self.add_builtin_bot(PR_MERGER),
            None => {
                self.sidebar_state.set_bot_mode(true);
                self.open_all_history()
            }
        }
    }

    /// Opens the page of every bot's runs.
    fn open_all_history(&mut self) -> Task<Message> {
        self.automation_ui.leave_commands();
        let open = self.open_bots_page(BotPlace::Shared);
        Task::batch([open, self.update_automation_ui(Action::AllHistory)])
    }

    /// Automations, their runs or their receipts changed: `told` by the
    /// daemon, which is answering again, or possibly while the window could
    /// not watch it, when reads that failed keep waiting before they retry.
    pub(super) fn automations_changed(&mut self, told: bool) {
        if told {
            self.automation_ui.told_changed();
        } else {
            self.automation_ui.changed();
        }
    }

    /// Whether the automations themselves are in view: an Automations card
    /// showing its Commands tab shows the commands instead.
    pub(super) fn automations_visible(&self) -> bool {
        !self.automation_ui.shows_commands() && self.automations_pane_visible()
    }

    /// Whether the Automations pane is in view, whichever of its tabs it shows.
    fn automations_pane_visible(&self) -> bool {
        self.utility_pane_visible(&CardKind::Automations)
    }

    /// The projects a new automation can run in. Automations run on the
    /// primary; another device's checkouts aren't there.
    pub(super) fn automation_projects(
        &self,
    ) -> impl Iterator<Item = &crate::sidebar::SidebarProject> {
        self.sidebar_model
            .projects
            .iter()
            .filter(|project| !self.project_elsewhere(project.id))
    }

    /// Keeps the pane's account names and what it offers current. The
    /// directories a draft chooses from grow with every worktree, so only
    /// opening one works them out; see [`Self::refresh_automation_choices`].
    pub(super) fn refresh_automation_labels(&mut self) {
        let has_targets = self
            .automation_projects()
            .any(|project| automation_directories(project).next().is_some());
        self.automation_ui
            .set_labels(self.automation_account_choices(), has_targets);
        self.automation_ui
            .set_archived_accounts(self.automation_archived_account_choices());
        self.automation_ui
            .set_turned_off(self.account_ui.turned_off().collect());
        let main_checkouts = self
            .automation_projects()
            .filter(|project| project.is_relocated())
            .map(|project| {
                (
                    project.repository.clone(),
                    project.primary_worktree().to_path_buf(),
                )
            })
            .collect();
        self.automation_ui.set_main_checkouts(main_checkouts);
        self.automation_ui
            .set_syntax_theme(self.settings.syntax_theme());
    }

    /// Names the accounts in an open pane, and what each has left, as they are
    /// now, at the end of an update that may have changed them: nothing else
    /// reads the pane again when one is found or says who it is signed in as.
    pub(super) fn sync_automation_accounts(&mut self) {
        let shown = Some((
            self.account_ui.revision(),
            self.settings.account_usage_display,
        ));
        if self.automation_accounts != shown
            // The bot inspector names a bot's account too.
            && (self.utility_card(&CardKind::Automations).is_some()
                || self.focused_bot_id().is_some())
        {
            self.automation_accounts = shown;
            self.refresh_automation_labels();
        }
    }

    /// Offers an open bot or command form the models known now, at the end of
    /// an update that may have opened it or learned of others, and asks for
    /// those it hasn't asked for, as a chat's model picker does.
    pub(super) fn sync_form_models(&mut self) -> Task<Message> {
        let mut unread = self.commands.pane.models_to_read();
        unread.extend(self.automation_ui.models_to_read());
        let version = self.account_ui.catalog_version();
        if self.form_models != version && self.utility_card(&CardKind::Automations).is_some() {
            self.form_models = version;
            let models = self.automation_models();
            self.automation_ui.set_models(models.clone());
            self.commands.pane.set_models(models);
        }
        if unread.is_empty() {
            return Task::none();
        }
        let reads: Vec<_> = unread
            .into_iter()
            .map(|(provider, account)| {
                let account = account
                    .and_then(|id| self.known_account(&id))
                    .unwrap_or_else(|| self.default_account(provider));
                self.read_account_models(account)
            })
            .collect();
        Task::batch(reads)
    }

    /// Reads what the agent of the open bot, or of the form of one, may do
    /// where that depends on the files of the computer it runs on, at the end of
    /// an update that may have opened it or changed it.
    pub(super) fn sync_bot_permissions(&mut self) -> Task<Message> {
        if !self.automations_visible() && self.focused_bot_id().is_none() {
            return Task::none();
        }
        let Some(of) = self.automation_ui.start_to_read() else {
            return Task::none();
        };
        let account = of
            .account
            .as_ref()
            .and_then(|id| self.known_account(id))
            .unwrap_or_else(|| self.default_account_for_directory(of.provider, &of.directory));
        super::chat_ui::read_start_mode(of.provider, &account, &of.directory, of.chosen.clone())
            .map(move |mode| {
                cosmic::Action::App(Message::AutomationUi(Action::StartsIn(of.clone(), mode)))
            })
    }

    /// Everything a draft about to open copies its choices from.
    pub(super) fn refresh_automation_choices(&mut self) {
        let mut targets = Vec::new();
        for project in self.automation_projects() {
            // A project's worktrees all start work on its own accounts.
            let defaults: std::collections::BTreeMap<_, _> = crate::agent::Provider::ALL
                .into_iter()
                .map(|provider| {
                    let account =
                        self.lasting_account_for_repository(provider, &project.repository);
                    (provider, account.id())
                })
                .collect();
            let own: std::collections::BTreeSet<_> = crate::agent::Provider::ALL
                .into_iter()
                .filter(|provider| {
                    self.project_account(*provider, &project.repository)
                        .is_some()
                })
                .collect();
            let may_leave = self.automation_accounts_left(&project.repository);
            let main = project.primary_worktree();
            let mut directories: Vec<_> = automation_directories(project).collect();
            // An automation usually runs in the project itself.
            directories.sort_by_key(|(directory, _)| *directory != main);
            // The main checkout goes by what it is, so its name is free.
            let name_counts = count_non_main_directory_names(&directories, main);
            targets.extend(directories.iter().map(|(directory, name)| TargetChoice {
                project: project.name.clone(),
                label: automation_directory_label(directory, name, main, &name_counts),
                main: *directory == main && !project.lacks_main_checkout(),
                target: crate::agent_execution::Target {
                    repository: project.repository.clone(),
                    directory: directory.to_path_buf(),
                    placement: None,
                },
                defaults: defaults.clone(),
                own: own.clone(),
                may_leave: Arc::clone(&may_leave),
            }));
        }
        self.automation_ui.set_choices(
            targets,
            self.automation_account_choices(),
            self.automation_models(),
        );
        let defaults = self.new_chat_defaults();
        self.automation_ui.set_new_chat_permissions(
            crate::agent::Provider::ALL
                .into_iter()
                .filter_map(|provider| {
                    let mode = defaults.chosen_permission_mode(provider)?;
                    Some((provider, mode.to_owned()))
                })
                .collect(),
        );
    }

    /// Opens the Automations pane on automation `id`, from elsewhere in the
    /// window. Its detail is read ahead of the list, which would hold the
    /// selection back until it arrived; the list is read after it.
    /// Unsaved changes to another being written there wait on the pane's own
    /// dialog; a form of this one is just gone back to.
    pub(super) fn open_automation(&mut self, id: uuid::Uuid) -> Task<Message> {
        if self.automation_ui.draft_bot() == Some(id) && self.automation_ui.import_makes_way() {
            self.automation_ui.leave_commands();
            return self.open_bots_page(BotPlace::Bot(id));
        }
        self.read_automation(id)
    }

    /// Opens the page of automation `id` and reads it anew, for something to
    /// be done with it as it is.
    pub(super) fn read_automation(&mut self, id: uuid::Uuid) -> Task<Message> {
        self.automation_ui.leave_commands();
        let open = self.open_bots_page(BotPlace::Bot(id));
        Task::batch([open, self.select_bot(id)])
    }

    /// Opens the pane where it was left, beside the list of bots.
    pub(super) fn open_automations(&mut self) -> Task<Message> {
        self.sidebar_state.set_bot_mode(true);
        self.automation_ui.leave_commands();
        let open = self.open_bots_page(
            self.automation_ui
                .page_bot()
                .map_or(BotPlace::Shared, BotPlace::Bot),
        );
        // A retained editor owns its choices and does not need a list read.
        // Starting a foreground refresh here would drop the first keystrokes
        // after reopening the pane or returning from a window-close warning.
        let read = if self.automation_ui.has_draft() {
            // What it can choose may have loaded or changed since it opened.
            self.refresh_automation_labels();
            self.refresh_automation_choices();
            Task::none()
        } else if self.automation_ui.has_read() {
            // What was last read shows at once, and is read again behind it.
            self.automation_ui.reopened();
            Task::none()
        } else {
            self.update_automation_ui(Action::Refresh)
        };
        Task::batch([open, read])
    }

    /// Opens `link`, clicked in a run's result: a web page, or a file by its
    /// URL or its full path.
    fn open_result_link(&mut self, link: &str) -> Task<Message> {
        if let Ok(url) = url::Url::parse(link)
            && matches!(url.scheme(), "https" | "http" | "file")
        {
            return self.open_clicked_link(url);
        }
        let (path, _) = crate::document_link::file_position(link);
        if path.starts_with("~/") || std::path::Path::new(path).is_absolute() {
            return self.open_clicked_document_link_from(None, None, link);
        }
        let refusal = if url::Url::parse(path).is_ok() {
            "Only web links and files can be opened from here.".to_owned()
        } else {
            // A run can work in a worktree of its own, so its path read
            // against the automation's folder could open another copy.
            format!("Can't open {path:?} from here. Open the run's chat and follow the link there.")
        };
        self.status = Some(TransientNotice::error(Raised::Asked, refusal));
        Task::none()
    }

    pub(super) fn update_automation_ui(&mut self, action: Action) -> Task<Message> {
        if matches!(action, Action::ShowCommands) {
            return self.show_commands();
        }
        if let Action::OpenChat(id) = action {
            // The page stays where no chat can be opened.
            let close = self.apply_automation_ui(Action::Menu(false), None, None);
            return Task::batch([close, self.find_bot_chat(id, super::bot_chat::Sought::Page)]);
        }
        if let Action::Pin { id, pinned } = action {
            // It closes the menu it was chosen in, and the page stays.
            let opener = crate::automation_ui::remove_opener_id();
            return Task::batch([
                self.update_automation_ui(Action::DismissMenu(opener)),
                self.handle_bot_inspector(bot_inspector::Action::TogglePin { id, pinned }),
            ]);
        }
        if let Action::Export(id) = action {
            let close = self.apply_automation_ui(Action::Menu(false), None, None);
            return Task::batch([close, self.export_bots(Some(vec![id]))]);
        }
        // These are done as they are from the sidebar.
        if let Action::DiscardFound { id, found } = action {
            return self.handle_bot_inspector(bot_inspector::Action::DiscardFound { id, found });
        }
        if let Action::CopyTriggerCommand(id) = action {
            chat_ui::invalidate_copy_intent();
            self.status = Some(TransientNotice::success(
                Raised::Asked,
                "Copied bot trigger command.",
            ));
            return iced::clipboard::write(format!("cagents bot trigger {id} --stdin"))
                .map(cosmic::Action::App);
        }
        // Leaving the page is asked about where leaving a form is.
        let action = match action {
            Action::Import(message)
                if message != crate::automation_ui::import_review::Message::Close =>
            {
                return self.review_import(message);
            }
            action => action,
        };
        if let Action::OpenPromptSession(session) = action {
            return self.open_session_link(session.to_string());
        }
        if let Action::OpenLink(link) = &action {
            return self.open_result_link(link);
        }
        // Turning on an automation that answers permission prompts changes
        // what the sessions' prompts say, so that is read along with them.
        let answering = if matches!(action, Action::Refresh | Action::Tick) {
            self.update_prompt_answering(crate::prompt_answering_ui::Action::Refresh)
        } else {
            Task::none()
        };
        let sends = matches!(action, Action::Save | Action::SaveAndEnable);
        let goes = !action.background();
        if matches!(action, Action::AllHistory) {
            self.stay_among_bots();
        }
        let gives_up = self
            .automation_ui
            .gives_up(&action)
            .then(|| self.automation_ui.draft_bot());
        let task = self.apply_automation_ui(action, None, None);
        let left = gives_up.and_then(|form| {
            self.leave_what_was_made().or_else(|| {
                // A form opened from beside a chat had no page beneath it.
                let bot = form.filter(|_| !self.automation_ui.has_draft())?;
                (self.automation_ui.page_bot().is_none()
                    && self.shown_bot_place() == Some(BotPlace::Bot(bot)))
                .then(|| self.select_bot(bot))
            })
        });
        let task = if let Some(left) = left {
            Task::batch([task, left])
        } else if goes {
            Task::batch([task, self.follow_bots_page()])
        } else {
            task
        };
        if sends {
            self.save_unsent_text();
        }
        // Decisions name the sessions open here that they answered.
        if self.automation_ui.shows_decisions() {
            let titles = self
                .durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .filter_map(|card| {
                    Some((
                        super::notification_ui::card_session(card)?,
                        self.card_display_title(card).to_owned(),
                    ))
                })
                .collect();
            self.automation_ui.set_session_titles(titles);
        }
        Task::batch([task, answering, self.save_unsent_text_soon()])
    }

    /// Reads the saved command that the automation form open here shows the
    /// text of, unless it has it.
    pub(super) fn read_automation_command(&mut self) -> Task<Message> {
        use crate::commands::{Request, Response};
        let Some(id) = self.automation_ui.command_to_read() else {
            return Task::none();
        };
        super::command_ui::send(Request::Show { id }).map(move |result| {
            let result = match result {
                Ok(Response::Command(command)) => Ok(*command),
                Ok(Response::Refused(error)) => Err(error.to_string()),
                Ok(_) => Err("The background service answered with something else".into()),
                Err(failure) => Err(failure.to_string()),
            };
            cosmic::Action::App(Message::AutomationUi(Action::CommandRead {
                id,
                result: Arc::new(result),
            }))
        })
    }

    /// Reads the linked devices that the automation form open here offers,
    /// unless it has them.
    fn read_automation_devices(&mut self) -> Task<Message> {
        use crate::automations::prompts::devices::Request;
        let Some(read) = self.automation_ui.devices_to_read() else {
            return Task::none();
        };
        let activity = super::request_failure::Activity::ReadBotDevices;
        on_connection(activity, move |client| match read.automation {
            Some(automation) => client
                .prompt_devices(Request::Read { automation })
                .map(Option::unwrap_or_default),
            None => client.linked_devices(),
        })
        .map(move |result| {
            cosmic::Action::App(Message::AutomationUi(Action::DevicesRead {
                form: read.form,
                result: Arc::new(result),
            }))
        })
    }

    /// Reads which devices' prompts `automation` answers, for what is said before
    /// it is turned on, unless that is known.
    pub(super) fn read_answered_devices(
        &mut self,
        automation: &crate::automations::Automation,
    ) -> Task<Message> {
        use crate::automations::prompts::devices::Request;
        if !self.automation_ui.answers_to_read(automation) {
            return Task::none();
        }
        let id = automation.id;
        let activity = super::request_failure::Activity::ReadBotDevices;
        on_connection(activity, move |client| {
            client
                .prompt_devices(Request::Read { automation: id })
                .map(Option::unwrap_or_default)
        })
        .map(move |result| {
            if let Err(error) = &result {
                tracing::warn!(bot_id = %id, %error, "couldn't read the devices a bot answers");
            }
            cosmic::Action::App(Message::AutomationUi(Action::AnswersRead {
                automation: id,
                result: Arc::new(result),
            }))
        })
    }

    /// Applies a daemon's reply. One that shows a run on an account added
    /// elsewhere has the accounts read again, so that it can be named.
    pub(super) fn automation_received(
        &mut self,
        action: Action,
        receipt_source: Option<(CardId, HostSessionProof)>,
        open_from: Option<(CardId, u64)>,
    ) -> Task<Message> {
        let removes = matches!(&action, Action::Received { result, .. }
            if matches!(result.as_ref(), Ok(crate::automations::Response::Removed)));
        let open = self
            .automation_ui
            .selected_automation()
            .filter(|_| removes)
            .map(|open| open.id)
            .filter(|&id| self.shown_bot_place() == Some(BotPlace::Bot(id)));
        let task = self.apply_automation_ui(action, receipt_source, open_from);
        let follow = match open {
            Some(_) if self.automation_ui.selected_automation().is_none() => self.leave_gone_bot(),
            _ => self.follow_answered_page(),
        };
        let task = Task::batch([task, follow]);
        self.save_unsent_text();
        if self.automation_ui.take_unlisted_account() {
            Task::batch([task, self.reload_registry()])
        } else {
            task
        }
    }

    /// Withdraws what was said of an open draft once it was saved or
    /// discarded.
    pub(super) fn resolve_draft_notice(&mut self) {
        if !self.automation_ui.has_draft() {
            self.resolve_notice(NoticeKey::AutomationDraft);
        }
    }

    pub(super) fn apply_automation_ui(
        &mut self,
        action: Action,
        receipt_source: Option<(CardId, HostSessionProof)>,
        open_from: Option<(CardId, u64)>,
    ) -> Task<Message> {
        let starts_work = matches!(
            action,
            Action::RunNow(_)
                | Action::CancelRun { .. }
                | Action::Bot {
                    action: BotAction::Run,
                    ..
                }
        );
        if starts_work && self.refuse_workspace_write() {
            return Task::none();
        }
        // Restored utility cards bypass open_automations, and the account
        // catalog can finish loading after the card opens. Keep labels and
        // availability current before displaying or confirming a definition.
        // Existing drafts own their choice snapshots, so polling cannot move
        // a user's account or target selection.
        let starts_draft = self.automation_ui.starts_draft(&action);
        if starts_draft
            || matches!(
                action,
                Action::Tick
                    | Action::Refresh
                    | Action::Select(_)
                    | Action::Bot { .. }
                    | Action::Enable(_)
                    | Action::RunNow(_)
            )
        {
            self.refresh_automation_labels();
        }
        if starts_draft {
            self.refresh_automation_choices();
        }
        let was_draft_dialog = self.automation_ui.draft_dialog_open();
        let was_asking = self.automation_ui.question();
        let cancels_question = matches!(action, Action::CancelConfirmation);
        let opens_run = matches!(action, Action::OpenSession);
        let receipt_card = if matches!(action, Action::Run(_) | Action::InspectRun(_)) {
            self.utility_card(&CardKind::Automations)
        } else {
            None
        };
        // What the pane reads after a reply belongs with that reply; anything
        // else it reads must not be answered from before it was asked for.
        let follows = matches!(action, Action::Received { .. });
        let wrote_placeholder = matches!(action, Action::Placeholder(_));
        let received_automation = matches!(action, Action::Received { .. });
        let received_selected_id = match &action {
            Action::Received { result, .. } => match result.as_ref() {
                Ok(crate::automations::Response::Automation(automation)) => Some(automation.id),
                _ => None,
            },
            _ => None,
        };
        let was_question = self.automation_ui.draft_question();
        let effect = self.automation_ui.update(action);
        let reads_form = Task::batch([
            self.read_automation_command(),
            self.read_automation_devices(),
        ]);
        if let Some(selected) = self.automation_ui.selected_automation() {
            self.bot_inspector
                .cache
                .insert(selected.id, selected.clone());
        }
        self.resolve_draft_notice();
        let bot_channels = self.sync_bot_channels();
        self.sync_sidebar_bots();
        let refresh_inspector = if received_automation {
            self.refresh_bot_inspectors_after_receive(received_selected_id)
        } else {
            Task::none()
        };
        if let Some(automation) = self.automation_ui.take_opened() {
            self.acknowledge_automation_pauses(automation);
            self.resolve_notice(NoticeKey::BotRunMissed(automation));
            // They may have been chosen elsewhere since.
            self.automation_ui.forget_answers(automation);
        }
        let selected = self.automation_ui.selected_automation().cloned();
        let reads_answers =
            selected.map_or_else(Task::none, |selected| self.read_answered_devices(&selected));
        let listed = self.automation_ui.take_listed_runs();
        if !listed.is_empty() {
            self.acknowledge_listed_failures(&listed);
        }
        // A press elsewhere opened the page, whose button agrees to it.
        let next_focus = self
            .automation_ui
            .take_focus()
            .filter(|_| !self.modal_is_open())
            .map_or_else(Task::none, |control| {
                let retry = control == crate::automation_ui::retry_run_button_id();
                // A run read again may fail once the person has gone on to
                // another pane or control, which keeps the keyboard.
                if retry && !self.bots_page_is_focused() {
                    return Task::none();
                }
                // The key that opened the page isn't an answer to it.
                crate::interaction::rest_answer_key(crate::interaction::SECOND_PRESS);
                if retry {
                    crate::interaction::focus_if_free(control)
                } else {
                    iced::widget::operation::focus(control).map(cosmic::Action::App)
                }
            });
        let restores_draft_dialog_focus = was_draft_dialog
            && !self.automation_ui.draft_dialog_open()
            && !self.modal_covers(ModalLayer::AutomationDraft)
            && !matches!(
                effect,
                Some(Effect::ReviewProposal { .. } | Effect::OpenRun(_))
            );
        let task = match effect {
            None if self.automation_ui.question().is_some()
                && self.automation_ui.question() != was_asking =>
            {
                let (_, question) = self.automation_ui.question().expect("asked above");
                question.focus(
                    crate::automation_ui::confirmation_cancel_id(),
                    crate::automation_ui::confirmation_confirm_id(),
                )
            }
            // A question dismissed leaves the keyboard on the control that
            // asked it, not nowhere.
            None if cancels_question && self.automation_ui.question().is_none() => match was_asking
            {
                Some(_) => iced::widget::operation::focus(crate::automation_ui::remove_opener_id())
                    .map(cosmic::Action::App),
                None => Task::none(),
            },
            // One answered may lead to another, which begins at its own
            // harmless answer.
            None if self.automation_ui.draft_question() != was_question
                && self.automation_ui.draft_dialog_open()
                && !self.modal_covers(ModalLayer::AutomationDraft) =>
            {
                iced::widget::operation::focus(crate::automation_ui::draft_dialog_focus_id())
                    .map(cosmic::Action::App)
            }
            // Opening an automation draft begins with its instructions, and
            // what was pressed into them is typed on from there.
            None if !self.modal_is_open()
                && (wrote_placeholder
                    || (!was_draft_dialog && starts_draft && self.automation_ui.has_draft())) =>
            {
                iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
                    .map(cosmic::Action::App)
            }
            None => Task::none(),
            Some(Effect::PickImport) => self.pick_import(),
            Some(Effect::EnterMenu(content)) => crate::ui_controls::enter_popover(content),
            Some(Effect::ReturnFocus(opener)) => crate::ui_controls::return_focus(opener),
            Some(Effect::Widget(task)) => task.map(|never| match never {}),
            Some(Effect::ChooseDevices { sequence, request }) => {
                let activity = super::request_failure::Activity::ChangeAutomations;
                on_connection(activity, move |client| client.prompt_devices(request)).map(
                    move |result| {
                        let result = result.and_then(|chosen| {
                            chosen
                                .map(drop)
                                .ok_or_else(|| DEVICES_NEED_UPDATE.to_owned())
                        });
                        cosmic::Action::App(Message::AutomationUi(Action::DevicesChosen {
                            sequence,
                            result: Arc::new(result),
                        }))
                    },
                )
            }
            Some(Effect::ReadRun(run)) => {
                if let Some((card, host)) = receipt_source {
                    self.defer_run_attention(card, run, host);
                }
                Task::none()
            }
            Some(Effect::Request { sequence, request }) => {
                if let crate::automations::Request::RunNow { id, .. } = &request
                    && !self
                        .automation_ui
                        .selected_automation()
                        .is_some_and(|bot| bot.id == *id && bot.definition.answers_when_run())
                {
                    self.expect_bot_chat(*id);
                }
                let history_open = match &request {
                    crate::automations::Request::ShowFiring { id } if opens_run => self
                        .utility_card(&CardKind::Automations)
                        .map(|card| HistoryOpen {
                            firing: *id,
                            card,
                            generation: self.workspace_view_generation,
                        }),
                    _ => None,
                };
                let focus = history_open.map_or_else(Task::none, HistoryOpen::focus);
                let context = transport::Context::capture();
                let opens_writable_pane = opens_run && !self.workspace_write_held();
                if !follows {
                    self.automation_reads_ahead = ReadsAhead::default();
                }
                let on_its_way = self.automation_reads_ahead.take(&request);
                let ahead = self
                    .automation_reads_ahead
                    .start(&context, self.automation_ui.read_with());
                let request = iced::Task::future(async move {
                    if let Some(read) = on_its_way
                        && let Ok((response, host)) = read.await
                    {
                        return Ok((response, Vec::new(), None, host));
                    }
                    tokio::task::spawn_blocking(move || {
                        open_run_on_client(context, request, opens_run, opens_writable_pane)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()))
                })
                .then(move |result| {
                    let (result, labels, opened_model, host) = match result {
                        Ok((response, labels, opened_model, host)) => {
                            (Ok(response), labels, opened_model, Some(host))
                        }
                        Err(error) => (Err(error), Vec::new(), None, None),
                    };
                    let received =
                        automation_reply(sequence, result, receipt_card.zip(host), history_open);
                    let model = opened_model.map_or_else(Task::none, |model| {
                        cosmic::task::message(Message::WorkspaceModelObserved(Box::new(
                            super::workspace_model_sync::ModelUpdate::Read(model),
                        )))
                    });
                    let labels = if labels.is_empty() {
                        Task::none()
                    } else {
                        cosmic::task::message(Message::WorkspaceModelObserved(Box::new(
                            super::workspace_model_sync::ModelUpdate::AgentLabels(labels),
                        )))
                    };
                    labels.chain(model).chain(received)
                });
                Task::batch([focus.chain(request), ahead])
            }
            Some(Effect::OpenRun(detail)) => {
                if !open_from.is_some_and(|(card, generation)| {
                    generation == self.workspace_view_generation
                        && self.utility_card(&CardKind::Automations) == Some(card)
                        && self
                            .workspace
                            .visibility(card)
                            .is_some_and(VisibilityClass::is_mounted)
                }) || self.workspace_inputs_blocked()
                    || self.navigation_completion_blocked()
                {
                    return Task::none();
                }
                let Some(agent) = openable_run_agent(&detail) else {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "This run has no agent to open. Its result remains in history.",
                    ));
                    return Task::none();
                };
                self.open_agent_pane(agent, " Its result remains available in run history.")
                    .unwrap_or_else(Task::none)
            }
            Some(Effect::ReviewProposal { id, revision }) => {
                self.update_automation_approval(super::automation_approval::Action::Open {
                    id,
                    revision,
                })
            }
        };
        if restores_draft_dialog_focus {
            let focus = if !self.modal_is_open() && self.automation_ui.shows_import() {
                iced::widget::operation::focus(crate::automation_ui::import_review::focus_id())
                    .map(cosmic::Action::App)
            } else if self.modal_is_open() || !self.automation_ui.has_draft() {
                self.focus_after_dialog()
            } else {
                // Automations may have been opened along with the question,
                // whose dialog kept every scroll from the panes.
                Task::batch([
                    iced::widget::operation::focus(crate::automation_ui::draft_editor_focus_id())
                        .map(cosmic::Action::App),
                    self.synchronize_workspace_scroll(),
                ])
            };
            Task::batch([
                focus,
                task,
                refresh_inspector,
                reads_form,
                reads_answers,
                bot_channels,
            ])
        } else {
            Task::batch([
                task,
                next_focus,
                refresh_inspector,
                reads_form,
                reads_answers,
                bot_channels,
            ])
        }
    }

    /// Brings forward managed `agent`'s own pane, `CardId::from_uuid` of its
    /// ID, in the channel or worktree view it was placed in, adopting it into
    /// that view when this window has not shown it yet. A chat closed here
    /// reopens. `None` when this window cannot show it, with a notice saying
    /// why that ends in `remains`.
    pub(super) fn open_agent_pane(
        &mut self,
        agent: &crate::agent_execution::Agent,
        remains: &str,
    ) -> Option<Task<Message>> {
        if self.agent_bot_strip(agent).is_some()
            && let Some(opened) = self.open_bot_strip_pane(agent)
        {
            return Some(opened);
        }
        let card = CardId::from_uuid(agent.id.as_uuid());
        // One a save only left out is shown again like one never shown.
        let returning_as_chat = matches!(
            agent.session,
            Some(crate::agent_execution::HostedSession::Chat(_))
        ) && agent.console.is_none();
        if let Some(closed) = self
            .closed_pane(card)
            .filter(|closed| {
                !(if returning_as_chat {
                    cagents_window_store::card_may_return_as_chat(closed)
                } else {
                    cagents_window_store::chat_may_return(closed)
                })
            })
            .cloned()
        {
            return self.reopen_closed_chat(&closed, remains);
        }
        let shown = self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open());
        let Some(placement) = self.workspace_model.agent_view_scope(agent).cloned() else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                format!("{PLACE_UNKNOWN}{remains}"),
            ));
            return None;
        };
        if !shown && self.refuse_workspace_write() {
            return None;
        }
        let selected = match &placement {
            crate::agent_execution::Placement::Channel(id) => {
                let Some(channel) = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == *id)
                else {
                    self.status = Some(TransientNotice::error(Raised::Asked, PROJECT_NOT_LOADED));
                    return None;
                };
                self.sidebar_model.project(channel.project_id)?;
                self.navigate_to_channel(*id)
            }
            crate::agent_execution::Placement::Worktree { path, .. } => {
                if self.project_ui.deleting_directory(path) {
                    self.status = Some(TransientNotice::error(Raised::Asked, WORKTREE_NOT_LOADED));
                    return None;
                }
                if self.worktree_view_scope(path).as_ref() != Some(&placement) {
                    self.status = Some(TransientNotice::error(Raised::Asked, WORKTREE_NOT_LOADED));
                    return None;
                }
                self.navigate_to_worktree(path.clone(), false)
            }
        };
        let adopted = self.adopt_execution_agent(agent).unwrap_or_else(Task::none);
        let focus = self.dispatch(Message::FocusCard(card));
        Some(Task::batch([adopted, selected, focus]))
    }
}
