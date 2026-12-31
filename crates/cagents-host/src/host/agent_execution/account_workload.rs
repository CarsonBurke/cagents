//! Measures how long each account's conversations work, beside the usage
//! history, so routing can learn how fast work draws on each account's
//! allowance (see [`crate::account::workload`]).
//!
//! A background thread samples the hosted conversations every [`TICK`]. It
//! reads only their activity, never a transcript, and resolves a
//! conversation's account once, when it first sees it. The ledger is written
//! from this thread alone: intermediate load changes are staged in memory at
//! [`workload::KNOT_SPACING_MS`] resolution and flushed to disk at most every
//! [`HEARTBEAT_MS`] while anything works (or staged work waits), every
//! [`workload::IDLE_HEARTBEAT_MS`] while nothing works to record that the
//! daemon was measuring, and on clean shutdown.
//!
//! The same thread writes the forecasts of routing decisions whose
//! conversations started (see [`crate::account::forecasts`]), which the
//! reservations only queue, so that routing never waits on the disk.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    account::{
        cache::Cache,
        forecasts::Decision,
        home::Homes,
        registry::Store,
        workload::{self, Load, Workload},
    },
    agent::Provider,
    host::{service, state::SharedHost},
    model::TerminalId,
};

use super::account_info::Candidates;

/// How often the hosted conversations are sampled.
const TICK: Duration = Duration::from_secs(15);
/// The longest time between disk writes while anything works (or buffered
/// work waits), in milliseconds: well within [`workload::HOLD_MS`], past which
/// readers stop extending the count, while avoiding frequent full-file
/// rewrites when many conversations start and stop.
const HEARTBEAT_MS: u64 = 3 * 60_000;
/// Samples further apart than this, in milliseconds, were interrupted, as by
/// the computer sleeping: nothing is counted across them, and coverage
/// starts again.
const MAX_STEP_MS: u64 = 4 * 15_000;
/// Maximum number of in-memory staged knot intervals held between disk
/// flushes, bounding memory if disk writes fail repeatedly.
const MAX_STAGED: usize = 64;
/// The longest a queued decision waits to be written, in milliseconds.
const DECISIONS_FLUSH_MS: u64 = 2 * 60_000;
/// Queued decisions written at once without waiting.
const DECISIONS_BATCH: usize = 32;
/// The most decisions queued; past this, as when nothing writes them, the
/// oldest go.
const MAX_QUEUED_DECISIONS: usize = 256;

/// Decisions whose launches went ahead, until the sampler writes them.
static DECIDED: Mutex<Decisions> = Mutex::new(Decisions(VecDeque::new()));

/// Queues `decision`, made for a conversation that started, to be recorded.
pub(super) fn decided(decision: Decision) {
    DECIDED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(decision);
}

/// Takes every queued decision, for a test to inspect.
#[cfg(test)]
pub(super) fn take_decided() -> Vec<Decision> {
    DECIDED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take_due(0, true)
}

/// Routing decisions waiting to be written, oldest first.
#[derive(Debug, Default)]
struct Decisions(VecDeque<Decision>);

impl Decisions {
    fn push(&mut self, decision: Decision) {
        if self.0.len() >= MAX_QUEUED_DECISIONS {
            self.0.pop_front();
        }
        self.0.push_back(decision);
    }

    /// The queued decisions, where they are due to be written at `now`:
    /// enough of them, the oldest waited long enough, or the daemon is
    /// stopping.
    fn take_due(&mut self, now: u64, stopping: bool) -> Vec<Decision> {
        let due = self.0.front().is_some_and(|oldest| {
            stopping
                || self.0.len() >= DECISIONS_BATCH
                || now.saturating_sub(oldest.at) >= DECISIONS_FLUSH_MS
        });
        if due {
            std::mem::take(&mut self.0).into()
        } else {
            Vec::new()
        }
    }
}

