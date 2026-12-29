//! Which account a new agent that waited to start starts on, where its
//! project was given another one meanwhile.
//!
//! The project's, as the person's latest choice, if a new agent asked for now
//! by whoever started this one would get the same permissions there.
//! Otherwise the one it was accepted on. It is settled once, as the agent
//! takes its slot, and its run says which it is. One that somebody named an
//! account for, or that ever started, stays where it was. An automation's
//! agent does too: its scheduler chooses its account.

use super::{
    SharedRegistry,
    account_selection::{self, AccountSelection, Routing},
    running_ceiling, starting,
};
use crate::{
    account::{Account, routing::Hold},
    agent_execution::{
        Agent, MAX_PARENT_DEPTH, Origin, Run, STARTED_ON, Spec, permission::KeepsSandbox,
    },
    host::{account_lifecycle, model::Cause, state::SharedHost},
};
use std::sync::Arc;

/// `agent` and `run`, its next, as the agent starts, or why it can't start on
/// any account. Decides from usage already read: the courier asks no provider.
pub(super) fn settle(
    host: &SharedHost,
    registry: &SharedRegistry,
    agent: Agent,
    run: Run,
) -> Result<Result<(Agent, Run), String>, String> {
    let follows_project = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(agent.origin, Origin::Automation { .. })
            || !registry.agent_never_started(&agent)?
        {
            return Ok(Ok((agent, run)));
        }
        let settled = run
            .result
            .diagnostic
            .as_deref()
            .is_some_and(|said| said.starts_with(STARTED_ON));
        !settled && registry.agent_hold(&agent)? == Some(Hold::Preferred)
    };
    // Its launch says what is wrong where the accounts can't be read.
    let Ok(accounts) = AccountSelection::current(host) else {
        return Ok(Ok((agent, run)));
    };
    let spec = &agent.spec;
    let accepted = accounts.select(spec);
    let given = follows_project
        .then(|| accounts.given_instead(spec))
        .flatten();
    let Some(given) = given else {
        return Ok(accepted.map(|_| (agent, run)));
    };
    let refused = refused(host, &agent, &given);
    let unfit = refused.or_else(|| unfit(&accounts, spec, &given));
    let (account, said) = match (accepted, unfit) {
        (Ok(accepted), Some(why)) => {
            let said = stayed(&accounts, &accepted, &given, why);
            (accepted, said)
        }
        (Err(gone), _) if refused.is_some() => return Ok(Err(gone)),
        // With its own account gone, it finds out there what this one lacks.
        _ => {
            let said = moved(&accounts, &given);
            (given, said)
        }
    };
    let unlisted = accounts.unlisted(
        &account,
        spec.model.as_deref(),
        spec.reasoning_effort.as_deref(),
    );
    let settled = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .settle_agent_account(&agent, &run, account.id(), said, unlisted.as_deref())?;
    if agent.spec.account.as_ref() != Some(&account.id()) {
        // Its work counts against the account it starts on.
        account_selection::release_run(host, run.id, false);
        let reservations = Arc::clone(host.account_reservations());
        Routing::lock(&reservations)
            .reserve(
                &account,
                accounts.proposal().autonomous,
                accounts.now(),
                None,
            )
            .bind(run.id);
    }
    Ok(Ok(settled))
}

/// Why `agent` can't start on `account` at all: the account is on its way out,
/// or whoever started the agent can't be shown to be able to start one with
/// its permissions there now. That covers a plain no and what can't be told,
/// as from a shell or a starter that has ended.
fn refused(host: &SharedHost, agent: &Agent, account: &Account) -> Option<&'static str> {
    if account_lifecycle::admit_agent(host, account).is_err() {
        return Some("is being removed");
    }
    (!keeps_permissions(host, agent, account).unwrap_or(false))
        .then_some("wasn't used: cagents can't confirm that it keeps its permissions there")
}

/// Whether a new agent asked for now by whoever started `agent`, in its mode,
/// would be admitted on `account` in just that mode. What can't be read
/// admits nothing.
fn keeps_permissions(host: &SharedHost, agent: &Agent, account: &Account) -> Result<bool, String> {
    let spec = &agent.spec;
    let admitted = match &agent.origin {
        Origin::User => true,
        Origin::Child { parent } => {
            let Some(mode) = spec.permission_mode.as_deref() else {
                return Ok(false);
            };
            // One that keeps its starter's sandbox never waits.
            running_ceiling(host, *parent, MAX_PARENT_DEPTH)?.is_some_and(|ceiling| {
                ceiling.keeps_sandbox() == KeepsSandbox::No
                    && ceiling
                        .child(spec.provider, Some(mode))
                        .is_ok_and(|admitted| admitted == mode)
            })
        }
        Origin::Automation { .. } | Origin::Browser => false,
    };
    Ok(admitted && starting::keeps_mode(spec, account)?)
}

/// What `account` lacks now to take an agent with `spec`.
fn unfit(accounts: &AccountSelection, spec: &Spec, account: &Account) -> Option<&'static str> {
    let model = spec.model.as_deref();
    let effort = spec.reasoning_effort.as_deref();
    let stopped = accounts
        .stops(account, model, effort)
        .or_else(|| accounts.stopped_when_read(account, model, effort));
    match stopped {
        Some(Cause::SignIn) => Some("is signed out"),
        Some(_) => Some("is at its limit"),
        None => starting::unlisted(spec, accounts.catalog(account).as_ref())
            .map(|_| "doesn't list its model or effort"),
    }
}

fn moved(accounts: &AccountSelection, given: &Account) -> String {
    let project = "the account its project uses now";
    match accounts.label(given) {
        Some(name) => format!("{STARTED_ON}{name}, {project}."),
        None => format!("{STARTED_ON}{project}."),
    }
}

fn stayed(accounts: &AccountSelection, accepted: &Account, given: &Account, why: &str) -> String {
    let own = "the account it was accepted with";
    let own = match accounts.label(accepted) {
        Some(name) => format!("{name}, {own}"),
        None => own.to_owned(),
    };
    let project = match accounts.label(given) {
        Some(name) => format!("{name}, which its project uses now,"),
        None => "The account its project uses now".to_owned(),
    };
    format!("{STARTED_ON}{own}. {project} {why}.")
}
