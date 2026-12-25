//! Which session last worked on each pull request and branch, without anyone
//! saying so.
//!
//! When a session's turn ends, and now and then while it runs, a thread reads
//! what its conversation's transcripts gained and saves what was done: which
//! pull requests and branches were created, pushed, edited, checked out,
//! updated or reviewed, and when. Subagents count as the conversation. Where
//! reading stopped is saved with what it found, so a restarted daemon reads
//! on from there. None of it asks GitHub or holds the host's lock while it
//! reads, and all it asks Git is which of the edited files a checkout ignores.

use super::{
    super::{
        agent_execution::{self, Conversation},
        file_revision::modified_unix_ms,
        state::SharedHost,
    },
    Handle, PROJECT_RETRY, Signal, conversations, now_unix_ms, store,
    transcript::Found,
};
use crate::{
    agent_execution::{Lineage, directory::Entry},
    model::TerminalId,
    workspace_model::is_unnamed_chat,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) use lookup::Sessions;
pub(super) use touches::branch as on_branch;

mod lookup;
mod reading;
mod show;
mod touches;

#[cfg(test)]
pub(super) mod tests;

/// A turn's last lines are written after it is reported over.
const SETTLE: Duration = Duration::from_secs(2);
/// How often a conversation is read while its agent works.
const WORKING: Duration = Duration::from_secs(60);
/// Conversations not written for this long are neither read nor remembered.
const KEPT: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// Each step of the backlog is followed by a rest this many times as long,
/// so reading years of history after an update takes a quarter of a core.
const REST: u32 = 3;
/// How often, at most, windows are told of new holders.
const TOLD: Duration = Duration::from_secs(5);

pub(super) struct Holders {
    pub(super) signal: Signal,
    /// Whether there is a store to save to; without one nothing is read.
    pub(super) saved: bool,
    /// Sessions whose conversation may have more to read.
    woken: Mutex<BTreeSet<TerminalId>>,
    /// Holders whose state someone has asked for since it last changed.
    named: Mutex<BTreeSet<TerminalId>>,
    /// Something has another holder than windows were last told, or the state
    /// of one that was asked for has changed.
    changed: AtomicBool,
    /// Counts what windows were told.
    revision: AtomicU64,
    /// What sessions did before the daemon started is still being read.
    reading: AtomicBool,
}

impl Holders {
    pub(super) fn new(saved: bool) -> Self {
        Self {
            signal: Signal::default(),
            saved,
            woken: Mutex::default(),
            named: Mutex::default(),
            changed: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            reading: AtomicBool::new(saved),
        }
    }

    /// `session` started or ended a turn, closed, or changed its
    /// conversation. Its caller may hold the host's lock.
    pub(super) fn wake(&self, session: TerminalId) {
        if !self.saved {
            return;
        }
        let named = lock(&self.named).remove(&session);
        if named {
            self.changed.store(true, Ordering::Release);
        }
        if lock(&self.woken).insert(session) || named {
            self.signal.notify();
        }
    }

    /// Something shown beside holders changed.
    pub(super) fn tell_again(&self) {
        self.changed.store(true, Ordering::Release);
        self.signal.notify();
    }

    /// Whether a holder may still be an earlier one.
    pub(super) fn is_reading(&self) -> bool {
        self.reading.load(Ordering::Acquire)
    }

    /// Which holders windows were last told of.
    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
}

fn lock(sessions: &Mutex<BTreeSet<TerminalId>>) -> MutexGuard<'_, BTreeSet<TerminalId>> {
    sessions.lock().unwrap_or_else(|p| p.into_inner())
}

/// A conversation and the row that keeps it.
#[derive(Debug, Clone)]
struct Followed {
    row: i64,
    conversation: Conversation,
    written_at_unix_ms: u64,
}

/// State only the thread touches.
struct Observer {
    /// When to queue what sessions did before the daemon started, until that
    /// has been done.
    start_at: Option<Instant>,
    /// When each session's conversation is next read.
    due: BTreeMap<TerminalId, Instant>,
    /// Working sessions whose transcript was not found, and how often.
    missed: HashMap<TerminalId, u32>,
    /// The conversation each session was last found in.
    found: HashMap<TerminalId, Followed>,
    /// Conversations with more to read, the last of them first.
    backlog: Vec<Followed>,
    rest_until: Option<Instant>,
    threads: reading::Threads,
    told: Option<Instant>,
}