/// Starts sampling the conversations `host` hosts.
pub(in crate::host) fn start(host: &SharedHost) -> io::Result<()> {
    let (Some(store), Some(cache)) = (Store::installation(), Cache::installation()) else {
        return Ok(());
    };
    let homes = Homes::installation();
    let host = Arc::downgrade(host);
    let mut sampler = Sampler::default();
    service::periodic("cagents-account-workload", TICK, move || {
        let Some(now) = crate::chat::now_ms() else {
            return service::Next::Continue;
        };
        let host = host.upgrade();
        let stopping = host.is_none() || crate::daemon::termination_requested();
        let decisions = DECIDED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_due(now, stopping);
        if !decisions.is_empty()
            && let Err(error) = cache.record_forecasts(decisions)
        {
            tracing::debug!(%error, "routing forecasts could not be recorded");
        }
        let Some(host) = host.filter(|_| !stopping) else {
            if sampler.has_unflushed()
                && let Err(error) = cache.record_workload(|workload, _| sampler.flush(workload))
            {
                tracing::debug!(%error, "account workload could not be recorded");
            }
            return service::Next::Stop;
        };
        let chats = host.chat_presentation().running_provider_handles();
        let running = chats.iter().map(|(id, ..)| *id).collect();
        super::account_selection::settle_chats(&host, &running);
        drop(host);
        // The registry is read only when a conversation not seen before
        // needs its account resolved.
        let mut candidates: Option<Option<Candidates>> = None;
        let observations = chats
            .into_iter()
            .map(|(id, provider, handle)| {
                let account = sampler.known_account(id).unwrap_or_else(|| {
                    let candidates = candidates.get_or_insert_with(|| {
                        store
                            .try_load()
                            .ok()
                            .filter(|registry| !registry.is_newer())
                            .map(|registry| Candidates::new(registry.all_accounts(homes.as_ref())))
                    });
                    Resolved::from(candidates.as_ref(), provider, &handle)
                });
                Observation {
                    id,
                    account,
                    working: handle.activity().goes_on(),
                    subagents: u16::try_from(handle.background_subagents().len())
                        .unwrap_or(u16::MAX),
                    finished_at: handle.finished_at(),
                }
            })
            .collect();
        sampler.observe(now, observations);
        if sampler.due(now)
            && let Err(error) = cache.record_workload(|workload, _| sampler.flush(workload))
        {
            tracing::debug!(%error, "account workload could not be recorded");
        }
        service::Next::Continue
    })?;
    Ok(())
}

/// A conversation's account, once looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resolved {
    /// Its account's cache key.
    Account(String),
    /// It runs on no account with a usage history, such as one with an API
    /// key, or one the registry no longer lists.
    None,
    /// The registry could not be read; try again next time.
    Unknown,
}

impl Resolved {
    fn from(
        candidates: Option<&Candidates>,
        provider: Provider,
        handle: &crate::chat::runtime::Handle,
    ) -> Self {
        let Some(candidates) = candidates else {
            return Self::Unknown;
        };
        candidates
            .select_running(provider, handle)
            .and_then(|account| account.cache_key())
            .map_or(Self::None, Self::Account)
    }
}

/// What one conversation was doing at a sample.
#[derive(Debug, Clone)]
struct Observation {
    id: TerminalId,
    account: Resolved,
    working: bool,
    subagents: u16,
    /// When its latest turn finished, in Unix milliseconds.
    finished_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct Chat {
    account: Resolved,
    working: bool,
    subagents: u16,
}

/// What an account worked since the last write.
#[derive(Debug, Clone, Default)]
struct Pending {
    worked: f64,
    delegated: f64,
    /// The load at the latest sample.
    load: Load,
    /// The load at the last write.
    written: Load,
    /// Whether the load has held since the last write.
    steady: bool,
}

/// One staged in-memory interval ready to replay into [`Workload`] on the next
/// disk flush, preserving [`workload::KNOT_SPACING_MS`] knot resolution
/// without rewriting the file on every load change.
#[derive(Debug, Clone)]
struct Staged {
    since: u64,
    at: u64,
    accounts: Vec<(String, u64, u64, Option<Load>, Load)>,
}

/// Integrates samples of the hosted conversations into each account's
/// working time.
#[derive(Debug, Default)]
struct Sampler {
    /// When the latest sample was taken.
    last: Option<u64>,
    chats: HashMap<TerminalId, Chat>,
    pending: BTreeMap<String, Pending>,
    /// Intervals staged in memory since the last disk flush.
    staged: Vec<Staged>,
    /// When this sampler took its first sample, so an idle daemon does not
    /// write immediately on startup.
    started_at: Option<u64>,
    /// When the last write measured up to.
    written_at: Option<u64>,
    /// Where uninterrupted measuring since the last snapshot or write began.
    covered_from: Option<u64>,
}

impl Sampler {
    fn known_account(&self, id: TerminalId) -> Option<Resolved> {
        self.chats
            .get(&id)
            .map(|chat| chat.account.clone())
            .filter(|account| *account != Resolved::Unknown)
    }

