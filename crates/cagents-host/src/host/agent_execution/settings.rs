//! An owner changes its agent's model, reasoning effort or fast mode between
//! runs, through the same chat commands the person's model picker sends, so
//! the agent's chat pane shows the change as it would the person's.

use super::{
    HostedSession, NEW_WORK_HELD, NO_LIVE_PROVIDER, Provider, SharedHost, agent_gate, announce,
    live_chat, mailbox, no_live_provider, provider, registry, resume, start_gate, status,
};
use crate::{
    agent_execution::{AppliedSettings, Authority, Settings},
    chat::{self, Command},
    host::model::Did,
    model::{AgentId, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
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

fn invalid(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

fn transient(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
}

fn store_error(message: String) -> ProtocolError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("database is locked") || lower.contains("database is busy") {
        ProtocolError::new(ProtocolErrorCode::StoreBusy, message, true)
    } else if lower.contains("execution registry is unavailable") {
        transient(message)
    } else {
        invalid(message)
    }
}

fn is_transient_command_refusal(message: &str) -> bool {
    use chat::failure::delivery;
    let lower = message.to_ascii_lowercase();
    message == chat::failure::PARKED_BEFORE_INPUT
        || matches!(
            message,
            delivery::UNCONFIRMED_INPUT
                | delivery::UNSETTLED_INPUT
                | delivery::RECONNECTING_INPUT
                | delivery::CROWDED_INPUT
                | delivery::RETIRING_INPUT
                | delivery::HANDOVER_INPUT
                | delivery::CLOSING_INPUT
                | delivery::UNAVAILABLE_INPUT
                | delivery::DAMAGED_INPUT
        )
        || lower.contains("still initializing")
        || lower.contains("already pending")
        || lower.contains("still starting")
        || lower.contains("still applying")
        || lower.contains("provider process exited")
        || lower.contains("chat is closing")
        || lower.contains("no longer accepting commands")
        || lower.contains("command queue is full")
        || lower.contains("is not running")
        || lower.contains("no longer running")
        || lower.contains("stopping while idle")
}

fn command_rejection(rejection: chat::runtime::Rejection) -> ProtocolError {
    match rejection {
        chat::runtime::Rejection::Unacknowledged(message) => transient(message),
        chat::runtime::Rejection::Refused(message) => {
            if is_transient_command_refusal(&message) {
                transient(message)
            } else {
                invalid(message)
            }
        }
    }
}

fn resume_error(message: String) -> ProtocolError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("database is locked") || lower.contains("database is busy") {
        ProtocolError::new(ProtocolErrorCode::StoreBusy, message, true)
    } else if message.contains(NEW_WORK_HELD)
        || lower.contains("stopping while idle")
        || lower.contains("still starting")
        || lower.contains("still serving")
        || lower.contains("daemon is shutting down")
        || lower.contains("temporarily unavailable")
    {
        transient(message)
    } else {
        invalid(message)
    }
}

/// Claude's stream-json picker represents its unset default model as `"default"`,
/// whereas `Spec.model` represents that default as `None` (so fresh launches
/// omit `--model`).
pub(in crate::host) fn normalize_recorded_model(
    provider: crate::agent::Provider,
    model: Option<String>,
) -> Option<String> {
    match (provider, model.as_deref()) {
        (crate::agent::Provider::Claude, Some("default")) => None,
        _ => model,
    }
}

fn record_agent_settings(
    host: &SharedHost,
    registry: &super::SharedRegistry,
    id: AgentId,
    provider: crate::agent::Provider,
    model: Option<String>,
    reasoning_effort: Option<String>,
) {
    let model = normalize_recorded_model(provider, model);
    // Drop the registry mutex guard before calling `announce(host, registry)`,
    // which acquires `registry.lock()` on the same thread.
    let changed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .update_agent_settings(id, model, reasoning_effort);
    match changed {
        Ok(true) => announce(host, registry),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%id, %error, "failed to record updated agent model settings");
        }
    }
}

