use super::*;

#[derive(Debug, Clone)]
pub enum Destination {
    Local(TerminalId),
    Saved(Box<crate::persistence::SavedConversation>),
    Window(String, TerminalId),
}

/// What was asked of `agent`, if all of it ended without being sent.
fn never_sent(
    agent: crate::model::AgentId,
) -> Result<Option<Box<crate::agent_execution::Submitted>>, String> {
    use crate::agent_execution::{Authority, Operation, Reply};
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&socket).map_err(|error| error.to_string())?;
    match client
        .agent(
            Authority::default(),
            Operation::Submitted(agent.to_string()),
        )
        .map_err(|error| error.to_string())?
    {
        Reply::Submitted(submitted) => Ok(submitted),
        _ => Err("The daemon answered something else".into()),
    }
}

fn unique_destination(
    prefix: &str,
    candidates: Vec<(TerminalId, Destination)>,
) -> Result<Destination, String> {
    // Saved windows can contain multiple views of the same canonical session.
    // Current-window candidates come first; ambiguity concerns distinct IDs.
    let mut seen = std::collections::HashSet::new();
    let mut matches = candidates
        .into_iter()
        .filter(|(session, _)| session.to_string().starts_with(prefix))
        .filter(|(session, _)| seen.insert(*session));
    match (matches.next(), matches.next()) {
        (Some((_, destination)), None) => Ok(destination),
        // The prefix is the CLI's address for the session, not a name the
        // person was shown, so neither notice repeats it.
        (None, _) => Err("That session is no longer open.".into()),
        _ => Err("More than one open session matches this link.".into()),
    }
}

