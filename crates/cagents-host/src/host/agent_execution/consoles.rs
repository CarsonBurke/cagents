//! Puts an agent's console away when its process ends or its conversation
//! goes on elsewhere, and opens another. A console only shows the agent, so it
//! can go while the conversation stays, and the agent's pane shows that until
//! there is a console again.
use super::{SharedHost, SharedRegistry, agent_gate, announce, create_console, mailbox, registry};
use crate::{
    agent_execution::{
        Agent, HostedSession, Origin, Surface, console_agent, same_chat_process,
        same_terminal_process,
    },
    chat::{self, Session},
    model::{CardId, CardKind, RunId, TerminalId, TerminalSession},
    terminal::TerminalHandle,
};

/// Ends `console`, which the agent in `handle` is paired with, and leaves the
/// agent running as `alone`. The pair stands until the console is proved
/// ended: whoever cleans up after a crash in between learns of it there.
pub(super) fn end(
    host: &SharedHost,
    handle: &chat::runtime::Handle,
    alone: Session,
    console: &TerminalSession,
    worker: &TerminalHandle,
) -> Result<(), String> {
    let id = alone.id;
    let (shown, proof) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let terminal = state
            .terminals
            .get(&id)
            .filter(|record| {
                record.handle.same_worker(worker)
                    && crate::host::chat::matches_paired_terminal(
                        &record.session,
                        console,
                        state.proof(),
                    )
            })
            .ok_or("the exact console is no longer registered; its pairing was retained")?;
        (terminal.session.clone(), state.proof().clone())
    };
    let ended = if worker.holder_identity().is_some() {
        worker.close_with_receipt(console, &proof)
    } else {
        worker.shutdown().map_err(|error| error.to_string())
    };
    ended.map_err(|close| {
        format!("console teardown is unconfirmed: {close}. Its exact pairing was retained.")
    })?;
    handle
        .update_native_source(alone, None, None)
        .map_err(|rollback| {
            format!(
                "console ownership rollback is unconfirmed: {rollback}. Its cleanup proof and pair were retained."
            )
        })?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(record) = state
        .chats
        .get_mut(&id)
        .filter(|record| record.handle().same_actor(handle))
    {
        record.set_terminal(None);
        record.console_recipe = None;
        record.paired_terminal = None;
    }
    if state.terminals.get(&id).is_some_and(|record| {
        crate::host::chat::matches_paired_terminal(&record.session, &shown, state.proof())
            && record.handle.same_worker(worker)
    }) {
        state.retire_terminal(id);
    }
    Ok(())
}

/// Ends the console of the agent that runs in `chat`, whose conversation goes
/// on in another process. Returns the conversation as it runs without one.
pub(super) fn put_away(
    host: &SharedHost,
    chat: TerminalId,
    handle: &chat::runtime::Handle,
) -> Result<Session, String> {
    let paired = || -> Result<_, String> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&chat)
            .filter(|record| record.handle().same_actor(handle))
            .ok_or("the conversation is no longer hosted")?;
        let session = record.current_session();
        match (&session.terminal, &record.paired_terminal) {
            (Some(console), Some(worker)) if record.owns_execution_console() => {
                let console = (**console).clone();
                let worker = worker.clone();
                Ok((session, Some((console, worker))))
            }
            (_, None) => Ok((session, None)),
            _ => Err("a terminal that is no agent's console shares the conversation".into()),
        }
    };
    let registry = registry(host)?;
    let agent = match paired()? {
        (_, Some((console, _))) => {
            console_agent(&console.launch).ok_or("the console names no agent")?
        }
        (session, None) => {
            let agent = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_for_session(chat)?;
            match agent {
                Some(agent) if agent.console.is_some() => agent.id,
                _ => return Ok(session),
            }
        }
    };
    // Nothing is sent to the agent, and it isn't closed, meanwhile.
    let gate = agent_gate(host, agent);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let (session, pair) = paired()?;
    let bound = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agent(agent)?;
    let Some((console, worker)) = pair else {
        forget_ended(host, &registry, &bound, &session)?;
        return Ok(session);
    };
    let recorded = bound
        .console
        .as_ref()
        .filter(|recorded| !bound.closed && same_terminal_process(recorded, &console))
        .ok_or("the agent has another console than its conversation")?;
    let alone = Session {
        terminal: None,
        ..session
    };
    if !matches!(&bound.session, Some(HostedSession::Chat(bound)) if same_chat_process(bound, &alone))
    {
        return Err("the agent runs in another process than its console".into());
    }
    end(host, handle, alone.clone(), &console, &worker)?;
    unbind(host, &registry, &bound, &alone, recorded)?;
    Ok(alone)
}

