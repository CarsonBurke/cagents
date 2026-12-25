use super::*;

/// An owner that dies - killed, crashed, out of memory, or taken down with
/// its provider - writes no receipt, and discovery deletes its record once it
/// has gone. Exact cleanup then has nothing to adopt, retire or confirm, and
/// refused every Close of the pane again, so the pane could never be closed.
///
/// An open agent that still runs as this conversation ends with it, as it
/// would have with a receipt: a person closing the pane closes the agent.
///
/// The evidence proves an absence only if nothing Cagents runs can launch a
/// writer of this conversation while it is read: the process scan judges
/// only processes that exist as it reads them. A writer is a provider
/// process naming this pane's listener allocation or the conversation.
/// - This pane's own helper is gone: [`what_holds`] reads its holder record
///   and refuses for a launch, startup, handoff or cleanup of the pane.
/// - The caller's claim on the pane, its `chat_spawning` entry, refuses every
///   Start, Resume, restore or terminal view of the pane (admission in
///   [`capacity::Reservation`], `start_publishing` and
///   `reserve_spawn_for_view_reserved`), so none launches its provider.
/// - A native chat of another pane runs its provider with only its own
///   listener in its arguments (`codex app-server --listen`), which names
///   neither, so it launches no writer of this one.
/// - A terminal running Codex's CLI on the conversation does name it. The
///   claim refuses such a terminal's spawn from any other pane, and one
///   already spawning or running holds the Close ([`codex_terminal_owner`]).
///
/// A program started outside Cagents is no launch of it, and no fence can
/// hold one back.
pub(super) fn settle_lost_execution(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
) -> Result<(), String> {
    settle_lost_execution_after_startup(host, session, proof, None)
}

pub(super) fn settle_lost_execution_after_startup(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
    startup: Option<&retained_actor::ClosedStartup>,
) -> Result<(), String> {
    if !claimed_for_close(&host.lock().unwrap_or_else(|p| p.into_inner()), session) {
        return Err("This conversation's Close lost its claim; it was not closed".into());
    }
    refuse_scheduled_agent(host, session)?;
    let registry = crate::host::agent_execution::registry(host)?;
    let sources = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_sources(session.id)?;
    if let Some(startup) = startup
        && sources.iter().any(|source| {
            !matches!(source, crate::agent_execution::HostedSession::Chat(source) if startup.startup.matches(source))
        })
    {
        return Err("The retained startup belongs to another exact descriptor".into());
    }
    if let Some(holds) = what_holds_after_startup(host, session, proof, startup)? {
        return Err(lost_execution_refusal(session, holds));
    }
    let _ = return_listener_allocation(session);
    for source in sources {
        let crate::agent_execution::HostedSession::Chat(source) = source else {
            return Err("Retained execution ownership changed to another surface".into());
        };
        // Every descriptor of this allocation, under older conversation
        // metadata too: the evidence covers the allocation, not one descriptor.
        crate::host::agent_execution::retired(host, &source)?;
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_agent_process_authority(
                &crate::agent_execution::HostedSession::Chat(source),
                true,
            )?;
    }
    // One held because its console could not reconnect owes nothing any more.
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_native_adoption(session.id);
    Ok(())
}

/// Whether `session`'s pane is claimed, so that no Start, Resume or startup
/// of it can be admitted (see [`settle_lost_execution`]). A Codex claim must
/// also name its conversation: admission compares conversations by the
/// claim, and the process scan counts any process naming it as a writer. A
/// retained Claude actor's claim is its issued descriptor, which may predate
/// the conversation its resident confirmed; its evidence is its own roster.
pub(super) fn claimed_for_close(state: &HostState, session: &Session) -> bool {
    state.chat_spawning.get(&session.id).is_some_and(|claim| {
        session.launch.provider != Provider::Codex
            || same_conversation(&claim.launch, &session.launch)
            || session.launch.session_id.is_none()
    })
}

