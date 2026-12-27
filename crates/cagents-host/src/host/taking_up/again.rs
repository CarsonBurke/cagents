//! Asks the helpers of the sessions that a start left again.
//!
//! A helper can have been slow or stopped when the daemon asked it, and goes on
//! with its session either way. It is asked until it answers or has ended, in
//! growing intervals, and at once when somebody wants its session. Nothing
//! waits for that: a request holds back an update or a shutdown only once the
//! helper has answered.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, PoisonError},
    thread,
    time::Duration,
};

use super::{Kind, Left, TerminalId, is_held, is_here, with_helper};
use crate::{
    agent_execution::{HostedSession, Run},
    chat::Session,
    daemon::holder_registry,
    host::{
        agent_execution, chat, save_agent_pane_identities,
        service::{self, Backoff, Next},
        state::{self, SharedHost},
        workspace,
    },
    terminal_ipc::StartupState,
};

/// The first interval, and the shortest one between two attempts.
const SOON: Duration = Duration::from_secs(1);
/// The longest interval.
const AT_LEAST_EVERY: Duration = Duration::from_secs(5 * 60);

/// Asks beside everything else until no session is left to come back. Call it
/// before the daemon takes up work, which any chat that comes back may get.
pub(in crate::host) fn start(host: &SharedHost) {
    let taking_up = host.lifecycle().taking_up();
    if taking_up.is_interrupted()
        || taking_up.returning().is_empty()
        // More is uncertain then than one session, and nothing is taken up.
        || matches!(host.startup_state(), StartupState::Retained { .. })
    {
        return;
    }
    let left = LeftAlone::of(host);
    let (lifecycle, host) = (host.lifecycle().clone(), Arc::downgrade(host));
    let mut intervals = Backoff::new(SOON);
    let asking = service::spawn("cagentsd-take-up-again", SOON, move || {
        thread::sleep(SOON);
        let interval = intervals.fail().min(AT_LEAST_EVERY);
        lifecycle.taking_up().wait_until_wanted(interval);
        match host.upgrade() {
            Some(host) if !stopping(&host) => left.ask(&host),
            _ => Next::Stop,
        }
    });
    if let Err(error) = asking {
        tracing::warn!(%error, "sessions whose helpers didn't answer come back with the next start");
    }
}

fn stopping(host: &SharedHost) -> bool {
    host.lifecycle().shutting_down()
        || host.lifecycle().shutdown_requested()
        || crate::daemon::termination_requested()
}

/// What the agents in the chats that a start left had been sent, which it left
/// alone. A run that is sent later has an answer of its own.
pub(in crate::host) struct LeftAlone(BTreeMap<TerminalId, Agent>);

impl LeftAlone {
    pub(in crate::host) fn of(host: &SharedHost) -> Self {
        let returning = host.lifecycle().taking_up().returning();
        let chats = returning
            .into_iter()
            .filter(|(kind, _)| *kind == Kind::Native);
        let agents = chats.filter_map(|(_, id)| {
            let agent = Agent::of(host, id).unwrap_or_else(|error| {
                tracing::warn!(session = %id, %error, "what a chat had been sent stays open until the next start");
                None
            });
            Some((id, agent?))
        });
        Self(agents.collect())
    }

    /// Asks each helper once more.
    pub(in crate::host) fn ask(&self, host: &SharedHost) -> Next {
        let taking_up = host.lifecycle().taking_up();
        let returning: Vec<_> = taking_up.returning().into_iter().collect();
        let back = state::side_by_side::each(&returning, |&(kind, id)| {
            self.ask_one(host, kind, id).unwrap_or_else(|error| {
                tracing::warn!(session = %id, %error, "a session that was left with its helper could not be taken up");
                false
            })
        });
        if back.contains(&true) {
            settle_in(host);
            #[cfg(target_os = "macos")]
            crate::host::chat::capacity::provider_retirement::wake();
        }
        if taking_up.returning().is_empty() {
            Next::Stop
        } else {
            Next::Continue
        }
    }

