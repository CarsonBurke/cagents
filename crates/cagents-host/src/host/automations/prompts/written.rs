//! What the person wrote in the sessions since a prompt there was first an
//! automation's to decide. A yes to a prompt stays theirs to give once they
//! wrote there: they may have written not to, and the automation isn't told.
//!
//! The count goes on from the first look that saw the prompt, however long it
//! waits its turn, however many runs fail on it and whichever computer decides
//! it. One the person writes under before any look saw it, as while the computer
//! that decides it is away, counts as written after too. The store keeps those
//! prompts and which the person wrote after, so a restart forgets neither.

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
        agent_execution, device_trust,
        model::{
            Registry as Store,
            automation_prompts::{SentPrompt, SettledRequest},
        },
        state::{ClientId, SharedHost},
    },
    model::TerminalId,
};

/// No count of what was written: the person wrote after the prompt.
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
    /// Locked before the registry, and never by whoever holds that.
    sent: Mutex<Prompts>,
    /// When it was last looked whether they still wait.
    looked_ms: AtomicU64,
}

/// The prompts counted for.
#[derive(Default)]
struct Prompts {
    sessions: BTreeMap<TerminalId, Vec<Sent>>,
    /// Whether those the store keeps are among them.
    read: bool,
}

/// A prompt an automation decides or is about to.
struct Sent {
    prompt: SentPrompt,
    /// How often the person had written in its session as it was first seen,
    /// [`UNSEEN`] once they wrote after.
    count: u64,
    /// Whether the store has it as it is here. It holds until the daemon
    /// restarts either way, and what could not be kept is tried again.
    kept: bool,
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

    /// Notes that the person wrote after it.
    fn wrote_after(&mut self) {
        self.kept &= self.prompt.written;
        self.prompt.written = true;
        self.count = UNSEEN;
    }

    fn keep(&mut self, store: &Store) -> Result<(), String> {
        if !self.kept {
            store.keep_sent_prompt(&self.prompt)?;
            self.kept = true;
        }
        Ok(())
    }
}

type Registry = agent_execution::SharedRegistry;

impl Written {
    fn sent(&self) -> MutexGuard<'_, Prompts> {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that the person writes in `session`, before the session knows.
    /// Every prompt it shows then was there before what they write, whether or
    /// not one who may decide it has looked yet.
    pub(in crate::host) fn note(&self, host: &SharedHost, session: TerminalId) {
        let registry = agent_execution::registry(host);
        // Read before `sent` is locked.
        let mut shown = shown(host, session);
        if !shown.is_empty() && !may_be_decided(registry.as_ref().ok()) {
            shown.clear();
        }
        let mut sent = self.sent();
        *self
            .times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(session)
            .or_default() += 1;
        let read = registry.and_then(|registry| {
            self.read(&mut sent, &registry)?;
            Ok(registry)
        });
        for request in shown {
            let prompts = sent.sessions.entry(session).or_default();
            if !prompts.iter().any(|sent| sent.may_be(&request)) {
                let now = chat::now_ms().unwrap_or_default();
                push(prompts, session, &request, UNSEEN, now);
            }
        }
        let prompts = sent.sessions.get_mut(&session);
        let prompts = prompts.map(Vec::as_mut_slice).unwrap_or_default();
        prompts.iter_mut().for_each(Sent::wrote_after);
        let kept = read.and_then(|registry| {
            if prompts.iter().all(|sent| sent.kept) {
                return Ok(());
            }
            let store = registry.lock().unwrap_or_else(PoisonError::into_inner);
            prompts.iter_mut().try_for_each(|sent| sent.keep(&store))
        });
        if let Err(error) = kept {
            tracing::warn!(%error, %session, "cannot keep that the person wrote while a prompt waited for an automation");
        }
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
        let mut seen = Ok(());
        // One that can't be kept doesn't stop the others from being counted.
        for (session, request) in prompts {
            let before = before.get(&session).copied().unwrap_or_default();
            let counted = self.counted(registry, session, request, before, now);
            seen = seen.and(counted.map(drop));
        }
        seen.and(self.forget_gone(host, registry, now))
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
        self.read(&mut sent, registry)?;
        let prompts = sent.sessions.entry(session).or_default();
        let known = prompts.iter().position(|sent| sent.may_be(request));
        let at = known.unwrap_or_else(|| push(prompts, session, request, before, now));
        let sent = &mut prompts[at];
        // One that comes now waits for `sent`, and marks it.
        if known.is_none() && self.so_far(session) != before {
            sent.wrote_after();
        }
        sent.keep(&registry.lock().unwrap_or_else(PoisonError::into_inner))?;
        Ok(sent.count)
    }