/// Applies an open managed agent's recorded `(model, reasoning_effort)` onto a
/// private resume `LaunchRecipe`, stripping any stale spawn-time model/effort
/// flags first while preserving all other arguments (such as permission mode,
/// sandbox flags, value-taking options, and anything after `--`).
pub(in crate::host) fn apply_recorded_model_settings(
    recipe: &mut crate::model::LaunchRecipe,
    provider: crate::agent::Provider,
    model: Option<&str>,
    effort: Option<&str>,
) {
    use crate::agent::Provider;
    if provider == Provider::Codex {
        return;
    }
    let acp = provider.acp();
    let canonical_effort = match provider {
        Provider::Claude => "--effort",
        Provider::Omp => "--thinking",
        provider if provider.is_acp() => acp.map_or("--reasoning-effort", |acp| acp.effort_option),
        _ => return,
    };
    let is_stripped_flag = |flag: &str| match provider {
        Provider::Claude => matches!(flag, "--model" | "--effort"),
        Provider::Omp => matches!(flag, "--model" | "--thinking"),
        provider if provider.is_acp() => {
            flag == "--model"
                || (provider == Provider::OpenCode && flag == "-m")
                || flag == canonical_effort
                || matches!(flag, "--reasoning-effort" | "--effort" | "--thinking")
        }
        _ => false,
    };
    let takes_separate_value = |flag: &str| {
        provider.is_value_option(flag)
            || provider.is_identity_option(flag)
            || acp.is_some_and(|acp| flag == acp.mode_option)
            || (provider == Provider::Claude
                && crate::chat::fresh::claude_arity(flag)
                    == Some(crate::chat::fresh::ArgumentArity::Value))
            || (provider == Provider::Omp && flag == "--mode")
    };

    let mut stripped = Vec::with_capacity(recipe.arguments.len() + 4);
    let mut tail = Vec::new();
    let mut iter = std::mem::take(&mut recipe.arguments).into_iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            tail.push(arg);
            tail.extend(iter);
            break;
        }
        if is_stripped_flag(&arg) {
            if iter.peek().is_some_and(|next| !next.starts_with('-')) {
                let _ = iter.next();
            }
            continue;
        }
        if let Some((flag, _)) = arg.split_once('=')
            && is_stripped_flag(flag)
        {
            continue;
        }
        let preserve_value = takes_separate_value(&arg);
        stripped.push(arg);
        if preserve_value && let Some(value) = iter.next() {
            stripped.push(value);
        }
    }
    if let Some(model) = model {
        stripped.extend(["--model".to_owned(), model.to_owned()]);
    }
    if let Some(effort) = effort {
        stripped.extend([canonical_effort.to_owned(), effort.to_owned()]);
    }
    stripped.extend(tail);
    recipe.arguments = stripped;
}

/// Keeps an open managed agent's recorded `spec.model` / `spec.reasoning_effort`
/// in step when the person changes them via the native chat picker or mobile
/// bridge (`ChatCommand::SetModel`).
pub(in crate::host) fn sync_session_model_settings(
    host: &SharedHost,
    chat_id: TerminalId,
    model: String,
    reasoning_effort: Option<String>,
) {
    let Ok(registry) = registry(host) else {
        return;
    };
    super::continuation::settings_chosen(host, chat_id, |kept| {
        kept.model = Some(model.clone());
        kept.reasoning = reasoning_effort.clone();
    });
    let changed = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .update_agent_settings_for_session(
            chat_id,
            Some(model),
            reasoning_effort,
            normalize_recorded_model,
        );
    match changed {
        Ok(true) => announce(host, &registry),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                %chat_id,
                %error,
                "failed to sync agent settings after chat SetModel command"
            );
        }
    }
}