impl Cagents {
    /// Brings forward the tab of the open agent whose ID starts with
    /// `prefix`, wherever its channel is. An agent whose session has not
    /// started yet has no tab to show, so its channel opens instead.
    pub(in crate::app) fn open_agent_tab(&mut self, prefix: &str) -> Task<Message> {
        let mut agents = self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| !agent.closed && agent.id.to_string().starts_with(prefix));
        let (agent, None) = (agents.next(), agents.next()) else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "More than one open agent matches this link.",
            ));
            return Task::none();
        };
        let Some(agent) = agent else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This agent is closed or not open on this device.",
            ));
            return Task::none();
        };
        let session = match agent.spec.surface {
            // Its pane shows the conversation once the terminal is put away.
            crate::agent_execution::Surface::Terminal => agent
                .console
                .as_ref()
                .map(|console| console.id)
                .or_else(|| {
                    self.card_state(crate::model::CardId::from_uuid(agent.id.as_uuid()))
                        .filter(|card| card.existence.is_open())
                        .and_then(notification_ui::card_session)
                }),
            crate::agent_execution::Surface::Chat => {
                agent.session.as_ref().map(|session| session.id())
            }
        };
        if let Some(session) = session {
            return self.update_notifications(notification_ui::Action::Activated(
                crate::notifications::Target::Session(session),
            ));
        }
        match agent.channel() {
            Some(channel) => self.navigate_to_channel(channel),
            None => {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "This agent has not started yet; open it once it has.",
                ));
                Task::none()
            }
        }
    }

    /// Shows an agent the conversation at `target` started, from its row in
    /// that conversation's list.
    pub(super) fn open_started_agent(
        &mut self,
        target: Target,
        agent: crate::model::AgentId,
    ) -> Task<Message> {
        if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
            return Task::none();
        }
        let Some(agent) = self
            .workspace_model
            .agents
            .iter()
            .find(|listed| listed.id == agent && !listed.closed)
            .cloned()
        else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This agent is closed or not open on this device.",
            ));
            return Task::none();
        };
        let started = agent.session.is_some() || agent.console.is_some();
        let opened = if self.workspace_model.agent_view_scope(&agent).is_some() {
            let Some(opened) = self.open_agent_pane(&agent, "") else {
                return Task::none();
            };
            opened
        } else if started {
            // Placed in no single view, a started agent is still
            // shown wherever its session is.
            self.open_agent_tab(&agent.id.to_string())
        } else {
            // Until it starts, only a pane the daemon already
            // placed for it can be shown.
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This agent has not started yet; open it once it has.",
            ));
            return Task::none();
        };
        // An inspector covering a narrow pane gives it back, as
        // choosing a subagent does.
        Task::batch([self.close_pane_inspector_overlay(target.card), opened])
    }

    /// Asks the daemon, off the UI thread, whether anything of `agent` was
    /// ever sent, for [`Self::show_unstarted_agent`]. The window's own copy
    /// may be behind.
    pub(super) fn read_unstarted_agent(
        target: Target,
        agent: crate::model::AgentId,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let read = tokio::task::spawn_blocking(move || never_sent(agent))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::UnstartedAgentRead {
                target,
                agent,
                read,
            })
        })
    }

    /// Puts all that was asked of an agent that never started in a new chat in
    /// its checkout, unsent, where it can be read, copied and started again on
    /// any account. One that did start, or still may, is shown as any other.
    pub(super) fn show_unstarted_agent(
        &mut self,
        target: Target,
        agent: crate::model::AgentId,
        read: Result<Option<Box<crate::agent_execution::Submitted>>, String>,
    ) -> Task<Message> {
        let crate::agent_execution::Submitted { request, accepted } = match read {
            Ok(Some(submitted)) => *submitted,
            Ok(None) => return self.open_started_agent(target, agent),
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't read what this agent was asked. Try again.",
                    error,
                ));
                return Task::none();
            }
        };
        if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
            return Task::none();
        }
        let spec = accepted.agent.spec;
        let provider = Some(spec.provider)
            .filter(|provider| {
                provider.has_native_chat() && self.chat_provider_available(*provider)
            })
            .unwrap_or_else(|| self.preferred_chat_provider());
        // A second press goes to what the first one opened, while that is
        // neither sent nor changed.
        let standing = self.cards.iter().find_map(|(card, runtime)| match runtime {
            CardRuntime::Chat(runtime)
                if runtime.is_draft()
                    && runtime.session.launch.provider == provider
                    && runtime.session.launch.recipe.working_directory == spec.target.directory
                    && runtime.composer.text().trim_end() == request.prompt.trim_end() =>
            {
                Some(*card)
            }
            _ => None,
        });
        let standing = standing.filter(|card| {
            !self.closes_out_of_sight(*card)
                && self
                    .card_state(*card)
                    .is_some_and(|state| state.existence.is_open())
        });
        let opened = if let Some(card) = standing {
            self.focus_attention_card(card)
        } else {
            self.draft_new_chat_on(provider, spec.target.directory, &request.prompt)
                .1
        };
        Task::batch([self.close_pane_inspector_overlay(target.card), opened])
    }

    pub(in crate::app) fn open_session_link(&mut self, prefix: String) -> Task<Message> {
        if let Ok(session) = prefix.parse::<TerminalId>()
            && self.durable.cards.iter().any(|card| {
                card.existence.is_open() && notification_ui::card_session(card) == Some(session)
            })
        {
            return self.session_link_resolved(Ok(Destination::Local(session)));
        }
        // Include all windows before accepting an abbreviated identity. A
        // locally unique prefix can still identify another window's session.
        let mut local = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(notification_ui::card_session)
            .map(|id| (id, Destination::Local(id)))
            .collect::<Vec<_>>();
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| !card.existence.is_open())
            .chain(self.recently_closed.iter().map(|(card, _)| card))
        {
            if let CardKind::Chat(session) = &card.kind
                && session.launch.session_id.is_some()
                && !local.iter().any(|(id, _)| *id == session.id)
            {
                local.push((
                    session.id,
                    Destination::Saved(Box::new(crate::persistence::SavedConversation {
                        card: card.id,
                        title: card.title.clone(),
                        session: session.clone(),
                        open: false,
                        updated_at_unix_ms: 0,
                    })),
                ));
            }
        }
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let current_path = self
            .session
            .as_ref()
            .map(|session| session.database_path().to_owned());
        let current_slot = instance::window_slot().to_owned();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let mut candidates = local;
                if let Some(store) = store {
                    for entry in store
                        .saved_conversations()
                        .map_err(|error| error.to_string())?
                    {
                        if !entry.open && !candidates.iter().any(|(id, _)| *id == entry.session.id)
                        {
                            candidates
                                .push((entry.session.id, Destination::Saved(Box::new(entry))));
                        }
                    }
                }
                for path in instance::window_database_paths().map_err(|error| error.to_string())? {
                    if current_path.as_ref() == Some(&path) || !path.is_file() {
                        continue;
                    }
                    let slot = if path
                        == instance::window_database_path(instance::PRIMARY_WINDOW)
                            .map_err(|error| error.to_string())?
                    {
                        instance::PRIMARY_WINDOW.to_owned()
                    } else {
                        path.parent()
                            .and_then(Path::file_name)
                            .and_then(|name| name.to_str())
                            .ok_or_else(|| "Invalid saved window directory.".to_owned())?
                            .to_owned()
                    };
                    if slot == current_slot
                        || !instance::window_matches_selected_device(&slot)
                            .map_err(|error| error.to_string())?
                    {
                        continue;
                    }
                    for id in crate::persistence::read_navigable_session_ids(&path)
                        .map_err(|error| error.to_string())?
                    {
                        candidates.push((id, Destination::Window(slot.clone(), id)));
                    }
                }
                unique_destination(&prefix, candidates)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::SessionResolved(result))
        })
    }

    pub(super) fn session_link_resolved(
        &mut self,
        result: Result<Destination, String>,
    ) -> Task<Message> {
        match result {
            Ok(Destination::Local(session)) => self.update_notifications(
                notification_ui::Action::Activated(crate::notifications::Target::Session(session)),
            ),
            Ok(Destination::Saved(entry)) => {
                if self.modal_is_open() {
                    self.chat_ui.filed_turn.forget();
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "Finish the open dialog, then open the session link again.",
                    ));
                    self.activate_main_window(None)
                } else {
                    self.filed_turn_reopens(&entry.session);
                    Task::batch([
                        self.resume_saved_conversation(*entry),
                        self.activate_main_window(None),
                    ])
                }
            }
            Ok(Destination::Window(slot, session)) => {
                self.chat_ui.filed_turn.forget();
                let Some(window) = self.core.main_window_id() else {
                    return handoff_session_window(slot, session, None);
                };
                iced::window::run_with_handle(window, |handle| {
                    matches!(
                        handle.as_raw(),
                        iced::runtime::window::raw_window_handle::RawWindowHandle::Wayland(_)
                    )
                })
                .map(move |wayland| {
                    cosmic::Action::App(Message::ChatUi(Action::SessionLinkWindowBackend(
                        slot.clone(),
                        session,
                        wayland,
                    )))
                })
            }
            Err(error) => {
                self.chat_ui.filed_turn.forget();
                self.status = Some(TransientNotice::warning(Raised::Asked, error));
                Task::none()
            }
        }
    }
    pub(super) fn session_window_backend(
        &self,
        slot: String,
        session: TerminalId,
        wayland: bool,
    ) -> Task<Message> {
        if !wayland {
            return handoff_session_window(slot, session, None);
        }
        self.request_activation_token(slot, session)
    }

    /// Asks the compositor for a token that lets the session's window take
    /// focus from this one's click, then hands the session over with it.
    #[cfg(target_os = "linux")]
    fn request_activation_token(&self, slot: String, session: TerminalId) -> Task<Message> {
        use iced::runtime::{Action as RuntimeAction, platform_specific};
        let window = self.core.main_window_id();
        iced::runtime::task::oneshot(move |channel| {
            RuntimeAction::PlatformSpecific(platform_specific::Action::Wayland(
                platform_specific::wayland::Action::Activation(
                    platform_specific::wayland::activation::Action::RequestToken {
                        app_id: Some(instance::APPLICATION_ID.to_owned()),
                        window,
                        channel,
                    },
                ),
            ))
        })
        .map(move |token| {
            cosmic::Action::App(Message::ChatUi(Action::SessionLinkToken(
                slot.clone(),
                session,
                token,
            )))
        })
    }
}

