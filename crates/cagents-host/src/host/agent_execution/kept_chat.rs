//! Sends a run of an automation to the chat its last one was in, once a person
//! used that. It runs with what the automation is defined to run with: the
//! permission mode and model a person chose are for their own turns, and so is
//! what they allowed for the rest of the session.
//!
//! What they allowed ends only with the chat's process, which nobody can ask
//! for it. So the provider is opened again, once nothing is under way there. But
//! a command left running in the background can keep that from happening for
//! hours, and Claude's goes on with what it was started with whatever the chat
//! has after. So where a person is known to have allowed a Claude chat nothing
//! that lasts, its process is [given back](as_defined) what the chat shows to be
//! different, and goes on. Codex's agent can type into a terminal that it
//! started under a person's permissions, so its chat is always opened again.
use super::*;
use crate::agent_execution::permission::allows_no_more;
use crate::automations::{CHAT_AT_WORK, CHAT_RUNS_COMMAND};
use crate::host::{
    chat::capacity::provider_retirement::{self, Parking},
    model::{Did, PutBack, RanWith},
};

/// Why a run fails whose chat can't be put back. The next one starts a chat.
const NOT_PUT_BACK: &str = "You used this automation's chat, and it couldn't be put back to the automation's own model and permissions, so nothing was sent. The chat is yours now, and the next run starts a new one.";

/// Why a run waits whose chat was opened for it. It is tried again there.
const STILL_STARTING: &str = "The chat is still starting, so nothing was sent yet";

/// Why a run waits whose chat has to be opened for it after all.
const NOT_TAKEN_BACK: &str =
    "The chat didn't go back to the automation's permissions, so nothing was sent yet";

/// The mode of Claude's that an approved plan leaves again. What it is left for
/// depends on the modes its process had before.
const PLAN: &str = "plan";

/// The mode of Claude's that a process has only where it was started in it, and
/// of which one that was keeps something in any other.
const BYPASS: &str = "bypassPermissions";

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

/// What a person does in a chat with `request`, which directs its agent.
/// Anything that isn't known to leave no permission behind may.
pub(super) fn did(request: &ClientRequest) -> Did {
    let (ClientRequest::ChatCommand { command, .. } | ClientRequest::ChatDeliver { command, .. }) =
        request
    else {
        return Did::Allowed;
    };
    match command {
        // The provider takes it for a command of its own, as the adapter does.
        Command::Prompt { text, .. } if text.trim_start().starts_with('/') => Did::Allowed,
        Command::Prompt { .. }
        | Command::Interrupt
        | Command::StopSubagent { .. }
        | Command::RemoveQueued { .. }
        | Command::StartQueued { .. }
        | Command::SendQueuedNow
        | Command::SetInterruptMode { .. }
        | Command::Compact
        | Command::RevisePlan { .. } => Did::Wrote,
        // The process may have to be started in it, and keeps some of it then.
        Command::SetPermissionMode { mode } if mode == BYPASS => Did::Allowed,
        Command::SetPermissionMode { .. } => Did::SetMode,
        Command::SetModel { .. } | Command::SetFastMode { .. } => Did::Set,
        _ => Did::Allowed,
    }
}

/// A person is about to allow or set something in the chat of `agent`, which
/// stays with its automation, as `did` says. `before` is what it ran with before
/// they first did, where that was read already. The caller holds the agent's
/// gate, and neither the host nor the registry.
pub(in crate::host) fn note_use(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    did: Did,
    before: Option<RanWith>,
) -> Result<(), String> {
    let before = match before {
        Some(before) => before,
        None => before_use(host, registry, agent)?,
    };
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .note_person_use(agent.id, did, &before, now())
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
        Some(agent) if agent.id == bound.id => {
            note_use(host, &registry, &agent, Did::Allowed, None)
        }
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

/// Whether `agent` or one of its subagents may have something under way. So may
/// one that can't be told of now, as while its chat is opened after a restart,
/// moves or can't be reached.
pub(in crate::host) fn may_be_at_work(host: &SharedHost, agent: &Agent) -> bool {
    let Some(session) = hosted_chat(agent).filter(|_| !agent.closed) else {
        return false;
    };
    let rests = live_chat(host, session).is_some_and(|handle| {
        handle.is_ready()
            && handle.is_idle()
            && handle.continuity_loss().is_none()
            && handle.background_subagents().is_empty()
    });
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let known = state.chat_availability(session.id) != super::super::chat::Availability::Retiring
        && !state.chat_spawning.contains_key(&session.id);
    let held = state.held_agent(session.id).is_some()
        || state
            .chats
            .get(&session.id)
            .is_some_and(|record| record.handle().lost_helper());
    if held || !(rests && known) && state.is_live(&session.id) {
        return true;
    }
    let hosted = state.hosts_chat(session.id);
    drop(state);
    // Its helper can have outlived a restart that couldn't reach it, which
    // leaves nothing of it here.
    !hosted && super::super::chat::has_native_owner(session).unwrap_or(true)
}

/// What in the chat of `agent` a run waits for that has to have its process
/// started again. The caller holds neither the host nor the registry.
pub(super) fn waits_for(host: &SharedHost, agent: &Agent) -> &'static str {
    let only_runs_a_command = hosted_chat(agent)
        .and_then(|session| live_chat(host, session))
        .is_some_and(|handle| {
            handle.is_idle()
                && handle.background_subagents().is_empty()
                && !handle.background_commands().is_empty()
        });
    if only_runs_a_command {
        CHAT_RUNS_COMMAND
    } else {
        CHAT_AT_WORK
    }
}