impl Handle {
    pub(super) fn holder_loop(&self) {
        let holders = &self.0.holders;
        if !holders.saved {
            return;
        }
        let mut observer = Observer::new();
        while let Some(observed) = holders.signal.observe() {
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let wait = super::super::service::attempt("Pull request holders", || {
                Ok(observer.step(self, &host))
            })
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "pull request holders are temporarily unavailable");
                Some(SETTLE)
            });
            drop(host);
            holders.signal.wait_for_change(observed, wait);
        }
    }

    /// Saves what the daemon's own record of `session`'s conversation shows
    /// it did, for a provider whose transcripts are not read.
    pub(super) fn save_recorded(&self, host: &SharedHost, session: TerminalId, found: &[Found]) {
        if found.is_empty() || !self.0.holders.saved {
            return;
        }
        let Some((provider, recipe, Some(id))) = host.chat_presentation().locate_info(session)
        else {
            return;
        };
        let touches = touches::of(found, &recipe.working_directory, &self.0.cancellation)
            .filter(|touches| !touches.is_empty());
        let (Some(touches), Some(lineage)) = (touches, lineage(host, session)) else {
            return;
        };
        let live = agent_execution::live_session(host, session);
        let running = live.is_some();
        let conversation = store::Conversation {
            provider,
            id,
            session,
            lineage,
            title: live.and_then(|live| shown_name(host, &live)),
            written_at_unix_ms: now_unix_ms(),
        };
        let changed = self.store(|store| {
            let (row, taken_over) = store.keep_conversation(&conversation, running)?;
            Ok(store.save_work(row, &BTreeMap::new(), &touches)? || taken_over)
        });
        if changed == Some(true) {
            self.0.holders.changed.store(true, Ordering::Release);
            self.0.holders.signal.notify();
        }
    }
}

impl Observer {
    fn new() -> Self {
        Self {
            start_at: Some(Instant::now()),
            due: BTreeMap::new(),
            missed: HashMap::new(),
            found: HashMap::new(),
            backlog: Vec::new(),
            rest_until: None,
            threads: reading::Threads::default(),
            told: None,
        }
    }

    /// Reads a conversation that is due, or else one step of the backlog.
    /// Returns how long there is nothing more to do: until something
    /// happens, for `None`.
    fn step(&mut self, work: &Handle, host: &SharedHost) -> Option<Duration> {
        let holders = &work.0.holders;
        let now = Instant::now();
        if self.start_at.is_some_and(|at| at <= now) {
            // The saved sessions may still be opening.
            self.start_at = self
                .start(work, host)
                .inspect_err(
                    |error| tracing::debug!(%error, "what sessions did earlier can't be read yet"),
                )
                .err()
                .map(|_| now + PROJECT_RETRY);
        }
        let woken = std::mem::take(&mut *lock(&holders.woken));
        for session in woken {
            let settled = now + SETTLE;
            let due = self.due.entry(session).or_insert(settled);
            *due = settled.min(*due);
        }
        let due = self
            .due
            .iter()
            .filter(|(_, at)| **at <= now)
            .min_by_key(|(_, at)| **at)
            .map(|(session, _)| *session);
        if let Some(session) = due {
            self.due.remove(&session);
            self.follow(work, host, session);
        } else if self.rest_until.is_none_or(|until| until <= now)
            && let Some(followed) = self.backlog.pop()
        {
            if self.read(work, &followed) {
                self.backlog.push(followed);
            }
            self.rest_until = Some(Instant::now() + now.elapsed() * REST);
        }
        if self.start_at.is_none()
            && self.backlog.is_empty()
            && holders.reading.swap(false, Ordering::AcqRel)
        {
            holders.changed.store(true, Ordering::Release);
        }
        let now = Instant::now();
        [
            self.due.values().min().copied(),
            (!self.backlog.is_empty()).then(|| self.rest_until.unwrap_or(now)),
            self.start_at,
            self.tell(work, now),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| at.saturating_duration_since(now))
    }

