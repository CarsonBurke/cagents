use std::{path::Path, time::Duration};

use super::{CloseProofReply, CloseProofRequest, KeptPane, named_process};
use crate::{
    control::ControlClient,
    model::{HostSessionProof, TerminalSession},
    upgrade::{ScanError, UnreadableProcess},
    workspace_model::{removal::TerminalCleanupAuthority, views::TerminalRemovalBasis},
};

pub const UNREACHABLE: &str = "Cagents can't reach its daemon, so this terminal may still be running. The pane was kept. Close it again once the daemon is back.";
/// A window of another version knows these two by their every word, so they
/// keep the ones it was released with. [`KeptPane::shown`] has today's.
pub const STILL_HOSTED: &str = "The daemon still has this terminal, so the pane was kept. Use Retry or Reconnect on the pane to use it.";
pub const CONTINUED: &str = "A running terminal continues this one, so the pane was kept. Use Retry or Reconnect on the pane if it offers them, or stop that terminal and close the pane again.";
const SOURCE_CHANGED: &str = "Cagents couldn't confirm the pane still shows the same stopped terminal. The pane was kept. Try Close again.";
/// Retry holds the lease through attachment, so waiting longer than this would
/// leave the pane looking unresponsive to a click on Close.
pub const LEASE_WAIT: Duration = Duration::from_secs(5);

pub fn holder_of_kind(
    terminal: crate::model::TerminalId,
    kind: crate::daemon::holder_registry::Kind,
) -> Result<Option<i32>, String> {
    crate::daemon::holder_registry::holding_process(terminal, kind)
        .map_err(|error| error.to_string())
}

