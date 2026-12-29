//! What the person wrote in the sessions since an automation was first sent a
//! prompt of theirs. A yes to a prompt stays theirs to give once they wrote
//! there: they may have written not to, and the automation isn't told.
//!
//! The count goes on from the first time a prompt was sent, however many runs
//! fail on it and whichever computer decides it. The store keeps which prompts
//! were sent and which the person wrote after, so a restart forgets neither.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

use super::{
    ledger::{Key, SETTLED_RETENTION_MS, stays_settled},
    session::waiting_prompts,
};
use crate::{
    chat,
    host::{
        agent_execution,
        model::automation_prompts::{SentPrompt, SettledRequest},
        state::{ClientId, SharedHost},
    },
    model::TerminalId,
};

/// No count of what was written: the person wrote before a restart.
const UNSEEN: u64 = u64::MAX;

/// How often the person wrote in each session, or took back what they wrote,
/// since the daemon started, and how often they had as each prompt was first
/// sent. It keeps none of their words.
#[derive(Default)]
pub(in crate::host) struct Written {
    times: Mutex<BTreeMap<TerminalId, u64>>,
    /// `None` until read from the store. Locked before the registry, and never
    /// by whoever holds that.
    sent: Mutex<Option<BTreeMap<TerminalId, Vec<Sent>>>>,
}

/// A prompt an automation was sent.
struct Sent {
    prompt: SentPrompt,
    /// How often the person had written in its session then.
    count: u64,
}

type Registry = agent_execution::SharedRegistry;

impl Written {
    fn sent(&self) -> MutexGuard<'_, Option<BTreeMap<TerminalId, Vec<Sent>>>> {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that the person writes in `session`, before the session knows.
    pub(in crate::host) fn note(&self, host: &SharedHost, session: TerminalId) {
        *self
            .times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(session)
            .or_default() += 1;
        // It holds until the daemon restarts, kept or not.
        if let Err(error) = self.keep_noted(host, session) {
            tracing::warn!(%error, %session, "cannot keep that the person wrote after a prompt was sent to an automation");
        }
    }

    /// Has the store keep that the person wrote after the prompts sent in
    /// `session`, if any were.
    fn keep_noted(&self, host: &SharedHost, session: TerminalId) -> Result<(), String> {
        let mut sent = self.sent();
        let none = |sent: &BTreeMap<_, Vec<Sent>>| {
            let mut sent = sent.get(&session).into_iter().flatten();
            sent.all(|sent| sent.prompt.written)
        };
        if sent.as_ref().is_some_and(none) {
            return Ok(());
        }
        let registry = agent_execution::registry(host)?;
        // Reading them the first time keeps it too.
        let sent = self.read(&mut sent, &registry, chat::now_ms().unwrap_or_default())?;
        let sent = sent.get_mut(&session).into_iter().flatten();
        let unmarked: Vec<_> = sent.filter(|sent| !sent.prompt.written).collect();
        if !unmarked.is_empty() {
            registry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .wrote_after_prompts(session)?;
            for sent in unmarked {
                sent.prompt.written = true;
            }
        }
        Ok(())
    }

    /// How often the person has written in `session`.
    pub(in crate::host) fn so_far(&self, session: TerminalId) -> u64 {
        let times = self.times.lock().unwrap_or_else(PoisonError::into_inner);
        times.get(&session).copied().unwrap_or_default()
    }

    /// Notes that an automation is about to be sent `request`, and returns how
    /// often the person had written in its session the first time one was. An
    /// error means that it must not be sent.
    pub(super) fn sending(
        &self,
        host: &SharedHost,
        registry: &Registry,
        session: TerminalId,
        request: &chat::Request,
        now: u64,
    ) -> Result<u64, String> {
        self.forget_gone(host, registry, now)?;
        let mut sent = self.sent();
        let sent = self.read(&mut sent, registry, now)?;
        let sent = sent.entry(session).or_default();
        let known = |sent: &Sent| match &sent.prompt.request {
            Some(kept) => stays_settled(&sent.prompt.request_id, kept, request),
            // It can't be read, so it may be this one.
            None => sent.prompt.request_id == request.id,
        };
        if let Some(sent) = sent.iter().find(|sent| known(sent)) {
            return Ok(sent.count);
        }
        let prompt = SentPrompt {
            session,
            request_id: request.id.clone(),
            request: Some(SettledRequest::of(request)),
            at_ms: now,
            written: false,
        };
        registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keep_sent_prompt(&prompt)?;
        // Another request had this ID.
        sent.retain(|sent| sent.prompt.request_id != prompt.request_id);
        let count = self.so_far(session);
        sent.push(Sent { prompt, count });
        Ok(count)
    }