    fn has_unflushed(&self) -> bool {
        self.last.is_some() && self.written_at != self.last
    }

    /// Snapshots the currently accumulated interval into `self.staged` in
    /// memory without touching the disk.
    fn stage_current(&mut self, preserve_steady: bool) {
        let Some(at) = self.last else {
            return;
        };
        let since = self.covered_from.unwrap_or(at);
        let mut accounts = Vec::new();
        self.pending.retain(|key, pending| {
            let worked = pending.worked.round() as u64;
            let delegated = pending.delegated.round() as u64;
            if worked != 0 || delegated != 0 || pending.load != pending.written {
                accounts.push((
                    key.clone(),
                    worked,
                    delegated,
                    (preserve_steady && pending.steady).then_some(pending.load),
                    pending.load,
                ));
            }
            pending.worked = 0.0;
            pending.delegated = 0.0;
            pending.written = pending.load;
            pending.steady = true;
            !pending.load.is_idle()
        });
        if self.staged.len() < MAX_STAGED {
            self.staged.push(Staged {
                since,
                at,
                accounts,
            });
        } else if let Some(last) = self.staged.last_mut().filter(|last| last.at == since) {
            last.at = last.at.max(at);
            for (key, worked, delegated, _, load) in accounts {
                if let Some(entry) = last.accounts.iter_mut().find(|(k, ..)| *k == key) {
                    entry.1 = entry.1.saturating_add(worked);
                    entry.2 = entry.2.saturating_add(delegated);
                    entry.3 = None;
                    entry.4 = load;
                } else {
                    last.accounts.push((key, worked, delegated, None, load));
                }
            }
        } else {
            // Across an interruption gap, never bridge `last.at` to `at`:
            // drop the oldest staged interval to keep the gap boundary intact.
            self.staged.remove(0);
            self.staged.push(Staged {
                since,
                at,
                accounts,
            });
        }
        self.covered_from = Some(at);
    }

