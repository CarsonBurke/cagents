//! Commit a user's claim to an automatic pane before applying its chat actions.

use super::automation_ui::transport;
use super::request_failure::Activity;
use super::*;
use crate::agent_execution::{HostedSession, Origin};
use crate::model::ChannelId;

#[derive(Clone, Default)]
pub(super) struct State {
    pending: HashMap<CardId, Pending>,
    opened: HashSet<CardId>,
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
    pub(super) result: Arc<
        Result<Option<crate::workspace_model::WorkspaceModel>, super::request_failure::Failure>,
    >,
}

impl State {
    pub(super) fn protects(&self, card: CardId) -> bool {
        self.pending.contains_key(&card) || self.opened.contains(&card)
    }

    pub(super) fn observe_agent(&mut self, agent: &crate::agent_execution::Agent) {
        if !self.opened.is_empty()
            && (agent.closed || !matches!(agent.origin, Origin::Automation { .. }))
        {
            self.opened.remove(&CardId::from_uuid(agent.id.as_uuid()));
        }
    }

    pub(super) fn observe_agents(&mut self, agents: &[crate::agent_execution::Agent]) {
        if !self.opened.is_empty() {
            for agent in agents {
                self.observe_agent(agent);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn reply(&self, card: CardId, registry: uuid::Uuid) -> Option<Opened> {
        Some(Opened {
            card,
            registry,
            request: self.pending.get(&card)?.request,
            result: Arc::new(Ok(None)),
        })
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
        !self.workspace_write_held()
            && !self
                .shared_views
                .automation_interaction
                .opened
                .contains(&card)
            && self.automation_pane_source(card).is_some()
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
                let result = tokio::task::spawn_blocking(move || {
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
                        return Err(
                            "The automation's workspace changed. Open the agent again.".into()
                        );
                    }
                    let agent = crate::model::AgentId::from_uuid(card.as_uuid());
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
                    Ok(model)
                })
                .await
                .unwrap_or_else(|error| {
                    Err(super::request_failure::Failure::of(
                        Activity::ViewAutomations,
                        error,
                    ))
                });
                Opened {
                    card,
                    registry,
                    request,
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
        state.opened.insert(opened.card);
        let mut tasks = Vec::new();
        // A swap and explicit republication can both finish between view
        // reads. The saved descriptor does not show that its original
        // subscription was retired. A changed view (or lost follow-up read)
        // cannot certify that attachment even though the Open is committed.
        let may_have_republished = model
            .as_ref()
            .is_none_or(|model| pane_view_revision(model, opened.card) != pending.view_revision);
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
                "The automation conversation is reconnecting. Your draft is kept. Retry the action once it’s open.",
            ));
        }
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
