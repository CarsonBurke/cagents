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
        other => {
            tracing::warn!(
                reply = ?std::mem::discriminant(&other),
                "unexpected background service reply for submitted agent lookup"
            );
            Err(
                "The background service returned an unreadable reply. Reopen this window if cagents was recently updated."
                    .into(),
            )
        }
    }
}

const MORE_THAN_ONE_AGENT: &str = "More than one agent matches this link.";

/// How long the background service has to say which sessions it runs.
const RUNNING_TIMEOUT: Duration = Duration::from_secs(10);

/// The sessions the background service of the computer this window works on
/// is running, whichever window shows them, if any.
fn running_sessions() -> Result<Vec<TerminalId>, String> {
    let socket = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    crate::control::ControlClient::connect_before(&socket, Instant::now() + RUNNING_TIMEOUT)
        .and_then(|mut client| client.resident_terminals())
        .map(|resident| resident.terminals)
        .map_err(|error| error.to_string())
}

/// Why no window on this computer leads to the session whose ID starts with
/// `prefix`: it is open or running elsewhere on `device`, or on this computer
/// when there is none, or it is over. `open` is what this window knows to be
/// open there, and `running` asks.
fn session_not_here(
    prefix: &str,
    device: Option<&str>,
    open: &[TerminalId],
    running: impl FnOnce() -> Result<Vec<TerminalId>, String>,
) -> String {
    let named = |sessions: &[TerminalId]| {
        sessions
            .iter()
            .any(|session| session.to_string().starts_with(prefix))
    };
    let there = if named(open) {
        true
    } else {
        match running() {
            Ok(running) => named(&running),
            Err(error) => {
                tracing::warn!(%error, "could not ask whether a linked session is running");
                return match device {
                    Some(device) => format!(
                        "Couldn't ask {device} whether that session is still open. Open the link again once {device} is connected."
                    ),
                    None => "Couldn't check whether that session is still open. Open the link again in a moment.".into(),
                };
            }
        }
    };
    match (there, device) {
        (true, Some(device)) => {
            format!("That session is open on {device}, but in no window on this computer.")
        }
        (true, None) => "That session is still open, but no window shows it.".into(),
        (false, _) => "That session is no longer open.".into(),
    }
}

/// Whether `prefix` is a session's whole ID, which names one session whatever
/// else is saved.
fn is_whole_id(prefix: &str) -> bool {
    prefix.parse::<TerminalId>().is_ok()
}

/// The sessions that saved windows lead to, and whether one of the windows
/// couldn't be read.
#[derive(Default)]
struct Sought {
    candidates: Vec<(TerminalId, Destination)>,
    unread: bool,
}

impl Sought {
    /// Adds what `own`, this window's saved conversations, leads to.
    fn add_own(&mut self, own: Result<Vec<crate::persistence::SavedConversation>, String>) {
        let own = own.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read this window's saved conversations for a session link");
            self.unread = true;
            Vec::new()
        });
        for entry in own {
            if !entry.open
                && !self
                    .candidates
                    .iter()
                    .any(|(id, _)| *id == entry.session.id)
            {
                self.candidates
                    .push((entry.session.id, Destination::Saved(Box::new(entry))));
            }
        }
    }

    /// Adds what the window saved at `path` leads to, when `slot` says which
    /// one that is. It is `None` for a window that isn't to be searched.
    fn add_window(&mut self, path: &Path, slot: Result<Option<String>, String>) {
        let sessions = slot.and_then(|slot| {
            let Some(slot) = slot else {
                return Ok(Vec::new());
            };
            let ids = crate::persistence::read_navigable_session_ids(path)
                .map_err(|error| error.to_string())?;
            Ok(ids
                .into_iter()
                .map(|id| (id, Destination::Window(slot.clone(), id)))
                .collect())
        });
        match sessions {
            Ok(sessions) => self.candidates.extend(sessions),
            Err(error) => {
                tracing::warn!(database = %path.display(), %error, "could not read a saved window for a session link");
                self.unread = true;
            }
        }
    }

    /// Whether no other window can change where `prefix` leads.
    fn settles(&self, prefix: &str) -> bool {
        is_whole_id(prefix)
            && self
                .candidates
                .iter()
                .any(|(session, _)| session.to_string() == prefix)
    }
}