/// Drops the console of the agent that ran in `source`, whose provider ended:
/// by itself, or killed with its daemon, or with an earlier boot. Returns the
/// conversation, which reopens without it, or `None` where there is none to
/// drop or its provider may still run: its helper then has the console. A
/// start that failed after an earlier drop leaves a conversation that still
/// names the console its agent no longer has, and is given it without again.
pub(super) fn drop_ended(
    host: &SharedHost,
    registry: &SharedRegistry,
    source: &Session,
) -> Result<Option<Session>, String> {
    let read = |id| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(id)
    };
    let Some(agent) = read(source.id)? else {
        return Ok(None);
    };
    let gate = agent_gate(host, agent.id);
    let dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let Some(agent) = read(source.id)?.filter(|agent| !agent.closed) else {
        return Ok(None);
    };
    let Some(HostedSession::Chat(bound)) = &agent.session else {
        return Ok(None);
    };
    let recorded = agent.console.as_ref();
    let Some(console) = recorded.or(source.terminal.as_deref()) else {
        return Ok(None);
    };
    // Codex's own terminal shares its server and reopens with it.
    if console_agent(&console.launch) != Some(agent.id) {
        return Ok(None);
    }
    let proof = host.proof();
    let mut finished = None;
    let _dispatch = if crate::host::chat::from_earlier_boot(host, source)
        || crate::host::chat::from_earlier_boot(host, bound)
    {
        crate::host::chat::require_ended_resume_terminal(host, console, proof, true)?;
        dispatch
    } else {
        // What this daemon has ends through its own workers. Release the gate
        // around retained teardown because lost-helper cleanup coordinates
        // through the same agent gate.
        drop(dispatch);
        finished =
            crate::host::chat::retained_actor::finish_exited_with_console(host, bound.id, console)?;
        let dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
        let current = read(source.id)?.filter(|current| {
            !current.closed
                && matches!(
                    &current.session,
                    Some(HostedSession::Chat(current)) if same_chat_process(current, bound)
                )
                && current.console == agent.console
        });
        if current.is_none() {
            return Ok(None);
        }
        if finished.is_none() {
            let this_boot = console
                .continuity
                .live_proof()
                .is_some_and(|opened| opened.is_complete() && opened.boot_id == proof.boot_id);
            if !this_boot || !crate::host::chat::provider_ended(host, source)? {
                return Ok(None);
            }
            crate::host::chat::require_console_ended(host, console)?;
        }
        dispatch
    };
    // `source` can have the conversation's ID where the agent's record lacks it.
    let session = finished.unwrap_or_else(|| {
        let named = if same_chat_process(bound, source) {
            source
        } else {
            bound
        };
        Session {
            terminal: None,
            ..named.clone()
        }
    });
    if recorded.is_some() {
        unbind(host, registry, &agent, &session, console)?;
    }
    Ok(Some(session))
}

/// Drops the consoles that ended with an earlier boot, as the next prompt to
/// their agents would. Nothing runs in one, and starting its command again
/// would show an agent that doesn't run, so its pane shows the saved
/// conversation, which goes on from there. An agent no pane shows yet keeps
/// its console, by which a window finds it. An automation's run is its
/// automation's to put away, and keeps its terminal for the saved output.
pub(super) fn drop_from_earlier_boots(host: &SharedHost) -> Result<(), String> {
    let registry = registry(host)?;
    let agents = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .agents(None)?;
    for agent in agents {
        let (Some(console), Some(HostedSession::Chat(session))) = (&agent.console, &agent.session)
        else {
            continue;
        };
        if matches!(agent.origin, Origin::Automation { .. })
            || !crate::host::chat::from_earlier_boot(host, session)
        {
            continue;
        }
        let pane = CardId::from_uuid(agent.id.as_uuid());
        let view = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pane_view(pane);
        let view = match view {
            Ok(view) => view,
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "could not read the pane of an agent whose console ended");
                continue;
            }
        };
        if !view.is_some_and(|view| {
            view.panes.iter().any(|shown| {
                shown.id == pane
                    && matches!(&shown.kind, CardKind::Terminal(shown) if shown.id == console.id)
            })
        }) {
            continue;
        }
        match mailbox::with_control(host, || drop_ended(host, &registry, session)) {
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                tracing::warn!(agent = %agent.id, %error, "an ended console stays in its agent's pane");
            }
            // The next daemon does it.
            None => return Ok(()),
        }
    }
    Ok(())
}