/// A holder that this daemon didn't adopt is alive, and unlisted, by design.
pub fn registered_holder(terminal: crate::model::TerminalId) -> Result<Option<i32>, String> {
    use crate::daemon::holder_registry::Kind;
    for kind in [Kind::Terminal, Kind::Native] {
        if let Some(pid) = holder_of_kind(terminal, kind)? {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Retry reconnects the console of an agent the daemon holds, and refuses for
/// any other such process, which a reader can't tell apart from here.
pub fn unadopted_refusal(pid: i32) -> String {
    format!(
        "This terminal may still be running in process {pid}, which the daemon isn't showing, so the pane was kept. Press Try again on the pane. If that can't reconnect it and you no longer need what it was running, stop that process, then close the pane again. Otherwise leave the pane in place."
    )
}

/// How Close says that a pane's agent still runs without its console. A window
/// knows by it that ending the agent, once the person agrees, closes the pane.
/// A device's daemon sends only this sentence, so it is part of what the two
/// sides agree on: a window must know it from an older or a newer daemon.
const HELD_AGENT: &str = "This pane's agent may still be working, but its console couldn't reconnect, so the pane was kept.";

/// Only a person's own shell may close an agent, and only one a person started.
pub fn held_agent_refusal(agent: &crate::agent_execution::Agent) -> String {
    let end = match agent.origin {
        crate::agent_execution::Origin::User => format!(
            ", or run `cagents agent close {}` in a terminal outside Cagents to end it",
            agent.id
        ),
        _ => String::new(),
    };
    format!("{HELD_AGENT} Press Try again on the pane to reconnect it{end}.")
}

/// Whether what kept the pane is its own agent, still running without its
/// console.
pub fn kept_for_held_agent(kept: &KeptPane) -> bool {
    kept.reason.starts_with(HELD_AGENT)
}

/// Where a proof reads: the daemon's socket, holder registry, process table,
/// and the exact provider processes it still hosts as native conversations.
pub struct Evidence<'a, H> {
    pub socket: &'a Path,
    pub proc_root: &'a Path,
    pub holder: H,
    pub lease_wait: Duration,
    pub hosted_native: &'a dyn Fn(u32, u64) -> bool,
}

/// `capture` reads the removal basis once the lease is held and the daemon
/// admits work, before any absence is checked: a basis taken after the checks
/// would adopt a replacement that started in between.
pub fn prove_not_hosted_with<T>(
    session: &TerminalSession,
    evidence: Evidence<'_, impl FnOnce(crate::model::TerminalId) -> Result<Option<i32>, String>>,
    leave: &[UnreadableProcess],
    capture: impl FnOnce(&mut ControlClient) -> Result<T, KeptPane>,
) -> Result<(T, Option<crate::chat::Session>), KeptPane> {
    let Evidence {
        socket,
        proc_root,
        holder,
        lease_wait,
        hosted_native,
    } = evidence;
    let completed = matches!(
        session.continuity,
        crate::model::TerminalContinuity::Exited { .. }
            | crate::model::TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_),
                ..
            }
    );
    if !completed
        && session
            .continuity
            .live_proof()
            .filter(HostSessionProof::is_complete)
            .is_none()
    {
        return Err("This pane's saved identity is incomplete, so Cagents can't confirm its terminal has stopped. The pane was kept, and there's no way to close it yet.".into());
    }
    // Retry holds this from discovery through attachment, so an absence read
    // here cannot be a replacement another window is starting.
    let _lease = crate::daemon::RecoveryLease::acquire(socket, lease_wait).map_err(|error| {
        match error {
            crate::daemon::PlatformError::Io(error)
                if error.kind() == std::io::ErrorKind::TimedOut =>
            {
                "Another terminal is being recovered, so the pane was kept. Close it again in a moment."
            }
            _ => UNREACHABLE,
        }
    })?;
    let mut client = ControlClient::connect(socket).map_err(|_| UNREACHABLE)?;
    let current = client.proof().clone();
    if !current.is_complete() {
        return Err(UNREACHABLE.into());
    }
    // A daemon in startup recovery still answers inventory reads, but an
    // unlisted terminal can belong to an original it has yet to recover.
    if client.startup_state().map_err(|_| UNREACHABLE)? != crate::terminal::ipc::StartupState::Ready
    {
        return Err(
            "Startup recovery hasn't confirmed whether this terminal is still running. The pane was kept."
                .into(),
        );
    }
    let basis = capture(&mut client)?;
    let terminals = client
        .list_for_terminal_sources([session])
        .map_err(|_| UNREACHABLE)?;
    let chats = client.list_chats().map_err(|_| UNREACHABLE)?;
    let (_, agents) = client.read_workspace_agents().map_err(|_| UNREACHABLE)?;
    if terminals
        .iter()
        .any(|hosted| hosted.session.id == session.id)
    {
        return Err(STILL_HOSTED.into());
    }
    let origin = session.recovery_origin.unwrap_or(session.id);
    if terminals.iter().any(|hosted| {
        hosted
            .upgrade_sources
            .iter()
            .any(|source| source.id == session.id)
            || (hosted.session.recovery_origin == Some(origin)
                && hosted.session.continuity.can_resume_live(&current))
    }) {
        return Err(CONTINUED.into());
    }
    if chats.iter().any(|chat| {
        chat.id == session.id
            || chat
                .terminal
                .as_ref()
                .is_some_and(|terminal| terminal.id == session.id)
    }) {
        return Err("A conversation still uses this terminal, so the pane was kept. Close that conversation, then close this pane.".into());
    }
    // Removing the pane would leave an open agent with no way to show it,
    // unless the pane is that agent's own conversation, whose provider is gone
    // from the daemon: closing it is then a person closing that conversation,
    // which ends its agent. Carry the exact conversation until the process
    // checks finish; the caller decides how to submit its checked Close.
    let mut agent_conversation = None;
    if let Some(agent) = agents
        .iter()
        .find(|agent| !agent.closed && agent_uses_terminal(agent, session.id))
    {
        let Some(conversation) = lost_conversation_of_pane(agent, session.id, &chats) else {
            return Err(open_agent_refusal(agent, &chats, &current.boot_id).into());
        };
        agent_conversation = Some((agent, conversation.clone()));
    }
    // Authenticate the answer: reaching a socket that reports another identity
    // is not evidence that the daemon holding the runtime's lease answered.
    let owner = crate::daemon::replacement_owner(socket, &current).map_err(|_| UNREACHABLE)?;
    let cannot_confirm = || {
        "Cagents can't confirm this terminal has stopped, so the pane was kept. Try Close again in a moment. If this keeps happening, leave the pane in place.".to_owned()
    };
    if let Some(pid) = holder(session.id).map_err(|error| {
        tracing::warn!(%error, terminal = %session.id, "could not read the holder record for Close");
        cannot_confirm()
    })? {
        // The agent's own helper outlived its console. The daemon can still
        // stop it, which takes the person's consent.
        return Err(match &agent_conversation {
            Some((agent, _)) => held_agent_refusal(agent),
            None => unadopted_refusal(pid),
        }
        .into());
    }
    // Check even when the saved boot is over. No process outlives its boot, but
    // a replacement started on this one carries the saved terminal's lineage
    // and stays unlisted if its daemon failed to adopt it. Another terminal
    // running the same conversation, as after a resume in a second pane, is
    // one the daemon still hosts, and its writer doesn't keep this pane: Retry
    // refuses this pane while that terminal holds the conversation, so keeping
    // it too would leave stopping that terminal as the only way to close it.
    let hosted = terminals.iter().map(|hosted| hosted.session.id);
    let witnessed = std::cell::RefCell::new(Vec::new());
    let another_chat_hosts = |pid, start| {
        if !hosted_native(pid, start) {
            return false;
        }
        witnessed.borrow_mut().push((pid, start));
        true
    };
    let closed_receipt =
        || match crate::terminal::holder::cleanup::has_verified_closed_receipt_for_socket(
            socket,
            session,
            &current.boot_id,
            completed,
        ) {
            Ok(verified) => verified,
            Err(error) => {
                tracing::warn!(
                    %error,
                    terminal = %session.id,
                    "could not verify terminal cleanup receipt for Close"
                );
                false
            }
        };
    let survivor = crate::upgrade::surviving_process_of_terminal(
        session,
        hosted,
        Some(&another_chat_hosts),
        owner,
        proc_root,
        leave,
    );
    let kept = match survivor {
        Ok(None) => None,
        Ok(Some(survivor)) => {
            if survivor.link != crate::upgrade::SurvivorLink::Conversation && closed_receipt() {
                // The first scan stopped on a lineage or unit match, so still
                // rule out any live process writing this exact conversation.
                // Pass no `hosted_elsewhere` exclusions here: `probe` uses a
                // fresh ID so `launched_in_another_terminal` cannot observe
                // `session`'s markers, and passing an empty exclusion list
                // fails closed whenever any non-native conversation writer is
                // still running.
                if let Some(resume) = session
                    .agent_resume_recipe()
                    .filter(|recipe| crate::upgrade::exact_conversation(recipe).is_some())
                {
                    let probe = TerminalSession {
                        id: crate::model::TerminalId::new(),
                        launch: resume,
                        owned_codex_listener: None,
                        recovery_origin: None,
                        predecessor: None,
                        transcript_path: None,
                        resume_hint: None,
                        continuity: session.continuity.clone(),
                    };
                    match crate::upgrade::surviving_process_of_terminal(
                        &probe,
                        std::iter::empty(),
                        Some(&another_chat_hosts),
                        owner,
                        proc_root,
                        leave,
                    ) {
                        Ok(Some(conv))
                            if conv.link == crate::upgrade::SurvivorLink::Conversation =>
                        {
                            Some(survivor_refusal(&conv, PANE_KEPT, "close the pane again").into())
                        }
                        Err(ScanError::Incomplete(_)) => Some(cannot_confirm().into()),
                        Ok(None | Some(_)) | Err(ScanError::Unreadable(_)) => None,
                    }
                } else {
                    None
                }
            } else {
                Some(survivor_refusal(&survivor, PANE_KEPT, "close the pane again").into())
            }
        }
        Err(ScanError::Unreadable(processes)) => {
            if closed_receipt() {
                None
            } else {
                tracing::warn!(
                    terminal = %session.id,
                    unreadable = processes.len(),
                    "could not finish the process check for Close"
                );
                // Close anyway passes over a process only while it is the
                // same one, which takes knowing when it started.
                let can_leave = processes.iter().all(UnreadableProcess::identified);
                Some(KeptPane {
                    reason: unreadable_close_refusal(&processes, can_leave),
                    unreadable: if can_leave { processes } else { Vec::new() },
                })
            }
        }
        Err(error @ ScanError::Incomplete(_)) => {
            tracing::warn!(
                %error,
                terminal = %session.id,
                "could not finish the process check for Close"
            );
            Some(cannot_confirm().into())
        }
    };
    if let Some(kept) = kept {
        return Err(kept);
    }
    if crate::daemon::replacement_owner(socket, &current).map_err(|_| UNREACHABLE)? != owner {
        return Err(UNREACHABLE.into());
    }
    if witnessed
        .into_inner()
        .into_iter()
        .any(|(pid, start)| !hosted_native(pid, start))
    {
        return Err(cannot_confirm().into());
    }
    Ok((
        basis,
        agent_conversation.map(|(_, conversation)| conversation),
    ))
}

