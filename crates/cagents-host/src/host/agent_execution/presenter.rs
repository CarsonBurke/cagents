//! Who, inside one of the daemon's terminals, opened a connection.
//!
//! Every process in a terminal inherits that terminal's session authority,
//! so the authority alone cannot say whether the person typed a command in a
//! shell they opened or an agent CLI they started there ran it. The kernel's
//! process tree can: the daemon walks from the connection's peer up to the
//! terminal's first process and reads which of those processes run agent
//! CLIs.
//!
//! Threat model. The person's own shell is theirs, so a command typed there
//! acts as the person, as one typed in a terminal outside cagents does. An
//! agent CLI started in that shell, and every process beneath it, acts as
//! that agent, held to its own permission mode, which its command line and
//! environment name. A process can leave the agent's subtree only by leaving
//! the terminal's process tree altogether, as a daemonized process does: it
//! is then reparented away from the terminal's first process, its ancestry no
//! longer reaches it, and it keeps only the standing the terminal's
//! authority had before this module existed. Evidence that cannot be read
//! completely, or that changes while it is read, likewise counts for
//! nothing. Only an interactive shell counts as the person's, since a program
//! cagents doesn't recognise as an agent CLI, or one that adopts orphaned
//! processes, may run as a terminal's first process. No agent types into the
//! person's shell, even one running in it, since the shell would run what it
//! typed as the person. Only agent CLIs cagents recognises, by the name they
//! were started under, are seen: another program the person runs in their
//! shell, including a known CLI started under another name, acts for them, as
//! it would outside cagents. So does a process an agent detached from itself
//! under a program the person ran it beneath that adopts orphaned processes,
//! such as `tini -s`, since that program, not the agent, is then its parent. Nothing here defends against a process of the same user that
//! runs outside cagents altogether, such as one started through the user's
//! service manager: that process is not hosted and already acts for the
//! person, as it would without cagents.
use crate::{
    agent_execution::{Lineage, Presenter},
    model::{LaunchRecipe, TerminalId},
};
use std::sync::Arc;

use super::super::state::SharedHost;

/// What the daemon sees of a hosted peer's process inside one of its
/// terminals, or `None` when it runs in none it can confirm.
#[cfg(target_os = "linux")]
pub(in crate::host) fn observe(
    host: &SharedHost,
    socket: &std::os::unix::net::UnixStream,
    peer: crate::daemon::PeerCredentials,
) -> Option<Arc<Presenter>> {
    use crate::model::agent_recovery::{ObservedProgram, observed_program};
    let ancestry = crate::daemon::hosted_ancestry(socket, peer).ok()?;
    let root = ancestry.processes.last()?;
    let presentation = host.presentation();
    let (terminal, launch) = presentation.find_started(
        // Which one a holder belongs to is known only once it has started. No
        // start concerns a chat's agent.
        |_| ancestry.in_terminal,
        || presentation.find_live_by_holder(&ancestry.host, root),
    )?;
    let last_index = ancestry.processes.len().saturating_sub(1);
    let mut agents = Vec::new();
    let mut root_is_agent = false;
    for (index, process) in ancestry.processes.iter().enumerate() {
        if let ObservedProgram::Agent(launch) = observed_program(process.pid, process.start)? {
            if index == last_index {
                root_is_agent = true;
            }
            agents.push(crate::agent_execution::PresentedAgent {
                launch,
                process: Some((process.pid, process.start)),
            });
        }
    }
    let person = agents.is_empty() && opened_by_person(host, terminal, &launch);
    Some(Arc::new(Presenter {
        terminal,
        agents,
        root_is_agent,
        person,
    }))
}

#[cfg(not(target_os = "linux"))]
pub(in crate::host) fn observe(
    _host: &SharedHost,
    _socket: &std::os::unix::net::UnixStream,
    _peer: crate::daemon::PeerCredentials,
) -> Option<Arc<Presenter>> {
    None
}

/// Whether `terminal` is an interactive shell the person opened: no agent
/// started it or runs as it. A terminal launched to run a command or a
/// program other than a shell is not one, since that program may be an agent
/// cagents doesn't recognise, or adopt processes that leave an agent's. Any
/// doubt counts as no.
pub(super) fn opened_by_person(
    host: &SharedHost,
    terminal: TerminalId,
    launch: &LaunchRecipe,
) -> bool {
    if !launch.is_interactive_shell() || crate::agent_execution::console_agent(launch).is_some() {
        return false;
    }
    let Ok(registry) = super::registry(host) else {
        return false;
    };
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let unowned = |lineage| matches!(registry.terminal_owner(lineage), Ok(None));
    // An agent's terminal is recorded under its own ID, which a relaunch
    // keeps as its lineage.
    unowned(Lineage(terminal))
        && matches!(registry.session_lineage(terminal), Ok(lineage)
            if lineage.is_none_or(unowned))
        && matches!(registry.agent_for_session(terminal), Ok(None))
}

/// The presenter of `authority` when it is the person, typing in the shell
/// `terminal` they opened.
pub(in crate::host) fn person_in(
    authority: &crate::agent_execution::Authority,
    terminal: TerminalId,
) -> bool {
    authority
        .presenter()
        .is_some_and(|presenter| presenter.person && presenter.terminal == terminal)
}
