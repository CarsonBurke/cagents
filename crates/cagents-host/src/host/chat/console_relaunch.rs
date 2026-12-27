//! Restore the console view, never the provider or an accepted prompt.
use super::*;
use crate::{
    agent_execution::{HostedSession, Surface},
    host::model::console_relaunch::ConsoleRelaunch,
    model::{LaunchRecipe, TerminalContinuity, TerminalSession},
    terminal::holder,
};

pub(super) struct Prepared {
    pub intent: ConsoleRelaunch,
    pub terminal: TerminalSession,
    pub handle: crate::terminal::TerminalHandle,
    pub sources: Vec<Session>,
}

#[cfg(test)]
thread_local! {
    static FAIL_AFTER: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(in crate::host) fn fail_after_for_test(point: &'static str) {
    FAIL_AFTER.with(|slot| slot.set(Some(point)));
}

pub(in crate::host) fn checkpoint(_point: &'static str) -> Result<(), String> {
    #[cfg(test)]
    if FAIL_AFTER.with(|slot| {
        slot.get() == Some(_point) && {
            slot.set(None);
            true
        }
    }) {
        return Err(format!("fixture crash after console {_point}"));
    }
    Ok(())
}

/// The CLI matched to this daemon, which every agent console runs.
pub(in crate::host) fn matched_cli() -> Result<std::path::PathBuf, String> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("CAGENTS_TEST_CONSOLE_CLI") {
        let path = std::path::PathBuf::from(path);
        if path.is_absolute() && path.is_file() {
            return Ok(path);
        }
        return Err("The fixture's matched console executable is unavailable".into());
    }
    let program = crate::companion::Product::Cli
        .beside_current()
        .map_err(|e| e.to_string())?;
    if !program.is_file() {
        return Err("The matched cagents CLI for the console is unavailable".into());
    }
    Ok(program)
}

fn matched_program() -> Result<String, String> {
    matched_cli()?
        .into_os_string()
        .into_string()
        .map_err(|_| "Console executable path is not UTF-8".into())
}

fn detached(proof: &HostSessionProof) -> TerminalContinuity {
    TerminalContinuity::DetachedSameBoot {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    }
}

/// Holds the agent of the conversation `id` by itself after its console could
/// not reconnect. A console failure cannot turn retained provider work into an
/// unproven run, so the startup sweep keeps leaving what its helper owns alone.
pub(super) fn hold(
    host: &SharedHost,
    id: TerminalId,
    owner: &crate::daemon::holder_registry::Record,
    sources: Vec<Session>,
    runs: Option<Vec<crate::model::RunId>>,
    reason: &str,
) {
    let registry = super::super::agent_execution::registry(host).ok();
    let bound = |registry: &super::super::agent_execution::SharedRegistry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(id)
            .ok()
            .flatten()
    };
    let agent = registry.as_ref().and_then(bound);
    let title = registry.as_ref().and_then(|registry| {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry.saved_names(id).ok()?.name(None)
    });
    tracing::warn!(session = %id, %reason, "an agent's console could not reconnect; only that agent is held");
    host.lock().unwrap_or_else(|p| p.into_inner()).hold_agent(
        id,
        super::super::state::HeldAgent {
            agent: agent.as_ref().map(|agent| agent.id),
            title,
            reason: reason.to_owned(),
            helper: owner.holder.clone(),
            sources,
            runs,
        },
    );
    // Only once the console has left the terminal list, or a window that still
    // saw it there could save it to the pane again.
    if let (Some(registry), Some(agent)) = (registry, agent) {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        match registry.restore_held_console_pane(&agent) {
            // Announced under the writer, so windows see edits in order.
            Ok(Some((edit, applied))) if applied.changed => host.announce_model_edit(
                0,
                applied.receipt.sequence,
                &edit,
                &applied.receipt.effects,
            ),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(session = %id, %error, "a held agent's pane still names the console that could not reconnect");
            }
        }
    }
}

/// A closed console whose record stays until its conversation is settled, so a
/// Close that fails in between finds it again.
#[must_use]
pub(super) struct ClosedConsole {
    id: TerminalId,
    worker: crate::terminal::TerminalHandle,
}

impl ClosedConsole {
    pub(super) fn retire(self, host: &SharedHost) {
        let retired = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_terminal_if_current(self.id, &self.worker);
        drop(retired);
    }
}

