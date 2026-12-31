use super::{
    Handle, SharedHost, caller, directory, earlier, registry, resolve_id, routing_lineages,
};
use crate::{
    agent_execution::{
        Authority, Compaction, CompactionState, Lineage, TrackedCompaction, directory::UsageLimit,
    },
    chat::runtime::{CompactionOwner, Handle as Conversation, IdleCompaction, Rejection},
    host::chat::Availability,
    model::{MIN_ID_PREFIX, TerminalId},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use uuid::Uuid;

const RECEIPT_LIFETIME: Duration = Duration::from_secs(15 * 60);
const MAX_RECEIPTS: usize = 512;

pub(super) struct Receipt {
    created: Instant,
    session: TerminalId,
    owner: CompactionOwner,
    state: CompactionState,
}

/// A compaction belongs to the exact live conversation the caller selected.
#[derive(Clone)]
pub(super) struct Pending {
    session: TerminalId,
    conversation: Conversation,
    request: Uuid,
    /// The requesting connection has finished its first attempt. Only the
    /// courier can dispatch after that, so a second request coalesces.
    deferred: bool,
}

pub(in crate::host::agent_execution) fn compact(
    host: &SharedHost,
    authority: &Authority,
    name: &str,
    tracked: bool,
) -> Result<TrackedCompaction, String> {
    // Like sending a message, compaction requires a valid caller, including
    // when the target is a peer. It confers no other control of the target.
    caller(host, authority)?;
    if super::defers_for_update(host) {
        return Err("Compaction is paused while cagents updates".into());
    }
    let live = directory::live_sessions(host);
    let registry = registry(host)?;
    let prefix = name.to_ascii_lowercase();
    if prefix.len() < MIN_ID_PREFIX {
        return Err(format!(
            "Name the session by at least {MIN_ID_PREFIX} characters of its ID"
        ));
    }
    let (lineage, lineages) = {
        let store = registry.lock().unwrap_or_else(|p| p.into_inner());
        let lineages = routing_lineages(&store, &live, None)?;
        let find = |handle: &str| {
            resolve_id(
                &store,
                &live,
                &|id| lineages.get(&id).copied().unwrap_or(Lineage(id)),
                handle,
            )
        };
        let mut found = find(&prefix)?;
        if found.is_none()
            && let Some(first) = earlier(&store, &prefix)?
        {
            found = find(&first.to_string())?;
        }
        let lineage = found.ok_or_else(|| {
            format!("No session or agent matches {prefix}; list them with `cagents sessions --all`")
        })?;
        (lineage, lineages)
    };
    let mut matching = live.iter().filter(|entry| {
        lineages
            .get(&entry.id)
            .copied()
            .unwrap_or(Lineage(entry.id))
            == lineage
    });
    let first = matching
        .next()
        .ok_or("The session's provider is no longer running")?;
    let target = if let Some(second) = matching.next() {
        let candidates: Vec<&directory::Live> =
            [first, second].into_iter().chain(matching).collect();
        let mut exact = candidates
            .iter()
            .copied()
            .filter(|entry| entry.id.to_string().starts_with(&prefix));
        match (exact.next(), exact.next()) {
            (Some(entry), None) => entry,
            _ => {
                // If an older pane-less parked half sits alongside a single
                // running or paned half, prefer that active half instead of
                // refusing with ambiguity.
                let active: Vec<&directory::Live> = {
                    let store = registry.lock().unwrap_or_else(|p| p.into_inner());
                    candidates
                        .iter()
                        .copied()
                        .filter(|entry| {
                            host.chat_presentation().availability(entry.id) == Availability::Running
                                || store
                                    .chat_pane_descriptor(entry.id)
                                    .ok()
                                    .flatten()
                                    .is_some()
                        })
                        .collect()
                };
                match active.as_slice() {
                    [only] => *only,
                    _ => {
                        return Err(
                            "This lineage has multiple live sessions; name the exact session ID"
                                .into(),
                        );
                    }
                }
            }
        }
    } else {
        first
    };
    let session = target.id;
    let Some(conversation) = target.chat.as_ref() else {
        return Ok(reply(session, None, CompactionState::Unsupported));
    };
    if conversation.compact_support() == Some(false) {
        return Ok(reply(session, None, CompactionState::Unsupported));
    }
    let courier = host
        .services()
        .mailbox()
        .ok_or("The conversation courier is unavailable")?;
    let now = super::super::now();
    let limited = target.provider.is_some_and(|provider| {
        directory::chat_limit(
            provider,
            conversation,
            || {
                super::super::account_info::Accounts::load(host, now)
                    .and_then(|accounts| accounts.of(provider, conversation))
            },
            now,
        )
        .is_some()
    });
    courier.request_compaction(host, session, conversation, limited, tracked)
}

fn reply(session: TerminalId, request: Option<Uuid>, state: CompactionState) -> TrackedCompaction {
    TrackedCompaction {
        request,
        compaction: Compaction { session, state },
    }
}

pub(in crate::host::agent_execution) fn status(
    host: &SharedHost,
    authority: &Authority,
    request: Uuid,
) -> Result<TrackedCompaction, String> {
    caller(host, authority)?;
    let courier = host
        .services()
        .mailbox()
        .ok_or("The conversation courier is unavailable")?;
    let (session, state, owner) = {
        let state = courier.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let receipt = state
            .compaction_receipts
            .get(&request)
            .filter(|receipt| receipt.created.elapsed() < RECEIPT_LIFETIME)
            .ok_or("The compaction receipt is unavailable")?;
        (
            receipt.session,
            receipt.state.clone(),
            receipt.owner.upgrade(),
        )
    };
    let state = if matches!(state, CompactionState::Submitted) {
        match owner {
            Some(owner) => match owner.compaction_outcome(request) {
                Ok(Some(outcome)) => outcome.into(),
                Ok(None) if !owner.is_completed() => state,
                Ok(None) => owner.compaction_outcome(request)?.map_or_else(
                    || {
                        CompactionState::Unconfirmed(
                            "The original provider stopped without confirming compaction".into(),
                        )
                    },
                    Into::into,
                ),
                Err(reason) => CompactionState::Unconfirmed(reason),
            },
            None => CompactionState::Unconfirmed(
                "The original conversation is no longer available".into(),
            ),
        }
    } else {
        state
    };
    Ok(reply(session, Some(request), state))
}

impl Handle {
    pub(in crate::host) fn has_pending_compaction(&self, session: TerminalId) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.compactions.contains_key(&session)
            || state
                .compactions
                .values()
                .any(|pending| pending.session == session)
    }

    fn request_compaction(
        &self,
        host: &SharedHost,
        session: TerminalId,
        conversation: &Conversation,
        limited: bool,
        tracked: bool,
    ) -> Result<TrackedCompaction, String> {
        let pending = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.stopped {
                return Err("The conversation courier is unavailable".into());
            }
            let existing = state.compactions.get(&session).or_else(|| {
                state
                    .compactions
                    .values()
                    .find(|pending| pending.session == session)
            });
            let request = match existing {
                Some(pending) if pending.conversation.same_attachment(conversation) => {
                    pending.request
                }
                Some(_) => {
                    return Err("A compaction is still queued for the previous conversation".into());
                }
                None => Uuid::new_v4(),
            };
            let coalesced = existing.is_some();
            if tracked {
                state
                    .compaction_receipts
                    .retain(|_, receipt| receipt.created.elapsed() < RECEIPT_LIFETIME);
            }
            if tracked && !state.compaction_receipts.contains_key(&request) {
                if state.compaction_receipts.len() >= MAX_RECEIPTS {
                    return Err("Too many tracked compactions are pending or recent".into());
                }
                state.compaction_receipts.insert(
                    request,
                    Receipt {
                        created: Instant::now(),
                        session,
                        owner: conversation.compaction_owner(),
                        state: CompactionState::Queued,
                    },
                );
            }
            if coalesced {
                if tracked && let Some(receipt) = state.compaction_receipts.get_mut(&request) {
                    receipt.created = Instant::now();
                }
                return Ok(reply(
                    session,
                    tracked.then_some(request),
                    CompactionState::Queued,
                ));
            }
            let pending = Pending {
                session,
                conversation: conversation.clone(),
                request,
                deferred: false,
            };
            state.compactions.insert(session, pending.clone());
            pending
        };
        let request = pending.request;
        let (result, _) = self.try_compact(host, session, &pending, limited);
        self.record_compaction(session, request, &result);
        if matches!(result, Ok(CompactionState::Queued)) {
            // The actor may have become idle during our first attempt.
            self.wake();
        }
        if tracked {
            let state = tracked_state(&result);
            return Ok(reply(session, Some(request), state));
        }
        result.map(|state| reply(session, None, state))
    }

    fn record_compaction(
        &self,
        session: TerminalId,
        request: Uuid,
        result: &Result<CompactionState, String>,
    ) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(receipt) = state.compaction_receipts.get_mut(&request) {
            receipt.state = tracked_state(result);
        }
        if matches!(result, Ok(CompactionState::Queued)) {
            if let Some(pending) = state.compactions.get_mut(&session) {
                pending.deferred = true;
            }
        } else {
            state.compactions.remove(&session);
        }
    }

    pub(super) fn deliver_compactions(
        &self,
        host: &SharedHost,
        limits: &BTreeMap<TerminalId, UsageLimit>,
    ) -> Option<u64> {
        let pending: Vec<_> = self
            .0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .compactions
            .iter()
            .filter(|(_, pending)| pending.deferred)
            .map(|(&session, pending)| (session, pending.clone()))
            .collect();
        let mut due = None;
        for (session, pending) in pending {
            let Some((result, wait)) = super::with_control(host, || {
                self.try_compact(
                    host,
                    session,
                    &pending,
                    limits.contains_key(&pending.session),
                )
            }) else {
                // Upgrade-fence release wakes the shared courier; otherwise
                // retry with its normal bounded backoff.
                return Some(super::super::now().saturating_add(super::RETRY.as_millis() as u64));
            };
            self.record_compaction(session, pending.request, &result);
            if matches!(result, Ok(CompactionState::Queued)) {
                due = due.into_iter().chain(wait).min();
                continue;
            }
            match result {
                Ok(CompactionState::Unconfirmed(reason)) | Err(reason) => {
                    tracing::warn!(%session, %reason, "queued compaction could not be confirmed");
                }
                _ => {}
            }
        }
        due
    }

    fn try_compact(
        &self,
        host: &SharedHost,
        original: TerminalId,
        pending: &Pending,
        limited: bool,
    ) -> (Result<CompactionState, String>, Option<u64>) {
        use CompactionState::{Queued, Submitted, Unconfirmed, Unsupported};
        let Pending {
            session,
            conversation,
            request,
            ..
        } = pending;
        let availability = host
            .chat_presentation()
            .availability_and_handle(*session)
            .filter(|(_, handle)| handle.same_attachment(conversation))
            .map_or(Availability::Exited, |(availability, _)| availability);
        let held = host.held_followups().is_held(*session);
        if availability == Availability::Exited && !conversation.provider_parked() {
            return (
                Err("The session's provider is no longer running".into()),
                None,
            );
        }
        if conversation.compact_support() == Some(false) {
            return (Ok(Unsupported), None);
        }
        if limited
            || availability == Availability::Retiring
            || (availability == Availability::Running && !conversation.takes_courier())
        {
            return (Ok(Queued), None);
        }
        if availability != Availability::Running && !pending.deferred {
            return (Ok(Queued), None);
        }
        if held && let Some(until) = self.yields(*session, super::super::now()) {
            return (Ok(Queued), Some(until));
        }
        if availability != Availability::Running {
            let (session, conversation) =
                match super::super::reopen_parked_status(host, *session, conversation) {
                    Ok(super::super::ReopenParked::Reopened(session, conversation)) => {
                        (session, conversation)
                    }
                    Ok(super::super::ReopenParked::Busy) => {
                        return (
                            Ok(Queued),
                            Some(
                                super::super::now().saturating_add(super::RETRY.as_millis() as u64),
                            ),
                        );
                    }
                    Ok(super::super::ReopenParked::Unavailable) => {
                        return (
                            Err("The paused conversation cannot be reopened automatically".into()),
                            None,
                        );
                    }
                    Err(reason) => return (Err(reason), None),
                };
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pending) = state.compactions.get_mut(&original) {
                pending.session = session;
                pending.conversation = conversation.clone();
            }
            if let Some(receipt) = state.compaction_receipts.get_mut(request) {
                receipt.owner = conversation.compaction_owner();
            }
            // Recheck held follow-ups, readiness and usage limits against the
            // successor before dispatching.
            return (Ok(Queued), Some(super::super::now()));
        }
        let Some(work) = super::super::begin_courier_work(host, *session, conversation) else {
            return (Ok(Queued), None);
        };
        let result = match conversation.try_tracked_compaction(*request) {
            Ok(IdleCompaction::Submitted) => Ok(Submitted),
            Ok(IdleCompaction::Busy) => Ok(Queued),
            Ok(IdleCompaction::Retry) => {
                work.finish(false);
                return (
                    Ok(Queued),
                    Some(super::super::now().saturating_add(super::RETRY.as_millis() as u64)),
                );
            }
            Ok(IdleCompaction::Unsupported) => Ok(Unsupported),
            Err(Rejection::Refused(reason)) => Err(reason),
            Err(Rejection::Unacknowledged(reason)) => Ok(Unconfirmed(reason)),
        };
        work.finish(matches!(result, Ok(Submitted | Unconfirmed(_))));
        (result, None)
    }
}

// Even an uncertain actor admission may later produce a receipt. Only
// retry admission when the actor proved the command had no effects.
fn tracked_state(result: &Result<CompactionState, String>) -> CompactionState {
    match result {
        Ok(CompactionState::Unconfirmed(_)) => CompactionState::Submitted,
        Ok(state) => state.clone(),
        Err(reason) => CompactionState::Failed(reason.clone()),
    }
}
