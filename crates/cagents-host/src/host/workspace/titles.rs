//! Publishes the title of a channel's leftmost conversation, its first chat or
//! an agent in a terminal left of that, even with no open window.
use super::{apply_title, unavailable, writer};
use crate::{
    host::{
        service,
        state::{SharedHost, TerminalAgent},
    },
    model::{
        CardId, CardKind, ChannelId, ChannelTitleSource, TerminalId,
        agent_recovery::AgentProcessIdentity,
    },
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
    workspace_model::{ModelEdit, views::Scope},
};
use ChannelTitleSource::{Prompt, Provider};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::host) enum Target {
    Chat(TerminalId),
    Terminal(TerminalId),
    Channel(ChannelId),
}

#[derive(Clone)]
pub(in crate::host) struct Updates {
    pending: Arc<Mutex<BTreeSet<Target>>>,
    /// Set, with `pending`'s lock held, while a step works on what it took.
    #[cfg(test)]
    working: Arc<AtomicBool>,
    wake: crossbeam_channel::Sender<()>,
}

impl Updates {
    pub(in crate::host) fn offer(&self, target: Target) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(target);
        let _ = self.wake.try_send(());
    }

    /// Whether nothing offered is waiting or being worked on.
    #[cfg(test)]
    pub(in crate::host) fn idle(&self) -> bool {
        let pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.is_empty() && !self.working.load(Ordering::Acquire)
    }
}

pub(in crate::host) fn install(host: &SharedHost) {
    let Some(registry) = host.services().workspace_registry() else {
        return;
    };
    // A channel nobody has named takes its conversation's title when that
    // title changes or its chat becomes resident. Check each once at start
    // too, for one whose name was taken away while no title changed, as
    // schema 61 did to the main checkout's channels named only after their
    // branch. A resident chat names it from its conversation. A dormant one
    // is not revived for it: the channel takes the title its pane kept from
    // when the conversation was last shown, else its transcript's opening
    // prompt. A channel with no conversation stays unnamed.
    let unnamed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unnamed_channels()
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot list the channels awaiting a title");
            Vec::new()
        });
    if host.services().workspace_registry().is_none() {
        return;
    }
    let owner = Arc::downgrade(host);
    let pending = Arc::new(Mutex::new(
        unnamed
            .into_iter()
            .map(Target::Channel)
            .collect::<BTreeSet<_>>(),
    ));
    let waiting = !pending.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
    let work = pending.clone();
    let working = Arc::new(AtomicBool::new(false));
    let working_step = working.clone();
    let (wake, receive) = crossbeam_channel::bounded(1);
    // What each dormant conversation's transcript opening read this run, so
    // a channel's later view edits, or a retry, do not read it again.
    let mut openings = HashMap::new();
    let mut named = Named::new();
    if let Err(error) = service::spawn(
        "cagents-channel-titles",
        Duration::from_secs(1),
        move || {
            if receive.recv().is_err() {
                return service::Next::Stop;
            }
            let Some(host) = owner.upgrade() else {
                return service::Next::Stop;
            };
            let targets = {
                let mut pending = work.lock().unwrap_or_else(|p| p.into_inner());
                working_step.store(true, Ordering::Release);
                std::mem::take(&mut *pending)
            };
            let mut retry = Vec::new();
            let mut wait = Duration::from_millis(100);
            for target in targets {
                let outcome = refresh(&host, target, &mut named).and_then(|dormant| {
                    let Some(dormant) = dormant else {
                        return Ok(());
                    };
                    let opening = match &dormant.picked {
                        Some(picked) => crate::agent::muse::instead_of_own_name(
                            &dormant.launch,
                            picked,
                        )
                        .map(|title| {
                            stored_title(&title, dormant.launch.provider).unwrap_or_default()
                        }),
                        None => openings
                            .entry(dormant.key())
                            .or_insert_with(|| {
                                cagents_conversation_history::opening_name(&dormant.launch)
                            })
                            .clone(),
                    };
                    opening.map_or(Ok(()), |title| name_dormant(&host, &dormant, title))
                });
                if let Err(error) = outcome {
                    match error.code {
                        ProtocolErrorCode::QueueFull | ProtocolErrorCode::StoreBusy => {
                            if crate::terminal_ipc::says_disk_is_full(&error.message) {
                                wait = super::terminal_metadata::FULL_DISK_WAIT;
                            }
                            retry.push(target);
                        }
                        ProtocolErrorCode::InvalidRequest => {} // A newer source owns the name.
                        _ => {
                            tracing::warn!(?target, error = %error.message, "cannot refresh channel title")
                        }
                    }
                }
            }
            if !retry.is_empty() {
                std::thread::sleep(wait);
                if let Some(updates) = host.services().channel_titles() {
                    for target in retry {
                        updates.offer(target);
                    }
                }
            }
            working_step.store(false, Ordering::Release);
            service::Next::Continue
        },
    ) {
        tracing::error!(%error, "cannot start the channel title publisher");
        return;
    }
    if waiting {
        let _ = wake.try_send(());
    }
    host.services().set_channel_titles(Some(Updates {
        pending,
        #[cfg(test)]
        working,
        wake,
    }));
}

