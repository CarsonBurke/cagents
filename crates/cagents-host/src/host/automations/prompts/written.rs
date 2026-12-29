//! What the person wrote in the sessions since a prompt there was first an
//! automation's to decide. A yes to a prompt stays theirs to give once they
//! wrote there: they may have written not to, and the automation isn't told.
//!
//! The count goes on from the first look that saw the prompt, however long it
//! waits its turn, however many runs fail on it and whichever computer decides
//! it. The store keeps those prompts and which the person wrote after, so a
//! restart forgets neither.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use super::{
    ledger::{Key, SETTLED_RETENTION_MS, stays_settled},
    session::{answerable, waiting_prompts},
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

/// How often it is looked whether the prompts still wait.
const LOOK_EVERY_MS: u64 = 60 * 1000;

/// How long an open session has to show a prompt again before it is forgotten,
/// as one taken over by a new daemon shows none at first. A closed one has
/// [`SETTLED_RETENTION_MS`], to be opened again.
const GONE_FOR_MS: u64 = 5 * 60 * 1000;

/// How often the person wrote in each session, or took back what they wrote,
/// since the daemon started, and how often they had as each prompt was first
/// seen. It keeps none of their words.
#[derive(Default)]
pub(in crate::host) struct Written {
    times: Mutex<BTreeMap<TerminalId, u64>>,
    /// `None` until read from the store. Locked before the registry, and never
    /// by whoever holds that.
    sent: Mutex<Option<BTreeMap<TerminalId, Vec<Sent>>>>,
    /// When it was last looked whether they still wait.
    looked_ms: AtomicU64,
}

/// A prompt an automation decides or is about to.
struct Sent {
    prompt: SentPrompt,
    /// How often the person had written in its session as it was first seen.
    count: u64,
    /// Since when no session shows it, if none does.
    gone_ms: Option<u64>,
}