pub const NOTHING_STARTED: &str = "so nothing was started";
pub const PANE_KEPT: &str = "so the pane was kept";

/// Retry cannot determine whether the unreadable processes belong to the
/// terminal. Keep their identities in diagnostics and give the user a way
/// to review closing the pane without authorizing a second launch.
pub fn unreadable_retry_refusal() -> String {
    format!(
        "Cagents couldn't confirm that this terminal's earlier processes have exited, {NOTHING_STARTED}. Use Close to review whether you can remove the pane and leave any remaining processes running."
    )
}

/// What Close says when only `processes` kept the pane. `can_leave` says the
/// dialog offers Close anyway, so the text explains what that button does.
pub fn unreadable_close_refusal(processes: &[UnreadableProcess], can_leave: bool) -> String {
    let words = Pronouns::of(processes);
    let checked = format!(
        "Cagents can't check whether {} came from this terminal, {PANE_KEPT}.",
        unreadable_list(processes)
    );
    if !can_leave {
        return format!(
            "{checked} Close the pane again once {} {}.",
            words.subject, words.exits
        );
    }
    let (
        Pronouns {
            subject, object, ..
        },
        keeps,
    ) = (
        words,
        if processes.len() == 1 {
            "keeps"
        } else {
            "keep"
        },
    );
    format!(
        "{checked} Close anyway removes the pane and leaves {object} running: Cagents won't stop or signal {object}. If {subject} did come from this terminal, {subject} {keeps} running with no pane to show {object}. To close the pane without leaving anything, end {object} first, then close it again."
    )
}