/// Applies `settings` to the conversation of `id`, which `authority` must
/// own, reopening it first when its provider has stopped. Each provider
/// applies them from its next turn; a turn under way is the provider's.
pub(in crate::host) fn change(
    host: &SharedHost,
    authority: &Authority,
    id: AgentId,
    settings: Settings,
) -> Result<AppliedSettings, ProtocolError> {
    settings.validate().map_err(invalid)?;
    // Ownership first, as `control` checks it, so a caller learns nothing
    // about an agent it does not own.
    let (agent, _) = status(host, authority, id).map_err(store_error)?;
    changeable(&agent)?;
    let registry = registry(host).map_err(store_error)?;
    if registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent_is_interactive(id)
        .map_err(store_error)?
    {
        return Err(invalid(TAKEN_OVER));
    }
    // No prompt starts, or reopens the conversation, while the settings
    // change, so a prompt sent after this reply runs under them.
    let gate = start_gate(host, id);
    let starting = gate.lock().unwrap_or_else(|p| p.into_inner());
    // A prompt that finished while this waited for the gate may have closed
    // the agent or reopened its conversation under another session.
    let (agent, _) = status(host, authority, id).map_err(store_error)?;
    let session = changeable(&agent)?;
    if host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .chat_availability(session.id)
        == crate::host::chat::Availability::Retiring
    {
        return Err(transient(
            "The agent's provider is stopping while idle; change its settings once it has",
        ));
    }
    let (session, reopened) = match provider(host, &registry, &agent, false).map_err(store_error)? {
        // Reopening starts a provider, which an update holds back.
        Some(Provider::Gone(_)) if mailbox::defers_for_update(host) => {
            return Err(transient(NEW_WORK_HELD));
        }
        Some(Provider::Gone(source)) => (
            resume(host, &registry, &agent, &source).map_err(resume_error)?,
            true,
        ),
        _ => (session.clone(), false),
    };
    let handle =
        live_chat(host, &session).ok_or_else(|| transient(no_live_provider(host, &session)))?;
    let snapshot = ready_snapshot(&handle)?;
    let commands = commands(agent.spec.provider, &snapshot, &settings).map_err(invalid)?;
    let mut applied_model: Option<(String, Option<String>)> = None;
    let command_error = {
        let gate = agent_gate(host, id);
        let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
        // A person may have taken the agent over while it reopened.
        if registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_is_interactive(id)
            .map_err(store_error)?
        {
            return Err(invalid(TAKEN_OVER));
        }
        // An automation's next run has its own again.
        super::kept_chat::note_use(host, &registry, &agent, Did::Set, None).map_err(store_error)?;
        let mut error = None;
        for command in &commands {
            match handle.try_command(command.clone()) {
                Ok(()) => {
                    if let Command::SetModel { model, reasoning } = command {
                        applied_model = Some((model.clone(), reasoning.clone()));
                    }
                }
                Err(rejection) => {
                    error = Some(command_rejection(rejection));
                    break;
                }
            }
        }
        error
    };
    if let Some(error) = command_error {
        // Persist any `SetModel` that already succeeded before a subsequent
        // command (such as `SetFastMode(true)`) failed so `spec` stays aligned
        // with the live provider.
        if let Some((model, reasoning)) = applied_model {
            record_agent_settings(
                host,
                &registry,
                id,
                agent.spec.provider,
                Some(model),
                reasoning,
            );
        }
        return Err(error);
    }
    let result = applied(&handle, &commands, reopened);
    if let Some((requested_model, requested_reasoning)) = applied_model {
        let (model, reasoning) = if result.confirmed {
            (
                result.model.clone().or(Some(requested_model)),
                result.reasoning_effort.clone(),
            )
        } else {
            (Some(requested_model), requested_reasoning)
        };
        record_agent_settings(host, &registry, id, agent.spec.provider, model, reasoning);
    }
    drop(starting);
    Ok(result)
}

/// Gives the conversation of `session`, which was just opened again, the model,
/// effort and speed of `with`, where it has others.
pub(super) fn put_back(
    host: &SharedHost,
    session: &chat::Session,
    with: &crate::host::model::RanWith,
) -> Result<(), ProtocolError> {
    let handle =
        live_chat(host, session).ok_or_else(|| transient(no_live_provider(host, session)))?;
    let snapshot = ready_snapshot(&handle)?;
    let differs =
        |wanted: &Option<String>, has: &Option<String>| wanted.clone().filter(|_| wanted != has);
    let model = differs(&with.model, &snapshot.selected_model);
    let effort = differs(&with.reasoning_effort, &snapshot.reasoning);
    let fast = snapshot.fast_mode.as_ref().map(chat::FastMode::enabled);
    let settings = Settings {
        // An effort alone is the current model's.
        model: model.or_else(|| effort.as_ref().and(with.model.clone())),
        reasoning_effort: effort.or_else(|| with.reasoning_effort.clone()),
        fast: with.fast.filter(|wanted| Some(*wanted) != fast),
    };
    if settings.model.is_none() && settings.fast.is_none() {
        return Ok(());
    }
    for command in commands(session.launch.provider, &snapshot, &settings).map_err(invalid)? {
        handle.try_command(command).map_err(command_rejection)?;
    }
    Ok(())
}