/// A scheduled agent is its automation's to end, as when a changed boot
/// leaves one behind, so a lost conversation it runs as is not settled here.
pub(super) fn refuse_scheduled_agent(host: &SharedHost, session: &Session) -> Result<(), String> {
    if let Ok(registry) = crate::host::agent_execution::registry(host)
        && registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(session.id)?
            .is_some_and(|agent| {
                matches!(
                    agent.origin,
                    crate::agent_execution::Origin::Automation { .. }
                )
            })
    {
        return Err(SCHEDULED_AGENT.into());
    }
    Ok(())
}

/// Whether nothing of `session` still runs, whose helper left no word of how
/// it ended. True only while the caller claims the conversation, as an exact
/// close does; see [`settle_lost_execution`].
pub(in crate::host) fn nothing_runs(host: &SharedHost, session: &Session) -> Result<bool, String> {
    let proof = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !claimed_for_close(&state, session) {
            return Ok(false);
        }
        state.proof().clone()
    };
    Ok(what_holds(host, session, &proof)?.is_none())
}

/// Holds an automation's lost agent while its close commits, where its helper
/// left no word and [`nothing_runs`] of it. `None` leaves it to the ordinary
/// close, whose refusal says what holds it.
pub(in crate::host) fn fence_lost_automation(
    host: &SharedHost,
    session: &Session,
    console: Option<&crate::model::TerminalSession>,
) -> Result<Option<LostHolderFence>, String> {
    let Ok(fence) = reserve_unhosted_allocation(host, session, console) else {
        return Ok(None);
    };
    Ok(nothing_runs(host, session)?.then_some(LostHolderFence(fence)))
}

/// Lets go of what was kept for `session` until its helper answered, once its
/// close or release is saved. The caller still claims the conversation.
pub(in crate::host) fn let_go_of_lost(host: &SharedHost, session: &Session) {
    let _ = return_listener_allocation(session);
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_native_adoption(session.id);
}

/// Gives back the listener allocation of a Codex conversation whose provider
/// has ended, as its holder does when it releases. A holder that died never
/// will, and its directory would outlive the conversation. An endpoint that
/// something still serves keeps it.
pub(super) fn return_listener_allocation(session: &Session) -> Result<(), String> {
    return_listener_allocation_checked(session, false)
}

pub(super) fn return_listener_allocation_checked(
    session: &Session,
    require_stopped: bool,
) -> Result<(), String> {
    let Some(listener) = session
        .owned_codex_listener
        .as_ref()
        .filter(|_| session.owns_codex_listener())
    else {
        return Ok(());
    };
    if owned_listener::served(&listener.socket).map_err(|error| error.to_string())? {
        if require_stopped {
            return Err("The failed restart still serves its local listener".into());
        }
        return Ok(());
    }
    if let Some(parent) = listener.socket.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

/// What still holds a conversation whose native owner ended without its
/// close receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Holds {
    /// A start, handoff or exact close is under way for it.
    InProgress,
    /// Its agent's launch, or that launch's teardown, never confirmed how it
    /// ended.
    LaunchUnconfirmed,
    /// A process of its provider survives the helper that controlled it.
    /// [`lost_processes`] says which, and can end them.
    Running,
    /// A process that could be its provider is still starting; the same
    /// Close can tell in a moment.
    Starting,
    /// Nothing proves whether something of it still runs.
    Unproved,
}

