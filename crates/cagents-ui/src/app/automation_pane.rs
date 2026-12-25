//! Commit a user's claim to an automatic pane before applying its chat actions.
//!
//! A background run is shown only because it waits for the person, so reading
//! and answering it leave the conversation with its automation. Its pane then
//! stays for as long as it is in view, whatever the shared view says, and goes
//! once the person has left it.

use super::automation_ui::transport;
use super::request_failure::Activity;
use super::*;
use crate::agent_execution::{HostedSession, Origin};
use crate::model::ChannelId;

#[derive(Clone, Default)]
pub(super) struct State {
    pending: HashMap<CardId, Pending>,
    opened: HashSet<CardId>,
    /// The background runs' panes in view, which their automations keep.
    reading: HashSet<CardId>,
    /// Automation chats the daemon said are not kept by a background run, so
    /// scrolling them back into view does not ask again.
    not_kept: HashSet<CardId>,
    /// In-flight ownership checks for automation panes that came into view.
    looking: HashMap<CardId, uuid::Uuid>,
    pub(super) offscreen_keyboard: Option<CardId>,
}

#[derive(Clone)]
struct Pending {
    request: uuid::Uuid,
    view_revision: Option<u64>,
    interactions: Vec<Interaction>,
}

#[derive(Clone)]
pub(super) enum Interaction {
    Chat(Box<chat_ui::Action>),
    Move {
        source: crate::workspace_model::views::Scope,
        destination: MoveDestination,
    },
    Reorder {
        before: Option<CardId>,
        generation: u64,
    },
    Notification(u64),
    Read,
}

#[derive(Clone, Copy)]
pub(super) enum MoveDestination {
    Channel(ChannelId),
    Project(ProjectId),
}

#[derive(Debug, Clone)]
pub struct Opened {
    pub(super) card: CardId,
    pub(super) registry: uuid::Uuid,
    pub(super) request: uuid::Uuid,
    /// The automation keeps the conversation, which was only read.
    pub(super) kept: bool,
    pub(super) result: Arc<
        Result<Option<crate::workspace_model::WorkspaceModel>, super::request_failure::Failure>,
    >,
}

impl State {
    /// Whether `card` is on its way here, asked of the daemon.
    pub(super) fn opening(&self, card: CardId) -> bool {
        self.pending.contains_key(&card)
    }

    pub(super) fn protects(&self, card: CardId) -> bool {
        self.pending.contains_key(&card) || self.opened.contains(&card)
    }

    /// Drops any cached or in-flight visibility check for `card`, so a later
    /// run or reopened pane asks the daemon again when shown.
    pub(super) fn forget_seen(&mut self, card: CardId) {
        self.not_kept.remove(&card);
        self.looking.remove(&card);
    }

    /// Drops all cached and in-flight visibility checks while keeping
    /// confirmed ownership and active reading holds.
    pub(super) fn forget_all_seen(&mut self) {
        self.not_kept.clear();
        self.looking.clear();
    }

    pub(super) fn observe_agent(&mut self, agent: &crate::agent_execution::Agent) {
        if !(self.opened.is_empty()
            && self.reading.is_empty()
            && self.not_kept.is_empty()
            && self.looking.is_empty())
            && (agent.closed || !matches!(agent.origin, Origin::Automation { .. }))
        {
            let card = CardId::from_uuid(agent.id.as_uuid());
            self.opened.remove(&card);
            self.reading.remove(&card);
            self.not_kept.remove(&card);
            self.looking.remove(&card);
        }
    }

