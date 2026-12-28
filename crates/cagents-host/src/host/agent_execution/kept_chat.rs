//! Sends a run of an automation to the chat its last one was in, once a person
//! used that. The chat's provider is opened again first, with what the
//! automation is defined to run with: the permission mode and model a person
//! chose are for their own turns, and what they allowed for the rest of the
//! session ends with its process.
use super::*;
use crate::agent_execution::permission::allows_no_more;
use crate::host::{
    chat::capacity::provider_retirement::{self, Parking},
    model::{PutBack, RanWith},
};

/// Why a run fails whose chat can't be put back. The next one starts a chat.
const NOT_PUT_BACK: &str = "You used this automation's chat, and it couldn't be put back to the automation's own model and permissions, so nothing was sent. The chat is yours now, and the next run starts a new one.";

/// Why a run waits whose chat was opened for it. It is tried again there.
const STILL_STARTING: &str = "The chat is still starting, so nothing was sent yet";

/// What became of the process of a chat that a person used.
pub(super) enum Ended {
    /// It has none now, so it can be opened again.
    Gone(Box<chat::Session>),
    /// Something of the person's is under way there or waits.
    Waits,
    /// The chat was given to the person. Says why the run can't go on.
    GivenAway(String),
}

/// What the process of `session` runs with, or is still to be given. The caller
/// holds neither the host nor the registry.
pub(in crate::host) fn runs_with_now(host: &SharedHost, session: &chat::Session) -> RanWith {
    let handle = live_chat(host, session);
    let owed = handle
        .as_ref()
        .and_then(|handle| handle.confirmed_session_id())
        .or_else(|| session.launch.session_id.clone())
        .and_then(|conversation| host.services().owed_modes().kept(&conversation));
    let shown = || handle.as_ref()?.permission_mode_ahead();
    let permission_mode = owed.or_else(shown);
    let snapshot = handle.and_then(|handle| handle.snapshot(None));
    RanWith {
        permission_mode,
        model: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.selected_model.clone()),
        reasoning_effort: snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.reasoning.clone()),
        fast: snapshot
            .and_then(|snapshot| snapshot.fast_mode)
            .map(|fast| fast.enabled()),
        // Opening it again has the agent name this one.
        account: account_selection::running_account(host, session).map(|account| account.id()),
    }
}

/// As [`runs_with_now`], for the chat of `agent`.
fn ran_with(host: &SharedHost, registry: &SharedRegistry, agent: &Agent) -> RanWith {
    let Some(session) = hosted_chat(agent) else {
        return RanWith::default();
    };
    let mut with = runs_with_now(host, session);
    if with.permission_mode.is_none() {
        with.permission_mode = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_chosen_mode(agent.id)
            .ok()
            .flatten();
    }
    with
}

/// What the chat of `agent` runs with before a person first uses it, where its
/// automation goes on in it. Nothing is read for any other.
pub(super) fn before_use(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
) -> Result<RanWith, String> {
    let first = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.automation_keeps_chat(agent)? && !registry.person_uses_kept_chat(agent)?
    };
    Ok(if first {
        ran_with(host, registry, agent)
    } else {
        RanWith::default()
    })
}

/// A person is about to allow or set something in the chat of `agent`, which
/// stays with its automation. `before` is what it ran with before they first
/// did, where that was read already. The caller holds the agent's gate, and
/// neither the host nor the registry.
pub(in crate::host) fn note_use(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    before: Option<RanWith>,
) -> Result<(), String> {
    let before = match before {
        Some(before) => before,
        None => before_use(host, registry, agent)?,
    };
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .note_person_use(agent.id, &before, now())
}