/// Why a Close of a conversation whose owner is gone was refused, and what
/// the person can do about it. Both a pane's Close and `cagents agent close`
/// show it.
pub(super) fn lost_execution_refusal(session: &Session, holds: Holds) -> String {
    let provider = session.launch.provider.label();
    match holds {
        Holds::InProgress => "This conversation is still starting, moving or closing elsewhere in Cagents. Close it again once that finishes.".into(),
        Holds::LaunchUnconfirmed => format!(
            "{LOST_EXECUTION_UNPROVED}. Its agent's launch never confirmed whether {provider} started or stopped, so it and its agent were kept rather than leave {provider} running unseen."
        ),
        Holds::Running => format!(
            "{provider} is still running for this conversation, but the Cagents helper that controlled it is gone, so the conversation was kept rather than leave {provider} running unseen."
        ),
        Holds::Starting => {
            "A program on this computer was still starting, so Cagents can't yet tell whether this conversation stopped. Close it again in a moment.".into()
        }
        Holds::Unproved => format!(
            "{LOST_EXECUTION_UNPROVED}. Its Cagents helper is gone, and Cagents can't tell whether its {provider} process stopped, so it was kept rather than leave {provider} running unseen. After the computer restarts nothing of it can run, so closing it will work."
        ),
    }
}

/// The refusal for a conversation whose native owner's helper has died while
/// its provider runs on, if that is what happened to `owner`.
///
/// Nothing can ask that provider to stop any more: Release reaches only a
/// closed channel, and settling would leave it running unseen. Close says so,
/// rather than report the dead channel's I/O error, and [`lost_processes`]
/// can end what is left.
pub(super) fn holder_lost_refusal(
    source: &Session,
    owner: &crate::daemon::holder_registry::Record,
) -> Result<Option<String>, String> {
    if owner.holder.is_current()
        || crate::chat::runtime::retained_actor_abandoned(&owner.holder, &owner.root)?
    {
        return Ok(None);
    }
    Ok(Some(lost_execution_refusal(source, Holds::Running)))
}

/// [`holder_lost_refusal`] for any owner of this boot registered for
/// `source`: its Codex holder, or a retained Claude helper.
///
/// With no live owner registered, the provider may still run after its
/// helper's record went: the evidence [`what_holds`] reads, such as a Codex
/// process still naming its listener, says so in the same words.
pub(super) fn registered_holder_lost_refusal(
    host: &SharedHost,
    source: &Session,
) -> Result<Option<String>, String> {
    let owners = lost_owners(host, source)?;
    for owner in &owners {
        if let Some(refusal) = holder_lost_refusal(source, owner)? {
            return Ok(Some(refusal));
        }
    }
    if owners.iter().any(|owner| owner.holder.is_current()) {
        return Ok(None);
    }
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    Ok((what_holds(host, source, &proof)? == Some(Holds::Running))
        .then(|| lost_execution_refusal(source, Holds::Running)))
}

/// Every owner of this boot registered for `session`: its native Codex
/// holder's discovery record and its retained Claude helpers.
pub(super) fn lost_owners(
    host: &SharedHost,
    session: &Session,
) -> Result<Vec<crate::daemon::holder_registry::Record>, String> {
    let mut owners: Vec<_> = owners_with_retirement(host, session)?
        .into_iter()
        .map(|(owner, _)| owner)
        .collect();
    owners.dedup();
    Ok(owners)
}

/// [`lost_owners`], each with whether this source records its retirement. The
/// discovery record of a helper that was killed stays behind and never does, so
/// an owner can be here twice.
fn owners_with_retirement(
    host: &SharedHost,
    session: &Session,
) -> Result<Vec<(crate::daemon::holder_registry::Record, bool)>, String> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    let mut owners: Vec<_> = registered_native_owner(session)?
        .into_iter()
        .map(|owner| (owner, false))
        .collect();
    if let Ok(registry) = crate::host::agent_execution::registry(host) {
        owners.extend(
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_actor_owners_of(session.id)?,
        );
    }
    owners.retain(|(owner, _)| owner.boot == boot);
    owners.dedup();
    Ok(owners)
}

pub(super) fn registered_native_owner(
    source: &Session,
) -> Result<Option<crate::daemon::holder_registry::Record>, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let socket = registry::socket(&registry::directory(Kind::Native)?, source.id);
    registry::recovery_candidate(&socket, Kind::Native)
}

