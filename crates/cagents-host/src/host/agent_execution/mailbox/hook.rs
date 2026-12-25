//! Gives a provider in a terminal its messages through the hook cagents
//! installs for it.
//!
//! The courier never prompts a terminal, as typing into it could clobber
//! what a person is writing there. A provider that runs cagents' hook asks
//! for the messages waiting for its session before each step of its agent's
//! turn instead, and puts them into the turn itself. The call also shows that
//! the provider runs the hook, so while that process is the terminal's agent
//! a receipt can say that the agent receives the message before its next
//! step.

use super::{SharedHost, caller, registry, wake};
use crate::{
    agent_execution::{
        AcceptanceError, Authority, Lineage, MAX_PROMPT_BYTES,
        mailbox::{FramedPrompt, Hook},
    },
    host::model::{ClaimOutcome, ConversationClaim, HookClaim},
    model::{TerminalId, agent_recovery::AgentProcessIdentity},
    terminal::TerminalHandle,
};
use std::collections::BTreeSet;

/// How long before the hook stops waiting the daemon stops handing messages
/// over, for the reply to reach it.
const REPLY_MARGIN_MS: u64 = 500;
/// The hook fails open, so a missed Stop cannot silence later inbox alerts
/// forever. Each new lead model step renews the proof that it is working.
const WORKING_LEASE_MS: u64 = 30 * 60 * 1000;
const MAX_HOOK_DEADLINE_MS: u64 = 2_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::host) struct Proof {
    process: AgentProcessIdentity,
    worker: uuid::Uuid,
    activity: Option<(u64, bool)>,
}

impl Proof {
    pub(in crate::host) fn current(self, handle: &TerminalHandle) -> bool {
        self.worker == handle.execution_instance()
            && handle
                .cached_agent_process()
                .is_some_and(|agent| agent.identity() == self.process)
    }

    pub(in crate::host) fn working(self, now: u64) -> Option<bool> {
        let (_, working) = self.activity?;
        if working && self.work_expires_at()? <= now {
            return None;
        }
        Some(working)
    }

    pub(in crate::host) fn work_expires_at(self) -> Option<u64> {
        let (deadline, working) = self.activity?;
        working.then(|| deadline.saturating_add(WORKING_LEASE_MS))
    }
}

/// Framed messages claimed for a terminal hook together with the 32-byte
/// `PreDispatch` claim to settle once the reply flushes to the hook's socket.
pub(in crate::host) struct HookDelivery {
    pub(in crate::host) text: Option<String>,
    pub(in crate::host) claim: Option<ConversationClaim>,
}

impl HookDelivery {
    fn none() -> Self {
        Self {
            text: None,
            claim: None,
        }
    }
}

/// The framed messages waiting for the caller, claimed for its hook to put
/// into its agent's turn once the reply flushes to the socket. `peer` is the
/// process that made the call, which the provider's hook started. Nothing, and
/// no proof of the hook, unless the caller is a session in a terminal whose
/// own agent, a `provider` process, ran that process.
pub(in crate::host) fn take(
    host: &SharedHost,
    authority: &Authority,
    hook: Hook,
    peer: Option<u32>,
    activity: Option<(u64, bool)>,
) -> Result<HookDelivery, AcceptanceError> {
    let (_, session) = caller(host, authority)?;
    let Some(session) = session else {
        return Ok(HookDelivery::none());
    };
    // The courier prompts a native conversation, including one whose
    // provider loads the same hooks.
    if host.chat_presentation().contains(session) {
        return Ok(HookDelivery::none());
    }
    let Some(handle) = host.presentation().worker_handle(session) else {
        return Ok(HookDelivery::none());
    };
    let Some(process) = peer
        .and_then(|pid| crate::model::agent_recovery::hook_provider_process(pid, hook.provider))
    else {
        return Ok(HookDelivery::none());
    };
    // Only the terminal's own agent: another one it runs, such as `agy -p`
    // as a tool, inherits the session's authority but not its messages.
    let own = |agent: Option<crate::model::agent_recovery::AgentProcess>| {
        agent.is_some_and(|agent| agent.pid == process.pid && agent.start == process.start)
    };
    if !own(handle.cached_agent_process()) && !own(handle.observe_agent_process()) {
        return Ok(HookDelivery::none());
    }
    if !host
        .presentation()
        .worker_handle(session)
        .is_some_and(|current| current.same_worker(&handle))
    {
        return Ok(HookDelivery::none());
    }
    let worker = handle.execution_instance();
    let previous = host
        .terminal_hooks()
        .get(session)
        .filter(|proof| proof.worker == worker && proof.process == process);
    let old_activity = previous.and_then(|proof| proof.activity);
    let now = super::super::now();
    let activity = activity
        .filter(|(deadline, _)| {
            (now..=now.saturating_add(MAX_HOOK_DEADLINE_MS)).contains(deadline)
                && old_activity.is_none_or(|(old, _)| *deadline >= old)
        })
        .or(old_activity);
    let proof = Proof {
        process,
        worker,
        activity,
    };
    host.terminal_hooks().insert(session, proof);
    let changed = previous.and_then(|proof| proof.working(now)) != proof.working(now);
    let delivery = match hook.take_until_ms {
        Some(until) => hand_waiting_messages(host, session, until),
        None => Ok(HookDelivery::none()),
    };
    if changed
        || delivery
            .as_ref()
            .is_ok_and(|delivery| delivery.text.is_some())
    {
        wake(host);
    }
    delivery
}

