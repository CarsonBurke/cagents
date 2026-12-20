//! An owner changes its agent's model, reasoning effort or fast mode between
//! runs, through the same chat commands the person's model picker sends, so
//! the agent's chat pane shows the change as it would the person's.

use super::{
    HostedSession, NEW_WORK_HELD, NO_LIVE_PROVIDER, Provider, SharedHost, agent_gate, live_chat,
    mailbox, provider, registry, resume, start_gate, status,
};
use crate::{
    agent_execution::{AppliedSettings, Authority, Settings},
    chat::{self, Command},
    model::AgentId,
};
use std::time::{Duration, Instant};

/// How long a conversation that is still starting gets to become ready, and
/// a provider to confirm what it was asked, before the reply goes without it.
const READY: Duration = Duration::from_secs(5);
const CONFIRM: Duration = Duration::from_secs(3);

/// Every agent `agent spawn` starts runs its provider natively, whether its
/// pane is a chat or a console terminal, so only an agent recorded before
/// that, whose provider runs inside a terminal, has no chat to change.
pub(super) const TERMINAL: &str = "This agent's provider runs inside a terminal, where cagents can't change its model, effort or fast mode. Spawn a new agent with --model and --reasoning-effort instead";
pub(super) const TAKEN_OVER: &str = "A person took this agent over; its controls are theirs";

/// Applies `settings` to the conversation of `id`, which `authority` must
/// own, reopening it first when its provider has stopped. Each provider
/// applies them from its next turn; a turn under way is the provider's.
pub(in crate::host) fn change(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
    settings: Settings,
) -> Result<AppliedSettings, String> {
    settings.validate()?;
    // Ownership first, as `control` checks it, so a caller learns nothing
    // about an agent it does not own.
    let (agent, _) = status(host, authority, id)?;
    changeable(&agent)?;
    let registry = registry(host)?;
    if registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_is_interactive(id)?
    {
        return Err(TAKEN_OVER.into());
    }
    // No prompt starts, or reopens the conversation, while the settings
    // change, so a prompt sent after this reply runs under them.
    let gate = start_gate(host, id);
    let starting = gate.lock().unwrap_or_else(|p| p.into_inner());
    // A prompt that finished while this waited for the gate may have closed
    // the agent or reopened its conversation under another session.
    let (agent, _) = status(host, authority, id)?;
    let session = changeable(&agent)?;
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_availability(session.id)
        == crate::host::chat::Availability::Retiring
    {
        return Err(
            "The agent's provider is stopping while idle; change its settings once it has".into(),
        );
    }
    let (session, reopened) = match provider(host, &registry, &agent, false)? {
        // Reopening starts a provider, which an update holds back.
        Some(Provider::Gone(_)) if mailbox::defers_for_update(host) => {
            return Err(NEW_WORK_HELD.into());
        }
        Some(Provider::Gone(source)) => (resume(host, &registry, &agent, &source)?, true),
        _ => (session.clone(), false),
    };
    let handle = live_chat(host, &session).ok_or(NO_LIVE_PROVIDER)?;
    let snapshot = ready_snapshot(&handle)?;
    let commands = commands(agent.spec.provider, &snapshot, &settings)?;
    {
        let gate = agent_gate(host, id);
        let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
        // A person may have taken the agent over while it reopened.
        if registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_is_interactive(id)?
        {
            return Err(TAKEN_OVER.into());
        }
        for command in &commands {
            handle.command(command.clone())?;
        }
    }
    drop(starting);
    Ok(applied(&handle, &commands, reopened))
}

/// The chat session of an agent whose settings can change, or why they can't.
fn changeable(agent: &crate::agent_execution::Agent) -> Result<&chat::Session, String> {
    if agent.closed {
        return Err("The agent is closed".into());
    }
    match &agent.session {
        Some(HostedSession::Chat(session)) => Ok(session),
        Some(HostedSession::Terminal(_)) => Err(TERMINAL.into()),
        None => Err(
            "The agent's conversation has not started yet; change its settings once it has".into(),
        ),
    }
}