/// The processes still running for a conversation whose Cagents helper has
/// died, which is why its Close was refused, and with `end`, ends those
/// proved to be the conversation's first (see
/// [`crate::daemon::lost_processes`]). The person closes it again afterwards.
///
/// A conversation's processes are those in a dead helper's session or its
/// provider's process group, for every owner of this boot registered for it
/// and every start of it whose helper was killed,
/// and for Codex the provider named by its listener directory with its group:
/// exactly what its Close counts. Only those of `end` are ended, the ones the
/// person was shown, so a process found later is shown before it is ended. A
/// conversation whose helper still runs has nothing here to end; its own
/// Close stops it.
pub(in crate::host) fn lost_processes(
    host: &SharedHost,
    session: &Session,
    end: &[crate::terminal::ipc::ProcessStart],
) -> Result<Vec<crate::terminal::ipc::LostProcess>, String> {
    // Ending holds the conversation as its Close does, so no start or handoff
    // can put a new provider where the lost one ran meanwhile.
    let _claim = if !end.is_empty() {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.chat_handoffs.contains_key(&session.id)
            || state.native_actor_startups.values().any(|startup| {
                (startup.source.id == session.id || startup.requested.id == session.id)
                    && startup.context.killed_startup().is_none()
            })
        {
            return Err(lost_execution_refusal(session, Holds::InProgress));
        }
        Some(
            capacity::Reservation::closing(host, &mut state, session)
                .map_err(|_| lost_execution_refusal(session, Holds::InProgress))?,
        )
    } else {
        None
    };
    let owners = lost_owners(host, session)?;
    processes_of(host, session, &owners, end)
}

/// [`lost_processes`] of `owners`, under the claim that ending any needs.
fn processes_of(
    host: &SharedHost,
    session: &Session,
    owners: &[crate::daemon::holder_registry::Record],
    end: &[crate::terminal::ipc::ProcessStart],
) -> Result<Vec<crate::terminal::ipc::LostProcess>, String> {
    if owners.iter().any(|owner| owner.holder.is_current()) {
        return Err(HELPER_STILL_RUNS.into());
    }
    // A start whose helper was killed may be registered nowhere else.
    let killed = retained_actor::killed_startup_owners(
        &host.lock().unwrap_or_else(|p| p.into_inner()),
        session,
    );
    let listener = session
        .owned_codex_listener
        .as_ref()
        .filter(|_| session.owns_codex_listener());
    let census = || -> Result<Vec<crate::daemon::lost_processes::Survivor>, String> {
        let mut found = Vec::new();
        let registered = owners.iter().map(|owner| (&owner.holder, &owner.root));
        let killed = killed.iter().map(|(helper, root)| (helper, root));
        for (holder, root) in registered.chain(killed) {
            found.extend(crate::daemon::lost_processes::census(holder, root)?);
        }
        if let Some(listener) = &listener {
            #[cfg(target_os = "linux")]
            let providers = crate::host::upgrade_inspect::codex_listener_providers(
                session.id,
                &listener.socket,
            )?;
            #[cfg(target_os = "macos")]
            let providers =
                crate::daemon::lost_processes::listener_providers(session.id, &listener.socket)?;
            if !providers.is_empty() {
                found.extend(crate::daemon::lost_processes::listener_census(&providers)?);
            }
        }
        // One process can be in an owner's session and name the listener;
        // it is proved if either proves it.
        found.sort_by_key(|survivor| (survivor.pid, !survivor.proved));
        found.dedup_by_key(|survivor| survivor.pid);
        Ok(found)
    };
    let found = if end.is_empty() {
        census()?
    } else {
        let chosen = end
            .iter()
            .map(|process| (process.pid, process.start))
            .collect::<Vec<_>>();
        crate::daemon::lost_processes::end(census, &chosen)?
    };
    Ok(found
        .into_iter()
        // One that has exited is collected in a moment and needs nothing.
        .filter(|survivor| !survivor.zombie)
        .map(|survivor| crate::terminal::ipc::LostProcess {
            process: crate::terminal::ipc::ProcessStart {
                pid: survivor.pid,
                start: survivor.start,
            },
            name: survivor.name,
            command: survivor.command,
            proved: survivor.proved,
        })
        .collect())
}