/// The agent in a terminal this run last named each channel after. Says whose
/// a name is once that agent left, was moved or began a conversation that has
/// none.
pub(super) type Named = HashMap<ChannelId, Giver>;

pub(super) struct Giver {
    card: CardId,
    process: Option<AgentProcessIdentity>,
    name: String,
}

/// Which of the agents in the terminals that lead a channel names it.
enum Lead {
    Names(CardId, String, ChannelTitleSource),
    /// The leading one may still be there, or has no new name yet.
    Keeps,
    /// The leading one's conversation metadata is busy; retry the refresh.
    Retry,
    Nobody,
}

/// Picks from `agents`, in pane order. `gave` says whether the agent in a
/// pane gave the channel the name it shows, which is not empty if `titled`.
fn lead(agents: Vec<(CardId, TerminalAgent)>, titled: bool, gave: impl Fn(CardId) -> bool) -> Lead {
    for (card, agent) in agents {
        match agent {
            TerminalAgent::Named(title, source) => return Lead::Names(card, title, source),
            TerminalAgent::Busy => return Lead::Retry,
            TerminalAgent::Unknown if titled => return Lead::Keeps,
            TerminalAgent::Unnamed if gave(card) => return Lead::Keeps,
            TerminalAgent::Absent | TerminalAgent::Unknown | TerminalAgent::Unnamed => {}
        }
    }
    Lead::Nobody
}