/// Activation tokens are a Wayland protocol, and no other window handle
/// asks for one.
#[cfg(target_os = "macos")]
impl Cagents {
    fn request_activation_token(&self, slot: String, session: TerminalId) -> Task<Message> {
        handoff_session_window(slot, session, None)
    }
}

pub(super) fn handoff_session_window(
    slot: String,
    session: TerminalId,
    token: Option<String>,
) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            if instance::activate_window_session(&slot, session, token.as_deref())
                .map_err(|error| error.to_string())?
            {
                return Ok(());
            }
            instance::launch_window(false, Some(&slot), None).map_err(|error| error.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if instance::activate_window_session(&slot, session, token.as_deref())
                    .map_err(|error| error.to_string())?
                {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err("The session's window did not finish opening.".to_owned());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
        // A successful handoff leaves the originating pane in place.
        Message::ChatUi(Action::SessionLinkOpened(result))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_saved_views_of_one_session_are_not_ambiguous() {
        let session = TerminalId::new();
        let prefix = &session.to_string()[..8];
        let destination = unique_destination(
            prefix,
            vec![
                (session, Destination::Local(session)),
                (session, Destination::Window("peer".into(), session)),
            ],
        )
        .unwrap();
        assert!(matches!(destination, Destination::Local(id) if id == session));
    }

    // Activation tokens are a Wayland protocol.
    #[cfg(target_os = "linux")]
    #[test]
    fn cross_window_link_requests_a_token_for_its_native_origin_window() {
        use cosmic::iced::futures::StreamExt as _;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let session = TerminalId::new();
        let task = app.session_window_backend("peer".into(), session, true);
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            let Some(iced::runtime::Action::PlatformSpecific(iced::runtime::platform_specific::Action::Wayland(
                iced::runtime::platform_specific::wayland::Action::Activation(
                    iced::runtime::platform_specific::wayland::activation::Action::RequestToken { app_id, window: origin, channel }
                )
            ))) = stream.next().await else { panic!("expected native activation token request"); };
            assert_eq!(origin, Some(window));
            assert_eq!(app_id.as_deref(), Some(instance::APPLICATION_ID));
            channel.send(Some("click-token".into())).unwrap();
            assert!(matches!(stream.next().await,
                Some(iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(Action::SessionLinkToken(slot, id, Some(token))))))
                if slot == "peer" && id == session && token == "click-token"));
        });
    }

    #[test]
    fn abbreviated_session_ids_are_resolved_across_windows() {
        let first = TerminalId::from_uuid(
            uuid::Uuid::parse_str("12345678-0000-0000-0000-000000000001").unwrap(),
        );
        let second = TerminalId::from_uuid(
            uuid::Uuid::parse_str("12345678-0000-0000-0000-000000000002").unwrap(),
        );
        let candidates = vec![
            (first, Destination::Local(first)),
            (second, Destination::Window("other".into(), second)),
        ];
        // The prefix is an address the person was never shown.
        let ambiguous = unique_destination("12345678", candidates.clone()).unwrap_err();
        assert!(ambiguous.contains("More than one"), "{ambiguous}");
        assert!(!ambiguous.contains("12345678"), "{ambiguous}");
        assert!(
            matches!(unique_destination(&second.to_string(), candidates), Ok(Destination::Window(slot, id)) if slot == "other" && id == second)
        );
        let missing = unique_destination("missing", Vec::new()).unwrap_err();
        assert_eq!(missing, "That session is no longer open.");
    }
}