    /// Adds what each conversation worked between the previous sample and
    /// this one, at `now`. A conversation working at both counts throughout;
    /// one that started or stopped between them counts until it finished,
    /// where it says, and otherwise for half the time.
    fn observe(&mut self, now: u64, observations: Vec<Observation>) {
        let step = self
            .last
            .and_then(|last| now.checked_sub(last))
            .filter(|step| *step <= MAX_STEP_MS);
        if step.is_none() {
            if self.last.is_some() {
                // Snapshot what was measured before the interruption so its
                // work and coverage stay anchored before the gap.
                self.stage_current(false);
            } else {
                self.started_at = Some(now);
            }
            // The first sample, or one after an interruption: nothing is
            // known of the time before it, so no load held across it.
            self.covered_from = Some(now);
            for pending in self.pending.values_mut() {
                pending.steady = false;
            }
        }
        let last = self.last.unwrap_or(now);
        let step = step.unwrap_or(0) as f64;
        let mut previous = std::mem::take(&mut self.chats);
        let mut loads: BTreeMap<String, Load> = BTreeMap::new();
        for observation in observations {
            let before = previous.remove(&observation.id);
            let finished = observation
                .finished_at
                .filter(|finished| *finished > last && *finished <= now)
                .map(|finished| (finished - last) as f64);
            let (was_working, was_subagents) = before
                .as_ref()
                .map_or((false, 0), |chat| (chat.working, chat.subagents));
            let worked = match (was_working, observation.working) {
                (true, true) => step,
                (true, false) => finished.map_or(step / 2.0, |until| until.min(step)),
                (false, true) => step / 2.0,
                (false, false) => finished.map_or(0.0, |until| until.min(step) / 2.0),
            };
            let delegated =
                (f64::from(was_subagents) + f64::from(observation.subagents)) / 2.0 * step;
            if let Resolved::Account(key) = &observation.account {
                let pending = self.pending.entry(key.clone()).or_default();
                pending.worked += worked;
                pending.delegated += delegated;
                let load = loads.entry(key.clone()).or_default();
                load.working = load.working.saturating_add(u16::from(observation.working));
                load.subagents = load.subagents.saturating_add(observation.subagents);
            }
            self.chats.insert(
                observation.id,
                Chat {
                    account: observation.account,
                    working: observation.working,
                    subagents: observation.subagents,
                },
            );
        }
        // A conversation no longer hosted stopped some time in between.
        for chat in previous.into_values() {
            if let Resolved::Account(key) = chat.account {
                let pending = self.pending.entry(key).or_default();
                if chat.working {
                    pending.worked += step / 2.0;
                }
                pending.delegated += f64::from(chat.subagents) / 2.0 * step;
            }
        }
        for (key, pending) in &mut self.pending {
            let load = loads.remove(key).unwrap_or_default();
            pending.steady &= pending.load == load;
            pending.load = load;
        }
        self.last = Some(now);
        // Preserve per-minute knot fidelity in memory when load changes
        // between disk heartbeats.
        if self.written_at.is_some()
            && self
                .covered_from
                .is_some_and(|since| now.saturating_sub(since) >= workload::KNOT_SPACING_MS)
            && self
                .pending
                .values()
                .any(|pending| pending.load != pending.written)
        {
            self.stage_current(true);
        }
    }

    /// Whether the ledger should be written after the sample at `now`.
    fn due(&self, now: u64) -> bool {
        let active = !self.staged.is_empty()
            || self.pending.values().any(|pending| {
                !pending.load.is_idle()
                    || pending.worked > 0.0
                    || pending.delegated > 0.0
                    || pending.load != pending.written
            });
        let Some(written_at) = self.written_at else {
            let since = self.started_at.unwrap_or(now);
            return active || now.saturating_sub(since) >= workload::IDLE_HEARTBEAT_MS;
        };
        let elapsed = now.saturating_sub(written_at);
        elapsed >= workload::IDLE_HEARTBEAT_MS || active && elapsed >= HEARTBEAT_MS
    }

    /// Adds what was measured since the last write to `workload`. Returns
    /// whether anything changed.
    fn flush(&mut self, workload: &mut Workload) -> bool {
        let Some(at) = self.last else {
            return false;
        };
        let mut changed = false;
        for staged in self.staged.drain(..) {
            changed |= workload.cover(staged.since, staged.at);
            for (key, worked, delegated, steady, load) in staged.accounts {
                changed |= workload.accounts.entry(key).or_default().advance(
                    staged.since,
                    staged.at,
                    worked,
                    delegated,
                    steady,
                    load,
                );
            }
        }
        // After an interruption, what was worked since was worked after it.
        let since = self.covered_from.unwrap_or(at);
        changed |= workload.cover(since, at);
        self.pending.retain(|key, pending| {
            let worked = pending.worked.round() as u64;
            let delegated = pending.delegated.round() as u64;
            if worked != 0 || delegated != 0 || pending.load != pending.written {
                changed |= workload.accounts.entry(key.clone()).or_default().advance(
                    since,
                    at,
                    worked,
                    delegated,
                    pending.steady.then_some(pending.load),
                    pending.load,
                );
            }
            pending.worked = 0.0;
            pending.delegated = 0.0;
            pending.written = pending.load;
            pending.steady = true;
            !pending.load.is_idle()
        });
        self.written_at = Some(at);
        self.covered_from = Some(at);
        changed
    }
}

#[cfg(test)]
mod tests;