    /// Queues the conversation of every session, those whose agent has
    /// exited too, the most recently written to be read first.
    fn start(&mut self, work: &Handle, host: &SharedHost) -> Result<(), String> {
        let (members, saved) = agent_execution::sessions(host, false)?;
        let oldest = now_unix_ms().saturating_sub(KEPT.as_millis() as u64);
        work.store(|store| store.forget_conversations(oldest));
        let mut sessions = members
            .into_iter()
            // Finding one's conversation can take seconds.
            .take_while(|_| work.0.holders.signal.observe().is_some())
            .filter_map(|member| {
                let session = member.session.id;
                let conversation =
                    agent_execution::conversation(host, session, saved.get(&session)).ok()?;
                let metadata = std::fs::metadata(&conversation.transcript).ok()?;
                (modified_unix_ms(&metadata)? >= oldest)
                    .then(|| (metadata.created().ok(), member, conversation))
            })
            .collect::<Vec<_>>();
        // A forked conversation repeats what its original did, at the same
        // times. The one kept first holds what both did, so originals come
        // first; of two sessions in one conversation the live one is last,
        // which has it.
        sessions.sort_by_key(|(created, member, _)| (*created, !member.exited));
        for (_, member, conversation) in sessions {
            let session = member.session.id;
            let described = (member.session.lineage, own_name(&member.session));
            if let Some(followed) = keep(work, session, described, !member.exited, conversation) {
                self.found.insert(session, followed.clone());
                self.queue(followed);
            }
        }
        self.queue_unlisted(work, oldest);
        self.backlog
            .sort_by_key(|followed| followed.written_at_unix_ms);
        Ok(())
    }

    /// Queues what was written to conversations that no session is in any
    /// more, and that an earlier daemon stopped before reading: the last
    /// thing an agent did before it ended is often a push.
    fn queue_unlisted(&mut self, work: &Handle, oldest_unix_ms: u64) {
        let listed = self
            .backlog
            .iter()
            .map(|followed| followed.row)
            .collect::<BTreeSet<_>>();
        let left = work.store(|store| store.conversations_left());
        for left in left.into_iter().flatten() {
            if listed.contains(&left.row) {
                continue;
            }
            let unread = std::fs::metadata(&left.source.transcript)
                .ok()
                .filter(|metadata| metadata.len() != left.read_to)
                .and_then(|metadata| modified_unix_ms(&metadata))
                .is_some_and(|written| written >= oldest_unix_ms);
            if !unread {
                continue;
            }
            let store::Conversation {
                provider,
                id,
                session,
                lineage,
                title,
                ..
            } = left.conversation;
            let store::Source {
                transcript,
                home,
                directory,
            } = left.source;
            let conversation = Conversation {
                provider,
                id,
                transcript,
                home,
                directory,
            };
            let followed = keep(work, session, (lineage, title), false, conversation);
            self.backlog.extend(followed);
        }
    }

    /// Reads on in the conversation `session` is in and plans its next read.
    fn follow(&mut self, work: &Handle, host: &SharedHost, session: TerminalId) {
        let live = agent_execution::live_session(host, session);
        // The daemon's own record of these is read instead, by
        // `save_recorded`.
        if live
            .as_ref()
            .and_then(|live| live.provider)
            .is_some_and(conversations::recorded_provider)
        {
            return;
        }
        let working = live.as_ref().is_some_and(|live| live.state.goes_on());
        let conversation = agent_execution::conversation(host, session, None).ok();
        let last = self.found.remove(&session);
        if let Some(last) = &last
            && conversation
                .as_ref()
                .is_none_or(|now| now.id != last.conversation.id)
        {
            // It went on to another conversation, or closed before its last
            // turn was read.
            self.queue(last.clone());
        }
        let running = live.as_ref().is_some_and(|live| live.provider.is_some());
        let title = live.and_then(|live| shown_name(host, &live));
        let Some(followed) =
            conversation
                .zip(lineage(host, session))
                .and_then(|(conversation, lineage)| {
                    keep(work, session, (lineage, title), running, conversation)
                })
        else {
            // Its provider writes the transcript once the first turn runs.
            let missed = self.missed.remove(&session).unwrap_or_default() + 1;
            if working {
                self.missed.insert(session, missed);
                self.due.insert(
                    session,
                    Instant::now() + conversations::search_backoff(missed),
                );
            }
            return;
        };
        self.missed.remove(&session);
        if self.read(work, &followed) {
            self.queue(followed.clone());
        }
        // Nothing may report what an agent in a terminal is doing, so one
        // that writes is taken to be working.
        let wrote = last.is_none_or(|last| last.written_at_unix_ms != followed.written_at_unix_ms);
        if working || wrote {
            self.due.insert(session, Instant::now() + WORKING);
        }
        self.found.insert(session, followed);
    }