/// Gives the process of `handle`, which a person changed the settings of, the
/// model, effort and speed of `with`, and waits until it says that it has just
/// those. What `with` doesn't know can't be given back, so that is refused.
pub(super) fn give_back(
    handle: &chat::runtime::Handle,
    provider: crate::agent::Provider,
    with: &crate::host::model::RanWith,
) -> Result<(), ProtocolError> {
    let model = with
        .model
        .clone()
        .ok_or_else(|| invalid("Nothing says which model it had"))?;
    let fast = with.fast.unwrap_or(false);
    let is_fast = |snapshot: &chat::Snapshot| {
        let mode = snapshot.fast_mode.as_ref();
        mode.is_some_and(chat::FastMode::enabled)
    };
    let snapshot = ready_snapshot(handle)?;
    let settings = Settings {
        model: Some(model),
        reasoning_effort: with.reasoning_effort.clone(),
        fast: Some(fast).filter(|fast| *fast != is_fast(&snapshot)),
    };
    let mut commands = commands(provider, &snapshot, &settings).map_err(invalid)?;
    // A model takes the effort the person chose where none is named.
    for command in &mut commands {
        if let Command::SetModel { reasoning, .. } = command {
            reasoning.clone_from(&with.reasoning_effort);
        }
    }
    let has = |snapshot: &chat::Snapshot| {
        shows(snapshot, &commands)
            && snapshot.reasoning == with.reasoning_effort
            && is_fast(snapshot) == fast
    };
    if has(&snapshot) {
        return Ok(());
    }
    for command in &commands {
        if !shows(&snapshot, std::slice::from_ref(command)) {
            handle
                .try_command(command.clone())
                .map_err(command_rejection)?;
        }
    }
    applied(handle, &commands, false);
    if handle.snapshot(None).as_ref().is_some_and(has) {
        Ok(())
    } else {
        Err(transient("It doesn't say that it took them"))
    }
}

/// Whether `snapshot` has what each of `commands` sets.
fn shows(snapshot: &chat::Snapshot, commands: &[Command]) -> bool {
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
}

/// The chat session of an agent whose settings can change, or why they can't.
fn changeable(agent: &crate::agent_execution::Agent) -> Result<&chat::Session, ProtocolError> {
    if agent.closed {
        return Err(invalid(
            "The agent is closed, so its settings no longer matter. `cagents agent spawn` starts another with the ones you want",
        ));
    }
    match &agent.session {
        Some(HostedSession::Chat(session)) => Ok(session),
        Some(HostedSession::Terminal(_)) => Err(invalid(TERMINAL)),
        None => Err(transient(
            "The agent's conversation has not started yet; change its settings once it has",
        )),
    }
}