/// Closes the agent console this daemon has at the pane `id`, if any. It is
/// the original, or the replacement of a reconnection that failed before
/// pairing it with its helper.
///
/// Its holder's receipt proves that it ended, and so does a holder that died
/// with it: that one can never write a receipt.
pub(super) fn close_attached(
    host: &SharedHost,
    id: TerminalId,
    proof: &HostSessionProof,
) -> Result<Option<ClosedConsole>, String> {
    use crate::{terminal::TerminalRetirement, terminal_ipc::TerminalCloseResult};
    let console = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .terminals
        .get(&id)
        .filter(|record| crate::agent_execution::console_agent(&record.session.launch).is_some())
        .map(|record| (record.handle.clone(), record.session.clone()));
    let Some((worker, issued)) = console else {
        return Ok(None);
    };
    match worker.close_checked(true) {
        TerminalCloseResult::Closed => {}
        other => return Err(format!("The console's close is unconfirmed: {other:?}")),
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    match worker.completed_retirement_until(&issued, proof, deadline) {
        TerminalRetirement::Released => Ok(Some(ClosedConsole { id, worker })),
        TerminalRetirement::Retained(error) => Err(error),
        TerminalRetirement::Pending | TerminalRetirement::WaitingForHolder(_) => {
            Err("The console's holder is still exiting. Close it again in a moment.".into())
        }
    }
}

/// Ends the console that a daemon opened for `agent` in the conversation `id`,
/// and that no helper has: it was gone before it could pair the two. The next
/// console takes the same ID, so it opens only once this one is proved ended.
pub(in crate::host) fn end_unpaired(
    host: &SharedHost,
    id: TerminalId,
    agent: crate::model::AgentId,
) -> Result<(), String> {
    let (left, proof) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let left = state.terminals.get(&id).is_some_and(|terminal| {
            crate::agent_execution::console_agent(&terminal.session.launch) == Some(agent)
        }) && state
            .chats
            .get(&id)
            .is_some_and(|chat| chat.paired_terminal.is_none());
        (left, state.proof().clone())
    };
    if left && let Some(closed) = close_attached(host, id, &proof)? {
        closed.retire(host);
    }
    Ok(())
}

/// Ends the console of `source`, whose helper died with no resident here to
/// name that console's worker, or refuses while nothing proves it ended.
///
/// Of a console that was being replaced, the relaunch record can tell: it is
/// written once the original has proved its release, and names a replacement.
pub(super) fn close_orphaned(
    host: &SharedHost,
    source: &Session,
    proof: &HostSessionProof,
) -> Result<Option<ClosedConsole>, String> {
    if let Some(closed) = close_attached(host, source.id, proof)? {
        return Ok(Some(closed));
    }
    let Some(terminal) = source.terminal.as_deref() else {
        return Ok(None);
    };
    let unproved = || Err(lost_execution_refusal(source, Holds::Unproved));
    // A changed kernel boot ended it with everything else.
    if source
        .proof
        .as_ref()
        .is_some_and(|issued| issued.boot_id != proof.boot_id)
    {
        return Ok(None);
    }
    let Some(agent) = crate::agent_execution::console_agent(&terminal.launch) else {
        return unproved();
    };
    let relaunch = {
        let registry = super::super::agent_execution::registry(host)?;
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let latest = registry
            .native_actor_owners_of(source.id)?
            .pop()
            .map(|(owner, _)| owner);
        // An earlier actor's record says nothing of a later one's console.
        registry.agent_console_relaunch(agent)?.filter(|relaunch| {
            relaunch.source.id == source.id && Some(&relaunch.owner) == latest.as_ref()
        })
    };
    let Some(relaunch) = relaunch else {
        // Nothing was replacing it, so it went with its daemon or was killed:
        // no holder has it, and no process of it is left.
        return match require_ended(host, terminal) {
            Ok(()) => Ok(None),
            Err(error) => {
                tracing::warn!(terminal = %terminal.id, %error, "a console can still run, so its agent stays open");
                unproved()
            }
        };
    };
    // A replacement publishes its holder before the record can name it.
    let socket = holder::socket(&holder::directory()?, terminal.id);
    if crate::daemon::holder_registry::recovery_candidate(
        &socket,
        crate::daemon::holder_registry::Kind::Terminal,
    )?
    .is_some()
    {
        return unproved();
    }
    if let Some(owner) = &relaunch.replacement_holder {
        let original = relaunch
            .target
            .continuity
            .live_proof()
            .ok_or("The issued replacement lacks its startup owner")?;
        let role =
            crate::daemon::holder_registry::OriginalRole::authenticated(owner, &original, proof)?;
        if !holder::cleanup::proved_released(owner, proof, role.as_ref())? {
            return unproved();
        }
    }
    Ok(None)
}