    /// Stops counting for prompt `key`: it was decided, or the person asked
    /// for it to be decided anew.
    pub(super) fn forget(&self, registry: &Registry, (session, request_id): &Key) {
        let mut sent = self.sent();
        if let Some(prompts) = sent.sessions.get_mut(session) {
            prompts.retain(|sent| sent.prompt.request_id != *request_id);
        }
        let registry = registry.lock().unwrap_or_else(PoisonError::into_inner);
        // One that stays only has a yes to it left for the person.
        if let Err(error) = registry.forget_sent_prompt(*session, request_id) {
            tracing::warn!(%error, %session, "cannot forget a prompt that waited for an automation");
        }
    }

    /// Adds the prompts the store keeps to those in memory, the first time.
    fn read(&self, sent: &mut Prompts, registry: &Registry) -> Result<(), String> {
        if sent.read {
            return Ok(());
        }
        let store = registry.lock().unwrap_or_else(PoisonError::into_inner);
        for prompt in store.sent_prompts()? {
            let session = prompt.session;
            let prompts = sent.sessions.entry(session).or_default();
            // The person wrote after each that is here before the store was
            // read, so what is kept of it says no more.
            if prompts
                .iter()
                .any(|sent| sent.prompt.request_id == prompt.request_id)
            {
                continue;
            }
            let written = prompt.written;
            let mut sent = Sent {
                prompt,
                count: 0,
                kept: true,
                gone_ms: None,
            };
            // What was written since this daemon started is counted, so it had
            // been written there not once as it did.
            if written || self.so_far(session) > 0 {
                sent.wrote_after();
            }
            prompts.push(sent);
        }
        sent.read = true;
        Ok(())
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
        if now.saturating_sub(looked) < LOOK_EVERY_MS {
            return Ok(());
        }
        {
            let mut sent = self.sent();
            self.read(&mut sent, registry)?;
            if sent.sessions.is_empty() {
                return Ok(());
            }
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
        let store = registry.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failed = None;
        for (session, prompts) in &mut sent.sessions {
            let keep_for = if open.contains(session) {
                GONE_FOR_MS
            } else {
                SETTLED_RETENTION_MS
            };
            let shown = waiting.get(session).map_or(&[][..], Vec::as_slice);
            prompts.retain_mut(|sent| {
                if let Err(error) = sent.keep(&store) {
                    failed = Some(error);
                }
                if shown.iter().any(|shown| sent.may_be(shown)) {
                    sent.gone_ms = None;
                    return true;
                }
                let gone_ms = *sent.gone_ms.get_or_insert(now);
                if now.saturating_sub(gone_ms) < keep_for {
                    return true;
                }
                let forgotten = store.forget_sent_prompt(*session, &sent.prompt.request_id);
                let kept = forgotten.is_err();
                failed = forgotten.err().or(failed.take());
                kept
            });
        }
        sent.sessions.retain(|_, prompts| !prompts.is_empty());
        failed.map_or(Ok(()), Err)
    }

    /// Forgets what a restart of the daemon does.
    #[cfg(test)]
    pub(super) fn restart(&self) {
        self.times.lock().unwrap().clear();
        *self.sent() = Prompts::default();
        self.looked_ms.store(0, Ordering::Relaxed);
    }
}

/// Counts for `request` from `count` on, and gives its place in `prompts`.
fn push(
    prompts: &mut Vec<Sent>,
    session: TerminalId,
    request: &chat::Request,
    count: u64,
    now: u64,
) -> usize {
    // Another request had this ID.
    prompts.retain(|sent| sent.prompt.request_id != request.id);
    prompts.push(Sent {
        prompt: SentPrompt {
            session,
            request_id: request.id.clone(),
            request: Some(SettledRequest::of(request)),
            at_ms: now,
            written: false,
        },
        count,
        kept: false,
        gone_ms: None,
    });
    prompts.len() - 1
}

/// The prompts `session` waits on now, which someone may answer.
fn shown(host: &SharedHost, session: TerminalId) -> Vec<chat::Request> {
    let handle = {
        let state = host.lock().unwrap_or_else(PoisonError::into_inner);
        state.chats.get(&session).map(|record| record.handle())
    };
    let handle = handle.filter(answerable);
    handle.map_or_else(Vec::new, |handle| handle.requests())
}

/// Whether an automation here or on a linked computer may decide a prompt.
/// Where that can't be told, one may.
fn may_be_decided(registry: Option<&Registry>) -> bool {
    let here = registry.map(|registry| {
        let store = registry.lock().unwrap_or_else(PoisonError::into_inner);
        store.prompt_answerers()
    });
    !matches!(here, Some(Ok(answerers)) if answerers.is_empty())
        || device_trust::prompts_decided_elsewhere().unwrap_or(true)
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