pub(super) fn refresh(
    host: &SharedHost,
    target: Target,
    named: &mut Named,
) -> Result<Option<Dormant>, ProtocolError> {
    let _control = host.control_gate().shared();
    let writer = writer(host)?;
    let mut registry = super::Registry::lock_syncing_late(&writer);
    let id = match target {
        Target::Channel(id) => id,
        Target::Chat(chat) => {
            let Some(id) = registry.title_channel_for_chat(chat).map_err(unavailable)? else {
                return Ok(None);
            };
            id
        }
        Target::Terminal(terminal) => {
            let Some(id) = registry
                .title_channel_for_terminal(terminal)
                .map_err(unavailable)?
            else {
                return Ok(None);
            };
            id
        }
    };
    let Some(channel) = registry.channel(id).map_err(unavailable)? else {
        return Ok(None);
    };
    if channel.title_source.is_given() && !channel.title.is_empty() {
        return Ok(None);
    }
    let (view, _) = registry
        .view_snapshot(&Scope::Channel(id))
        .map_err(unavailable)?;
    let Some(view) = view else {
        return Ok(None);
    };
    let console_fallbacks: HashMap<_, _> = view
        .terminals()
        .filter_map(|(card, session)| {
            let title = registry.console_agent_title(session).transpose()?;
            Some(title.map(|title| (card, title)))
        })
        .collect::<Result<_, _>>()
        .map_err(unavailable)?;
    let resolve_terminal = |card: CardId, agent: TerminalAgent, allow_unknown: bool| match agent {
        TerminalAgent::Unnamed => console_fallbacks
            .get(&card)
            .cloned()
            .map_or(TerminalAgent::Unnamed, |title| {
                TerminalAgent::Named(title, Prompt)
            }),
        TerminalAgent::Unknown if allow_unknown => console_fallbacks
            .get(&card)
            .cloned()
            .map_or(TerminalAgent::Unknown, |title| {
                TerminalAgent::Named(title, Prompt)
            }),
        other => other,
    };
    let (agents, processes, still_said, busy_trailing) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_shutting_down() {
            return Ok(None);
        }
        let agents: Vec<_> = view
            .leading_terminals()
            .map(|(card, session)| {
                (
                    card,
                    resolve_terminal(
                        card,
                        state.terminal_agent(session),
                        channel.title.is_empty(),
                    ),
                )
            })
            .collect();
        let processes: HashMap<_, _> = view
            .leading_terminals()
            .filter_map(|(card, session)| {
                let process = state.terminals.get(&session.id)?.last_agent?;
                Some((card, process))
            })
            .collect();
        let mut still_said = false;
        let mut busy_trailing = false;
        for (card, session) in view.terminals() {
            match resolve_terminal(card, state.terminal_agent(session), true) {
                TerminalAgent::Named(title, _) if title == channel.title => {
                    still_said = true;
                }
                TerminalAgent::Busy => busy_trailing = true,
                _ => {}
            }
        }
        (agents, processes, still_said, busy_trailing)
    };
    let last = named.get(&id).filter(|giver| giver.name == channel.title);
    // Where no terminal agent leads now, whether one gave the name shown. The
    // chat's then takes its place, whatever its source.
    let replaces = !channel.title.is_empty() && (last.is_some() || still_said);
    let gave = |card: CardId| match last {
        // Another agent since in that pane gave it nothing.
        Some(giver) => {
            giver.card == card
                && giver
                    .process
                    .zip(processes.get(&card).copied())
                    .is_none_or(|(then, now)| then == now)
        }
        // Not named by a terminal since the daemon started: a pane keeps what
        // its agent was last called.
        None => view.panes.iter().any(|pane| {
            pane.id == card
                && crate::workspace_model::channel_title(&pane.title).is_some_and(|mut title| {
                    // As an earlier version saved it, with marks the
                    // channel's own title is read without.
                    crate::workspace_model::tidy_channel_title(&mut title, channel.title_source);
                    title == channel.title
                })
        }),
    };
    match lead(agents, !channel.title.is_empty(), gave) {
        Lead::Names(card, title, source) => {
            // A name the provider withdrew stays until the agent titles its
            // terminal anew: the title there now may be from before.
            let retitled = matches!(target, Target::Terminal(terminal) | Target::Chat(terminal)
                if view.terminals().any(|(pane, session)| pane == card && session.id == terminal));
            if source == Prompt && channel.title_source == Provider && !retitled && gave(card) {
                return Ok(None);
            }
            name_from_terminal(
                host,
                &mut registry,
                &channel,
                view.revision,
                (card, &title, source),
            )?;
            let process = processes.get(&card).copied();
            named.insert(
                id,
                Giver {
                    card,
                    process,
                    name: title,
                },
            );
            return Ok(None);
        }
        Lead::Keeps => return Ok(None),
        Lead::Retry => {
            return Err(ProtocolError::new(
                ProtocolErrorCode::QueueFull,
                "Conversation metadata is busy; retry the channel title refresh",
                true,
            ));
        }
        Lead::Nobody
            if last.is_none() && !still_said && !channel.title.is_empty() && busy_trailing =>
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::QueueFull,
                "Conversation metadata is busy; retry the channel title refresh",
                true,
            ));
        }
        Lead::Nobody => {}
    }
    let Some(card) = view.primary_chat() else {
        return Ok(None);
    };
    let Some(pane) = view.panes.iter().find(|pane| pane.id == card) else {
        return Ok(None);
    };
    let CardKind::Chat(expected) = &pane.kind else {
        return Ok(None);
    };
    if let Target::Chat(chat) = target
        && expected.id != chat
    {
        return Ok(None);
    }
    let naming = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_shutting_down() {
            return Ok(None);
        }
        if state.chats.contains_key(&expected.id) {
            Some(state.title_conversation(expected)?)
        } else {
            None
        }
    };
    let Some(naming) = naming else {
        // A dormant conversation names only a channel that shows no name:
        // what it last said may be older than a title the channel has. A
        // name Muse picked at random is one the channel should not have.
        let muse = expected.launch.provider == crate::agent::Provider::Muse;
        let picked = (muse && channel.title_source == Provider && !channel.title.is_empty())
            .then(|| channel.title.clone());
        if !channel.title.is_empty() && picked.is_none() {
            return Ok(None);
        }
        // The pane's title is its conversation's only while the channel's
        // empty name is a given one, as schema 61 or a person clearing it
        // left it. Replacing the primary conversation clears an inferred name
        // to an empty inferred one, and the pane keeps the previous
        // conversation's title until the new one is named. A managed agent's
        // pane is titled after the agent, not its conversation, and what a
        // Muse pane keeps may be the name Muse picked.
        if channel.title_source.is_given()
            && !muse
            && !registry.is_agent_card(card).map_err(unavailable)?
            && let Some(title) = stored_title(&pane.title, expected.launch.provider)
        {
            suggest_dormant(
                host,
                &mut registry,
                (id, card, view.revision),
                title,
                None,
                false,
            )?;
            return Ok(None);
        }
        return Ok(expected
            .launch
            .session_id
            .clone()
            .filter(|_| expected.launch.provider != crate::agent::Provider::Omp)
            .map(|conversation| Dormant {
                channel: id,
                card,
                launch: expected.launch.clone(),
                conversation,
                picked,
            }));
    };
    let replacing_provider = channel.title_source == Provider && naming.provider_cleared;
    let (title, source) = match naming.title() {
        Some(title) => title,
        // A name a terminal's agent gave is not this chat's to take away.
        None if replacing_provider && !replaces => (String::new(), Prompt),
        None => return Ok(None),
    };
    if channel.title == title && channel.title_source == source {
        // Now the chat's own name.
        named.remove(&id);
        return Ok(None);
    }
    if (!replacing_provider
        && !replaces
        && !channel.title_source.accepts_refresh(&channel.title, source))
        || (!replacing_provider
            && source == Prompt
            && naming
                .opening
                .as_ref()
                .is_some_and(crate::chat::OpeningTitle::provisional)
            && !channel.title.is_empty()
            && !crate::workspace_model::image_placeholder_prompt(&channel.title))
    {
        return Ok(None);
    }
    let edit = ModelEdit::SuggestConversationTitle {
        id,
        card,
        expected_revision: view.revision,
        title,
        source,
    };
    let applied = apply_title(host, &mut registry, &edit, replaces, false)?;
    named.remove(&id);
    if applied.changed {
        host.announce_model_edit(0, applied.receipt.sequence, &edit, &applied.receipt.effects);
    }
    Ok(None)
}