    /// Returns whether the session came back. If it didn't, or settling what it
    /// was doing failed, it is asked again.
    fn ask_one(&self, host: &SharedHost, kind: Kind, id: TerminalId) -> Result<bool, String> {
        let taking_up = host.lifecycle().taking_up();
        let left = if taking_up.returns(host, kind, id) {
            take_up(host, kind, id)?
        } else {
            None
        };
        let (here, held) = {
            let state = host.lock().unwrap_or_else(PoisonError::into_inner);
            (is_here(&state, kind, id), is_held(&state, kind, id))
        };
        let left = if held { Some(Left::Refused) } else { left };
        if left == Some(Left::Returning) {
            return Ok(false);
        }
        taking_up.became(kind, id, left);
        if kind == Kind::Native
            && let Some(agent) = self.0.get(&id)
            && let Err(error) = agent.settle(host, here, left)
        {
            taking_up.became(kind, id, Some(Left::Returning));
            return Err(error);
        }
        if here {
            tracing::info!(session = %id, ?kind, "took up a session whose helper had not answered the start");
        } else {
            tracing::warn!(session = %id, ?kind, "a session that was left with its helper does not come back");
        }
        if !here && !held && kind == Kind::Native {
            let state = host.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(unfinished) = host.services().unfinished()
                && unfinished.ended(id, false, None)
            {
                state.watchers_state.notifications_changed();
            }
        }
        Ok(here)
    }
}

struct Agent {
    session: Session,
    sent: Vec<Run>,
}

impl Agent {
    fn of(host: &SharedHost, id: TerminalId) -> Result<Option<Self>, String> {
        // Without the shared model there is nothing to settle either.
        let Ok(registry) = agent_execution::registry(host) else {
            return Ok(None);
        };
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(agent) = registry.agent_for_session(id)? else {
            return Ok(None);
        };
        let Some(HostedSession::Chat(session)) = agent.session else {
            return Ok(None);
        };
        let sent = registry.sent_agent_runs(agent.id)?;
        Ok(Some(Self { session, sent }))
    }

    /// Settles what the start would have, had it known what is known now.
    fn settle(&self, host: &SharedHost, here: bool, left: Option<Left>) -> Result<(), String> {
        if !here && left.is_none() {
            return agent_execution::lost(host, &self.session);
        }
        chat::retained_actor::reconcile_startup_loss_for(host, self.session.id)?;
        let retained = chat::retained_actor::retained_runs(host);
        let registry = agent_execution::registry(host)?;
        registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .interrupt_unproven_agent_runs_among(
                &self.sent,
                crate::chat::now_ms().unwrap_or(0),
                &retained,
            )?;
        agent_execution::announce(host, &registry);
        Ok(())
    }
}

/// Takes the session up if its helper answers now. Returns why it is still
/// left, if it is.
fn take_up(host: &SharedHost, kind: Kind, id: TerminalId) -> Result<Option<Left>, String> {
    let directory = holder_registry::directory(kind)?;
    let socket = holder_registry::socket(&directory, id);
    let Some(record) = holder_registry::recovery_candidate(&socket, kind)? else {
        return Ok(None);
    };
    let proof = host
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .proof()
        .clone();
    // As a client's request that starts one, but it doesn't wait its turn.
    let admit = || host.control_gate().try_shared().filter(|_| !stopping(host));
    Ok(match kind {
        Kind::Terminal => {
            state::adopt_orphaned_holder(host, &directory, &proof, &record, admit);
            let left = with_helper(host, BTreeSet::from([(kind, id)]));
            (!left.is_empty()).then_some(Left::Returning)
        }
        Kind::Native => chat::reattach_left(host, &record, &proof, admit),
    })
}

/// What a start does once it has taken up all it could.
fn settle_in(host: &SharedHost) {
    workspace::adopt_foreign_panes(host);
    chat::adopt_resumed_panes(host);
    save_agent_pane_identities(host);
    agent_execution::mailbox::wake(host);
    crate::daemon::wake();
}
