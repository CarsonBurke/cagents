//! The sandbox setting each launch of an agent starts it with. The registry
//! keeps it with the agent. One without it, as an earlier version accepted
//! them, gets it here, from the sessions that led to it, at its next launch.

use super::{Authority, SharedHost, SharedRegistry, registry};
use crate::{
    agent::{
        Provider,
        antigravity::{names_sandbox, permission_insertion_index},
    },
    agent_execution::{
        Agent, HostedSession, Lineage, Origin,
        permission::{Ceiling, KeepsSandbox, antigravity_launch_sandboxed},
    },
    chat::{DeliveryKind, Item, ItemContent, Role},
    host::{
        device_trust,
        model::{Led, Sandbox, started_by_person},
    },
    model::{AgentId, LaunchRecipe, TerminalId, TerminalSession},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};
use std::collections::BTreeSet;

/// The row that says why a chat runs in the sandbox. A chat has one, whichever
/// process shows it.
const NOTICE: &str = "cagents-assumed-sandbox";

/// What a caller settles of an agent it starts from `origin` under
/// `ceiling`. A person leaves the sandbox to the provider's own settings, and
/// an agent passes on its own; nothing is settled of that when what started
/// that one can't be read now.
pub(in crate::host) fn asked(
    host: &SharedHost,
    authority: &Authority,
    origin: &Origin,
    ceiling: Option<&Ceiling>,
) -> Result<Led, String> {
    let led = |sandbox, within_lead| Led {
        sandbox,
        within_lead: Some(within_lead),
    };
    let (Some(ceiling), Origin::Child { parent }) = (ceiling, origin) else {
        return Ok(led(Some(Sandbox::Unset), false));
    };
    // What led to a linked computer's session is recorded there.
    let here = device_trust::peer_origin(host, authority).is_none();
    let kept = ceiling.keeps_sandbox();
    if kept == KeepsSandbox::Yes {
        return Ok(led(Some(Sandbox::On), here));
    }
    if !here {
        return Ok(led(Some(Sandbox::Unset), false));
    }
    let registry = registry(host)?;
    let (sandbox, certain) = of_lead(
        &registry,
        *parent,
        kept == KeepsSandbox::No,
        by_person(host).as_ref(),
    )?;
    Ok(led(certain.then_some(sandbox), true))
}

/// The agents a person gave their task, whichever session they did it from.
pub(super) fn by_person(host: &SharedHost) -> Option<BTreeSet<AgentId>> {
    host.services()
        .work()
        .and_then(|work| work.agents_handed_over())
}

/// The setting of an agent that `lead` started, and whether it is certain;
/// see [`Registry::sandbox_leads`](crate::host::model::Registry::sandbox_leads).
fn of_lead(
    registry: &SharedRegistry,
    lead: Lineage,
    known: bool,
    by_person: Option<&BTreeSet<AgentId>>,
) -> Result<(Sandbox, bool), String> {
    let leads = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .sandbox_leads(lead, known, by_person)?;
    if leads.sandboxed {
        return Ok((Sandbox::On, !leads.unsure));
    }
    // Account settings are read without the registry.
    let sandboxed = leads.sessions.iter().map(sandboxed).collect::<Vec<_>>();
    Ok(if sandboxed.contains(&Some(true)) {
        (Sandbox::On, !leads.unsure)
    } else if leads.complete && !sandboxed.contains(&None) {
        (Sandbox::Unset, true)
    } else {
        (Sandbox::Assumed, !leads.unsure)
    })
}

/// The setting `agent` is about to start `recipe` with, kept from then on.
fn settle(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    recipe: &LaunchRecipe,
) -> Result<Sandbox, String> {
    let kept = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_sandbox(agent.id)?;
    if let Some(kept) = kept {
        return Ok(kept);
    }
    let handed_over = by_person(host);
    let by_person = started_by_person(agent, handed_over.as_ref());
    let (sandbox, certain) = match agent.origin {
        Origin::Child { parent } if by_person != Some(true) => {
            let (sandbox, certain) = of_lead(registry, parent, false, handed_over.as_ref())?;
            // It has started in the sandbox before, so nothing is assumed.
            if sandbox == Sandbox::Assumed
                && agent.session.is_some()
                && names_sandbox(&recipe.arguments)
            {
                (Sandbox::On, certain)
            } else {
                (sandbox, certain)
            }
        }
        _ => (Sandbox::Unset, true),
    };
    if sandbox == Sandbox::Unset || (certain && by_person.is_some()) {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keep_agent_sandbox(agent.id, sandbox)?;
    }
    Ok(sandbox)
}