/// This window's saved conversations, or why they can't be read. It has no
/// `store` when its database couldn't be opened, and then it may still have
/// saved some.
fn own_conversations(
    store: Option<&crate::persistence::StateStore>,
) -> Result<Vec<crate::persistence::SavedConversation>, String> {
    store
        .ok_or("This window's saved sessions couldn't be opened.")?
        .saved_conversations()
        .map_err(|error| error.to_string())
}

/// The name of the window saved at `path`, unless none is, it is `current` or
/// it works on another computer than this window does.
fn searched_window(path: &Path, current: &str) -> Result<Option<String>, String> {
    // The first window is listed whether or not it was ever saved. Anything
    // else there, as a link that leads nowhere, is for the reader to refuse.
    if std::fs::symlink_metadata(path)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    let primary = instance::window_database_path(instance::PRIMARY_WINDOW)
        .map_err(|error| error.to_string())?;
    let slot = if path == primary {
        instance::PRIMARY_WINDOW
    } else {
        path.parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .ok_or("Invalid saved window directory.")?
    };
    let searched = slot != current
        && instance::window_matches_selected_device(slot).map_err(|error| error.to_string())?;
    Ok(searched.then(|| slot.to_owned()))
}

/// The one session among those `sought` that `prefix` names, or why there is
/// none, which `missing` says when nothing matches and every window was read.
fn unique_destination(
    prefix: &str,
    sought: Sought,
    missing: impl FnOnce() -> String,
) -> Result<Destination, String> {
    // Saved windows can contain multiple views of the same canonical session.
    // Current-window candidates come first; ambiguity concerns distinct IDs.
    let mut seen = std::collections::HashSet::new();
    let mut matches = sought
        .candidates
        .into_iter()
        .filter(|(session, _)| session.to_string().starts_with(prefix))
        .filter(|(session, _)| seen.insert(*session));
    match (matches.next(), matches.next()) {
        // Another session's ID may start the same in the window that wasn't
        // read.
        (Some(_), None) if sought.unread && !is_whole_id(prefix) => Err(
            "One of your saved windows couldn't be read, so this link may lead to more than one session."
                .into(),
        ),
        (Some((_, destination)), None) => Ok(destination),
        (None, _) if sought.unread => Err(
            "That session wasn't found, but one of your saved windows couldn't be read and may hold it."
                .into(),
        ),
        // The prefix is the CLI's address for the session, not a name the
        // person was shown, so neither notice repeats it.
        (None, _) => Err(missing()),
        _ => Err("More than one open session matches this link.".into()),
    }
}

/// Notice when an agent has neither an open pane on this computer nor a saved
/// chat this window remembers.
const AGENT_NOT_OPEN_OR_SAVED: &str =
    "This agent isn't open on this computer and has no saved chat in this window.";

/// Finds a closed saved chat in this window's store whose card (agent) ID
/// starts with `prefix`.
fn find_saved_agent_in_store(
    store: &crate::persistence::StateStore,
    prefix: &str,
) -> Result<Destination, String> {
    if prefix.is_empty() {
        return Err(AGENT_NOT_OPEN_OR_SAVED.into());
    }
    let saved = store.saved_conversations().map_err(|error| {
        tracing::warn!(%error, "could not read this window's saved chats for an agent link");
        "This window's saved chats couldn't be opened.".to_owned()
    })?;
    let mut matches = saved
        .into_iter()
        .filter(|entry| !entry.open && entry.card.to_string().starts_with(prefix));
    match (matches.next(), matches.next()) {
        (Some(entry), None) => Ok(Destination::Saved(Box::new(entry))),
        (Some(_), Some(_)) => Err(MORE_THAN_ONE_AGENT.into()),
        (None, _) => Err(AGENT_NOT_OPEN_OR_SAVED.into()),
    }
}

impl Cagents {
    pub(in crate::app) fn saved_chat_of_agent(
        &self,
        agent: &crate::agent_execution::Agent,
    ) -> Option<crate::persistence::SavedConversation> {
        let title = self
            .chrome_ui
            .agent_labels
            .get(&agent.id)
            .cloned()
            .or_else(|| agent.name.clone())
            .unwrap_or_default();
        crate::app::resume_ui::saved_chat_of_agent(agent, title)
    }