/// Names a channel after the agent in the terminal `card`, which leads it.
/// The channel follows that agent, so its name replaces any automatic one.
fn name_from_terminal(
    host: &SharedHost,
    registry: &mut super::Registry,
    channel: &crate::workspace_model::ModelChannel,
    expected_revision: u64,
    (card, title, source): (CardId, &str, ChannelTitleSource),
) -> Result<(), ProtocolError> {
    if channel.title == title && channel.title_source == source {
        return Ok(());
    }
    let edit = ModelEdit::SuggestConversationTitle {
        id: channel.id,
        card,
        expected_revision,
        title: title.to_owned(),
        source,
    };
    // The commit checks the view's revision, and with it that this terminal
    // still leads the channel.
    let applied = registry
        .apply_title_delta(&edit, false, |_| {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.is_shutting_down() {
                return Err(super::TitleAdmission(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "The daemon is shutting down",
                    false,
                )));
            }
            Ok::<_, super::TitleAdmission>((state, true))
        })
        .map_err(|error| error.0)?;
    if applied.changed {
        host.announce_model_edit(0, applied.receipt.sequence, &edit, &applied.receipt.effects);
    }
    Ok(())
}

/// An unnamed channel whose primary conversation is not resident and whose
/// pane keeps no title of it: its transcript's opening may name it.
#[derive(Debug)]
pub(in crate::host) struct Dormant {
    channel: ChannelId,
    card: CardId,
    launch: crate::chat::Launch,
    conversation: String,
    /// The channel's name, where Muse may have picked it.
    picked: Option<String>,
}

impl Dormant {
    /// The conversation it reads, which is read once a run.
    fn key(&self) -> (ChannelId, String) {
        (self.channel, self.conversation.clone())
    }