    fn queue(&mut self, followed: Followed) {
        self.backlog.retain(|queued| queued.row != followed.row);
        self.backlog.push(followed);
    }

    /// Reads one step of a conversation and saves what it did. Returns
    /// whether there is more.
    fn read(&mut self, work: &Handle, followed: &Followed) -> bool {
        let Followed {
            row, conversation, ..
        } = followed;
        let Some(positions) = work.store(|store| store.read_positions(*row)) else {
            return false;
        };
        let reading = match reading::read(conversation, &positions, &mut self.threads) {
            Ok(reading) => reading,
            Err(error) => {
                tracing::debug!(%error, "a conversation's transcript could not be read");
                return false;
            }
        };
        if reading.positions.is_empty() {
            return reading.more;
        }
        let Some(touches) = touches::of(
            &reading.found,
            &conversation.directory,
            &work.0.cancellation,
        ) else {
            // The daemon is stopping. The next one reads this again.
            return false;
        };
        match work.store(|store| store.save_work(*row, &reading.positions, &touches)) {
            Some(changed) => {
                if changed {
                    work.0.holders.changed.store(true, Ordering::Release);
                }
                reading.more
            }
            // Not saved, so reading on would find the same again.
            None => false,
        }
    }

    /// Tells windows of new holders, or returns when to.
    fn tell(&mut self, work: &Handle, now: Instant) -> Option<Instant> {
        let holders = &work.0.holders;
        if !holders.changed.load(Ordering::Acquire) {
            return None;
        }
        if let Some(next) = self.told.map(|told| told + TOLD).filter(|next| *next > now) {
            return Some(next);
        }
        self.told = Some(now);
        holders.changed.store(false, Ordering::Release);
        holders.revision.fetch_add(1, Ordering::AcqRel);
        work.0.publisher.notify();
        None
    }
}

/// Saves that `session`, of a lineage and title, is in `conversation`, or
/// was before its agent stopped `running`. `None` when its transcript is not
/// there or nothing could be saved.
fn keep(
    work: &Handle,
    session: TerminalId,
    (lineage, title): (Lineage, Option<String>),
    running: bool,
    conversation: Conversation,
) -> Option<Followed> {
    let written_at_unix_ms = modified_unix_ms(&std::fs::metadata(&conversation.transcript).ok()?)?;
    let kept = store::Conversation {
        provider: conversation.provider,
        id: conversation.id.clone(),
        session,
        lineage,
        title,
        written_at_unix_ms,
    };
    let source = store::Source {
        transcript: conversation.transcript.clone(),
        home: conversation.home.clone(),
        directory: conversation.directory.clone(),
    };
    let (row, taken_over) = work.store(|store| {
        let kept = store.keep_conversation(&kept, running)?;
        store.keep_source(kept.0, &source)?;
        Ok(kept)
    })?;
    if taken_over {
        work.0.holders.changed.store(true, Ordering::Release);
    }
    Some(Followed {
        row,
        conversation,
        written_at_unix_ms,
    })
}

/// What a listed session is called, unless it only says that nothing has named
/// it yet.
fn own_name(session: &Entry) -> Option<String> {
    session.title.clone().filter(|title| {
        session
            .provider
            .is_none_or(|provider| !is_unnamed_chat(title, provider))
    })
}

/// The name `live` has wherever it is listed.
fn shown_name(host: &SharedHost, live: &agent_execution::Live) -> Option<String> {
    let registry = agent_execution::registry(host).ok()?;
    let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    live.shown_name(&registry)
}

fn lineage(host: &SharedHost, session: TerminalId) -> Option<Lineage> {
    agent_execution::registry(host)
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .session_lineages([session])
        })
        .inspect_err(|error| tracing::debug!(%error, "a session's lineage could not be read"))
        .ok()?
        .get(&session)
        .copied()
}