/// As [`note_use`], for an answer given from outside the conversation `chat`.
pub(in crate::host) fn note_answer(host: &SharedHost, chat: TerminalId) -> Result<(), String> {
    let Some(registry) = host.services().execution_registry() else {
        return Ok(());
    };
    let agent = || {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(chat)
    };
    let Some(bound) = agent()?.filter(|bound| matches!(bound.origin, Origin::Automation { .. }))
    else {
        return Ok(());
    };
    let gate = agent_gate(host, bound.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    // Read under the gate: an adoption may have moved the agent since.
    match agent()? {
        Some(agent) if agent.id == bound.id => note_use(host, &registry, &agent, None),
        _ => Ok(()),
    }
}

fn give_away(host: &SharedHost, registry: &SharedRegistry, agent: AgentId) -> Result<(), String> {
    let given = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .give_kept_chat_away(agent)?;
    if given {
        announce(host, registry);
    }
    Ok(())
}

/// Whether the process of the chat of `agent` has a turn or anything else under
/// way.
pub(in crate::host) fn is_at_work(host: &SharedHost, agent: &Agent) -> bool {
    hosted_chat(agent)
        .and_then(|session| live_chat(host, session))
        .is_some_and(|handle| !handle.is_idle())
}

/// Ends the process of the chat of `agent` once nothing is under way there. The
/// caller holds the agent's start gate and shared control admission, and
/// neither the host nor the registry.
pub(super) fn end_process(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    source: &chat::Session,
    with: &PutBack,
) -> Result<Ended, String> {
    let impossible = || {
        give_away(host, registry, agent.id)?;
        Ok(Ended::GivenAway(NOT_PUT_BACK.into()))
    };
    if *with == PutBack::Impossible {
        return impossible();
    }
    if live_chat(host, source).is_some() {
        return match provider_retirement::park_for_run(host, registry, agent.id, source)? {
            Parking::Parked => Ok(Ended::Gone(Box::new(source.clone()))),
            Parking::Waits => Ok(Ended::Waits),
            Parking::Unsupported => impossible(),
        };
    }
    // Opening it would hand the person's queued messages back to its draft.
    if matches!(
        super::super::chat::crash_resume(host, source),
        Some(super::super::chat::CrashResume::Queued(_))
    ) {
        return Ok(Ended::Waits);
    }
    Ok(Ended::Gone(Box::new(source.clone())))
}

/// Opens the conversation of `agent` again for `run`, whose process has ended,
/// `with` what its automation is defined to run with and nothing that its last
/// process was given. The caller holds the agent's start gate.
pub(super) fn reopen(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    source: &chat::Session,
    run: RunId,
    with: &RanWith,
) -> Result<(), String> {
    // What the person chose last is noted before the other takes its place.
    continuation::last_look(host, source.id);
    let agent = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .open_chat_as_defined(agent.id, run, with)?;
    let conversation = source.launch.session_id.clone();
    let conversation = conversation.unwrap_or_else(|| source.id.to_string());
    owed_modes::owe(host, &conversation, with.permission_mode.as_deref())?;
    let _defined = host.execution().open_as_defined(conversation);
    resume(host, registry, &agent, source).map(drop)
}

/// Refuses a run its turn in `session` unless the chat has the permissions of
/// `with`, or less, which its process says once it has started. A Codex thread
/// keeps its model, so that is given back first, each time it is tried. The caller holds the agent's gate, so nobody changes them
/// before the run is sent.
pub(super) fn confirm(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    session: &chat::Session,
    handle: &chat::runtime::Handle,
    with: &PutBack,
) -> Result<(), String> {
    let wanted = match with {
        PutBack::To(with) => with.permission_mode.as_deref(),
        PutBack::Impossible => None,
    };
    if wanted.is_some() {
        let until = Instant::now() + SETTLING;
        while !handle.is_ready() {
            if handle.is_completed() || Instant::now() >= until {
                return Err(STILL_STARTING.into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if let PutBack::To(with) = with
            // Claude takes its model as it starts.
            && agent.spec.provider == crate::agent::Provider::Codex
            && let Err(error) = settings::put_back(host, session, with)
        {
            tracing::warn!(agent = %agent.id, error = %error.message, "cannot put an automation's chat back to its model");
            if error.retryable {
                return Err(error.message);
            }
            give_away(host, registry, agent.id)?;
            return Err(NOT_PUT_BACK.into());
        }
        continuation::restored(host, session.id, handle, until, until, false).map_err(
            |rejection| match rejection {
                Rejection::Refused(error) | Rejection::Unacknowledged(error) => error,
            },
        )?;
    }
    let (now, next) = handle.permission_modes();
    let within = wanted.zip(now.as_deref()).is_some_and(|(wanted, now)| {
        let within = |mode| allows_no_more(agent.spec.provider, wanted, mode);
        within(now) && next.as_deref().is_none_or(within)
    });
    if within {
        return Ok(());
    }
    tracing::warn!(agent = %agent.id, ?wanted, ?now, ?next, "an automation's chat has other permissions than its run");
    give_away(host, registry, agent.id)?;
    Err(NOT_PUT_BACK.into())
}