    /// The same pane, as if it had held `conversation` when it was found.
    #[cfg(test)]
    pub(in crate::host) fn of_conversation(mut self, conversation: &str) -> Self {
        conversation.clone_into(&mut self.conversation);
        self
    }
}

/// The title a window last showed for a chat pane, which it keeps as the
/// pane's own title while the conversation is resident in it. A provider's
/// placeholder, the window's fallback names for an agent's pane, a prompt that
/// was only an image, or the line cagents heads another chat's message with,
/// names nothing.
fn stored_title(title: &str, provider: crate::agent::Provider) -> Option<String> {
    crate::workspace_model::channel_title(title).filter(|title| {
        ![
            provider.chat_title(),
            provider.label(),
            "Agent",
            "Automation",
        ]
        .contains(&title.as_str())
            && !crate::update::source_inspection::is_untitled(title, true)
            && !crate::workspace_model::image_placeholder_prompt(title)
            && !crate::agent_execution::mailbox::opens_with_heading(title)
    })
}

/// Names the channel from `title`, the opening of a conversation found
/// [`Dormant`], read from its transcript's head as a window names one whose
/// loaded history starts after its first prompt. The read happened outside
/// every lock, so this names the channel only while it still shows no name
/// and the same conversation is still its primary one, at whatever revision
/// its view has reached since.
pub(super) fn name_dormant(
    host: &SharedHost,
    dormant: &Dormant,
    title: String,
) -> Result<(), ProtocolError> {
    let _control = host.control_gate().shared();
    let writer = writer(host)?;
    let mut registry = super::Registry::lock_syncing_late(&writer);
    if registry
        .channel(dormant.channel)
        .map_err(unavailable)?
        .is_none_or(|channel| match &dormant.picked {
            Some(picked) => channel.title_source != Provider || channel.title != *picked,
            None => !channel.title.is_empty(),
        })
    {
        return Ok(());
    }
    let (view, _) = registry
        .view_snapshot(&Scope::Channel(dormant.channel))
        .map_err(unavailable)?;
    let Some(view) = view.filter(|view| {
        view.primary_chat() == Some(dormant.card)
            && view.panes.iter().any(|pane| {
                pane.id == dormant.card
                    && matches!(&pane.kind, CardKind::Chat(session)
                        if session.launch.session_id.as_deref() == Some(&dormant.conversation))
            })
    }) else {
        // The edit that changed it offered the channel again.
        return Ok(());
    };
    suggest_dormant(
        host,
        &mut registry,
        (dormant.channel, dormant.card, view.revision),
        title,
        Some(&dormant.conversation),
        dormant.picked.is_some(),
    )
}

/// Suggests `title` from the channel's primary conversation while it is not
/// resident. The title is a prompt's, the least of the automatic sources, so
/// the conversation's own naming replaces it once its chat is resident. The
/// commit is refused if the view changed, the chat became resident, the pane
/// now holds another conversation than `conversation`, or the daemon is
/// shutting down. Only with `replaces_provider`, for a name the provider's
/// title should not have given, does it take the place of one, and may the
/// title be empty.
fn suggest_dormant(
    host: &SharedHost,
    registry: &mut super::Registry,
    (id, card, expected_revision): (ChannelId, CardId, u64),
    title: String,
    conversation: Option<&str>,
    replaces_provider: bool,
) -> Result<(), ProtocolError> {
    let edit = ModelEdit::SuggestConversationTitle {
        id,
        card,
        expected_revision,
        title,
        source: Prompt,
    };
    let applied = registry
        .apply_title_delta(&edit, false, |sql| {
            let expected = super::Registry::title_conversation_at(sql, id, card, expected_revision)
                .map_err(super::TitleAdmission::from)?;
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.is_shutting_down()
                || state.chats.contains_key(&expected.chat.id)
                || conversation.is_some_and(|conversation| {
                    expected.chat.launch.session_id.as_deref() != Some(conversation)
                })
            {
                return Err(super::TitleAdmission(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "The channel's conversation became resident or changed",
                    false,
                )));
            }
            Ok::<_, super::TitleAdmission>((state, replaces_provider))
        })
        .map_err(|error| error.0)?;
    if applied.changed {
        host.announce_model_edit(0, applied.receipt.sequence, &edit, &applied.receipt.effects);
    }
    Ok(())
}