/// Starts `recipe`, an Antigravity process of `agent`, in the sandbox where
/// that is the agent's setting. Returns whether its chat says why, with
/// [`notice`].
pub(super) fn keep_for(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    recipe: &mut LaunchRecipe,
) -> Result<bool, String> {
    let sandbox = settle(host, registry, agent, recipe)?;
    if sandbox != Sandbox::Unset && !names_sandbox(&recipe.arguments) {
        let index = permission_insertion_index(&recipe.arguments);
        recipe.arguments.insert(index, "--sandbox".into());
    }
    Ok(sandbox == Sandbox::Assumed)
}

/// [`keep_for`] the agent that the first of `sessions` with one belongs to,
/// or else the one another agent started in the provider's `conversation`,
/// closed or not: reopening a conversation doesn't take it out of the sandbox.
/// Nothing starts while the registry, which knows the setting, can't be read.
pub(in crate::host) fn keep(
    host: &SharedHost,
    sessions: impl IntoIterator<Item = TerminalId>,
    conversation: Option<&str>,
    recipe: &mut LaunchRecipe,
) -> Result<bool, String> {
    let registry = registry(host)?;
    let agent = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut agent = None;
        for session in sessions {
            agent = registry.agent_of_session(session)?;
            if agent.is_some() {
                break;
            }
        }
        match (agent, conversation) {
            (None, Some(conversation)) => {
                registry.open_or_closed_agent_started_with(conversation)?
            }
            (agent, _) => agent,
        }
    };
    agent.map_or(Ok(false), |agent| keep_for(host, &registry, &agent, recipe))
}

/// Refuses a copy of the conversation of `chat` that would leave the sandbox
/// this one is in. A copy is launched as its chat was, and of an agent that an
/// earlier version accepted only the registry knows the setting.
pub(in crate::host) fn stays_with_copy(
    host: &SharedHost,
    chat: TerminalId,
) -> Result<(), ProtocolError> {
    let launch = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .chats
            .get(&chat)
            .map(|record| record.current_session().launch)
    };
    let Some(mut launch) = launch.filter(|launch| !names_sandbox(&launch.recipe.arguments)) else {
        return Ok(());
    };
    let conversation = launch.session_id.as_deref();
    keep(host, [chat], conversation, &mut launch.recipe)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, error, true))?;
    if names_sandbox(&launch.recipe.arguments) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "This chat runs in Antigravity’s sandbox, and a copy of it wouldn’t.",
            false,
        ));
    }
    Ok(())
}

/// What the terminal `session` runs in place of its own recipe: `execution`,
/// or either of them with the sandbox setting of the agent it belongs to.
pub(in crate::host) fn terminal_recipe(
    host: &SharedHost,
    session: &TerminalSession,
    execution: Option<LaunchRecipe>,
) -> Result<Option<LaunchRecipe>, ProtocolError> {
    let recipe = execution.as_ref().unwrap_or(&session.launch);
    if Provider::from_program(&recipe.program) != Some(Provider::Antigravity) {
        return Ok(execution);
    }
    let conversation = crate::upgrade::exact_conversation(recipe).map(|(_, id)| id.to_string());
    let sessions = [
        Some(session.id),
        session.predecessor,
        session.recovery_origin,
    ];
    let mut kept = recipe.clone();
    keep(
        host,
        sessions.into_iter().flatten(),
        conversation.as_deref(),
        &mut kept,
    )
    .map_err(|error| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, error, true))?;
    if kept == *recipe {
        return Ok(execution);
    }
    // A terminal runs another recipe than its own only to resume a conversation.
    if conversation.is_none() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "This agent runs in Antigravity’s sandbox, which a terminal can use only \
             once the agent has a conversation to go on with. Open it as a chat",
            false,
        ));
    }
    Ok(Some(kept))
}

/// Whether the agents `session` starts keep to its sandbox, or `None` when its
/// settings can't be read.
fn sandboxed(session: &HostedSession) -> Option<bool> {
    let (provider, recipe, arguments) = match session {
        HostedSession::Chat(session) => {
            let recipe = &session.launch.recipe;
            (session.launch.provider, recipe, recipe.arguments.as_slice())
        }
        HostedSession::Terminal(session) => match Provider::launched(&session.launch) {
            Some((provider, arguments)) => (provider, &session.launch, arguments),
            None => return Some(false),
        },
    };
    if provider == Provider::Antigravity {
        antigravity_launch_sandboxed(recipe, arguments)
    } else {
        Some(false)
    }
}

/// The row that tells the person why a chat's agent starts in the sandbox,
/// where that is only because its lead's setting can't be told.
pub(in crate::host) fn notice() -> Item {
    Item {
        id: NOTICE.into(),
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Started in Antigravity’s sandbox".into(),
            body: "An agent keeps the sandbox setting of the agent that started it. cagents \
                   couldn’t tell whether one started this, or its setting, so this one runs in \
                   the sandbox. A new agent you start yourself uses your own Antigravity settings."
                .into(),
        },
        started_at: None,
        at: None,
    }
}