/// The conversation's snapshot once its provider is ready to take a
/// setting, which it can only check against the models it has listed.
fn ready_snapshot(handle: &chat::runtime::Handle) -> Result<chat::Snapshot, String> {
    let deadline = Instant::now() + READY;
    loop {
        let snapshot = handle.snapshot(None).ok_or(NO_LIVE_PROVIDER)?;
        if snapshot.exited || handle.is_completed() {
            return Err(NO_LIVE_PROVIDER.into());
        }
        if snapshot.ready {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(
                "The agent's provider is still starting; change its settings once it is ready"
                    .into(),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The chat commands that make `snapshot`'s conversation take `settings`,
/// in the order its provider accepts them, or why it can't. They are the
/// picker's own: a model keeps the effort chosen when it offers that effort,
/// and an effort alone is the current model's.
pub(super) fn commands(
    provider: crate::agent::Provider,
    snapshot: &chat::Snapshot,
    settings: &Settings,
) -> Result<Vec<Command>, String> {
    let label = provider.label();
    if snapshot.read_only_reason.is_some() {
        return Err("The agent's conversation is read-only, so its settings can't change".into());
    }
    let mut commands = Vec::new();
    // Off first: a provider may refuse a model its fast mode doesn't serve.
    if settings.fast == Some(false) {
        commands.push(Command::SetFastMode { enabled: false });
    }
    if settings.model.is_some() || settings.reasoning_effort.is_some() {
        if !snapshot.capabilities.model_selection {
            return Err(format!(
                "{label} doesn't let cagents change this conversation's model or effort"
            ));
        }
        let choices = || {
            snapshot
                .models
                .iter()
                .map(|model| match model.label == model.id {
                    true => model.id.clone(),
                    false => format!("{} ({})", model.id, model.label),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let model = match &settings.model {
            Some(id) => snapshot
                .models
                .iter()
                .find(|model| &model.id == id)
                .ok_or_else(|| {
                    format!(
                        "{label} doesn't offer the model {id:?}. Choose one of: {}",
                        choices()
                    )
                })?,
            // The listed default where none has been chosen, as the picker
            // shows it.
            None => {
                let current = snapshot.selected_model.as_deref().unwrap_or("default");
                snapshot
                    .models
                    .iter()
                    .find(|model| model.id == current)
                    .ok_or_else(|| {
                        format!(
                            "{label} no longer lists the agent's model {current:?}, so name the model with the effort. Choose one of: {}",
                            choices()
                        )
                    })?
            }
        };
        let reasoning = match &settings.reasoning_effort {
            Some(effort) if model.reasoning.contains(effort) => Some(effort.clone()),
            Some(effort) if model.reasoning.is_empty() => {
                return Err(format!(
                    "{label}'s model {:?} has no reasoning effort to set, so {effort:?} can't apply",
                    model.id
                ));
            }
            Some(effort) => {
                return Err(format!(
                    "{label}'s model {:?} doesn't offer the effort {effort:?}. Choose one of: {}",
                    model.id,
                    model.reasoning.join(", ")
                ));
            }
            None => snapshot
                .reasoning
                .clone()
                .filter(|reasoning| model.reasoning.contains(reasoning)),
        };
        commands.push(Command::SetModel {
            model: model.id.clone(),
            reasoning,
        });
    }
    if settings.fast == Some(true) {
        // A new model's fast mode is the provider's to judge once it has it.
        if settings.model.is_none() {
            if !snapshot.capabilities.fast_mode {
                return Err(format!(
                    "{label} has no fast mode for this conversation's model"
                ));
            }
            if let Some(reason) = snapshot
                .fast_mode
                .as_ref()
                .filter(|mode| !mode.changeable())
                .and_then(chat::FastMode::unavailable_reason)
            {
                return Err(reason);
            }
        }
        commands.push(Command::SetFastMode { enabled: true });
    } else if settings.fast == Some(false) && !snapshot.capabilities.fast_mode {
        // Nothing to turn off, and nothing for the provider to refuse.
        commands.retain(|command| !matches!(command, Command::SetFastMode { .. }));
    }
    Ok(commands)
}

/// What the conversation reports once it confirms `commands`, or after
/// [`CONFIRM`] when its provider confirms them only with its next turn.
fn applied(
    handle: &chat::runtime::Handle,
    commands: &[Command],
    reopened: bool,
) -> AppliedSettings {
    let shows = |snapshot: &chat::Snapshot| {
        commands.iter().all(|command| match command {
            Command::SetModel { model, reasoning } => {
                // The provider keeps or resets the effort itself when none
                // was named for the new model.
                snapshot.selected_model.as_ref() == Some(model)
                    && (reasoning.is_none() || &snapshot.reasoning == reasoning)
            }
            Command::SetFastMode { enabled } => snapshot
                .fast_mode
                .as_ref()
                .is_some_and(|mode| mode.enabled() == *enabled),
            _ => true,
        })
    };
    let deadline = Instant::now() + CONFIRM;
    let mut snapshot = handle.snapshot(None);
    while let Some(current) = &snapshot
        && !shows(current)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
        snapshot = handle.snapshot(None);
    }
    let confirmed = snapshot.as_ref().is_some_and(shows);
    let snapshot = snapshot.unwrap_or_default();
    AppliedSettings {
        model: snapshot.selected_model,
        reasoning_effort: snapshot.reasoning,
        fast: snapshot.fast_mode.as_ref().map(chat::FastMode::enabled),
        confirmed,
        reopened,
        busy: snapshot.busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;

    fn snapshot() -> chat::Snapshot {
        let model = |id: &str, label: &str, reasoning: &[&str]| chat::Model {
            id: id.into(),
            label: label.into(),
            reasoning: reasoning.iter().map(|level| (*level).into()).collect(),
        };
        let mut snapshot = chat::Snapshot {
            models: vec![
                model("default", "Default (Sonnet)", &["low", "medium", "high"]),
                model("opus", "Opus", &["low", "medium", "high", "xhigh"]),
                model("haiku", "Haiku", &[]),
            ],
            selected_model: Some("opus".into()),
            reasoning: Some("high".into()),
            fast_mode: Some(chat::FastMode::default()),
            ..chat::Snapshot::default()
        };
        snapshot.capabilities.model_selection = true;
        snapshot.capabilities.fast_mode = true;
        snapshot
    }

    fn settings(model: Option<&str>, effort: Option<&str>, fast: Option<bool>) -> Settings {
        Settings {
            model: model.map(Into::into),
            reasoning_effort: effort.map(Into::into),
            fast,
        }
    }

    fn set(model: &str, reasoning: Option<&str>) -> Command {
        Command::SetModel {
            model: model.into(),
            reasoning: reasoning.map(Into::into),
        }
    }

    #[test]
    fn a_model_keeps_the_chosen_effort_only_where_it_offers_it() {
        let snapshot = snapshot();
        let commands = |model| {
            commands(
                Provider::Claude,
                &snapshot,
                &settings(Some(model), None, None),
            )
        };
        assert_eq!(commands("default").unwrap(), [set("default", Some("high"))]);
        assert_eq!(commands("haiku").unwrap(), [set("haiku", None)]);
    }

    #[test]
    fn an_effort_alone_is_the_current_model_s() {
        let mut snapshot = snapshot();
        let effort = settings(None, Some("xhigh"), None);
        assert_eq!(
            commands(Provider::Claude, &snapshot, &effort).unwrap(),
            [set("opus", Some("xhigh"))]
        );
        // With none chosen, the listed default is the model the picker shows.
        snapshot.selected_model = None;
        let error = commands(Provider::Claude, &snapshot, &effort).unwrap_err();
        assert_eq!(
            error,
            "Claude Code's model \"default\" doesn't offer the effort \"xhigh\". Choose one of: low, medium, high"
        );
        assert_eq!(
            commands(
                Provider::Claude,
                &snapshot,
                &settings(None, Some("low"), None)
            )
            .unwrap(),
            [set("default", Some("low"))]
        );
    }

    #[test]
    fn a_model_the_provider_does_not_offer_is_refused_with_its_choices() {
        let error = commands(
            Provider::Claude,
            &snapshot(),
            &settings(Some("gpt-5"), Some("high"), None),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "Claude Code doesn't offer the model \"gpt-5\". Choose one of: default (Default (Sonnet)), opus (Opus), haiku (Haiku)"
        );
        let error = commands(
            Provider::Claude,
            &snapshot(),
            &settings(Some("haiku"), Some("low"), None),
        )
        .unwrap_err();
        assert!(error.contains("has no reasoning effort to set"), "{error}");
    }

    #[test]
    fn fast_mode_goes_off_before_and_on_after_a_model() {
        let snapshot = snapshot();
        assert_eq!(
            commands(
                Provider::Codex,
                &snapshot,
                &settings(Some("opus"), None, Some(false))
            )
            .unwrap(),
            [
                Command::SetFastMode { enabled: false },
                set("opus", Some("high"))
            ]
        );
        assert_eq!(
            commands(
                Provider::Codex,
                &snapshot,
                &settings(Some("default"), None, Some(true))
            )
            .unwrap(),
            [
                set("default", Some("high")),
                Command::SetFastMode { enabled: true }
            ]
        );
    }

    #[test]
    fn a_conversation_without_the_control_refuses_it() {
        let mut snapshot = snapshot();
        snapshot.capabilities.fast_mode = false;
        let error = commands(
            Provider::Codex,
            &snapshot,
            &settings(None, None, Some(true)),
        )
        .unwrap_err();
        assert!(error.contains("has no fast mode"), "{error}");
        // Turning off what isn't there asks nothing.
        assert!(
            commands(
                Provider::Codex,
                &snapshot,
                &settings(None, None, Some(false))
            )
            .unwrap()
            .is_empty()
        );
        snapshot.capabilities.fast_mode = true;
        snapshot.fast_mode = Some(chat::FastMode {
            state: chat::FastModeState::Off,
            disabled_reason: Some("organization".into()),
        });
        assert_eq!(
            commands(
                Provider::Claude,
                &snapshot,
                &settings(None, None, Some(true))
            )
            .unwrap_err(),
            "Fast mode is disabled by the organization."
        );
        snapshot.capabilities.model_selection = false;
        let error = commands(
            Provider::Codex,
            &snapshot,
            &settings(Some("opus"), None, None),
        )
        .unwrap_err();
        assert!(error.contains("doesn't let cagents change"), "{error}");
        snapshot.read_only_reason = Some("history".into());
        assert!(
            commands(
                Provider::Codex,
                &snapshot,
                &settings(None, None, Some(false))
            )
            .unwrap_err()
            .contains("read-only")
        );
    }
}