/// The conversation's snapshot once its provider is ready to take a
/// setting, which it can only check against the models it has listed.
fn ready_snapshot(handle: &chat::runtime::Handle) -> Result<chat::Snapshot, ProtocolError> {
    let deadline = Instant::now() + READY;
    loop {
        let snapshot = handle
            .snapshot(None)
            .ok_or_else(|| transient(NO_LIVE_PROVIDER))?;
        if snapshot.exited || handle.is_completed() {
            return Err(transient(NO_LIVE_PROVIDER));
        }
        if snapshot.ready {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(transient(
                "The agent's provider is still starting; change its settings once it is ready",
            ));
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
            Some(id) => {
                match crate::model_catalog::resolve_in_provider(provider, &snapshot.models, id) {
                    crate::model_catalog::Resolution::Resolved {
                        model: resolved, ..
                    } => snapshot
                        .models
                        .iter()
                        .find(|model| model.id == resolved)
                        .ok_or_else(|| {
                            format!(
                                "{label} doesn't offer the model {id:?}. Choose one of: {}",
                                choices()
                            )
                        })?,
                    crate::model_catalog::Resolution::Ambiguous { matches, .. } => {
                        let matching = matches
                            .iter()
                            .map(|m| {
                                if m.label == m.id {
                                    m.id.clone()
                                } else {
                                    format!("{} ({})", m.id, m.label)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(format!(
                            "Multiple {label} models match {id:?}. Choose one of: {matching}"
                        ));
                    }
                    crate::model_catalog::Resolution::ProviderMismatch { named, .. } => {
                        return Err(format!(
                            "{id:?} names a {} model, but this agent uses {label}",
                            named.label()
                        ));
                    }
                    crate::model_catalog::Resolution::NotFound { .. } => {
                        return Err(format!(
                            "{label} doesn't offer the model {id:?}. Choose one of: {}",
                            choices()
                        ));
                    }
                }
            }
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
    let deadline = Instant::now() + CONFIRM;
    let mut snapshot = handle.snapshot(None);
    while let Some(current) = &snapshot
        && !shows(current, commands)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
        snapshot = handle.snapshot(None);
    }
    let confirmed = snapshot
        .as_ref()
        .is_some_and(|snapshot| shows(snapshot, commands));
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
    fn a_short_family_name_resolves_in_agent_set_and_ambiguity_is_refused() {
        let model = |id: &str, label: &str, reasoning: &[&str]| chat::Model {
            id: id.into(),
            label: label.into(),
            reasoning: reasoning.iter().map(|level| (*level).into()).collect(),
        };
        let mut agy = chat::Snapshot {
            models: vec![
                model("gemini-4-neon", "Gemini Neon", &["low", "high"]),
                model("gemini-4-carbon", "Gemini Carbon", &["low", "high"]),
                model("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", &[]),
                model("gemini-pro-orchestrator", "Orchestrator (Carbon)", &[]),
            ],
            selected_model: Some("gemini-4-neon".into()),
            reasoning: Some("high".into()),
            ..chat::Snapshot::default()
        };
        agy.capabilities.model_selection = true;
        assert_eq!(
            commands(
                Provider::Antigravity,
                &agy,
                &settings(Some("carbon"), None, None),
            )
            .unwrap(),
            [set("gemini-4-carbon", Some("high"))]
        );
        let ambiguous = commands(
            Provider::Antigravity,
            &agy,
            &settings(Some("orchestrator"), None, None),
        )
        .unwrap_err();
        assert!(
            ambiguous.contains("Multiple Antigravity models match"),
            "{ambiguous}"
        );
        assert!(
            ambiguous.contains("gemini-pro-orchestrator-neon"),
            "{ambiguous}"
        );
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

    #[test]
    fn normalize_recorded_model_clears_claude_default_only() {
        assert_eq!(
            normalize_recorded_model(Provider::Claude, Some("default".into())),
            None
        );
        assert_eq!(
            normalize_recorded_model(Provider::Claude, Some("opus".into())),
            Some("opus".into())
        );
        assert_eq!(
            normalize_recorded_model(Provider::Codex, Some("default".into())),
            Some("default".into())
        );
        assert_eq!(
            normalize_recorded_model(Provider::Antigravity, Some("gemini-4-neon".into())),
            Some("gemini-4-neon".into())
        );
    }

    #[test]
    fn apply_recorded_model_settings_replaces_flags_and_preserves_rest() {
        let mut recipe = crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: vec![
                "--permission-mode".into(),
                "default".into(),
                "--system-prompt".into(),
                "--model".into(),
                "--model".into(),
                "opus".into(),
                "--effort=xhigh".into(),
                "--".into(),
                "--model".into(),
                "keep-after-double-dash".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_recorded_model_settings(&mut recipe, Provider::Claude, Some("haiku"), None);
        assert_eq!(
            recipe.arguments,
            vec![
                "--permission-mode",
                "default",
                "--system-prompt",
                "--model",
                "--model",
                "haiku",
                "--",
                "--model",
                "keep-after-double-dash",
            ]
        );
        // Resetting Claude to default (`None`) strips `--model` cleanly.
        apply_recorded_model_settings(&mut recipe, Provider::Claude, None, None);
        assert_eq!(
            recipe.arguments,
            vec![
                "--permission-mode",
                "default",
                "--system-prompt",
                "--model",
                "--",
                "--model",
                "keep-after-double-dash",
            ]
        );

        // Antigravity's `--sandbox` is a boolean switch (no value) and must
        // never swallow a following `--model` or `--effort` flag.
        let mut agy_sandbox = crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: vec![
                "--sandbox".into(),
                "--model".into(),
                "gemini-4-neon".into(),
                "--effort".into(),
                "xhigh".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_recorded_model_settings(
            &mut agy_sandbox,
            Provider::Antigravity,
            Some("gemini-3.8-flash"),
            None,
        );
        assert_eq!(
            agy_sandbox.arguments,
            vec!["--sandbox", "--model", "gemini-3.8-flash"]
        );

        let mut agy = crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: vec![
                "--model=gemini-3.8-flash".into(),
                "--effort".into(),
                "high".into(),
                "--model".into(),
                "--sandbox".into(),
            ],
            working_directory: "/tmp".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        apply_recorded_model_settings(
            &mut agy,
            Provider::Antigravity,
            Some("gemini-4-neon"),
            Some("low"),
        );
        assert_eq!(
            agy.arguments,
            vec![
                "--sandbox",
                "--model",
                "gemini-4-neon",
                Provider::Antigravity
                    .acp()
                    .map_or("--reasoning-effort", |acp| acp.effort_option),
                "low",
            ]
        );
    }

    #[test]
    fn transient_refusals_are_retryable_while_permanent_refusals_stay_invalid() {
        let retiring = transient("stopping while idle");
        assert_eq!(retiring.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(retiring.retryable);

        let pending = command_rejection(chat::runtime::Rejection::Refused(
            "Claude fast mode change is already pending".into(),
        ));
        assert_eq!(pending.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(pending.retryable);

        let starting = command_rejection(chat::runtime::Rejection::Refused(
            "Antigravity is still starting its conversation.".into(),
        ));
        assert_eq!(starting.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(starting.retryable);

        let retained_delivery = command_rejection(chat::runtime::Rejection::Refused(
            chat::failure::delivery::RECONNECTING_INPUT.into(),
        ));
        assert_eq!(
            retained_delivery.code,
            ProtocolErrorCode::TerminalUnavailable
        );
        assert!(retained_delivery.retryable);

        let unack = command_rejection(chat::runtime::Rejection::Unacknowledged(
            "lost reply".into(),
        ));
        assert_eq!(unack.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(unack.retryable);

        let unsupported = command_rejection(chat::runtime::Rejection::Refused(
            "Antigravity has no fast mode.".into(),
        ));
        assert_eq!(unsupported.code, ProtocolErrorCode::InvalidRequest);
        assert!(!unsupported.retryable);

        let busy = store_error("database is locked".into());
        assert_eq!(busy.code, ProtocolErrorCode::StoreBusy);
        assert!(busy.retryable);

        let unavailable_registry =
            store_error("The agent execution registry is unavailable".into());
        assert_eq!(
            unavailable_registry.code,
            ProtocolErrorCode::TerminalUnavailable
        );
        assert!(unavailable_registry.retryable);

        let update_hold = resume_error(format!("Cannot reopen: {NEW_WORK_HELD}"));
        assert_eq!(update_hold.code, ProtocolErrorCode::TerminalUnavailable);
        assert!(update_hold.retryable);

        // Permanent errors that merely mention "update" must NOT be retryable.
        let permanent_update = resume_error(
            "This conversation was stopped for the update, and this start cannot continue it."
                .into(),
        );
        assert_eq!(permanent_update.code, ProtocolErrorCode::InvalidRequest);
        assert!(!permanent_update.retryable);

        let update_path = resume_error("Directory /home/user/update-service is missing".into());
        assert_eq!(update_path.code, ProtocolErrorCode::InvalidRequest);
        assert!(!update_path.retryable);
    }
}