    pub(super) fn observe_agents(&mut self, agents: &[crate::agent_execution::Agent]) {
        if !(self.opened.is_empty()
            && self.reading.is_empty()
            && self.not_kept.is_empty()
            && self.looking.is_empty())
        {
            for agent in agents {
                self.observe_agent(agent);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn seen_reply(
        &self,
        card: CardId,
        registry: uuid::Uuid,
        kept: Option<bool>,
    ) -> Option<Message> {
        Some(Message::AutomationPaneSeen {
            card,
            registry,
            request: *self.looking.get(&card)?,
            kept,
        })
    }

    #[cfg(test)]
    pub(super) fn reply(&self, card: CardId, registry: uuid::Uuid) -> Option<Opened> {
        Some(Opened {
            card,
            registry,
            request: self.pending.get(&card)?.request,
            kept: false,
            result: Arc::new(Ok(None)),
        })
    }
}

impl Interaction {
    /// Whether this makes a background run's conversation the person's, as a
    /// message of their own does and reading or answering it doesn't.
    fn claims(&self) -> bool {
        match self {
            Self::Chat(action) => !action.reads_or_answers(),
            Self::Move { .. } | Self::Reorder { .. } => true,
            Self::Notification(_) | Self::Read => false,
        }
    }
}

impl Pending {
    fn hold(&mut self, interaction: Interaction) {
        match interaction {
            Interaction::Read => return,
            Interaction::Move { .. } => self
                .interactions
                .retain(|held| !matches!(held, Interaction::Move { .. })),
            Interaction::Reorder { .. } => self
                .interactions
                .retain(|held| !matches!(held, Interaction::Reorder { .. })),
            Interaction::Notification(_) => self
                .interactions
                .retain(|held| !matches!(held, Interaction::Notification(_))),
            Interaction::Chat(_) => {}
        }
        self.interactions.push(interaction);
    }
}

fn pane_view_revision(model: &crate::workspace_model::WorkspaceModel, card: CardId) -> Option<u64> {
    model.views.iter().find_map(|view| {
        view.panes
            .iter()
            .any(|pane| pane.id == card)
            .then_some(view.revision)
    })
}

impl Cagents {
    #[cfg(test)]
    pub(super) fn complete_automation_pane_open_for_test(&mut self, card: CardId) {
        if let Some(opened) = self
            .shared_views
            .automation_interaction
            .reply(card, self.workspace_model.identity)
        {
            drop(self.automation_pane_opened(opened));
        }
    }

    /// A stopped pane can show a reader with its own proof. Claim the agent's
    /// original source so the daemon checks ownership of the saved run.
    fn automation_pane_source(&self, card: CardId) -> Option<HostedSession> {
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let agent = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.id.as_uuid() == card.as_uuid())
            .or_else(|| self.withdrawn_automation_agent(card))
            .filter(|agent| !agent.closed && matches!(agent.origin, Origin::Automation { .. }))?;
        agent
            .session
            .iter()
            .cloned()
            .chain(agent.console.iter().cloned().map(HostedSession::Terminal))
            .find(|owner| {
                owner.has_complete_proof()
                    && match (&state.kind, owner) {
                        (CardKind::Chat(current), HostedSession::Chat(source)) => {
                            crate::agent_execution::same_chat_process(current, source)
                                || self.automation_history_matches(card, source, current)
                        }
                        (CardKind::Terminal(current), HostedSession::Terminal(source)) => {
                            crate::agent_execution::same_terminal_process(current, source)
                                || terminal_ended(current)
                                    && current.id == source.id
                                    && current.launch == source.launch
                        }
                        _ => false,
                    }
            })
    }

    pub(super) fn automation_history_matches(
        &self,
        card: CardId,
        source: &crate::chat::Session,
        current: &crate::chat::Session,
    ) -> bool {
        if current.id != source.id
            || current.native_continuity != crate::chat::NativeContinuity::ReconnectOnly
        {
            return false;
        }
        current.is_saved_history_projection_of(source)
            || self.workspace_model.views.iter().any(|view| {
                view.panes.iter().any(|pane| {
                    pane.id == card
                        && matches!(&pane.kind, CardKind::Chat(saved)
                        if crate::agent_execution::same_chat_process(saved, source)
                            && current.is_saved_history_projection_of(saved))
                })
            })
    }

    pub(super) fn automation_pane_needs_open(&self, card: CardId) -> bool {
        let state = &self.shared_views.automation_interaction;
        !self.workspace_write_held()
            && !state.opened.contains(&card)
            && !state.reading.contains(&card)
            && self.automation_pane_source(card).is_some()
    }

    pub(super) fn automation_pane_in_view(&self, card: CardId) -> bool {
        self.workspace.focused() == Some(card)
            || self.workspace.visibility(card) == Some(VisibilityClass::Visible)
    }

    /// Whether `card` stays here though the shared view no longer lists it:
    /// it is the person's, or on its way to them, or they can be reading it.
    pub(super) fn holds_automation_pane(&self, card: CardId) -> bool {
        let state = &self.shared_views.automation_interaction;
        state.protects(card) || state.reading.contains(&card) && self.automation_pane_in_view(card)
    }

    fn automation_pane_to_look_at(&self, card: CardId) -> Option<uuid::Uuid> {
        let state = &self.shared_views.automation_interaction;
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
            || state.protects(card)
            || state.reading.contains(&card)
            || state.not_kept.contains(&card)
            || state.looking.contains_key(&card)
            || !matches!(
                self.automation_pane_source(card),
                Some(HostedSession::Chat(_))
            )
        {
            return None;
        }
        self.automation_for_card(card)
    }

    /// Asks whether the automation keeps the run in `card`, which came into
    /// view, so that it stays there for as long as it is, focused or not.
    /// Unlike [`Self::claim_automation_pane`], this never makes it the
    /// person's.
    pub(super) fn look_at_automation_pane(&mut self, card: CardId) -> Task<Message> {
        let Some(automation) = self.automation_pane_to_look_at(card) else {
            return Task::none();
        };
        let registry = self.workspace_model.identity;
        let request = uuid::Uuid::new_v4();
        self.shared_views
            .automation_interaction
            .looking
            .insert(card, request);
        let context = transport::Context::capture();
        iced::Task::future(async move {
            let kept = tokio::task::spawn_blocking(move || {
                let mut client = context
                    .connect_existing_for(Activity::ViewAutomations)
                    .ok()?;
                if client.workspace_registry_identity().ok()? != registry {
                    return None;
                }
                let agent = crate::model::AgentId::from_uuid(card.as_uuid());
                client.background_run_keeps(automation, agent).ok()
            })
            .await
            .ok()
            .flatten();
            Message::AutomationPaneSeen {
                card,
                registry,
                request,
                kept,
            }
        })
        .map(cosmic::Action::App)
    }

    /// Checks automation panes already in view that were not asked when they
    /// entered it, such as panes restored with the window before the registry
    /// connected.
    pub(super) fn look_at_visible_automation_panes(&mut self) -> Task<Message> {
        if self.workspace_model.identity == crate::workspace_model::NO_REGISTRY
            || (self.workspace_model.agents.is_empty()
                && self.shared_views.withdrawn_automation_agents.is_empty())
        {
            return Task::none();
        }
        let candidates: Vec<CardId> = self
            .workspace
            .focused()
            .into_iter()
            .chain(
                self.workspace
                    .mounted_visibility()
                    .filter_map(|(card, visibility)| {
                        (visibility == VisibilityClass::Visible).then_some(card)
                    }),
            )
            .filter(|card| self.automation_pane_to_look_at(*card).is_some())
            .collect();
        if candidates.is_empty() {
            return Task::none();
        }
        let mut tasks = Vec::with_capacity(candidates.len());
        for card in candidates {
            let task = self.look_at_automation_pane(card);
            if task.units() > 0 {
                tasks.push(task);
            }
        }
        if tasks.is_empty() {
            Task::none()
        } else {
            Task::batch(tasks)
        }
    }

    /// Drops any cached non-background answer for `card` after an execution
    /// edge for its agent, and re-checks immediately if `card` is in view.
    pub(super) fn recheck_automation_pane(&mut self, card: CardId) -> Task<Message> {
        self.shared_views.automation_interaction.forget_seen(card);
        if self.automation_pane_in_view(card) {
            self.look_at_automation_pane(card)
        } else {
            Task::none()
        }
    }

    /// Records whether the automation keeps a pane that came into view: holds
    /// a background run while it stays in view, and remembers an ordinary
    /// automation chat so scrolling it back into view does not ask the daemon
    /// again.
    pub(super) fn automation_pane_seen(
        &mut self,
        card: CardId,
        registry: uuid::Uuid,
        request: uuid::Uuid,
        kept: Option<bool>,
    ) {
        let state = &mut self.shared_views.automation_interaction;
        if self.workspace_model.identity != registry || state.looking.get(&card) != Some(&request) {
            return;
        }
        state.looking.remove(&card);
        let Some(kept) = kept else {
            return;
        };
        if self.automation_pane_source(card).is_none()
            || self.shared_views.automation_interaction.protects(card)
        {
            return;
        }
        if kept {
            if self.automation_pane_in_view(card) {
                self.shared_views
                    .automation_interaction
                    .reading
                    .insert(card);
            }
        } else {
            self.shared_views
                .automation_interaction
                .not_kept
                .insert(card);
        }
    }

    /// Stops holding the panes the person has left. One whose run ended while
    /// it was in view goes now.
    pub(super) fn leave_automation_panes(&mut self) -> Task<Message> {
        if self.shared_views.automation_interaction.reading.is_empty() {
            return Task::none();
        }
        let mut reading = std::mem::take(&mut self.shared_views.automation_interaction.reading);
        let mut withdrawn = false;
        reading.retain(|card| {
            let read = self.automation_pane_in_view(*card);
            withdrawn |= !read && pane_view_revision(&self.workspace_model, *card).is_none();
            read
        });
        self.shared_views.automation_interaction.reading = reading;
        if withdrawn {
            cosmic::task::message(Message::AutomationPaneLeft)
        } else {
            Task::none()
        }
    }

    /// Claim the pane in the same update that handles the user's selection.
    /// The daemon acknowledges ownership separately from the window's focus.
    pub(super) fn claim_automation_pane(&mut self, card: CardId) -> Task<Message> {
        self.open_automation_pane_for_input(card, || Interaction::Read)
            .unwrap_or_else(Task::none)
    }

    pub(super) fn open_automation_pane_for_input(
        &mut self,
        card: CardId,
        interaction: impl FnOnce() -> Interaction,
    ) -> Option<Task<Message>> {
        let state = &mut self.shared_views.automation_interaction;
        // An observed descriptor can already be user-owned while its reply
        // is in flight. Keep chat actions ordered behind earlier input.
        if let Some(pending) = state.pending.get_mut(&card) {
            pending.hold(interaction());
            return Some(Task::none());
        }
        if state.opened.contains(&card) {
            return None;
        }
        let source = self.automation_pane_source(card)?;
        self.open_automation_pane_before(card, source, interaction())
    }

    pub(super) fn open_automation_pane_before(
        &mut self,
        card: CardId,
        source: HostedSession,
        interaction: Interaction,
    ) -> Option<Task<Message>> {
        let registry = self.workspace_model.identity;
        if registry == crate::workspace_model::NO_REGISTRY
            || self
                .shared_views
                .automation_interaction
                .opened
                .contains(&card)
        {
            return None;
        }
        // A run with no pane here is shown for good by opening it, as from a
        // notification.
        let shown = self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open());
        let reads = shown && !interaction.claims();
        if reads
            && self
                .shared_views
                .automation_interaction
                .reading
                .contains(&card)
        {
            return None;
        }
        // Only a conversation tells reading from writing: what is typed in a
        // terminal goes straight to its program.
        let read_of = if reads && matches!(source, HostedSession::Chat(_)) {
            self.automation_for_card(card)
        } else {
            None
        };
        let pending = &mut self.shared_views.automation_interaction.pending;
        if let Some(pending) = pending.get_mut(&card) {
            pending.hold(interaction);
            return Some(Task::none());
        }
        if self.workspace_write_held() {
            // The old view can still be read and its local draft edited
            // while the shared registry hands its writer to a newer window.
            return None;
        }
        let request = uuid::Uuid::new_v4();
        self.shared_views
            .automation_interaction
            .looking
            .remove(&card);
        self.shared_views.automation_interaction.pending.insert(
            card,
            Pending {
                request,
                view_revision: pane_view_revision(&self.workspace_model, card),
                interactions: vec![interaction],
            },
        );
        let context = transport::Context::capture();
        Some(
            iced::Task::future(async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    let activity = Activity::ViewAutomations;
                    let scoped = context.is_scoped();
                    // Its refusal comes already told, and parts as it was.
                    let mut client = context.connect_existing_for(activity)?;
                    let failure =
                        |error| super::request_failure::Failure::control(error, activity, scoped);
                    if client
                        .workspace_registry_identity()
                        .map_err(|error| super::request_failure::Failure::of(activity, error))?
                        != registry
                    {
                        return Err("Your projects changed meanwhile. Open the agent again.".into());
                    }
                    let agent = crate::model::AgentId::from_uuid(card.as_uuid());
                    // Without an answer, opening it for good loses nothing the
                    // person sees.
                    if let Some(automation) = read_of
                        && client
                            .background_run_keeps(automation, agent)
                            .unwrap_or(false)
                    {
                        return Ok((true, None));
                    }
                    let opened = client
                        .open_automation_pane(agent, source)
                        .map_err(failure)?;
                    // The pane can have been hidden before Open won the
                    // transaction. Install its republication ahead of input.
                    let model = if opened {
                        client.read_workspace_model().ok()
                    } else {
                        None
                    };
                    Ok((false, model))
                })
                .await
                .unwrap_or_else(|error| {
                    Err(super::request_failure::Failure::of(
                        Activity::ViewAutomations,
                        error,
                    ))
                });
                let (kept, result) = match outcome {
                    Ok((kept, model)) => (kept, Ok(model)),
                    Err(error) => (false, Err(error)),
                };
                Opened {
                    card,
                    registry,
                    request,
                    kept,
                    result: Arc::new(result),
                }
            })
            .map(Message::AutomationPaneOpened)
            .map(cosmic::Action::App),
        )
    }

    pub(super) fn automation_pane_opened(&mut self, opened: Opened) -> Task<Message> {
        let state = &mut self.shared_views.automation_interaction;
        if self.workspace_model.identity != opened.registry
            || state
                .pending
                .get(&opened.card)
                .map(|pending| pending.request)
                != Some(opened.request)
        {
            return Task::none();
        }
        let pending = state
            .pending
            .remove(&opened.card)
            .expect("matching request");
        let result = Arc::unwrap_or_clone(opened.result);
        let model = match result {
            Ok(model) => model,
            Err(error) => {
                let mut tasks = Vec::new();
                for interaction in pending.interactions {
                    match interaction {
                        Interaction::Notification(generation) => {
                            self.finish_notification_pane_open(generation, false);
                        }
                        Interaction::Chat(action) => {
                            tasks.extend(self.keep_automation_composer_edit(*action, true));
                        }
                        _ => {}
                    }
                }
                let notice = TransientNotice::warning(Raised::Asked, error.message);
                self.status = Some(match error.details {
                    Some(details) => notice.with_details(details),
                    None => notice,
                });
                tasks.push(self.reconcile_shared_views());
                return Task::batch(tasks);
            }
        };
        state.looking.remove(&opened.card);
        if opened.kept {
            state.not_kept.remove(&opened.card);
            state.reading.insert(opened.card);
        } else {
            state.reading.remove(&opened.card);
            state.not_kept.remove(&opened.card);
            state.opened.insert(opened.card);
        }
        let mut tasks = Vec::new();
        // A swap and explicit republication can both finish between view
        // reads. The saved descriptor does not show that its original
        // subscription was retired. A changed view (or lost follow-up read)
        // cannot certify that attachment even though the Open is committed.
        // One the automation keeps wasn't opened, so nothing republished it.
        let may_have_republished = !opened.kept
            && model.as_ref().is_none_or(|model| {
                pane_view_revision(model, opened.card) != pending.view_revision
            });
        if let Some(model) = model {
            tasks.push(self.apply_workspace_model_update(
                super::workspace_model_sync::ModelUpdate::Read(model),
            ));
        }
        if let Some(agent) = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.id.as_uuid() == opened.card.as_uuid())
        {
            self.shared_views
                .automation_interaction
                .observe_agent(agent);
        }
        let refresh = if may_have_republished {
            self.automation_chat_refresh_source(opened.card)
        } else {
            None
        };
        // Of a kept pane, the first that claims it asks again and holds back
        // those after it.
        let mut retry_action = false;
        for interaction in pending.interactions {
            match interaction {
                Interaction::Chat(action)
                    if self
                        .card_state(opened.card)
                        .is_some_and(|card| card.existence.is_open()) =>
                {
                    if refresh.is_some() {
                        let edit = self.keep_automation_composer_edit(*action, false);
                        retry_action |= edit.is_none();
                        tasks.extend(edit);
                    } else {
                        tasks.push(self.dispatch(Message::ChatUi(*action)));
                    }
                }
                Interaction::Notification(generation) => {
                    if self.finish_notification_pane_open(generation, true) {
                        tasks.push(self.retry_notification_activation());
                    }
                }
                Interaction::Move {
                    source,
                    destination,
                } => tasks.push(self.complete_automation_pane_move(
                    opened.card,
                    &source,
                    destination,
                )),
                Interaction::Reorder { before, generation }
                    if generation == self.workspace_view_generation =>
                {
                    tasks.push(self.reorder_pane(opened.card, before));
                }
                _ => {}
            }
        }
        // Reattaching installs a starting generation synchronously, so apply
        // the buffered edits above while the original composer still owns them.
        if let Some(source) = refresh {
            tasks.push(self.start_chat(
                opened.card,
                source,
                crate::chat::Intent::RestoreExisting,
                None,
                false,
            ));
        }
        if retry_action {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "The automation chat is reconnecting. Your draft is kept. Retry the action once it’s open.",
            ));
        }
        // The person can have left it before the answer came.
        tasks.push(self.leave_automation_panes());
        Task::batch(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_run_reader_claims_the_saved_agent_source() {
        let (mut app, model, pane, _) =
            super::super::workspace_model_sync::tests::mounted_automation_chat();
        let CardKind::Chat(saved) = pane.kind else {
            unreachable!("the fixture represents an automation chat");
        };
        let mut reader = saved;
        reader.proof = Some(HostSessionProof {
            host_session_id: "restarted-daemon".into(),
            boot_id: "new-boot".into(),
            host_incarnation: "new-incarnation".into(),
        });
        reader.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        app.card_state_mut(pane.id).unwrap().kind = CardKind::Chat(reader.clone());

        assert_eq!(app.automation_pane_source(pane.id), model.agents[0].session);
        reader.launch.session_id = Some("different-provider-thread".into());
        app.card_state_mut(pane.id).unwrap().kind = CardKind::Chat(reader);
        assert!(app.automation_pane_source(pane.id).is_none());
    }
}
