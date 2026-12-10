//! Commit a user's claim to an automatic pane before applying the interaction.

use super::automation_ui::transport;
use super::request_failure::Activity;
use super::*;
use crate::agent_execution::{HostedSession, Origin};

#[derive(Clone, Default)]
pub(super) struct State {
    pending: HashMap<CardId, Pending>,
    opened: HashSet<CardId>,
    focus_choice: u64,
}

#[derive(Clone)]
struct Pending {
    request: uuid::Uuid,
    view_revision: Option<u64>,
    interactions: Vec<Interaction>,
}

#[derive(Clone)]
pub(super) enum Interaction {
    Focus {
        message: Box<Message>,
        generation: u64,
        previous: Option<CardId>,
        choice: u64,
    },
    Chat(Box<chat_ui::Action>),
    Notification(u64),
    Read,
    FocusKeyboard(u64),
}

#[derive(Debug, Clone)]
pub struct Opened {
    pub(super) card: CardId,
    pub(super) registry: uuid::Uuid,
    pub(super) request: uuid::Uuid,
    pub(super) result: Arc<Result<Option<crate::workspace_model::WorkspaceModel>, String>>,
}

impl State {
    pub(super) fn protects(&self, card: CardId) -> bool {
        self.pending.contains_key(&card) || self.opened.contains(&card)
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

    /// An ended terminal still presents its proved original launch. Send that
    /// original descriptor, so the daemon checks the same ownership as Close.
    fn automation_pane_source(&self, card: CardId) -> Option<HostedSession> {
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let agent = self.workspace_model.agents.iter().find(|agent| {
            agent.id.as_uuid() == card.as_uuid()
                && !agent.closed
                && matches!(agent.origin, Origin::Automation { .. })
        })?;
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

    pub(super) fn automation_pane_needs_open(&self, card: CardId) -> bool {
        !self.workspace_write_held()
            && !self
                .shared_views
                .automation_interaction
                .opened
                .contains(&card)
            && self.automation_pane_source(card).is_some()
    }

    pub(super) fn open_automation_pane_for_focus(
        &mut self,
        card: CardId,
        message: Message,
    ) -> Option<Task<Message>> {
        let state = &mut self.shared_views.automation_interaction;
        state.focus_choice = state.focus_choice.wrapping_add(1);
        let choice = state.focus_choice;
        let generation = self.workspace_view_generation;
        let previous = self.workspace.focused();
        self.open_automation_pane_for_input(card, || Interaction::Focus {
            message: Box::new(message),
            generation,
            previous,
            choice,
        })
    }

    pub(super) fn open_automation_pane_for_input(
        &mut self,
        card: CardId,
        interaction: impl FnOnce() -> Interaction,
    ) -> Option<Task<Message>> {
        if self
            .shared_views
            .automation_interaction
            .opened
            .contains(&card)
        {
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
            if matches!(
                interaction,
                Interaction::Notification(_) | Interaction::FocusKeyboard(_)
            ) {
                let kind = std::mem::discriminant(&interaction);
                pending
                    .interactions
                    .retain(|held| std::mem::discriminant(held) != kind);
            }
            if !matches!(interaction, Interaction::Read) {
                pending.interactions.push(interaction);
            }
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
                    let mut client = context.connect_existing_for(activity)?;
                    if client.workspace_registry_identity()? != registry {
                        return Err(
                            "The automation's workspace changed. Open the agent again.".into()
                        );
                    }
                    let agent = crate::model::AgentId::from_uuid(card.as_uuid());
                    let opened = client
                        .open_automation_pane(agent, source)
                        .map_err(|error| {
                            super::request_failure::message(error, activity, scoped)
                        })?;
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
                .unwrap_or_else(|error| Err(error.to_string()));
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
                self.status = Some(TransientNotice::warning(error));
                tasks.push(self.reconcile_shared_views());
                return Task::batch(tasks);
            }
        };
        state.opened.insert(opened.card);
        let focus_choice = state.focus_choice;
        let mut tasks = Vec::new();
        let generation = self.workspace_view_generation;
        let previous = self.workspace.focused();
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
        let refresh = if may_have_republished {
            self.automation_chat_refresh_source(opened.card)
        } else {
            None
        };
        let mut retry_action = false;
        for interaction in pending.interactions {
            match interaction {
                Interaction::Focus {
                    message,
                    generation: original,
                    previous: focus,
                    choice,
                } if original == generation && focus == previous && choice == focus_choice => {
                    tasks.push(cosmic::task::message(*message));
                }
                Interaction::FocusKeyboard(original)
                    if original == generation && self.card_holds_keyboard(opened.card) =>
                {
                    tasks.push(self.focus_confirmed_automation_keyboard(opened.card));
                }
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
                "The automation conversation is reconnecting. Your draft is kept. Retry the action once it’s open.",
            ));
        }
        Task::batch(tasks)
    }
}