impl Sent {
    /// Whether it may be `shown`, which an update can show under another ID.
    fn may_be(&self, shown: &chat::Request) -> bool {
        match &self.prompt.request {
            Some(kept) => stays_settled(&self.prompt.request_id, kept, shown),
            // It can't be read.
            None => self.prompt.request_id == shown.id,
        }
    }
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
            tracing::warn!(%error, %session, "cannot keep that the person wrote while a prompt waited for an automation");
        }
    }

    /// Has the store keep that the person wrote after the prompts seen in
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
        let sent = self.read(&mut sent, &registry)?;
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

    /// How often the person has written in each session, to take before looking
    /// at what waits: what they write after a look sees a prompt then counts.
    pub(super) fn before_look(&self) -> BTreeMap<TerminalId, u64> {
        let times = self.times.lock().unwrap_or_else(PoisonError::into_inner);
        times.clone()
    }

    /// Counts what the person writes from now on for each of `prompts`, which
    /// wait for an automation, and which a look saw that began when they had
    /// written `before` so often. One counted already goes on as it was.
    pub(super) fn seen<'a>(
        &self,
        host: &SharedHost,
        registry: &Registry,
        prompts: impl IntoIterator<Item = (TerminalId, &'a chat::Request)>,
        before: &BTreeMap<TerminalId, u64>,
        now: u64,
    ) -> Result<(), String> {
        self.forget_gone(host, registry, now)?;
        for (session, request) in prompts {
            let before = before.get(&session).copied().unwrap_or_default();
            self.counted(registry, session, request, before, now)?;
        }
        Ok(())
    }

    /// How often the person had written in `session` when `request`, which an
    /// automation is about to be sent, was first seen. An error means that it
    /// must not be sent.
    pub(super) fn sending(
        &self,
        registry: &Registry,
        session: TerminalId,
        request: &chat::Request,
        now: u64,
    ) -> Result<u64, String> {
        self.counted(registry, session, request, self.so_far(session), now)
    }

    fn counted(
        &self,
        registry: &Registry,
        session: TerminalId,
        request: &chat::Request,
        before: u64,
        now: u64,
    ) -> Result<u64, String> {
        let mut sent = self.sent();
        let sent = self.read(&mut sent, registry)?;
        let sent = sent.entry(session).or_default();
        if let Some(sent) = sent.iter().find(|sent| sent.may_be(request)) {
            return Ok(sent.count);
        }
        let prompt = SentPrompt {
            session,
            request_id: request.id.clone(),
            request: Some(SettledRequest::of(request)),
            at_ms: now,
            // One that comes now waits for `sent`, and marks it.
            written: self.so_far(session) != before,
        };
        registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keep_sent_prompt(&prompt)?;
        // Another request had this ID.
        sent.retain(|sent| sent.prompt.request_id != prompt.request_id);
        sent.push(Sent {
            prompt,
            count: before,
            gone_ms: None,
        });
        Ok(before)
    }

    /// Stops counting for prompt `key`: it was decided, or the person asked
    /// for it to be decided anew.
    pub(super) fn forget(&self, registry: &Registry, (session, request_id): &Key) {
        let mut sent = self.sent();
        if let Some(sent) = sent.as_mut().and_then(|sent| sent.get_mut(session)) {
            sent.retain(|sent| sent.prompt.request_id != *request_id);
        }
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        // One that stays only has a yes to it left for the person.
        if let Err(error) = registry.forget_sent_prompt(*session, request_id) {
            tracing::warn!(%error, %session, "cannot forget a prompt that waited for an automation");
        }
    }

    /// The prompts counted for, from the store the first time.
    fn read<'a>(
        &self,
        sent: &'a mut Option<BTreeMap<TerminalId, Vec<Sent>>>,
        registry: &Registry,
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
                let count = if prompt.written { UNSEEN } else { 0 };
                let session = prompt.session;
                read.entry(session).or_default().push(Sent {
                    prompt,
                    count,
                    gone_ms: None,
                });
            }
            *sent = Some(read);
        }
        Ok(sent.as_mut().expect("read above"))
    }

    /// Forgets the prompts no session has shown for a while: the person or the
    /// provider settled them.
    pub(super) fn forget_gone(
        &self,
        host: &SharedHost,
        registry: &Registry,
        now: u64,
    ) -> Result<(), String> {
        let looked = self.looked_ms.load(Ordering::Relaxed);
        if now.saturating_sub(looked) < LOOK_EVERY_MS
            || self.read(&mut self.sent(), registry)?.is_empty()
        {
            return Ok(());
        }
        self.looked_ms.store(now, Ordering::Relaxed);
        // Before what waits, so that a session opening meanwhile has a while.
        let open: BTreeSet<TerminalId> = {
            let state = host.lock().unwrap_or_else(PoisonError::into_inner);
            let chats = state.chats.iter();
            chats
                .filter(|(_, record)| answerable(&record.handle()))
                .map(|(session, _)| *session)
                .collect()
        };
        let waiting: BTreeMap<TerminalId, Vec<chat::Request>> = waiting_prompts(host)
            .into_iter()
            .map(|(session, _, requests)| (session, requests))
            .collect();
        let mut sent = self.sent();
        let sent = self.read(&mut sent, registry)?;
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failed = None;
        for (session, sent) in sent.iter_mut() {
            let keep_for = if open.contains(session) {
                GONE_FOR_MS
            } else {
                SETTLED_RETENTION_MS
            };
            let shown = waiting.get(session).map_or(&[][..], Vec::as_slice);
            sent.retain_mut(|sent| {
                if shown.iter().any(|shown| sent.may_be(shown)) {
                    sent.gone_ms = None;
                    return true;
                }
                let gone_ms = *sent.gone_ms.get_or_insert(now);
                if now.saturating_sub(gone_ms) < keep_for {
                    return true;
                }
                let forgotten = registry.forget_sent_prompt(*session, &sent.prompt.request_id);
                let kept = forgotten.is_err();
                failed = forgotten.err().or(failed.take());
                kept
            });
        }
        sent.retain(|_, sent| !sent.is_empty());
        failed.map_or(Ok(()), Err)
    }

    /// Forgets what a restart of the daemon does.
    #[cfg(test)]
    pub(super) fn restart(&self) {
        self.times.lock().unwrap().clear();
        *self.sent() = None;
        self.looked_ms.store(0, Ordering::Relaxed);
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