    /// Forgets that prompt `key` was sent: it was decided, or the person asked
    /// for it to be decided anew.
    pub(super) fn forget(&self, registry: &Registry, (session, request_id): &Key) {
        let mut sent = self.sent();
        if let Some(sent) = sent.as_mut().and_then(|sent| sent.get_mut(session)) {
            sent.retain(|sent| sent.prompt.request_id != *request_id);
        }
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        // One that stays only has a yes to it left for the person.
        if let Err(error) = registry.forget_sent_prompt(*session, request_id) {
            tracing::warn!(%error, %session, "cannot forget a prompt sent to an automation");
        }
    }

    /// What was sent, from the store the first time.
    fn read<'a>(
        &self,
        sent: &'a mut Option<BTreeMap<TerminalId, Vec<Sent>>>,
        registry: &Registry,
        now: u64,
    ) -> Result<&'a mut BTreeMap<TerminalId, Vec<Sent>>, String> {
        if sent.is_none() {
            let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
            let mut read = BTreeMap::<TerminalId, Vec<Sent>>::new();
            for mut prompt in registry.sent_prompts()? {
                // What was written since this daemon started is counted, so it
                // had been written there not once as it did.
                if !prompt.written && self.so_far(prompt.session) > 0 {
                    registry.wrote_after_prompts(prompt.session)?;
                    prompt.written = true;
                }
                // Its session has a while to come back.
                prompt.at_ms = now;
                let count = if prompt.written { UNSEEN } else { 0 };
                let session = prompt.session;
                read.entry(session)
                    .or_default()
                    .push(Sent { prompt, count });
            }
            *sent = Some(read);
        }
        Ok(sent.as_mut().expect("read above"))
    }

    /// Forgets the prompts sent a while ago that no session shows any more.
    fn forget_gone(&self, host: &SharedHost, registry: &Registry, now: u64) -> Result<(), String> {
        let old = |sent: &Sent| now.saturating_sub(sent.prompt.at_ms) >= SETTLED_RETENTION_MS;
        let any = |sent: &BTreeMap<_, Vec<Sent>>| sent.values().flatten().any(old);
        if !self.sent().as_ref().is_some_and(any) {
            return Ok(());
        }
        let waiting: Vec<Key> = waiting_prompts(host)
            .into_iter()
            .flat_map(|(session, _, requests)| {
                requests
                    .into_iter()
                    .map(move |request| (session, request.id))
            })
            .collect();
        let mut sent = self.sent();
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failed = None;
        for sent in sent.iter_mut().flat_map(BTreeMap::values_mut) {
            sent.retain_mut(|sent| {
                if !old(sent) {
                    return true;
                }
                let key = (sent.prompt.session, sent.prompt.request_id.clone());
                if waiting.contains(&key) {
                    sent.prompt.at_ms = now;
                    return true;
                }
                match registry.forget_sent_prompt(key.0, &key.1) {
                    Ok(()) => false,
                    Err(error) => {
                        failed = Some(error);
                        true
                    }
                }
            });
        }
        if let Some(sent) = sent.as_mut() {
            sent.retain(|_, sent| !sent.is_empty());
        }
        failed.map_or(Ok(()), Err)
    }

    /// Forgets what a restart of the daemon does.
    #[cfg(test)]
    pub(super) fn restart(&self) {
        self.times.lock().unwrap().clear();
        *self.sent() = None;
    }
}

/// Whether the person who gives a session `command` tells its agent something.
pub(in crate::host) fn tells(command: &chat::Command) -> bool {
    match command {
        chat::Command::Prompt { .. }
        | chat::Command::Slash { .. }
        | chat::Command::SendQueuedNow
        | chat::Command::StartQueued { .. }
        | chat::Command::RemoveQueued { .. }
        | chat::Command::RevisePlan { .. } => true,
        chat::Command::Answer { answers, .. } => {
            let mut values = answers.iter().flat_map(|answer| &answer.values);
            values.any(|value| !value.trim().is_empty())
        }
        _ => false,
    }
}

/// Notes that `client` is about to give `session` the `command`, if that is
/// the person writing there.
pub(in crate::host) fn person_writes(
    host: &SharedHost,
    client: ClientId,
    session: TerminalId,
    command: &chat::Command,
) {
    if tells(command) && host.client_standing().standing(client) == (None, false) {
        host.services().written().note(host, session);
    }
}