/// How long a console that lost its daemon may take to exit.
const CONSOLE_EXIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Refuses unless `console`, which a daemon of this boot opened for an agent,
/// is proved ended, and never ends one that runs. One that exited has a holder
/// that says so, which this daemon adopted. Killed with its holder it leaves no
/// receipt, so the proof is the one a terminal's Retry needs: no running
/// holder, and no process of that terminal.
pub(in crate::host) fn require_ended(
    host: &SharedHost,
    console: &TerminalSession,
) -> Result<(), String> {
    use crate::{
        close_proof,
        upgrade::{ScanError, surviving_process},
    };
    const AGAIN: &str = "send the agent a prompt again";
    let agent = crate::agent_execution::console_agent(&console.launch)
        .ok_or("The terminal is no agent's console, so nothing was started in its place")?;
    let (live, view) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let view = state
            .terminals
            .get(&console.id)
            .and_then(|record| record.handle.holder_identity().cloned());
        (state.terminal_is_live(&console.id), view)
    };
    // It exits by itself once its daemon is gone, which can be a moment ago.
    let exited = view.is_some_and(|view| view.root.exits_within(CONSOLE_EXIT));
    if exited {
        let proof = host.proof().clone();
        if let Some(closed) = close_attached(host, console.id, &proof)? {
            closed.retire(host);
        }
    } else if live {
        return Err(format!(
            "This agent's console is still open, {}. Once it has ended, {AGAIN}",
            close_proof::NOTHING_STARTED
        ));
    }
    let look = || -> Result<Result<(), String>, String> {
        let holder = close_proof::holder_of_kind(
            console.id,
            crate::daemon::holder_registry::Kind::Terminal,
        )?;
        if let Some(pid) = holder {
            return Ok(Err(format!(
                "This agent's console still runs in process {pid}, {}. Stop that process, then {AGAIN}",
                close_proof::NOTHING_STARTED
            )));
        }
        match surviving_process(
            console,
            std::process::id(),
            std::path::Path::new("/proc"),
            &[],
        ) {
            Ok(None) => Ok(Ok(())),
            Ok(Some(survivor)) => Ok(Err(close_proof::survivor_refusal(
                &survivor,
                close_proof::NOTHING_STARTED,
                AGAIN,
            ))),
            // Others can hide their environment, but a console never does, and
            // what a process was started with can be read all the same.
            Err(ScanError::Unreadable(processes))
                if !processes
                    .iter()
                    .any(|process| may_be_console(process.pid, agent)) =>
            {
                Ok(Ok(()))
            }
            Err(error) => Err(error.to_string()),
        }
    };
    // A process on its way out can't be read for a moment, and neither can the
    // record its holder is removing, so what couldn't be told is looked at
    // again. What was told stands.
    let deadline = std::time::Instant::now() + CONSOLE_EXIT;
    loop {
        match look() {
            Ok(told) => return told,
            Err(error) if std::time::Instant::now() >= deadline => {
                tracing::warn!(%error, terminal = %console.id, "cannot rule out an agent's console");
                return Err(format!(
                    "cagents couldn't check whether this agent's console still runs, {}. In a moment, {AGAIN}",
                    close_proof::NOTHING_STARTED
                ));
            }
            Err(error) => {
                tracing::debug!(%error, terminal = %console.id, "looking again for an agent's console");
                std::thread::sleep(CONSOLE_EXIT / 20);
            }
        }
    }
}