/// Has the chat of `agent` go on in the process it has for `run`, `with` what
/// its automation is defined to run with, where that leaves nothing of what a
/// person did there. What its last turn left running goes on. Whether it does;
/// if not, its process has to be started again. The caller holds the agent's
/// start gate and shared control admission, and neither the host nor the
/// registry.
///
/// This gives back the model, effort and speed. The permission mode is given
/// back by [`confirm`], right before the run is sent.
pub(super) fn as_defined(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    source: &chat::Session,
    run: RunId,
    with: &PutBack,
) -> Result<bool, String> {
    let PutBack::To(with) = with else {
        return Ok(false);
    };
    let (crate::agent::Provider::Claude, Some(mode)) =
        (agent.spec.provider, with.permission_mode.as_deref())
    else {
        return Ok(false);
    };
    let Some(handle) = live_chat(host, source) else {
        return Ok(false);
    };
    // A person who does something meanwhile does it before this or after.
    let gate = agent_gate(host, agent.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let did = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .person_did_in_kept_chat(agent)?;
    let changed = match did {
        Some(Did::SetMode | Did::Set) if same_mode(mode, PLAN) => return Ok(false),
        Some(Did::Wrote | Did::SetMode) => false,
        Some(Did::Set) => true,
        Some(Did::Allowed) | None => return Ok(false),
    };
    #[cfg(target_os = "linux")]
    if ownership::deferred_use(&host.lock().unwrap_or_else(|p| p.into_inner()), source.id) {
        return Ok(false);
    }
    // What the person chose last is noted before the other takes its place.
    continuation::last_look(host, source.id);
    let conversation = continuation::conversation(host, source);
    let modes = host.services().owed_modes();
    let Some(_held) = modes.hold(&conversation, SETTLING) else {
        return Ok(false);
    };
    if !provider_retirement::rests_for_run(host, registry, agent.id, source)?
        || !takes_mode(&handle, modes.kept(&conversation), mode)
    {
        return Ok(false);
    }
    if changed && let Err(error) = settings::give_back(&handle, agent.spec.provider, with) {
        tracing::info!(agent = %agent.id, error = %error.message, "an automation's chat doesn't take its model back as it is");
        start_again(registry, agent)?;
        return Ok(false);
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .open_chat_as_defined(agent.id, run, with)?;
    owed_modes::owe(host, &conversation, Some(mode))?;
    Ok(true)
}

/// Whether the process of `handle` can go over to `mode`, if it isn't in that,
/// and then has nothing left of the one it had. `chosen` is one that a person
/// chose, which the process may not show yet.
fn takes_mode(handle: &chat::runtime::Handle, chosen: Option<String>, mode: &str) -> bool {
    let (Some(now), next) = handle.permission_modes() else {
        return false;
    };
    let has = || {
        [Some(&now), next.as_ref(), chosen.as_ref()]
            .into_iter()
            .flatten()
    };
    has().all(|has| same_mode(has, mode))
        || !same_mode(mode, BYPASS) && !has().any(|has| same_mode(has, BYPASS))
}

fn same_mode(one: &str, other: &str) -> bool {
    crate::chat::permission_mode::same_mode(crate::agent::Provider::Claude, one, other)
}

/// Has the next try of a run start the process of the chat of `agent` again, if
/// it was to go on in the one it has, which didn't take back what a person
/// changed. Whether that is so. The caller holds the agent's gate, and neither
/// the host nor the registry.
fn start_again(registry: &SharedRegistry, agent: &Agent) -> Result<bool, String> {
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    match store.person_did_in_kept_chat(agent)? {
        Some(did) if did < Did::Allowed => {
            // What it ran with is known since they first did something.
            store.note_person_use(agent.id, Did::Allowed, &RanWith::default(), now())?;
            Ok(true)
        }
        _ => Ok(false),
    }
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
/// keeps its model, so that is given back first, each time it is tried. The
/// caller holds the agent's gate, so nobody changes them before the run is sent.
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
            // Claude has its model by now: see `as_defined` and `reopen`.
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
        if let Err(Rejection::Refused(error) | Rejection::Unacknowledged(error)) =
            continuation::restored(host, session.id, handle, until, until, false)
        {
            start_again(registry, agent)?;
            return Err(error);
        }
    }
    // A person can use a chat that was just found after a restart before its
    // agent's record can say so.
    #[cfg(target_os = "linux")]
    if ownership::deferred_use(&host.lock().unwrap_or_else(|p| p.into_inner()), session.id) {
        return Err(CHAT_AT_WORK.into());
    }
    let (now, next) = handle.permission_modes();
    let within = wanted.zip(now.as_deref()).is_some_and(|(wanted, now)| {
        let within = |mode| allows_no_more(agent.spec.provider, wanted, mode);
        within(now) && next.as_deref().is_none_or(within)
    });
    // A process that was to take a wider mode back and has less is opened anew.
    let has_less = agent.spec.provider == crate::agent::Provider::Claude
        && wanted
            .zip(now.as_deref())
            .is_some_and(|(wanted, now)| !same_mode(wanted, now));
    if within && !has_less {
        return Ok(());
    }
    tracing::warn!(agent = %agent.id, ?wanted, ?now, ?next, "an automation's chat has other permissions than its run");
    if start_again(registry, agent)? {
        return Err(NOT_TAKEN_BACK.into());
    }
    if within {
        return Ok(());
    }
    give_away(host, registry, agent.id)?;
    Err(NOT_PUT_BACK.into())
}