fn hand_waiting_messages(
    host: &SharedHost,
    session: TerminalId,
    until: u64,
) -> Result<HookDelivery, AcceptanceError> {
    enum Outcome {
        None,
        Abandoned(ConversationClaim),
        Claimed(
            Vec<crate::agent_execution::mailbox::Message>,
            ConversationClaim,
        ),
    }
    let registry = registry(host)?;
    let now = super::super::now();
    let claim_epoch = host.claim_epoch();
    let outcome = {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineage = registry
            .session_lineage(session)?
            .unwrap_or(Lineage(session));
        let waiting = registry.deliverable_to(lineage, now)?;
        let waiting = within_one_prompt(waiting, now);
        // A hook that stopped waiting would drop what it was given.
        let listens = || super::super::now() + REPLY_MARGIN_MS <= until;
        if waiting.is_empty() || !listens() {
            return Ok(HookDelivery::none());
        }
        let ids: Vec<_> = waiting.iter().map(|message| message.id).collect();
        match registry.claim_messages_for_hook(&ids, session, now, claim_epoch, listens)? {
            HookClaim::None => Outcome::None,
            HookClaim::Abandoned(claim) => Outcome::Abandoned(claim),
            HookClaim::Claimed(claim) => {
                let given = waiting
                    .into_iter()
                    .filter(|message| claim.ids.contains(&message.id))
                    .collect::<Vec<_>>();
                Outcome::Claimed(given, claim)
            }
        }
    };
    match outcome {
        Outcome::None => Ok(HookDelivery::none()),
        Outcome::Abandoned(claim) => {
            super::settle_hook_claim(host, claim, ClaimOutcome::ReturnPending);
            Ok(HookDelivery::none())
        }
        Outcome::Claimed(given, claim) => {
            if given.is_empty() {
                super::settle_hook_claim(host, claim, ClaimOutcome::ReturnPending);
                return Ok(HookDelivery::none());
            }
            Ok(HookDelivery {
                text: Some(FramedPrompt::batch(&given, now).text),
                claim: Some(claim),
            })
        }
    }
}

/// The oldest of `waiting` that fit in one prompt, as the courier gives a
/// conversation its messages; the rest wait for the next step.
fn within_one_prompt(
    waiting: Vec<crate::agent_execution::mailbox::Message>,
    now: u64,
) -> Vec<crate::agent_execution::mailbox::Message> {
    let mut bytes = 0;
    let mut together = Vec::with_capacity(waiting.len());
    for message in waiting {
        bytes += crate::agent_execution::mailbox::frame(&message, now).len() + 1;
        if !together.is_empty() {
            bytes += 2; // Blank line between frames.
        }
        // A single message always fits: a body is far smaller than a prompt.
        if bytes > MAX_PROMPT_BYTES && !together.is_empty() {
            break;
        }
        together.push(message);
    }
    together
}

/// The terminals whose own agent showed that it runs cagents' hook and still
/// is their agent. Forgets the rest.
pub(in crate::host) fn hooked_terminals(host: &SharedHost) -> BTreeSet<TerminalId> {
    let entries = host.terminal_hooks().snapshot();
    let mut live = BTreeSet::new();
    for (id, proof) in entries {
        if host
            .presentation()
            .worker_handle(id)
            .is_some_and(|handle| proof.current(&handle))
        {
            live.insert(id);
        } else {
            host.terminal_hooks().remove_if_matching(id, proof);
        }
    }
    live
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missed_stop_expires_working_evidence_without_forgetting_the_hook() {
        let deadline = 1500;
        let busy = Proof {
            process: AgentProcessIdentity { pid: 1, start: 1 },
            worker: uuid::Uuid::nil(),
            activity: Some((deadline, true)),
        };
        let expires = deadline + WORKING_LEASE_MS;
        assert_eq!(busy.work_expires_at(), Some(expires));
        assert_eq!(busy.working(expires - 1), Some(true));
        assert_eq!(busy.working(expires), None);

        let idle = Proof {
            activity: Some((deadline, false)),
            ..busy
        };
        assert_eq!(idle.work_expires_at(), None);
        assert_eq!(idle.working(expires + 1), Some(false));
    }

    #[test]
    fn hooked_terminals_and_hook_proofs_do_not_block_on_host_mutex() {
        let host = crate::host::chat::tests::completion_wake_host();
        let stale_id = TerminalId::new();
        host.terminal_hooks().insert(
            stale_id,
            Proof {
                process: AgentProcessIdentity { pid: 1, start: 1 },
                worker: uuid::Uuid::nil(),
                activity: None,
            },
        );
        let _hold_host = host.lock().unwrap();
        let worker_host = std::sync::Arc::clone(&host);
        let worker = std::thread::spawn(move || {
            let live = hooked_terminals(&worker_host);
            assert!(live.is_empty());
            assert!(worker_host.terminal_hooks().get(stale_id).is_none());
        });
        worker.join().unwrap();
    }
}