/// Whether the arguments of `pid` leave open that it is the console of `agent`.
#[cfg(target_os = "linux")]
fn may_be_console(pid: u32, agent: crate::model::AgentId) -> bool {
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(arguments) => {
            let agent = agent.to_string();
            arguments.is_empty()
                || arguments
                    .split(|byte| *byte == 0)
                    .any(|argument| argument == agent.as_bytes())
        }
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_apple_system_binary(path: &std::path::Path) -> bool {
    path.starts_with("/System/Library/") || path.starts_with("/usr/libexec/")
}

#[cfg(target_os = "macos")]
fn may_be_console(pid: u32, agent: crate::model::AgentId) -> bool {
    let agent = agent.to_string();
    match crate::process::inspect::arguments(pid) {
        Ok(arguments) if !arguments.rewritten && !arguments.arguments.is_empty() => arguments
            .arguments
            .iter()
            .any(|argument| argument == agent.as_bytes()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ => {
            // SIP blocks KERN_PROCARGS2 for Apple system daemons such as
            // `mdworker` that launchd spawns dynamically after lineage birth.
            // Sealed System Volume binaries can never be a cagents console.
            let Ok(raw_pid) = libc::c_int::try_from(pid) else {
                return true;
            };
            let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: the buffer is writable for exactly `buffer.len()` bytes.
            let written = unsafe {
                libc::proc_pidpath(raw_pid, buffer.as_mut_ptr().cast(), buffer.len() as u32)
            };
            if written <= 0 {
                return std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            }
            buffer.truncate(written as usize);
            use std::os::unix::ffi::OsStringExt;
            let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(buffer));
            !is_apple_system_binary(&path)
        }
    }
}

/// Only the helper's exact execution-console pairing and a durable agent
/// binding authorize this operation. Merely recognizing console argv does not.
pub(super) fn prepare(
    host: &SharedHost,
    handle: &Handle,
    requested: &Session,
    proof: &HostSessionProof,
    source: &Session,
    previous: &[Session],
    console: Option<&LaunchRecipe>,
    pair: Option<&holder::Record>,
) -> Result<Option<Prepared>, String> {
    let identity = handle
        .actor_identity()
        .ok_or("Console recovery lost its retained actor")?;
    let registry = super::super::agent_execution::registry(host)?;
    let pending = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .console_relaunch(identity.instance)?;
    if pending.is_none()
        && console
            .and_then(crate::agent_execution::console_agent)
            .is_none()
    {
        return Ok(None);
    }
    let result = (|| -> Result<Option<Prepared>, String> {
        let mut sources = previous.to_vec();
        sources.extend([source.clone(), requested.clone()]);
        let mut intent = if let Some(intent) = pending {
            if intent.owner != identity.record || intent.source.id != source.id {
                return Err("Console replacement belongs to another exact retained actor".into());
            }
            handle.recognize_retained_sources(&[source.clone(), intent.source.clone()])?;
            sources.push(intent.source.clone());
            intent
        } else {
            let terminal = source
                .terminal
                .as_ref()
                .ok_or("The retained console has no issued view")?;
            let pair = pair.ok_or("The retained console has no exact holder")?;
            if console != Some(&terminal.launch)
                || terminal.id != source.id
                || terminal.owned_codex_listener.is_some()
            {
                return Err("The retained execution console changed its issued pairing".into());
            }
            let agent_id = crate::agent_execution::console_agent(&terminal.launch)
                .ok_or("The retained view is not an agent console")?;
            let (mut agent, ownership) = {
                let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                (
                    registry.agent(agent_id)?,
                    registry
                        .native_actor_ownership(identity.instance)?
                        .ok_or("The retained console provider has no durable owner")?,
                )
            };
            if agent.closed
                || agent.spec.surface != Surface::Terminal
                || !chat::runtime::supports_retained_json_lines(agent.spec.provider)
                || agent
                    .console
                    .as_ref()
                    .is_some_and(|old| old.id != terminal.id || old.launch != terminal.launch)
                || ownership.owner() != &identity.record
            {
                return Err("The retained view does not own this agent's console".into());
            }
            let HostedSession::Chat(owned) = agent
                .session
                .clone()
                .ok_or("The console agent has no provider binding")?
            else {
                return Err("The console agent is not bound to its retained provider".into());
            };
            // The private protocol recognizes at most one source pair per
            // request. Inspect already authenticated its published lineage;
            // prove each additional Registry descriptor against that source.
            for registered in [owned, ownership.source().clone()] {
                handle.recognize_retained_sources(&[source.clone(), registered.clone()])?;
                sources.push(registered);
            }
            // Its daemon paired this console with the helper, and died before
            // it could save that the agent has it.
            if agent.console.is_none() {
                let bound = agent.session.clone().expect("checked provider binding");
                agent = registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .bind_agent_console(agent_id, &bound, (**terminal).clone())?;
            }
            let (worker, options, aliases) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                let worker = state
                    .terminals
                    .get(&terminal.id)
                    .map(|record| {
                        if record.handle.holder_identity() != Some(pair)
                            || record.session.launch != terminal.launch
                        {
                            return Err(
                                "Another terminal owns the retained console's ID".to_owned()
                            );
                        }
                        Ok((record.handle.clone(), record.session.clone()))
                    })
                    .transpose()?;
                if source.proof.as_ref() == Some(proof)
                    && worker
                        .as_ref()
                        .is_some_and(|(handle, _)| !handle.is_completed())
                {
                    return Ok(None);
                }
                let aliases = state
                    .descriptor_with_lineage(0, terminal.id)
                    .ok()
                    .map(|d| d.upgrade_sources)
                    .unwrap_or_default();
                (
                    worker,
                    state.terminal_options(terminal.id).unwrap_or_default(),
                    aliases,
                )
            };
            // Closing this thin CLI never closes its separately owned provider.
            // Its release is proved before the replacement intent.
            if let Some((worker, issued)) = worker {
                worker.close_with_receipt(&issued, proof)?;
            } else {
                let original = source
                    .proof
                    .as_ref()
                    .ok_or("The console lacks its issuing daemon proof")?;
                let role = crate::daemon::holder_registry::OriginalRole::authenticated(
                    pair, original, proof,
                )?;
                if !holder::cleanup::proved_released(pair, proof, role.as_ref())? {
                    return Err("The original console has not proved its exact release".into());
                }
            }
            checkpoint("close")?;
            let original = agent.console.unwrap();
            let mut target = original.clone();
            target.launch.program = matched_program()?;
            target.continuity = detached(proof);
            target.resume_hint = None;
            let mut aliases: Vec<_> = aliases
                .into_iter()
                .chain(
                    sources
                        .iter()
                        .filter_map(|s| s.terminal.as_deref().cloned()),
                )
                .chain(std::iter::once(original.clone()))
                .filter(|alias| alias.continuity.live_proof().is_some())
                .collect();
            aliases.sort_by_key(|alias| serde_json::to_vec(alias).unwrap_or_default());
            aliases.dedup();
            let intent = ConsoleRelaunch {
                actor: identity.instance,
                owner: identity.record.clone(),
                agent: agent_id,
                source: source.clone(),
                console: original,
                closed_holder: pair.clone(),
                target,
                options: crate::terminal_ipc::TerminalSpawnOptions {
                    initially_visible: false,
                    ..options
                },
                aliases,
                replacement_holder: None,
                closed_replacement: None,
            };
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .begin_console_relaunch(
                    &intent,
                    &sources
                        .iter()
                        .cloned()
                        .map(HostedSession::Chat)
                        .collect::<Vec<_>>(),
                )?;
            intent
        };
        // A real replacement CLI stops waiting when its launching daemon
        // loses the lease. Prove that exact view closed before retrying under
        // this daemon; the independently retained provider is never stopped.
        let ended = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.terminals.get(&intent.source.id).and_then(|record| {
                ((record.handle.is_completed()
                    || intent.target.continuity.live_proof().as_ref() != Some(proof))
                    && intent.recognizes_issued_target(&record.session)
                    && record.handle.holder_identity().is_some_and(|owner| {
                        intent
                            .replacement_holder
                            .as_ref()
                            .is_none_or(|expected| expected == owner)
                    }))
                .then(|| {
                    (
                        record.handle.clone(),
                        record.session.clone(),
                        record.handle.holder_identity().unwrap().clone(),
                    )
                })
            })
        };
        if let Some((worker, issued, owner)) = ended {
            worker.close_with_receipt(&issued, proof)?;
            intent = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retry_console_relaunch(&intent, &owner, &issued, proof)?;
        } else if let Some(owner) = &intent.replacement_holder {
            let present = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminals
                .contains_key(&intent.source.id);
            if !present {
                let original = intent
                    .target
                    .continuity
                    .live_proof()
                    .ok_or("The issued replacement lacks its startup owner")?;
                let role = crate::daemon::holder_registry::OriginalRole::authenticated(
                    owner, &original, proof,
                )?;
                if holder::cleanup::proved_released(owner, proof, role.as_ref())? {
                    intent = registry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .retry_console_relaunch(&intent, owner, &intent.target, proof)?;
                }
            }
        }
        // Old protocol-2 actors require a distinct unpair ACK before a new
        // terminal holder may be installed. Both sides retain the old aliases.
        if pair == Some(&intent.closed_holder)
            || pair.is_some() && pair == intent.closed_replacement.as_ref()
        {
            let mut unpaired = source.clone();
            unpaired.proof = Some(proof.clone());
            unpaired.terminal = None;
            handle.update_native_source(unpaired.clone(), None, None)?;
            checkpoint("unpair")?;
            sources.push(unpaired);
        } else if pair.is_none() {
            if console.is_some() || source.terminal.is_some() {
                return Err("The unpaired console helper returned inconsistent ownership".into());
            }
        } else if intent.replacement_holder.as_ref() != pair {
            return Err("The retained actor names an unknown replacement console holder".into());
        }
        let existing = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(record) = state.terminals.get(&intent.source.id) {
                if record.handle.holder_identity() == Some(&intent.closed_holder)
                    || record.handle.holder_identity().is_some()
                        && record.handle.holder_identity() == intent.closed_replacement.as_ref()
                {
                    if !record.handle.is_completed() {
                        return Err("The closed console worker is still active".into());
                    }
                    state.retire_terminal(intent.source.id);
                    None
                } else {
                    let holder = record
                        .handle
                        .holder_identity()
                        .ok_or("The replacement console has no authenticated holder")?;
                    if !intent.recognizes_issued_target(&record.session)
                        || record.handle.is_completed()
                        || intent
                            .replacement_holder
                            .as_ref()
                            .is_some_and(|expected| expected != holder)
                    {
                        return Err(
                            "Another worker owns the console replacement's preissued target".into(),
                        );
                    }
                    Some(record.handle.clone())
                }
            } else {
                None
            }
        };
        let worker = if let Some(worker) = existing {
            worker
        } else {
            let socket = holder::socket(&holder::directory()?, intent.source.id);
            if crate::daemon::holder_registry::recovery_candidate(
                &socket,
                crate::daemon::holder_registry::Kind::Terminal,
            )?
            .is_some()
            {
                return Err("An unadopted console holder still owns the preissued target; no second view was started".into());
            }
            if intent.replacement_holder.is_some() {
                return Err("The issued replacement console is unavailable; its provider and intent were preserved".into());
            }
            // Another version may have begun this replacement. What it started
            // of it has closed by now, and this one starts its own CLI.
            let mut current = intent.clone();
            current.target.continuity = detached(proof);
            current.target.launch.program = matched_program()?;
            if current != intent {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .update_console_relaunch(&intent, &current)?;
                intent = current;
            }
            super::super::state::spawn_console_replacement(
                host,
                intent.target.clone(),
                intent.options.clone(),
                &intent.aliases,
                requested,
            )
            .map_err(|e| e.message)?
            .1
        };
        checkpoint("spawn")?;
        let owner = worker
            .holder_identity()
            .ok_or("The replacement console did not install its holder")?
            .clone();
        if intent.replacement_holder.is_none() {
            let mut next = intent.clone();
            next.replacement_holder = Some(owner);
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .update_console_relaunch(&intent, &next)?;
            intent = next;
        }
        let terminal = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_terminal_projection(intent.source.id)?;
        if !intent.recognizes_target(&terminal) {
            return Err("The replacement console changed before native re-pairing".into());
        }
        Ok(Some(Prepared {
            intent,
            terminal,
            handle: worker,
            sources,
        }))
    })();
    if let Err(error) = &result {
        // This handle's own evidence still names the runs, where a second
        // inspection by the caller might not be answered.
        let mut sources = previous.to_vec();
        sources.extend([source.clone(), requested.clone()]);
        hold(
            host,
            requested.id,
            &identity.record,
            sources,
            Some(handle.retained_runs()),
            error,
        );
    }
    result
}

#[cfg(test)]
mod macos_console_check_tests {
    use super::is_apple_system_binary;
    use std::path::Path;

    #[test]
    fn apple_system_binaries_are_distinguished_from_user_consoles() {
        assert!(is_apple_system_binary(Path::new(
            "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/Metadata.framework/Versions/A/Support/mdworker"
        )));
        assert!(is_apple_system_binary(Path::new("/usr/libexec/xpcproxy")));
        assert!(!is_apple_system_binary(Path::new(
            "/Applications/cagents.app/Contents/MacOS/cagents"
        )));
        assert!(!is_apple_system_binary(Path::new("/usr/local/bin/cagents")));
    }
}