/// What a conversation says that can't be opened again because the agent from
/// before, or something it started, outlived its helper. `None` where nothing
/// of it is known to run, whatever else keeps it closed.
///
/// These are the processes the start itself refuses for: those
/// [`lost_processes`] finds, but not of an owner whose retirement is recorded.
/// The start takes that one as ended, whatever its close left running.
pub(in crate::host) fn left_running(host: &SharedHost, session: &Session) -> Option<String> {
    let found = owners_with_retirement(host, session).and_then(|owners| {
        let retired = |owner: &crate::daemon::holder_registry::Record| {
            owners.iter().any(|(other, retired)| {
                *retired && other.holder == owner.holder && other.root == owner.root
            })
        };
        let mut owners: Vec<_> = owners
            .iter()
            .map(|(owner, _)| owner)
            .filter(|owner| !retired(owner))
            .cloned()
            .collect();
        owners.dedup();
        Ok((processes_of(host, session, &owners, &[])?, owners))
    });
    match found {
        Ok((found, owners)) => {
            let agents: Vec<_> = owners
                .iter()
                .map(|owner| crate::terminal::ipc::ProcessStart {
                    pid: owner.root.pid,
                    start: owner.root.start,
                })
                .collect();
            left_running_words(&found, &agents)
        }
        Err(error) => {
            tracing::debug!(chat = %session.id, %error, "cannot tell what still runs of a conversation");
            None
        }
    }
}