struct Pronouns {
    subject: &'static str,
    object: &'static str,
    exits: &'static str,
}

impl Pronouns {
    fn of(processes: &[UnreadableProcess]) -> Self {
        if processes.len() == 1 {
            Self {
                subject: "it",
                object: "it",
                exits: "exits",
            }
        } else {
            Self {
                subject: "they",
                object: "them",
                exits: "exit",
            }
        }
    }
}

/// "ssh-agent (PID 1), gpg-agent (PID 2) and sshd-session (PID 3)".
pub fn unreadable_list(processes: &[UnreadableProcess]) -> String {
    let names: Vec<_> = processes
        .iter()
        .map(|process| named_process(process.name.as_deref(), process.pid))
        .collect();
    match names.as_slice() {
        [] => "a process".into(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub fn unfinished_check_refusal() -> String {
    format!(
        "Cagents couldn't check every running process, {NOTHING_STARTED}: this terminal may still be running. Wait a moment, then press Try again. If this keeps happening, leave the pane in place."
    )
}

/// Says what a finished check found. A pane goes on showing it, so it doesn't
/// claim that the process still runs.
pub fn survivor_refusal(
    survivor: &crate::upgrade::SurvivingProcess,
    outcome: &str,
    next: &str,
) -> String {
    use crate::upgrade::SurvivorLink;
    let process = named_process(survivor.name.as_deref(), survivor.pid);
    match &survivor.link {
        SurvivorLink::Lineage => format!(
            "{process}, started by this terminal, was still running when Cagents checked, {outcome}. Stop it if it hasn't exited, then {next}."
        ),
        SurvivorLink::Conversation => format!(
            "{process} was still running this terminal's conversation when Cagents checked, {outcome}. Stop it if it hasn't exited, then {next}."
        ),
        SurvivorLink::Unit(unit) => format!(
            "{process} was running in {unit}, the systemd unit this terminal was launched in, when Cagents checked, {outcome}. If it came from this terminal, stop it if it hasn't exited, then {next}. Otherwise the pane stays until that process exits."
        ),
    }
}

/// The conversation of an open agent that this pane is, when the daemon no
/// longer hosts it: what the pane's Close closes, as the conversation's own
/// Close would. A scheduled agent is its automation's to end.
pub fn lost_conversation_of_pane<'a>(
    agent: &'a crate::agent_execution::Agent,
    terminal: crate::model::TerminalId,
    hosted: &[crate::chat::Session],
) -> Option<&'a crate::chat::Session> {
    use crate::agent_execution::{HostedSession, Origin};
    match &agent.session {
        Some(HostedSession::Chat(chat))
            if chat.id == terminal
                && !matches!(agent.origin, Origin::Automation { .. })
                && !hosted.iter().any(|hosted| hosted.id == chat.id) =>
        {
            Some(chat)
        }
        _ => None,
    }
}

/// Why closing the agent conversation this pane is was refused, in the
/// daemon's words.
pub fn lost_agent_refusal(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    format!("This pane is an open agent's conversation, which Cagents couldn't close. {reason}.")
}

/// Never names a route the daemon is certain to refuse.
pub fn open_agent_refusal(
    agent: &crate::agent_execution::Agent,
    hosted: &[crate::chat::Session],
    boot: &crate::model::BootId,
) -> String {
    use crate::agent_execution::Origin;
    if !agent_close_can_release(agent, hosted, boot) {
        return "An open agent still uses this terminal and Cagents can't confirm it has stopped, so the pane was kept. There's no way to close this pane yet.".into();
    }
    // The daemon only lets an agent's owner close it. A person's own shell owns
    // the agents a person started, but a shell in a Cagents terminal counts as
    // that terminal's session and is refused.
    match agent.origin {
        Origin::User => format!(
            "An open agent still uses this terminal, so the pane was kept. Close the agent first by running `cagents agent close {}` in a terminal outside Cagents, then close the pane again.",
            agent.id
        ),
        Origin::Browser => "An open browser command still uses this terminal, so the pane was kept.".into(),
        Origin::Child { .. } | Origin::Automation { .. } => "An open agent started by another session or automation still uses this terminal, so the pane was kept. Only what started it can close it. Close this pane again after that.".into(),
    }
}

/// Whether the daemon has a way to close this agent: something to stop its
/// session with, or a changed kernel boot proving that session has gone. A
/// launch still pending isn't visible from here, and neither is what the daemon
/// checks before relying on the boot, so this can be optimistic.
pub fn agent_close_can_release(
    agent: &crate::agent_execution::Agent,
    hosted: &[crate::chat::Session],
    boot: &crate::model::BootId,
) -> bool {
    use crate::agent_execution::{HostedSession, Origin};
    match &agent.session {
        None => true,
        Some(HostedSession::Terminal(_)) => false,
        Some(HostedSession::Chat(session)) => {
            session.closes_without_hosted_actor()
                // The daemon closes a retained actor that died without its
                // retirement once nothing of it can still run.
                || session.native_continuity.is_retained_actor()
                || hosted.iter().any(|chat| chat.id == session.id)
                // A scheduled agent is its automation's to end, so the daemon
                // doesn't take this route for one.
                || (!matches!(agent.origin, Origin::Automation { .. })
                    && session
                        .proof
                        .as_ref()
                        .is_some_and(|saved| saved.is_complete() && saved.boot_id != *boot))
        }
    }
}

pub fn agent_uses_terminal(
    agent: &crate::agent_execution::Agent,
    terminal: crate::model::TerminalId,
) -> bool {
    use crate::agent_execution::HostedSession;
    agent
        .console
        .as_ref()
        .is_some_and(|console| console.id == terminal)
        || match &agent.session {
            Some(HostedSession::Terminal(session)) => session.id == terminal,
            Some(HostedSession::Chat(chat)) => {
                chat.id == terminal
                    || chat
                        .terminal
                        .as_ref()
                        .is_some_and(|source| source.id == terminal)
            }
            None => false,
        }
}

/// The removal basis Close captures before it checks anything: it must show no
/// worker is hosted for the terminal and be one the authority permits.
pub fn capture_absent_basis<'a>(
    authority: &'a TerminalCleanupAuthority,
    session: &'a TerminalSession,
) -> impl FnOnce(&mut ControlClient) -> Result<TerminalRemovalBasis, KeptPane> + 'a {
    move |client| {
        if !authority.matches_source(session) {
            return Err(SOURCE_CHANGED.into());
        }
        let basis = authority
            .read_basis(client, session)
            .map_err(|_| KeptPane::from(SOURCE_CHANGED))?;
        match basis {
            TerminalRemovalBasis::Absent { .. } if authority.permits_resolved(&basis) => Ok(basis),
            _ => Err(STILL_HOSTED.into()),
        }
    }
}

/// A window's [`CloseProofRequest`], answered where its terminal would
/// run. Whether the daemon admits the caller is decided before this runs.
pub fn answer(
    request: CloseProofRequest,
    evidence: Evidence<'_, impl FnOnce(crate::model::TerminalId) -> Result<Option<i32>, String>>,
) -> CloseProofReply {
    let CloseProofRequest {
        session,
        leave,
        authority,
    } = request;
    match prove_not_hosted_with(
        &session,
        evidence,
        &leave,
        capture_absent_basis(&authority, &session),
    ) {
        Ok((basis, Some(conversation))) => CloseProofReply::Retained {
            basis,
            conversation: Box::new(conversation),
        },
        Ok((basis, None)) => CloseProofReply::Proven(basis),
        Err(kept) => CloseProofReply::Kept(kept),
    }
}
