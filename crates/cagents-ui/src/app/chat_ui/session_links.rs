use super::*;

#[derive(Debug, Clone)]
pub enum Destination {
    Local(TerminalId),
    Saved(Box<crate::persistence::SavedConversation>),
    Window(String, TerminalId),
}

const MORE_THAN_ONE_AGENT: &str = "More than one agent matches this link.";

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
    /// started yet has no tab to show, so its channel opens instead. With
    /// none open, one closed since is reopened from the pane this window
    /// closed, as long as no other agent or pane goes by `prefix`.
    pub(in crate::app) fn open_agent_tab(&mut self, prefix: &str) -> Task<Message> {
        let mut agents = self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| !agent.closed && agent.id.to_string().starts_with(prefix));
        let (agent, None) = (agents.next(), agents.next()) else {
            self.status = Some(TransientNotice::warning(Raised::Asked, MORE_THAN_ONE_AGENT));
            return Task::none();
        };
        let Some(agent) = agent else {
            let known: std::collections::HashSet<CardId> = self
                .workspace_model
                .agents
                .iter()
                .map(|agent| CardId::from_uuid(agent.id.as_uuid()))
                .chain(self.durable.cards.iter().map(|card| card.id))
                .chain(self.recently_closed.iter().map(|(card, _)| card.id))
                .filter(|card| card.to_string().starts_with(prefix))
                .collect();
            if known.len() > 1 {
                self.status = Some(TransientNotice::warning(Raised::Asked, MORE_THAN_ONE_AGENT));
                return Task::none();
            }
            let closed = known.into_iter().next();
            if let Some(closed) = closed.and_then(|card| self.closed_pane(card)).cloned() {
                if self.session_link_held() {
                    return Task::none();
                }
                return self
                    .reopen_closed_chat(&closed, "")
                    .unwrap_or_else(Task::none);
            }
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

    /// Whether something open since the click keeps a link from going on, which
    /// the window then says. The lookup and each step to another window can end
    /// long after the click, and what the link opens would take the keyboard
    /// from what was opened meanwhile.
    fn session_link_held(&mut self) -> bool {
        let why = if self.window_exit.update_prepared {
            "An update is being prepared. Open the session link again if it doesn't go ahead."
        } else if self.modal_is_open() {
            "Finish the open dialog, then open the session link again."
        } else if self.chrome_ui.is_renaming() {
            "Finish or cancel the rename, then open the session link again."
        } else if self.chrome_ui.is_open() {
            "Close the open menu, then open the session link again."
        } else if self.palette.is_open() {
            "Close the command palette, then open the session link again."
        } else if self.quick_chat.is_shown() {
            "Close the new chat box, then open the session link again."
        } else {
            return false;
        };
        self.chat_ui.filed_turn.forget();
        self.status = Some(TransientNotice::warning(Raised::Asked, why));
        true
    }

    pub(super) fn session_link_resolved(
        &mut self,
        result: Result<Destination, String>,
    ) -> Task<Message> {
        if result.is_ok() && self.session_link_held() {
            return Task::none();
        }
        match result {
            Ok(Destination::Local(session)) => self.update_notifications(
                notification_ui::Action::Activated(crate::notifications::Target::Session(session)),
            ),
            Ok(Destination::Saved(entry)) => {
                self.filed_turn_reopens(&entry.session);
                Task::batch([
                    self.resume_saved_conversation(*entry),
                    self.activate_main_window(None),
                ])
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
        &mut self,
        slot: String,
        session: TerminalId,
        wayland: bool,
    ) -> Task<Message> {
        if self.session_link_held() {
            return Task::none();
        }
        if !wayland {
            return handoff_session_window(slot, session, None);
        }
        self.request_activation_token(slot, session)
    }

    pub(super) fn session_window_token(
        &mut self,
        slot: String,
        session: TerminalId,
        token: Option<String>,
    ) -> Task<Message> {
        if self.session_link_held() {
            return Task::none();
        }
        handoff_session_window(slot, session, token)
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

fn handoff_session_window(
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

    /// A link is looked up on every device, and another window is reached in
    /// steps, so each can find something opened since. It leaves that alone,
    /// and says what to do.
    #[test]
    fn a_link_that_finds_something_open_says_so_and_goes_no_further() {
        use super::super::{
            new_chat_scope_tests::add_project,
            tests::{chat_runtime, live_chat},
        };
        let open: [(fn(&mut Cagents, CardId), &str); 6] = [
            (
                |app, _| app.window_exit.update_prepared = true,
                "An update is being prepared. Open the session link again if it doesn't go ahead.",
            ),
            (
                |app, _| app.settings_ui.reset_confirm = true,
                "Finish the open dialog, then open the session link again.",
            ),
            (
                |app, card| drop(app.update_chrome(chrome_ui::Action::Rename(card))),
                "Finish or cancel the rename, then open the session link again.",
            ),
            (
                |app, _| drop(app.update_chrome(chrome_ui::Action::ToggleNewTab)),
                "Close the open menu, then open the session link again.",
            ),
            (
                |app, _| drop(app.update_palette(palette_ui::Action::Open)),
                "Close the command palette, then open the session link again.",
            ),
            (
                |app, _| {
                    let _ = add_project(app, "acme-api", "/workspace/acme-api");
                    drop(app.open_quick_chat());
                    assert!(app.quick_chat.is_shown());
                },
                "Close the new chat box, then open the session link again.",
            ),
        ];
        let steps: [fn(chat::Session) -> Action; 5] = [
            |session| Action::SessionResolved(Ok(Destination::Local(session.id))),
            |mut session| {
                session.id = TerminalId::new();
                Action::SessionResolved(Ok(Destination::Saved(Box::new(
                    crate::persistence::SavedConversation {
                        card: CardId::new(),
                        title: String::new(),
                        session,
                        open: false,
                        updated_at_unix_ms: 0,
                    },
                ))))
            },
            |_| Action::SessionResolved(Ok(Destination::Window("peer".into(), TerminalId::new()))),
            |_| Action::SessionLinkWindowBackend("peer".into(), TerminalId::new(), true),
            |_| Action::SessionLinkToken("peer".into(), TerminalId::new(), None),
        ];
        for (open, says) in open {
            for step in steps {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                let card = live_chat(&mut app, Some("link"));
                let session = chat_runtime(&app, card).session.clone();
                open(&mut app, card);
                let covered = app.workspace_inputs_blocked();
                let cards = app.durable.cards.len();
                drop(app.update(Message::ChatUi(step(session))));
                assert_eq!(app.notices.recent().next().unwrap().notice.message, says);
                assert_eq!(app.durable.cards.len(), cards);
                assert_eq!(app.workspace_inputs_blocked(), covered);
                // Nothing is left to jump there once that closes.
                assert!(!app.notification_ui.awaits_session());
            }
        }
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