/// [`left_running`] in words, of the processes `found`, where `agents` are the
/// agents' own. How to end one is left out: this can be minutes old when it is
/// read, and its PID another process's by then.
fn left_running_words(
    found: &[crate::terminal::ipc::LostProcess],
    agents: &[crate::terminal::ipc::ProcessStart],
) -> Option<String> {
    let (agent, others): (Vec<_>, Vec<_>) = found
        .iter()
        .partition(|process| process.proved && agents.contains(&process.process));
    let names = |processes: &[&crate::terminal::ipc::LostProcess]| {
        processes
            .iter()
            .map(|process| {
                crate::close_proof::named_process(
                    (!process.name.is_empty()).then_some(process.name.as_str()),
                    process.process.pid.unsigned_abs(),
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let started = if others.iter().all(|process| process.proved) {
        "started"
    } else {
        "may have started"
    };
    let what = match (agent.is_empty(), others.is_empty()) {
        (true, true) => return None,
        (true, false) => format!(
            "Something this chat's earlier agent {started} is still running: {}.",
            names(&others)
        ),
        (false, true) => format!(
            "This chat's earlier agent is still running: {}.",
            names(&agent)
        ),
        (false, false) => format!(
            "This chat's earlier agent is still running: {}. So is something it {started}: {}.",
            names(&agent),
            names(&others)
        ),
    };
    Some(format!("{what} {}", goes_on(found.len())))
}

/// What the end of the `running` processes changes. Where a helper that died
/// can't be shown to have left nothing behind, as on macOS, the end of what is
/// seen doesn't open the conversation by itself.
fn goes_on(running: usize) -> &'static str {
    match (cfg!(target_os = "macos"), running) {
        (true, 1) => "The chat can't go on while that runs.",
        (true, _) => "The chat can't go on while any of that runs.",
        (false, 1) => "The chat goes on by itself within about two minutes after that ends.",
        (false, _) => "The chat goes on by itself within about two minutes after all of that ends.",
    }
}

#[cfg(test)]
mod left_running_tests {
    use super::{goes_on, left_running_words};
    use crate::terminal::ipc::{LostProcess, ProcessStart};

    fn process(pid: i32, name: &str, proved: bool) -> LostProcess {
        LostProcess {
            process: ProcessStart { pid, start: 7 },
            name: name.into(),
            command: String::new(),
            proved,
        }
    }

    #[test]
    fn what_still_runs_is_named_as_the_agent_only_where_it_is() {
        let agent = process(42, "claude", true);
        let child = process(43, "node", true);
        assert_eq!(left_running_words(&[], &[agent.process]), None);
        assert_eq!(
            left_running_words(std::slice::from_ref(&agent), &[agent.process]).unwrap(),
            format!(
                "This chat's earlier agent is still running: claude (PID 42). {}",
                goes_on(1)
            )
        );
        assert_eq!(
            left_running_words(
                &[agent.clone(), child.clone(), process(44, "sleep", true)],
                &[agent.process]
            )
            .unwrap(),
            format!(
                "This chat's earlier agent is still running: claude (PID 42). So is something it started: node (PID 43), sleep (PID 44). {}",
                goes_on(3)
            )
        );
        // Its PID is another process's by now.
        let reused = ProcessStart { pid: 43, start: 1 };
        assert_eq!(
            left_running_words(std::slice::from_ref(&child), &[reused]).unwrap(),
            format!(
                "Something this chat's earlier agent started is still running: node (PID 43). {}",
                goes_on(1)
            )
        );
        let unproved = left_running_words(&[process(44, "", false)], &[]).unwrap();
        assert!(unproved.contains("may have started"), "{unproved}");
    }
}

/// The processes a person ending what `found` lists would choose: every one
/// proved to be the conversation's, as the pane's action does.
#[cfg(test)]
pub(super) fn shown(
    found: &[crate::terminal::ipc::LostProcess],
) -> Vec<crate::terminal::ipc::ProcessStart> {
    found
        .iter()
        .filter(|process| process.proved)
        .map(|process| process.process)
        .collect()
}

/// Why [`lost_processes`] ends nothing for a conversation whose helper runs.
pub(super) const HELPER_STILL_RUNS: &str =
    "This conversation's Cagents helper is still running, so closing it stops it as usual.";

/// The start of what a Close says when nothing proves a conversation whose
/// owner is gone stopped.
pub(super) const LOST_EXECUTION_UNPROVED: &str =
    "Cagents couldn't confirm this conversation stopped";

/// What a Close says of a scheduled agent's conversation whose owner is gone.
pub(super) const SCHEDULED_AGENT: &str =
    "A scheduled automation's agent runs this conversation, and only its automation can end it";

/// What still holds a conversation whose native owner ended without its
/// close receipt, if anything. Its Close settles without one only when
/// nothing does.
///
/// The owner is lost only when no start or handoff claims the conversation,
/// no unconfirmed agent launch or startup cleanup is pending for it, and
/// nothing of it can still run by the evidence an upgrade requires before
/// replacing its service: no live
/// holder record, and for Codex no process naming the conversation's
/// listener and nothing bound or served where it listens, or for a retained
/// Claude actor every registered owner gone with its process group and
/// session. A changed kernel boot proves the same. Anything else, including
/// an unavailable agent registry, is not proof of the loss.
pub(super) fn what_holds(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
) -> Result<Option<Holds>, String> {
    what_holds_after_startup(host, session, proof, None)
}

pub(super) fn what_holds_after_startup(
    host: &SharedHost,
    session: &Session,
    proof: &HostSessionProof,
    settled_startup: Option<&retained_actor::ClosedStartup>,
) -> Result<Option<Holds>, String> {
    // A receipt exact cleanup did not consume names another descriptor of
    // the terminal. It confirms that one's close, and says nothing either way
    // about this one, so it neither holds nor settles this Close: the evidence
    // below does.
    {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if codex_terminal_owner(&state, session).is_some()
            || state.chat_handoffs.contains_key(&session.id)
            || state.native_actor_startups.values().any(|startup| {
                (startup.source.id == session.id || startup.requested.id == session.id)
                    // One whose helper was killed after its installation has
                    // nothing more to report. What it left is read below.
                    && !(startup.failed_close.is_some() && startup.context.killed_startup().is_some())
                    && settled_startup.is_none_or(|settled| {
                        !Arc::ptr_eq(&startup.context, &settled.startup.context)
                    })
            })
        {
            return Ok(Some(Holds::InProgress));
        }
    }
    if has_native_owner(session).map_err(|error| error.message)? {
        return Ok(Some(Holds::InProgress));
    }
    let (agent, owners) = {
        let registry = crate::host::agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if registry.has_agent_launch_for_session(session.id)? {
            return Ok(Some(Holds::LaunchUnconfirmed));
        }
        (
            registry.agent_for_session(session.id)?,
            registry.native_actor_owners_of(session.id),
        )
    };
    // A startup cleanup owner retained for the agent is a launch of this boot
    // whose teardown is unconfirmed.
    if agent
        .as_ref()
        .is_some_and(|agent| host.execution_startups().contains_key(&agent.id))
    {
        return Ok(Some(Holds::LaunchUnconfirmed));
    }
    let mut owned_startup = None;
    if let Some(closed) = settled_startup {
        let startup = &closed.startup;
        let issued = &startup.source;
        if startup.matches(session)
            && issued.proof.as_ref() == Some(proof)
            && [session, issued].into_iter().all(|source| {
                source.terminal.is_none() && !source.native_continuity.retains_provider()
            })
            && agent.as_ref().is_none_or(|agent| agent.console.is_none())
            && owners.as_ref().is_ok_and(Vec::is_empty)
        {
            if session.owned_codex_listener.is_none()
                && issued.owned_codex_listener.is_none()
                && session.proof.as_ref().is_none_or(|saved| saved == proof)
            {
                return Ok(None);
            }
            // The holder can consume its receipt while proving this startup's
            // teardown. Inspect the issued endpoint even if Close came from
            // the original request, which may only name a bare remote.
            if closed.outcome == chat::protocol::LaunchOutcome::TeardownProved
                && let Some(owned) = &startup.owned_codex
                && issued.owns_codex_listener()
                && session.launch.session_id == issued.launch.session_id
                && let Some(listener) = &issued.owned_codex_listener
                && session
                    .recorded_codex_socket()
                    .is_none_or(|socket| socket == listener.socket)
                && session
                    .owned_codex_listener
                    .as_ref()
                    .is_none_or(|saved| saved.socket == listener.socket)
            {
                owned_startup = Some((issued, owned));
            }
        }
    }
    use crate::host::upgrade_inspect::ExecutionEnd;
    let issued = owned_startup.map(|(issued, _)| issued);
    match crate::host::upgrade_inspect::execution_end(session, &proof.boot_id, owners, issued) {
        ExecutionEnd::Ended => {}
        ExecutionEnd::Running => return Ok(Some(Holds::Running)),
        ExecutionEnd::Starting => return Ok(Some(Holds::Starting)),
        ExecutionEnd::Unproved => return Ok(Some(Holds::Unproved)),
    }
    if let Some((issued, owned)) = owned_startup
        && let Some(thread) = issued.launch.session_id.as_deref()
    {
        match codex_owners::writer(owned.writer_lock.as_deref(), thread) {
            Ok(Some(_)) => return Ok(Some(Holds::Running)),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "{LOST_EXECUTION_UNPROVED}. Codex writer inspection failed with {error}"
                ));
            }
        }
    }
    let inspected = issued.unwrap_or(session);
    match inspected
        .owned_codex_listener
        .as_ref()
        .filter(|_| inspected.owns_codex_listener())
    {
        Some(listener)
            if owned_listener::served(&listener.socket).map_err(|error| error.to_string())? =>
        {
            Ok(Some(Holds::Running))
        }
        _ => Ok(None),
    }
}