/// Drops the console `agent` still records although its conversation `session`,
/// which runs here, has none: a pair stands until its console is proved ended,
/// so this daemon ended that console and couldn't save that it did. Returns
/// whether the agent has none now.
fn forget_ended(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    session: &Session,
) -> Result<bool, String> {
    let Some(console) = &agent.console else {
        return Ok(true);
    };
    // Codex's own terminal shares its server, and is no pair of a helper's.
    if agent.closed
        || console_agent(&console.launch) != Some(agent.id)
        || !matches!(&agent.session, Some(HostedSession::Chat(bound)) if same_chat_process(bound, session))
    {
        return Ok(false);
    }
    let ended = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        !state.terminal_is_live(&console.id)
            && state.chats.get(&session.id).is_some_and(|record| {
                record.paired_terminal.is_none() && record.session().terminal.is_none()
            })
    };
    if ended {
        unbind(host, registry, agent, session, console)?;
    }
    Ok(ended)
}

/// Whether `agent`, which is to have a console and is about to be prompted in
/// `session`, needs one opened. Its caller holds the agent's gate.
pub(super) fn lacks(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    session: &Session,
) -> bool {
    if agent.console.is_none() {
        return true;
    }
    let unpaired = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state.chats.get(&session.id);
        record.is_some_and(|record| record.paired_terminal.is_none())
    };
    unpaired
        && forget_ended(host, registry, agent, session).unwrap_or_else(|error| {
            tracing::warn!(agent = %agent.id, %error, "an agent goes on without its console, which it still names");
            false
        })
}

fn unbind(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: &Agent,
    session: &Session,
    console: &TerminalSession,
) -> Result<(), String> {
    crate::host::chat::console_checkpoint("end")?;
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .unbind_agent_console(agent.id, session, console)?;
    announce(host, registry);
    Ok(())
}

/// Opens a console for the agent that runs in `chat` where it is to have one
/// and doesn't. Its next prompt opens one that can't be opened now.
pub(super) fn open(host: &SharedHost, chat: TerminalId, run: Option<RunId>) {
    let opened = mailbox::with_open_control(host, || open_admitted(host, chat, run));
    if let Some(Err(error)) = opened {
        tracing::warn!(%chat, %error, "an agent goes on without its console");
    }
}

fn open_admitted(host: &SharedHost, chat: TerminalId, run: Option<RunId>) -> Result<(), String> {
    let registry = registry(host)?;
    let read = || {
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_for_session(chat)?;
        Ok::<_, String>(
            agent.filter(|agent| !agent.closed && agent.spec.surface == Surface::Terminal),
        )
    };
    let Some(agent) = read()? else {
        return Ok(());
    };
    let gate = agent_gate(host, agent.id);
    let _dispatch = gate.lock().unwrap_or_else(|p| p.into_inner());
    let Some(agent) = read()? else {
        return Ok(());
    };
    let (session, handle) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state
            .chats
            .get(&chat)
            .filter(|record| record.provider_running() && record.paired_terminal.is_none())
        else {
            return Ok(());
        };
        (record.session(), record.handle())
    };
    if !forget_ended(host, &registry, &agent, &session)? {
        return Ok(());
    }
    let output = match run {
        Some(run) => keeps_output(&registry, &agent, run)?,
        None => false,
    };
    create_console(host, &registry, agent.id, &session, &handle, output)
        .map_err(|error| error.run_failure().1)
}

/// Whether what the console of `agent` prints during `run` is kept for a
/// reader who opens the automation's run later.
pub(super) fn keeps_output(
    registry: &SharedRegistry,
    agent: &Agent,
    run: RunId,
) -> Result<bool, String> {
    Ok(matches!(agent.origin, Origin::Automation { .. })
        && registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .automation_records_console(run)?)
}
