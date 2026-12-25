//! New agents that wait to start while their project is given another account.
//!
//! One is neither moved to that account, where other settings apply than those
//! it was accepted with, nor started on the one its project left: it ends, and
//! says so. One that somebody named an account for, or that ever started, goes
//! on as it was. An automation's agent does too: its scheduler chooses its
//! account.

use super::{SharedRegistry, account_selection::AccountSelection};
use crate::{
    account::{info::WaitingAgents, routing::Hold},
    agent_execution::{Agent, Origin},
    host::model::Registry,
};

/// Why `agent`, which has a prompt to send, doesn't start, if its project was
/// given another account since it was accepted.
pub(super) fn refusal(registry: &SharedRegistry, agent: &Agent) -> Result<Option<String>, String> {
    let goes_by_project =
        goes_by_project(&registry.lock().unwrap_or_else(|p| p.into_inner()), agent)?;
    if !goes_by_project {
        return Ok(None);
    }
    let accounts = AccountSelection::installation()?;
    Ok(accounts.given_instead(&agent.spec).map(|given| {
        let name = accounts.label(&given).unwrap_or("another account");
        format!(
            "Not started: its project now uses {name}. Start it again with the account you want."
        )
    }))
}

/// The agents that [`refusal`] would end, by the project and account they were
/// accepted with, if that project were given another account now.
pub(super) fn waiting(registry: &SharedRegistry) -> Result<Vec<WaitingAgents>, String> {
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let mut waiting: Vec<WaitingAgents> = Vec::new();
    for accepted in registry.queued_agent_runs()? {
        let agent = accepted.agent;
        if !goes_by_project(&registry, &agent)? {
            continue;
        }
        let Some(account) = agent.spec.account else {
            continue;
        };
        let repository = agent.spec.target.repository;
        match waiting
            .iter_mut()
            .find(|counted| counted.repository == repository && counted.account == account)
        {
            Some(counted) => counted.agents += 1,
            None => waiting.push(WaitingAgents {
                repository,
                provider: agent.spec.provider,
                account,
                agents: 1,
            }),
        }
    }
    Ok(waiting)
}

/// Whether `agent` has yet to start, on an account nobody named for it.
fn goes_by_project(registry: &Registry, agent: &Agent) -> Result<bool, String> {
    Ok(!matches!(agent.origin, Origin::Automation { .. })
        && registry.agent_never_started(agent)?
        && registry.agent_hold(agent)? == Some(Hold::Preferred))
}