    /// Opens or resumes the agent whose ID starts with `prefix` from what this
    /// window already holds in memory. Returns `None` when nothing in memory
    /// can open or reopen `prefix`.
    pub(in crate::app) fn try_open_agent_in_window(
        &mut self,
        prefix: &str,
    ) -> Option<Task<Message>> {
        if prefix.is_empty() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                AGENT_NOT_OPEN_OR_SAVED,
            ));
            return Some(Task::none());
        }
        let mut agents = self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| !agent.closed && agent.id.to_string().starts_with(prefix));
        let (agent, None) = (agents.next(), agents.next()) else {
            self.status = Some(TransientNotice::warning(Raised::Asked, MORE_THAN_ONE_AGENT));
            return Some(Task::none());
        };
        if let Some(agent) = agent {
            let agent_id = agent.id;
            let card_id = crate::model::CardId::from_uuid(agent_id.as_uuid());
            let surface = agent.spec.surface;
            let console = agent.console.as_ref().map(|console| console.id);
            let chat_session = agent.session.as_ref().map(|session| session.id());
            let channel = agent.channel();
            let agent_saved = self.saved_chat_of_agent(agent);
            // If this window explicitly closed the pane before it learned the
            // conversation ID, fall back to the agent's own saved chat session.
            if self.closed_pane(card_id).is_some_and(|card| {
                !cagents_window_store::chat_may_return(card)
                    && matches!(&card.kind, CardKind::Chat(session) if session.launch.session_id.is_none())
            }) && self.automation_for_card(card_id).is_none()
                && !self.closed_agent_reopens(agent_id)
                && let Some(saved) = agent_saved
            {
                if let Some(why) = self.session_link_held() {
                    self.status = Some(TransientNotice::warning(Raised::Asked, why));
                    return Some(Task::none());
                }
                return Some(self.resume_saved_conversation(saved));
            }
            let session = match surface {
                // Its pane shows the conversation once the terminal is put away.
                crate::agent_execution::Surface::Terminal => console.or_else(|| {
                    self.card_state(card_id)
                        .filter(|card| card.existence.is_open())
                        .and_then(notification_ui::card_session)
                }),
                crate::agent_execution::Surface::Chat => chat_session,
            };
            if let Some(session) = session {
                return Some(
                    self.update_notifications(notification_ui::Action::Activated(
                        crate::notifications::Target::Session(session),
                    )),
                );
            }
            return Some(match channel {
                Some(channel) => self.navigate_to_channel(channel),
                None => {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        "This agent has not started yet; open it once it has.",
                    ));
                    Task::none()
                }
            });
        }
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
            return Some(Task::none());
        }
        let card_id = known.into_iter().next()?;
        if let Some(closed) = self.closed_pane(card_id).cloned() {
            if let Some(why) = self.session_link_held() {
                self.status = Some(TransientNotice::warning(Raised::Asked, why));
                return Some(Task::none());
            }
            if let Some(task) = self.try_reopen_closed_chat(&closed, false) {
                return Some(task);
            }
            if self.automation_for_card(card_id).is_none()
                && let Some(saved) = self
                    .workspace_model
                    .agents
                    .iter()
                    .find(|agent| agent.closed && agent.id.as_uuid() == card_id.as_uuid())
                    .and_then(|agent| self.saved_chat_of_agent(agent))
            {
                return Some(self.resume_saved_conversation(saved));
            }
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This agent's pane was closed in this window.",
            ));
            return Some(Task::none());
        }
        if let Some(session) = self
            .card_state(card_id)
            .filter(|card| card.existence.is_open())
            .and_then(notification_ui::card_session)
        {
            return Some(
                self.update_notifications(notification_ui::Action::Activated(
                    crate::notifications::Target::Session(session),
                )),
            );
        }
        if let Some(saved) = self
            .workspace_model
            .agents
            .iter()
            .find(|agent| agent.closed && agent.id.as_uuid() == card_id.as_uuid())
            .and_then(|agent| self.saved_chat_of_agent(agent))
        {
            if let Some(why) = self.session_link_held() {
                self.status = Some(TransientNotice::warning(Raised::Asked, why));
                return Some(Task::none());
            }
            return Some(self.resume_saved_conversation(saved));
        }
        None
    }

    /// Brings forward the tab of the open agent whose ID starts with
    /// `prefix`, wherever its channel is. An agent whose session has not
    /// started yet has no tab to show, so its channel opens instead. With
    /// none open, one closed since is reopened from the pane this window
    /// closed, or from this window's saved chats, as long as no other agent
    /// or pane goes by `prefix`.
    pub(in crate::app) fn open_agent_tab(&mut self, prefix: &str) -> Task<Message> {
        if prefix.is_empty() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                AGENT_NOT_OPEN_OR_SAVED,
            ));
            return Task::none();
        }
        if let Some(task) = self.try_open_agent_in_window(prefix) {
            return task;
        }
        let Some(store) = self.session.as_ref().map(SessionRuntime::operation_store) else {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                AGENT_NOT_OPEN_OR_SAVED,
            ));
            return Task::none();
        };
        let key = prefix.to_owned();
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::SessionLink(key.clone()),
            "Looking for that chat…",
        ));
        if !self.chat_ui.session_links_sought.insert(key.clone()) {
            return Task::none();
        }
        cosmic::task::future(async move {
            let sought = key.clone();
            let result =
                tokio::task::spawn_blocking(move || find_saved_agent_in_store(&store, &key))
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::SessionResolved(sought, result))
        })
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
            let closed = self.closed_pane(CardId::from_uuid(agent.as_uuid()));
            if let Some(closed) = closed.cloned() {
                // Uncovered first: it takes the focus as it goes.
                let uncovered = self.close_pane_inspector_overlay(target.card);
                let opened = self.reopen_closed_chat(&closed, "");
                return Task::batch([uncovered, opened.unwrap_or_else(Task::none)]);
            }
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "This agent is closed or not open on this computer.",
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
                    && runtime.composer.text().trim_end() == request.prompt.trim_end()
                    && !self.closes_out_of_sight(*card)
                    && self
                        .card_state(*card)
                        .is_some_and(|state| state.existence.is_open()) =>
            {
                Some(*card)
            }
            _ => None,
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
            return self.session_link_resolved(&prefix, Ok(Destination::Local(session)));
        }
        // Another computer can take seconds to answer.
        self.status = Some(TransientNotice::progress(
            Raised::Asked,
            NoticeKey::SessionLink(prefix.clone()),
            "Looking for that session…",
        ));
        if !self.chat_ui.session_links_sought.insert(prefix.clone()) {
            return Task::none();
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
            if let Some(saved) = crate::app::resume_ui::closed_chat(card)
                && saved.session.launch.session_id.is_some()
                && !local.iter().any(|(id, _)| *id == saved.session.id)
            {
                let session_id = saved.session.id;
                local.push((session_id, Destination::Saved(Box::new(saved))));
            }
        }
        let store = self.session.as_ref().map(SessionRuntime::operation_store);
        let current_path = self
            .session
            .as_ref()
            .map(|session| session.database_path().to_owned());
        let current_slot = instance::window_slot().to_owned();
        let device = crate::device::selected().map(|device| device.name.clone());
        let open = self
            .workspace_model
            .agents
            .iter()
            .filter(|agent| !agent.closed)
            .flat_map(|agent| {
                let session = agent.session.as_ref().map(|session| session.id());
                session
                    .into_iter()
                    .chain(agent.console.as_ref().map(|console| console.id))
            })
            .collect::<Vec<_>>();
        cosmic::task::future(async move {
            let sought = prefix.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut sought = Sought {
                    candidates: local,
                    unread: false,
                };
                if !sought.settles(&prefix) {
                    sought.add_own(own_conversations(store.as_deref()));
                }
                if !sought.settles(&prefix) {
                    for path in
                        instance::window_database_paths().map_err(|error| error.to_string())?
                    {
                        if current_path.as_ref() != Some(&path) {
                            sought.add_window(&path, searched_window(&path, &current_slot));
                        }
                    }
                }
                unique_destination(&prefix, sought, || {
                    session_not_here(&prefix, device.as_deref(), &open, running_sessions)
                })
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            Message::ChatUi(Action::SessionResolved(sought, result))
        })
    }

    /// Whether something open since the click keeps a link from going on,
    /// and says why. The lookup and each step to another window can end
    /// long after the click, and what the link opens would take the keyboard
    /// from what was opened meanwhile.
    pub(in crate::app) fn session_link_held(&self) -> Option<&'static str> {
        Some(if self.window_exit.update_prepared {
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
            return None;
        })
    }

    /// Goes where `result` says the session is that the link to `prefix` names.
    pub(super) fn session_link_resolved(
        &mut self,
        prefix: &str,
        result: Result<Destination, String>,
    ) -> Task<Message> {
        self.chat_ui.session_links_sought.remove(prefix);
        let notice = NoticeKey::SessionLink(prefix.to_owned());
        self.resolve_notice(notice.clone());
        if result.is_ok()
            && let Some(why) = self.session_link_held()
        {
            self.chat_ui.filed_turn.forget(prefix);
            self.status = Some(TransientNotice::warning(Raised::Asked, why).with_key(notice));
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
                self.chat_ui.filed_turn.forget(prefix);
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
                self.chat_ui.filed_turn.forget(prefix);
                self.status = Some(TransientNotice::warning(Raised::Asked, error).with_key(notice));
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
        if let Some(why) = self.session_link_held() {
            self.status = Some(TransientNotice::warning(Raised::Asked, why));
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
        if let Some(why) = self.session_link_held() {
            self.status = Some(TransientNotice::warning(Raised::Asked, why));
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
            instance::launch_window(&slot).map_err(|error| error.to_string())?;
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

    /// What was found when every window could be read.
    fn read(candidates: Vec<(TerminalId, Destination)>) -> Sought {
        Sought {
            candidates,
            unread: false,
        }
    }

    /// A damaged window doesn't take the others' sessions with it. A link that
    /// may lead into it says so, and never picks one session of maybe several.
    #[test]
    fn a_window_that_cannot_be_read_leaves_links_to_the_others() {
        use crate::persistence::{SnapshotBase, StateStore};

        let directory = tempfile::tempdir().unwrap();
        let damaged = directory.path().join("damaged.sqlite3");
        std::fs::write(&damaged, "not a database ".repeat(100)).unwrap();
        let good = directory.path().join("good.sqlite3");
        let app = crate::app::tests::context_inspector_test_app(true);
        let session = notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let store = StateStore::open(&good, crate::model::BootId::new("links")).unwrap();
        store
            .save_workspace(
                &app.durable,
                SnapshotBase {
                    workspace: 0,
                    cards: &Default::default(),
                },
            )
            .unwrap();

        let search = |windows: &[(&Path, &str)]| {
            let mut sought = Sought::default();
            for (path, slot) in windows {
                sought.add_window(path, Ok(Some((*slot).to_owned())));
            }
            sought
        };
        let both = || search(&[(damaged.as_path(), "damaged"), (good.as_path(), "good")]);
        let whole = session.to_string();
        let found = unique_destination(&whole, both(), || panic!("found")).unwrap();
        assert!(
            matches!(&found, Destination::Window(slot, id) if slot == "good" && *id == session),
            "{found:?}"
        );
        assert_eq!(
            unique_destination(&whole[..8], both(), || panic!("found")).unwrap_err(),
            "One of your saved windows couldn't be read, so this link may lead to more than one session."
        );
        let readable = search(&[(good.as_path(), "good")]);
        assert!(unique_destination(&whole[..8], readable, || panic!("found")).is_ok());

        let other = TerminalId::new().to_string();
        assert_eq!(
            unique_destination(&other, both(), || panic!("it may be there")).unwrap_err(),
            "That session wasn't found, but one of your saved windows couldn't be read and may hold it."
        );

        // The same goes for a window that can't be told apart, and for what
        // this one has saved.
        let mut sought = read(vec![(session, Destination::Local(session))]);
        assert!(sought.settles(&whole));
        assert!(!sought.settles(&whole[..8]) && !sought.settles(&other));
        sought.add_window(&good, Err("no name".into()));
        assert!(sought.unread);
        let mut sought = Sought::default();
        sought.add_own(Err("locked".into()));
        assert!(sought.unread);
        sought = Sought::default();
        sought.add_window(&damaged, Ok(None));
        assert!(!sought.unread, "it isn't searched");
    }

    /// A window that couldn't open its own database may have saved another
    /// session that the link fits, or the one that isn't found.
    #[test]
    fn a_window_whose_own_sessions_cannot_be_opened_counts_as_unread() {
        assert_eq!(
            own_conversations(None).unwrap_err(),
            "This window's saved sessions couldn't be opened."
        );
        let session = TerminalId::new();
        let search = || {
            let mut sought = Sought::default();
            sought.add_own(own_conversations(None));
            sought
                .candidates
                .push((session, Destination::Window("other".into(), session)));
            sought
        };
        let whole = session.to_string();
        assert!(matches!(
            unique_destination(&whole, search(), || panic!("found")),
            Ok(Destination::Window(_, id)) if id == session
        ));
        assert_eq!(
            unique_destination(&whole[..8], search(), || panic!("found")).unwrap_err(),
            "One of your saved windows couldn't be read, so this link may lead to more than one session."
        );
        let other = TerminalId::new().to_string();
        assert_eq!(
            unique_destination(&other, search(), || panic!("it may be there")).unwrap_err(),
            "That session wasn't found, but one of your saved windows couldn't be read and may hold it."
        );
    }

    /// Only a window that was never saved is passed over. One whose file can't
    /// be reached may hold the session.
    #[test]
    fn a_saved_window_that_leads_nowhere_counts_as_unread() {
        let directory = tempfile::tempdir().unwrap();
        let saved = |slot: &str| {
            let window = directory.path().join("windows").join(slot);
            std::fs::create_dir_all(&window).unwrap();
            window.join("sessions.sqlite3")
        };
        let search = |path: &Path| {
            let mut sought = Sought::default();
            sought.add_window(path, searched_window(path, instance::PRIMARY_WINDOW));
            sought
        };
        assert!(!search(&saved("absent")).unread);

        let dangling = saved("dangling");
        std::os::unix::fs::symlink(directory.path().join("gone"), &dangling).unwrap();
        assert_eq!(
            searched_window(&dangling, instance::PRIMARY_WINDOW),
            Ok(Some("dangling".to_owned()))
        );
        assert!(search(&dangling).unread);
        assert_eq!(searched_window(&dangling, "dangling"), Ok(None));
    }

    #[test]
    fn multiple_saved_views_of_one_session_are_not_ambiguous() {
        let session = TerminalId::new();
        let prefix = &session.to_string()[..8];
        let destination = unique_destination(
            prefix,
            read(vec![
                (session, Destination::Local(session)),
                (session, Destination::Window("peer".into(), session)),
            ]),
            || panic!("found"),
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
            |session| {
                Action::SessionResolved(session.id.to_string(), Ok(Destination::Local(session.id)))
            },
            |mut session| {
                session.id = TerminalId::new();
                Action::SessionResolved(
                    session.id.to_string(),
                    Ok(Destination::Saved(Box::new(
                        crate::persistence::SavedConversation {
                            card: CardId::new(),
                            title: String::new(),
                            session,
                            open: false,
                            updated_at_unix_ms: 0,
                        },
                    ))),
                )
            },
            |_| {
                Action::SessionResolved(
                    "peer".into(),
                    Ok(Destination::Window("peer".into(), TerminalId::new())),
                )
            },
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

    /// The computer that has to say can take seconds, during which the person
    /// sees that it was asked and pressing again doesn't ask twice.
    #[test]
    fn a_link_says_it_is_looking_and_looks_once() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let link = TerminalId::new().to_string();
        let press = |app: &mut Cagents, link: &str| {
            iced::runtime::task::into_stream(app.open_session_link(link.to_owned())).is_some()
        };
        let shown = |app: &Cagents| {
            app.status
                .as_ref()
                .map(|notice| (notice.severity, notice.message.clone()))
        };
        let looking = Some((
            NoticeSeverity::Progress,
            "Looking for that session…".to_owned(),
        ));
        assert!(press(&mut app, &link));
        assert_eq!(shown(&app), looking);
        assert!(!press(&mut app, &link), "it is being looked for already");
        assert_eq!(shown(&app), looking);
        assert!(
            press(&mut app, &TerminalId::new().to_string()),
            "another link is another question"
        );

        let over = "That session is no longer open.";
        assert!(press(&mut app, "ffffffff"));
        drop(app.session_link_resolved("ffffffff", Err(over.into())));
        assert_eq!(
            shown(&app),
            Some((NoticeSeverity::Warning, over.to_owned()))
        );
        assert!(press(&mut app, "ffffffff"), "it was answered");
        assert_eq!(shown(&app), looking);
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
        let ambiguous = unique_destination("12345678", read(candidates.clone()), || {
            panic!("found twice")
        })
        .unwrap_err();
        assert!(ambiguous.contains("More than one"), "{ambiguous}");
        assert!(!ambiguous.contains("12345678"), "{ambiguous}");
        assert!(
            matches!(unique_destination(&second.to_string(), read(candidates), || panic!("found")), Ok(Destination::Window(slot, id)) if slot == "other" && id == second)
        );
        let missing = unique_destination("missing", read(Vec::new()), || "why".into()).unwrap_err();
        assert_eq!(missing, "why");
    }

    /// A session no window here shows may be open in the device's own window,
    /// or nobody may have been able to ask. Only an answer without it says it
    /// is over.
    #[test]
    fn a_session_is_over_only_when_its_computer_says_so() {
        let session = TerminalId::new();
        let prefix = &session.to_string()[..8];
        assert_eq!(
            session_not_here(prefix, Some("devbox"), &[session], || {
                panic!("known already")
            }),
            "That session is open on devbox, but in no window on this computer."
        );
        let on_device = |running: Result<Vec<TerminalId>, String>| {
            session_not_here(prefix, Some("devbox"), &[], || running)
        };
        assert_eq!(
            on_device(Ok(vec![TerminalId::new(), session])),
            "That session is open on devbox, but in no window on this computer."
        );
        assert_eq!(
            on_device(Ok(vec![TerminalId::new()])),
            "That session is no longer open."
        );
        assert_eq!(
            on_device(Err("connection refused".into())),
            "Couldn't ask devbox whether that session is still open. Open the link again once devbox is connected."
        );
        let here = |running: Result<Vec<TerminalId>, String>| {
            session_not_here(prefix, None, &[], || running)
        };
        assert_eq!(
            here(Ok(vec![session])),
            "That session is still open, but no window shows it."
        );
        assert_eq!(
            here(Err("connection refused".into())),
            "Couldn't check whether that session is still open. Open the link again in a moment."
        );
    }

    fn closed_agent_chat(directory: &Path, session_id: Option<&str>) -> CardState {
        let mut session = crate::chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            directory.to_path_buf(),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        session.launch.session_id = session_id.map(str::to_owned);
        CardState {
            id: CardId::new(),
            generation: 1,
            title: "Finished agent".into(),
            width_fraction: 0.5,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: None,
                },
            },
            kind: CardKind::Chat(session),
        }
    }

    #[test]
    fn open_agent_tab_resumes_closed_agent_chats_from_window_memory_or_closed_agent() {
        let directory = tempfile::tempdir().unwrap();

        // Closed card still in durable.cards.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_agent_chat(directory.path(), Some("closed-card-session"));
        let agent_id = closed.id.to_string();
        Arc::make_mut(&mut app.durable).cards.push(closed);
        drop(app.open_agent_tab(&agent_id));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(session)
                        if session.launch.session_id.as_deref() == Some("closed-card-session")
                )
        }));

        // Closed card in recently_closed.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let recent = closed_agent_chat(directory.path(), Some("recent-closed-session"));
        let recent_id = recent.id.to_string();
        app.recently_closed.push((recent, None));
        drop(app.open_agent_tab(&recent_id));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(session)
                        if session.launch.session_id.as_deref() == Some("recent-closed-session")
                )
        }));

        // Closed agent in workspace_model.agents with a saved chat session.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        let CardKind::Chat(session) =
            closed_agent_chat(directory.path(), Some("closed-agent-session")).kind
        else {
            unreachable!()
        };
        agent.closed = true;
        agent.session = Some(crate::agent_execution::HostedSession::Chat(session));
        let prefix = agent.id.to_string();
        app.workspace_model.agents.push(agent);
        drop(app.open_agent_tab(&prefix));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("closed-agent-session")
                )
        }));
    }

    #[test]
    fn open_agent_tab_warns_clearly_when_closed_agent_has_no_saved_chat() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);

        let unstarted = closed_agent_chat(directory.path(), None);
        let unstarted_id = unstarted.id.to_string();
        Arc::make_mut(&mut app.durable).cards.push(unstarted);
        drop(app.open_agent_tab(&unstarted_id));
        let notice = app.status.take().expect("closed without chat warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
        assert!(!notice.message.contains("device"));

        drop(app.open_agent_tab(&crate::model::AgentId::new().to_string()));
        let missing = app.status.take().expect("unknown agent warns");
        assert_eq!(missing.severity, NoticeSeverity::Warning);
        assert_eq!(missing.message, AGENT_NOT_OPEN_OR_SAVED);
        assert!(!missing.message.contains("device"));
    }

    #[test]
    fn find_saved_agent_in_store_matches_closed_chat_by_agent_id() {
        use crate::persistence::{SnapshotBase, StateStore};

        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("window.sqlite3");
        let store = StateStore::open(&database, crate::model::BootId::new("agent-links")).unwrap();
        let closed = closed_agent_chat(directory.path(), Some("stored-agent-session"));
        let card_id = closed.id;
        let workspace = WorkspaceState {
            cards: [closed].into(),
            ..WorkspaceState::default()
        };
        store
            .save_workspace(
                &workspace,
                SnapshotBase {
                    workspace: 0,
                    cards: &Default::default(),
                },
            )
            .unwrap();

        let found = find_saved_agent_in_store(&store, &card_id.to_string()).unwrap();
        assert!(
            matches!(
                &found,
                Destination::Saved(entry)
                    if entry.card == card_id
                        && entry.session.launch.session_id.as_deref() == Some("stored-agent-session")
            ),
            "{found:?}"
        );
        let missing = find_saved_agent_in_store(&store, &crate::model::AgentId::new().to_string())
            .unwrap_err();
        assert_eq!(missing, AGENT_NOT_OPEN_OR_SAVED);
        assert_eq!(
            find_saved_agent_in_store(&store, "").unwrap_err(),
            AGENT_NOT_OPEN_OR_SAVED
        );
    }

    #[test]
    fn empty_agent_prefix_is_rejected_without_matching_anything() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let closed = closed_agent_chat(directory.path(), Some("unrelated-session"));
        Arc::make_mut(&mut app.durable).cards.push(closed);
        app.workspace_model
            .agents
            .push(crate::agent_execution::Agent::fixture_placed_in(
                crate::model::ChannelId::new(),
            ));
        let cards_before = app.durable.cards.len();

        assert!(app.try_open_agent_in_window("").is_some());
        let notice = app.status.take().expect("empty prefix warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(notice.message, AGENT_NOT_OPEN_OR_SAVED);
        assert_eq!(app.durable.cards.len(), cards_before);

        drop(app.open_agent_tab(""));
        let notice = app.status.take().expect("empty prefix warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(notice.message, AGENT_NOT_OPEN_OR_SAVED);
        assert!(app.chat_ui.session_links_sought.is_empty());
        assert_eq!(app.durable.cards.len(), cards_before);
    }

    #[test]
    fn open_agent_tab_handles_explicit_tombstone_for_open_agent() {
        let directory = tempfile::tempdir().unwrap();

        // Explicit tombstone without a saved session_id falls back to the
        // agent's own chat session when that has a saved session_id.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let tombstone = closed_agent_chat(directory.path(), None);
        let CardKind::Chat(mut live_session) =
            closed_agent_chat(directory.path(), Some("from-agent-session")).kind
        else {
            unreachable!()
        };
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        agent.id = crate::model::AgentId::from_uuid(tombstone.id.as_uuid());
        agent.session = Some(crate::agent_execution::HostedSession::Chat(
            live_session.clone(),
        ));
        let prefix = agent.id.to_string();
        Arc::make_mut(&mut app.durable).cards.push(tombstone);
        app.workspace_model.agents.push(agent);

        drop(app.open_agent_tab(&prefix));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("from-agent-session")
                )
        }));

        // When neither the tombstone nor the agent's session has a saved
        // session_id, warn clearly instead of silently stopping at the tombstone.
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let tombstone = closed_agent_chat(directory.path(), None);
        live_session.launch.session_id = None;
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        agent.id = crate::model::AgentId::from_uuid(tombstone.id.as_uuid());
        agent.session = Some(crate::agent_execution::HostedSession::Chat(live_session));
        let prefix = agent.id.to_string();
        Arc::make_mut(&mut app.durable).cards.push(tombstone);
        app.workspace_model.agents.push(agent);

        drop(app.open_agent_tab(&prefix));
        let notice = app.status.take().expect("tombstone without chat warns");
        assert_eq!(notice.severity, NoticeSeverity::Warning);
        assert_eq!(
            notice.message,
            "This agent's pane was closed in this window."
        );
    }

    #[test]
    fn open_agent_tab_falls_back_to_closed_agent_session_when_tombstone_lacks_one() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let tombstone = closed_agent_chat(directory.path(), None);
        let CardKind::Chat(closed_session) =
            closed_agent_chat(directory.path(), Some("from-closed-agent-session")).kind
        else {
            unreachable!()
        };
        let mut agent =
            crate::agent_execution::Agent::fixture_placed_in(crate::model::ChannelId::new());
        agent.id = crate::model::AgentId::from_uuid(tombstone.id.as_uuid());
        agent.closed = true;
        agent.session = Some(crate::agent_execution::HostedSession::Chat(closed_session));
        let prefix = agent.id.to_string();
        Arc::make_mut(&mut app.durable).cards.push(tombstone);
        app.workspace_model.agents.push(agent);

        drop(app.open_agent_tab(&prefix));
        assert!(app.status.is_none(), "{:?}", app.status);
        assert!(app.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(
                    &card.kind,
                    CardKind::Chat(chat)
                        if chat.launch.session_id.as_deref() == Some("from-closed-agent-session")
                )
        }));
    }
}
