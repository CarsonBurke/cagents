//! Admit saved command prompts through the ordinary agent execution registry
//! and let its dispatcher and courier own delivery.

use super::*;
use crate::{
    commands::{AccountReset, RunError, RunOutcome, RunSummary, RunWait},
    host::model::{
        EARLIER_MESSAGES,
        command_runs::{Prepared, SubmissionError},
    },
};

/// `launch` is what a new agent starts with, on the account chosen and
/// reserved for it; `request` keeps what was asked for. `led` is what the
/// caller settles of it by what starts it, and `ceiling` what the caller may
/// let an agent do.
pub(in crate::host) fn submit_command(
    host: &SharedHost,
    origin: &Origin,
    request: Submit,
    command: &Prepared<'_>,
    launch: Option<(Spec, account_selection::ReservationGuard)>,
    led: Led,
    ceiling: Option<&crate::agent_execution::permission::Ceiling>,
) -> Result<RunOutcome, RunError> {
    request
        .validate_client()
        .map_err(RunError::InvalidRequest)?;
    if mailbox::refuses_for_update(host)
        || (matches!(request.destination, Destination::New(_)) && mailbox::defers_for_update(host))
    {
        return Err(RunError::Unavailable(NEW_WORK_HELD.into()));
    }
    let registry = registry(host).map_err(RunError::Unavailable)?;
    let (agent, directory, recorded) = match &request.destination {
        Destination::Existing(id) => {
            if let Some(reset_ms) = usage_limit(host, &registry, *id)
                .map_err(RunError::Unavailable)?
                .and_then(|limit| limit.resets_at)
                .and_then(|seconds| u64::try_from(seconds).ok())
                .map(|seconds| seconds.saturating_mul(1000))
                .filter(|reset| *reset > now())
            {
                return Err(RunError::NoEligibleAccount {
                    earliest: command.routing.map(|route| AccountReset {
                        provider: route.provider,
                        account: route.account.clone(),
                        reset_ms,
                    }),
                });
            }
            (Some(*id), None, None)
        }
        Destination::Saved(..) => {
            return Err(RunError::InvalidRequest(
                "A saved command starts a conversation of its own".into(),
            ));
        }
        Destination::New(spec) => {
            let projects = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .projects()
                .map_err(RunError::Unavailable)?;
            let directory = working_directory::admit(
                &spec.target.directory,
                &spec.target.repository,
                &projects,
            )
            .map_err(RunError::InvalidRequest)?;
            super::super::worktree_removal::ensure_outside_directory(host, &directory)
                .map_err(|error| RunError::Unavailable(error.message))?;
            let identity =
                working_directory::identity(&directory).map_err(RunError::Unavailable)?;
            (None, Some(directory), Some(identity))
        }
    };

    let (selected, reservation) = launch.unzip();
    let mut attempts = 0;
    let mut accepted = loop {
        if let Some(agent) = agent {
            mailbox::hand_earlier(host, &registry, origin, agent)
                .map_err(|error| RunError::Unavailable(error.to_string()))?;
        }
        let result = {
            let mut store = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(agent) = agent {
                refuse_widened(&store, ceiling, agent).map_err(RunError::PermissionDenied)?;
            }
            store.submit_command_agent(
                origin,
                &request,
                selected.as_ref(),
                recorded,
                led,
                command,
                now(),
            )
        };
        match result {
            Err(SubmissionError::Execution(crate::agent_execution::AcceptanceError::Invalid(
                message,
            ))) if message == EARLIER_MESSAGES && attempts < 3 => {
                attempts += 1;
            }
            Err(SubmissionError::Run(error)) => return Err(error),
            Err(SubmissionError::Execution(error)) => {
                return Err(RunError::Unavailable(error.to_string()));
            }
            Ok(accepted) => break accepted,
        }
    };
    if let (Some(reservation), RunOutcome::Started(run) | RunOutcome::ContinuedInBackground(run)) =
        (reservation, &accepted.outcome)
    {
        // Bound before dispatch, which releases it once the conversation
        // works or fails to start. A run awaiting confirmation may never
        // start, so it holds none; any other outcome releases it here.
        reservation.bind(run.id);
    }
    if let Some(receipt) = accepted.accepted {
        // An existing agent may be running a turn that no agent_run started
        // (such as one the person typed directly in chat). Check before waking
        // the courier so this run's own dispatch cannot be mistaken for one.
        if agent.is_some()
            && let Some(summary) = outcome_summary_mut(&mut accepted.outcome)
            && summary.state == State::Accepted
            && summary.waits.is_none()
            && matches!(
                provider(host, &registry, &receipt.agent, false),
                Ok(Some(Provider::Busy(_)))
            )
        {
            summary.waits = Some(RunWait::Agent);
        }
        // The person's, who may have put words of their own in it.
        if *origin == Origin::User
            && let Some(session) = &receipt.agent.session
        {
            host.services().written().note(host, session.id());
        }
        // Existing prompts keep their place in the courier queue. A new agent
        // retains the exact directory from admission through its first start.
        announce(host, &registry);
        if let Some(directory) = directory
            && let Err(error) = dispatch_accepted_in_directory(host, receipt, directory)
        {
            tracing::warn!(%error, "cannot dispatch accepted command");
        }
    }
    Ok(accepted.outcome)
}

fn outcome_summary_mut(outcome: &mut RunOutcome) -> Option<&mut RunSummary> {
    match outcome {
        RunOutcome::Started(run)
        | RunOutcome::AlreadyRunning(run)
        | RunOutcome::Replayed(run)
        | RunOutcome::ContinuedInBackground(run) => Some(run),
        RunOutcome::AwaitingConfirmation(_) => None,
    }
}

pub(in crate::host) fn command_recipient_mode(host: &SharedHost, agent: &Agent) -> Option<String> {
    let Some(HostedSession::Chat(session)) = &agent.session else {
        return None;
    };
    live_chat(host, session)?.permission_mode()
}
