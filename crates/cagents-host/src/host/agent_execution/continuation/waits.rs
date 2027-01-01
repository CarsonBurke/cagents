//! How each conversation a usage limit stopped goes on, from the
//! [row](LimitWait) that is saved for it.
//!
//! A new row goes on at once if it can. Where no account has room, the row
//! says which one is back first and when, and the conversation waits for that.
//! An account that has room again sooner is found by looking now and then, as
//! is one whose reset nobody knows.
//!
//! The row outlives the process it is about, so a conversation can wait for
//! hours after its provider was paused, or over a restart. It is then opened
//! again first, with the settings it had. Whether someone went on with it
//! meanwhile is judged by the turns its process has counted, and in a process
//! started since by the last turn in the provider's own history. Where neither
//! tells, or the daemon ended just as it asked, the person decides.
//!
//! The registry decides between the daemon, about to ask, and the person, who
//! ends the wait: each changes the row only as they last read it.

use super::{
    super::ownership, Asked, Attempt, Continuations, EXECUTION_CLIENT, Ended, FOLLOW_UP_FIRST,
    Kept, LONGEST_RETRY, Lineage, MODE_NOT_SAVED, NEAR_RESET, Outcome, RECENT, RECHECK, RETRY,
    Registry, SETTINGS_ON_THE_WAY, SETTLING, SharedHost, State, Stop, Turn, Who,
    account_selection::AccountSelection, after, attempts, consoles, conversation_of, give_up,
    limit_wait_prompt_name, lineage_of, mailbox, narrowed_meanwhile, network, now, owed_modes,
    resume, runtime, sooner, speaks_of_usage, unfinished, with_registry,
};
use crate::{
    account::{AccountId, handoff},
    agent::Provider,
    agent_execution::{
        HostedSession, directory::UsageLimit, permission::allows_no_more, same_chat_process,
    },
    chat::{Launch, Session, Snapshot, draft_permission::PermissionPreview, permission_mode},
    host::{
        chat::Availability,
        model::{AutomationWait, Cause, HeldRun, LimitWait, WaitPhase, WaitsFor},
        state::LinedUp,
    },
    model::{AgentId, RunId, TerminalId},
    terminal_ipc::{
        ClientRequest, ProtocolError, ProtocolErrorCode, ServerResponse,
        named::{LimitWaitChange, LimitWaitState, LimitWaitView, LimitWaits, LimitWaitsReply},
    },
    update::in_flight::ResumePoint,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

/// How long after its reset an account is asked for more, since the provider
/// may take a moment to act on it.
const GRACE: Duration = Duration::from_secs(30);
/// How often usage is read again where nobody knows when it is back.
const REREAD: Duration = Duration::from_secs(15 * 60);
/// How soon to try again to open a conversation that couldn't be opened.
const REOPEN: Duration = Duration::from_secs(5 * 60);
/// How long past its end a wait still starts work by itself.
const OVERDUE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a missing directory is waited for, as while a drive is mounted.
const MOUNTED: Duration = Duration::from_secs(10 * 60);
/// How long a permission mode the person chooses waits for another choice of
/// theirs to reach the conversation.
const ANOTHER_CHOICE: Duration = Duration::from_secs(1);
/// How far apart conversations that waited start.
const SPACING: Duration = Duration::from_secs(5);
/// How long an account that refused a conversation just as it was asked to go
/// on there is left alone, at first and at most.
const BACK_OFF: Duration = Duration::from_secs(5 * 60);
const LONGEST_BACK_OFF: Duration = Duration::from_secs(60 * 60);
/// How often in a row a conversation that can't be opened is tried again.
const MOST_REOPENS: u16 = (OVERDUE.as_secs() / REOPEN.as_secs()) as u16;
const WAITS_NO_MORE: &str = "This conversation no longer waits for usage.";
pub(super) const NEEDS_NEWER: &str =
    "This needs a newer version of cagents, and goes on once that is installed.";

/// Whether this version leaves `wait` alone for a later one, by its run or by
/// the agent of its conversation.
fn waits_for_newer(registry: &Registry, wait: &LimitWait) -> Result<bool, String> {
    if let Some(run) = wait.run {
        return registry.agent_run_waits_for_newer(run);
    }
    lineage_waits_for_newer(registry, wait.lineage)
}

fn lineage_waits_for_newer(registry: &Registry, lineage: Lineage) -> Result<bool, String> {
    match registry.lineage_agent(lineage)? {
        Some(agent) => registry.agent_waits_for_newer(agent.id),
        None => Ok(false),
    }
}

/// Whether this version leaves the conversation in `chat` alone for a later
/// one, stopped or not.
pub(super) fn chat_waits_for_newer(registry: &Registry, chat: TerminalId) -> Result<bool, String> {
    let lineage = registry.session_lineage(chat)?.unwrap_or(Lineage(chat));
    match registry.limit_wait(lineage)? {
        Some(wait) => waits_for_newer(registry, &wait),
        None => lineage_waits_for_newer(registry, lineage),
    }
}

/// What only this daemon knows of a [`LimitWait`].
#[derive(Debug, Clone, Default)]
pub(super) struct Followed {
    /// The turn it is stopped after, in the process it was last seen in.
    turn: Option<Turn>,
    /// Whether that is the process the limit stopped, whose settings and
    /// limit are its own.
    original: bool,
    /// Until when it has been followed without a gap since it stopped.
    tended: Option<u64>,
    /// Don't look at the accounts before this.
    look: Option<u64>,
    /// Since when its directory is missing.
    missing: Option<u64>,
    /// How many attempts in a row were refused.
    pub(super) failures: u8,
    /// What refused the last of those, where that is known.
    pub(super) trouble: Option<String>,
    /// The accounts it could not move to in those. They are left alone while
    /// another has room.
    pub(super) failed: BTreeSet<AccountId>,
    /// The accounts its history can't go to, as moving it there showed.
    pub(super) closed_to: BTreeSet<AccountId>,
    /// How many times in a row it could not be opened.
    closed: u16,
    /// The person asked for it to go on now.
    pressed: bool,
    /// Since when it could be asked to go on, and gives way instead to what
    /// the person lined up.
    gave_way: Option<u64>,
    /// The windows were told that it is overdue.
    overdue: bool,
}

impl Followed {
    /// The conversation was just stopped, after `turn` of the process that has
    /// it, if one does.
    pub(super) fn at(turn: Option<Turn>) -> Self {
        Self {
            turn,
            original: turn.is_some(),
            ..Self::default()
        }
    }

    /// It was saved by an earlier daemon, which nothing says was late with it.
    fn found(now: u64) -> Self {
        Self {
            tended: Some(now),
            ..Self::default()
        }
    }

    /// It is followed now, also while something else has to end first: a
    /// subagent, or the moves of others.
    fn tend(&mut self, wait: &LimitWait, now: u64) {
        if !self.lost(wait, now) {
            self.tended = Some(now);
        }
    }

    /// Whether nothing followed it for a while, as while the computer slept.
    fn lost(&self, wait: &LimitWait, now: u64) -> bool {
        now > after(self.tended.unwrap_or(wait.stopped_ms), RECENT)
    }

    /// Whether it was last seen in the process the limit stopped.
    pub(super) fn original(&self) -> bool {
        self.original
    }
}

#[cfg(test)]
impl Followed {
    /// How many attempts in a row were refused.
    pub(super) fn failures(&self) -> u8 {
        self.failures
    }

    /// Before when the accounts aren't looked at.
    pub(super) fn next_look(&self) -> Option<u64> {
        self.look
    }

    /// The accounts are next looked at in `gap`.
    pub(super) fn put_off(&mut self, gap: Duration) {
        self.look = Some(after(now(), gap));
    }

    /// No look has found it where the last attempt left it.
    pub(super) fn unseen(&mut self) {
        self.turn = None;
    }

    /// The next refused attempt is the last.
    pub(super) fn nearly_given_up(&mut self) {
        self.failures = super::RUN_ATTEMPTS - 1;
    }

    /// Nothing has followed it for `gap`.
    pub(super) fn left_alone_for(&mut self, gap: Duration) {
        self.tended = Some(now() - gap.as_millis() as u64);
    }
}

/// What to begin, and what was known when that was decided.
pub(super) struct Begin {
    pub wait: LimitWait,
    /// The process that has it, unless it has none.
    pub live: Option<(TerminalId, Turn, runtime::Handle)>,
    /// Whether that is the process the limit stopped, still running.
    pub original: bool,
    /// What its provider says stops that process.
    pub limit: Option<UsageLimit>,
    pub pressed: bool,
    /// Read the usage of every account again, since one is due back.
    pub reread: bool,
    /// The account it has isn't asked for more before this.
    pub not_before: u64,
    /// The person chose where it goes on.
    pub pick: Option<super::Pick>,
    /// Whether [`Self::wait`] is one that is saved. The person's own choice
    /// needs none: a daemon that ends meanwhile leaves the rest to them.
    pub saved: bool,
}

/// What an attempt leaves of the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum After {
    /// No account has room. The row says what it waits for.
    Waits,
    /// Something changed meanwhile, so it is looked at again.
    Look,
    /// It could not be opened now.
    Closed,
    /// As many agents run as may at once.
    Slot,
    /// What the person lined up goes first.
    Holds,
    /// Nothing changed, and it is tried again a few times.
    Refused,
    Asked,
    /// Nobody can tell whether it was asked, or went on otherwise.
    Unsure,
    /// It can't go on by itself.
    Stays,
    /// The person came first.
    Over,
    /// Someone went on with the conversation, as its history shows. It is over,
    /// unless the person said meanwhile that this is to go on all the same.
    WentOn,
}

pub(super) enum Stepped {
    Look(Option<u64>),
    Begun,
}

/// What a wait comes to now.
enum Look {
    /// Someone went on with, ended or closed the conversation, going by the
    /// wait as it was then.
    Over(Box<LimitWait>, Option<(TerminalId, Turn)>),
    /// Look again at this time, or at the next edge.
    At(Option<u64>),
    Begin(Box<Begin>),
}

/// How long to wait after `failures` refused attempts in a row.
fn pause(failures: u8) -> Duration {
    let doublings = u32::from(failures.saturating_sub(1)).min(8);
    (RETRY * 2u32.pow(doublings)).min(LONGEST_RETRY)
}

impl Asked {
    /// Until when the account that refused it then is left alone.
    fn not_before(&self) -> u64 {
        let Some(doublings) = self.again.checked_sub(1) else {
            return 0;
        };
        after(
            self.at,
            (BACK_OFF * 2u32.pow(doublings.min(4))).min(LONGEST_BACK_OFF),
        )
    }
}

impl State {
    fn not_before(&self, lineage: Lineage) -> u64 {
        self.asked.get(&lineage).map_or(0, Asked::not_before)
    }
}

impl Continuations {
    /// The conversation is about to be asked to go on, `here` under an account
    /// that has stopped it rather than one it just moved to.
    pub(super) fn asked(&self, lineage: Lineage, here: bool) {
        let at = now();
        let mut state = self.state();
        state
            .asked
            .retain(|_, asked| at < after(asked.at, LONGEST_BACK_OFF + RECENT));
        let again = match state.asked.get(&lineage) {
            _ if !here => 0,
            Some(last) if at < after(last.not_before(), RECENT) => last.again + 1,
            _ => 1,
        };
        state.asked.insert(lineage, Asked { at, again });
    }

    pub(super) fn asked_lately(&self, lineage: Lineage, now: u64) -> bool {
        self.state()
            .asked
            .get(&lineage)
            .is_some_and(|asked| now < after(asked.at, RECENT))
    }

    /// Saves that the conversation in `chat` is to go on after `stop`, unless
    /// that is saved already.
    pub(super) fn follow_stop(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        stop: Stop,
        run: Option<RunId>,
        now: u64,
    ) -> Result<(), String> {
        let (session, handle) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let record = state
                .chats
                .get(&chat)
                .ok_or("the conversation is no longer hosted")?;
            (record.current_session(), record.handle())
        };
        let snapshot = handle
            .snapshot(None)
            .ok_or("its provider is no longer running")?;
        let point = ResumePoint::last_sent(session.launch.provider, &snapshot)
            .or_else(|| ResumePoint::saved(&session.launch));
        // Read after the turn's own input, which a newer turn would replace.
        if Turn::of(host, chat) != Some(stop.turn) {
            return Ok(());
        }
        let lineage = lineage_of(host, chat)?;
        let on = AccountSelection::installation()?
            .running(host, &session)
            .map(|account| account.id());
        let asked = self.state().asked.get(&lineage).map(|asked| asked.at);
        let kept = Kept::carried(host, &session, &snapshot);
        with_registry(host, |registry| {
            let saved = registry.limit_wait(lineage)?.is_some_and(|wait| {
                wait.stopped_ms == stop.at
                    // Stopped again since it was asked, not still.
                    || point.is_some()
                        && wait.point == point
                        && wait.run == run
                        && asked.is_none_or(|asked| asked > stop.at)
                    // A daemon that ended while asking left the wait unsure; a
                    // later look at the same or an earlier stop must not reset
                    // it back to Waiting.
                    || wait.phase == WaitPhase::Asking
                        && wait.run == run
                        && stop.at <= wait.stopped_ms
            });
            if saved {
                return Ok(());
            }
            let wait = LimitWait::new(lineage, session, on, stop.at, point, kept, run);
            registry.follow_limit_stop(wait)?;
            self.state()
                .waits
                .insert(lineage, Followed::at(Some(stop.turn)));
            Ok(())
        })?;
        tracing::info!(%chat, age_ms = now.saturating_sub(stop.at), "a usage limit stopped a conversation that is to go on");
        Ok(())
    }

    /// Takes one step for each saved wait, until one begins to go on.
    pub(super) fn step_waits(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        held: &BTreeMap<TerminalId, HeldRun>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Stepped {
        let waits = with_registry(host, |registry| {
            let waits = registry.limit_waits()?;
            // While nobody can save another, which would be forgotten here.
            let mut state = self.state();
            let followed = &mut state.waits;
            followed.retain(|lineage, _| waits.iter().any(|wait| wait.lineage == *lineage));
            for wait in &waits {
                followed
                    .entry(wait.lineage)
                    .or_insert_with(|| Followed::found(now))
                    .tend(wait, now);
            }
            Ok(waits)
        });
        let waits = match waits {
            Ok(waits) => waits,
            Err(error) => {
                tracing::warn!(%error, "cannot read which conversations wait for usage");
                return Stepped::Look(Some(after(now, RETRY)));
            }
        };
        // One removed, added or chosen changes where each of them goes on.
        let accounts = (!waits.is_empty())
            .then(|| AccountSelection::installation().ok())
            .flatten()
            .map(|accounts| accounts.choosable());
        if let Some(accounts) = accounts {
            let mut state = self.state();
            let changed = state
                .accounts
                .as_ref()
                .is_some_and(|seen| *seen != accounts);
            state.accounts = Some(accounts);
            if changed {
                for followed in state.waits.values_mut() {
                    followed.look = None;
                }
            }
        }
        // An open question or an update can last, and one that isn't looked at
        // for longer than [`RECENT`] counts as forgotten.
        let mut due = waits
            .iter()
            .any(LimitWait::unannounced)
            .then(|| after(now, RECENT / 2));
        if mailbox::defers_for_update(host) {
            // The release of the update wakes the courier.
            return Stepped::Look(due);
        }
        for wait in waits {
            let chat = wait.session.id;
            let waited = wait.waits_for.is_some();
            match self.look(courier, host, wait, held, limits, now) {
                Ok(Look::Over(wait, turn)) => {
                    let over = self
                        .over_as_judged(courier, host, &wait, turn)
                        .unwrap_or_else(|error| {
                            tracing::warn!(%chat, %error, "cannot forget that a conversation waits for usage");
                            false
                        });
                    if !over {
                        due = sooner(due, after(now, RETRY));
                    }
                }
                Ok(Look::At(at)) => {
                    if let Some(at) = at {
                        due = sooner(due, at);
                    }
                }
                Ok(Look::Begin(begin)) => {
                    let next = self.state().next_start;
                    if waited && !begin.pressed && now < next {
                        due = sooner(due, next);
                    } else if self.begin(courier, host, *begin) {
                        return Stepped::Begun;
                    } else {
                        due = sooner(due, after(now, RETRY));
                    }
                }
                Err(error) => {
                    tracing::warn!(%chat, %error, "cannot tell whether a conversation that waits for usage can go on");
                    due = sooner(due, after(now, RETRY));
                }
            }
        }
        Stepped::Look(due)
    }

    fn look(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        mut wait: LimitWait,
        held: &BTreeMap<TerminalId, HeldRun>,
        limits: &BTreeMap<TerminalId, UsageLimit>,
        now: u64,
    ) -> Result<Look, String> {
        if let Some(run) = wait.run {
            let held = held.values().find(|held| held.run == run);
            if held.is_none() && with_registry(host, |registry| registry.agent_run_is_held(run))? {
                // `held` leaves out one this version can't read, which still
                // waits.
                return Ok(Look::At(Some(after(now, RETRY))));
            }
            match held {
                Some(held) if held.waits_for_newer => return Ok(Look::At(None)),
                Some(held) if held.may_go_on => {}
                // Whoever ended it, or took the agent over, decides what is next.
                _ => return Ok(Look::Over(wait.into(), None)),
            }
        } else if with_registry(host, |registry| waits_for_newer(registry, &wait))? {
            return Ok(Look::At(None));
        }
        if wait.phase == WaitPhase::Asking
            && wait.run.is_none()
            && wait.current_asking_actor().is_some()
            && let Some(outcome) = self.recover_asking(courier, host, &mut wait, now)?
        {
            return Ok(outcome);
        }
        let live = match hosted(host, &wait)? {
            Some((_, Availability::Retiring, _)) => {
                return Ok(Look::At(Some(after(now, RETRY))));
            }
            Some((chat, availability, handle)) => {
                let Some(turn) = Turn::of(host, chat) else {
                    return Ok(Look::At(Some(after(now, RETRY))));
                };
                let phase = wait.phase;
                match self.at_the_stop(host, &mut wait, chat, turn, availability, &handle)? {
                    Some(true) if wait.phase != phase => {
                        // The windows still say that it goes on by itself.
                        self.stops_giving_way(wait.lineage);
                        courier.plan_changed(sessions(host, &wait)?);
                    }
                    Some(true) => {}
                    Some(false) => return Ok(Look::Over(wait.into(), None)),
                    None => return Ok(Look::At(Some(after(now, RETRY)))),
                }
                Some((chat, turn, availability, handle))
            }
            None => {
                if let Some(until) = self.missing(&wait, now) {
                    return Ok(if now < until {
                        Look::At(Some(after(now, RECHECK).min(until)))
                    } else {
                        Look::Over(wait.into(), None)
                    });
                }
                if gone(host, &wait)? || self.wrote_to(&sessions(host, &wait)?, wait.stopped_ms) {
                    return Ok(Look::Over(wait.into(), None));
                }
                adopt_shown(host, &mut wait)?;
                None
            }
        };
        let stopped = live.as_ref().map(|(chat, turn, ..)| (*chat, *turn));
        if let Some((chat, turn)) = stopped
            && self.wrote_since(chat, &Stop::new(turn, wait.stopped_ms))
        {
            return Ok(Look::Over(wait.into(), stopped));
        }
        let followed = self
            .state()
            .waits
            .get(&wait.lineage)
            .cloned()
            .unwrap_or_default();
        if stopped.is_some_and(|(chat, turn)| self.has_ended(chat, &turn))
            && wait.phase == WaitPhase::Waiting
            && !followed.pressed
        {
            if wait.run.is_some() {
                return Ok(Look::Over(wait.into(), stopped));
            }
            wait.phase = WaitPhase::Ended;
            wait.clear_asking();
            with_registry(host, |registry| registry.change_limit_wait(&mut wait))?;
            self.stops_giving_way(wait.lineage);
            courier.plan_changed(sessions(host, &wait)?);
            return Ok(Look::At(None));
        }
        if wait.phase != WaitPhase::Waiting {
            return Ok(Look::At(None));
        }
        let original = followed.original
            && live
                .as_ref()
                .is_some_and(|(_, _, availability, _)| *availability == Availability::Running);
        if !followed.pressed {
            // Nobody was told that it goes on, so it does so only soon, also
            // where a failed move has opened it again since.
            let forgotten = (original || followed.failures > 0)
                && wait.unannounced()
                && followed.lost(&wait, now);
            if forgotten || wait.run.is_some() && overdue(&wait, now) {
                return Ok(Look::Over(wait.into(), stopped));
            }
            if overdue(&wait, now) {
                // It can have become so while the computer slept, when the
                // windows still say that it goes on by itself.
                let mut state = self.state();
                let followed = state.waits.entry(wait.lineage).or_default();
                let told = std::mem::replace(&mut followed.overdue, true);
                drop(state);
                if !told {
                    courier.plan_changed(sessions(host, &wait)?);
                }
                return Ok(Look::At(None));
            }
        }
        let limit = live
            .as_ref()
            .and_then(|(chat, ..)| limits.get(chat))
            .cloned();
        #[cfg(test)]
        if let Some((chat, _, Availability::Running, _)) = &live
            && self.state().kept == Some(*chat)
        {
            return Ok(Look::At(Some(after(now, RETRY))));
        }
        if let Some((_, _, Availability::Running, handle)) = &live
            && let Err(at) = Self::ready(&wait, handle, now)
        {
            return Ok(Look::At(at));
        }
        let lifted = original
            && limit.is_none()
            && live.as_ref().is_some_and(|(_, _, _, handle)| {
                speaks_of_usage(wait.session.launch.provider, handle)
            });
        let reread = match self.due(host, &wait, &followed, original, lifted, now)? {
            Ok(reread) => reread,
            Err(at) => return Ok(Look::At(Some(at))),
        };
        if !followed.pressed
            && wait.waits_for.is_some()
            && wait.waits_for_usage()
            && !network::may_connect()
        {
            // It is asked once, which would be lost without a network, as
            // where its usage came back while the computer slept. Its window
            // could send nothing either, so it has as long again after that.
            self.stops_giving_way(wait.lineage);
            return Ok(Look::At(Some(after(now, RECHECK))));
        }
        // Only from here on does the time run out that the window has.
        if let Some((chat, _, Availability::Running, _)) = &live
            && let Some(until) = self.window_first(host, wait.lineage, *chat, limit.as_ref(), now)
        {
            return Ok(Look::At(Some(until)));
        }
        let not_before = self.state().not_before(wait.lineage);
        Ok(Look::Begin(Box::new(Begin {
            live: live.map(|(chat, turn, _, handle)| (chat, turn, handle)),
            original,
            limit,
            pressed: followed.pressed,
            reread,
            not_before,
            pick: None,
            saved: true,
            wait,
        })))
    }

    /// Reconciles a `WaitPhase::Asking` wait whose `asking_actor` named a
    /// surviving `takes_once` retained helper at this exact row revision.
    /// Runs before `adopt_shown` and `at_the_stop` so:
    /// - an arriving `wait.session` is not clobbered to an older live session,
    /// - a lost/out-of-reach helper fails closed immediately instead of
    ///   retrying in `at_the_stop`, and
    /// - an untaken reset (`Asking -> Waiting`) flows through `at_the_stop`
    ///   before deciding whether the conversation can auto-continue.
    ///
    /// Queries `taken_and_pending` outside `host.lock()` and `registry.lock()`.
    /// Returns `Ok(None)` to let [`Self::look`] continue normally.
    fn recover_asking(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        wait: &mut LimitWait,
        now: u64,
    ) -> Result<Option<Look>, String> {
        let Some(asking_actor) = wait.current_asking_actor() else {
            return Ok(Some(Look::At(None)));
        };
        if self.moving_lineage(host, wait.lineage)? {
            return Ok(Some(Look::At(Some(after(now, RETRY)))));
        }
        let lineage_sessions = sessions(host, wait)?;
        for &chat in &lineage_sessions {
            if let Some(turn) = Turn::of(host, chat)
                && self.wrote_since(chat, &Stop::new(turn, wait.stopped_ms))
            {
                return Ok(Some(Look::Over(wait.clone().into(), Some((chat, turn)))));
            }
        }
        // Sample startup/adoption state before inspecting presentation so a
        // helper adopted concurrently cannot be misclassified as absent.
        let may_still_arrive = asking_actor_may_still_arrive(host, &lineage_sessions);
        let presentation = host.chat_presentation();
        let mut matched: Option<(TerminalId, Availability, runtime::Handle)> = None;
        let mut first_live: Option<runtime::Handle> = None;
        let mut wait_session_replaced = false;
        for &chat in &lineage_sessions {
            let Some((availability, handle)) = presentation.availability_and_handle(chat) else {
                continue;
            };
            if handle.is_read_only_history() {
                continue;
            }
            if availability != Availability::Exited && first_live.is_none() {
                first_live = Some(handle.clone());
            }
            if handle.surviving_once_actor() == Some(asking_actor) {
                matched = Some((chat, availability, handle));
                break;
            }
            if chat == wait.session.id && availability != Availability::Exited {
                wait_session_replaced = true;
            }
        }
        let Some((chat, availability, handle)) = matched else {
            if first_live.is_none()
                && (gone(host, wait)? || self.wrote_to(&lineage_sessions, wait.stopped_ms))
            {
                return Ok(Some(Look::Over(wait.clone().into(), None)));
            }
            if may_still_arrive && !wait_session_replaced {
                return Ok(Some(Look::At(Some(after(now, RETRY)))));
            }
            // If another healthy live actor replaced `asking_actor`, fall
            // through into `at_the_stop` (keeping `phase == Asking`) so a
            // conversation that already moved on in that actor can still be
            // forgotten, while one still at the stop stays `Unsure`.
            if first_live.as_ref().is_some_and(retained_reachable) {
                return Ok(None);
            }
            return Ok(Some(Look::At(None)));
        };
        if availability == Availability::Retiring {
            return Ok(Some(Look::At(Some(after(now, RETRY)))));
        }
        if !retained_reachable(&handle) {
            return Ok(Some(Look::At(None)));
        }
        match handle.local_input_status() {
            runtime::LocalInputStatus::InFlight => {
                return Ok(Some(Look::At(Some(after(now, RETRY)))));
            }
            runtime::LocalInputStatus::Unsettleable => {
                return Ok(Some(Look::At(None)));
            }
            runtime::LocalInputStatus::Clear => {}
        }
        let name = limit_wait_prompt_name(wait.lineage, wait.stopped_ms);
        let (taken, pending) = match handle.taken_and_pending(std::slice::from_ref(&name)) {
            Ok(answer) => answer,
            Err(error) => {
                if !retained_reachable(&handle) || handle.is_completed() {
                    tracing::warn!(
                        lineage = %wait.lineage,
                        %asking_actor,
                        %error,
                        "surviving helper cannot answer whether a limited conversation was asked"
                    );
                    return Ok(Some(Look::At(None)));
                }
                tracing::debug!(
                    lineage = %wait.lineage,
                    %asking_actor,
                    %error,
                    "deferring Asking limit-wait recovery until surviving helper responds"
                );
                return Ok(Some(Look::At(Some(after(now, RETRY)))));
            }
        };
        if taken.contains(&name) {
            let turn_before = (availability == Availability::Running)
                .then(|| Turn::of(host, chat))
                .flatten();
            if let Err(error) = handle.refresh_retained_state() {
                if retained_reachable(&handle) {
                    tracing::debug!(
                        lineage = %wait.lineage,
                        %asking_actor,
                        %error,
                        "deferring taken Asking limit-wait settlement until helper state refreshes"
                    );
                    return Ok(Some(Look::At(Some(after(now, RETRY)))));
                }
                self.asked(wait.lineage, false);
                return Ok(Some(Look::Over(wait.clone().into(), None)));
            }
            // Leave the old stop only if retained state still transiently shows
            // it; never suppress a newer turn that started or finished later.
            let old_stopped = (availability == Availability::Running)
                .then(|| Turn::of(host, chat))
                .flatten()
                .filter(|turn| {
                    turn_before.is_none_or(|before| before == *turn)
                        && !handle.turn_accepted()
                        && handle.finished_at().is_some_and(|at| at <= wait.stopped_ms)
                })
                .map(|turn| (chat, turn));
            self.asked(wait.lineage, false);
            return Ok(Some(Look::Over(wait.clone().into(), old_stopped)));
        }
        if pending.contains(&name) {
            return Ok(Some(Look::At(Some(after(now, RETRY)))));
        }
        match handle.local_input_status() {
            runtime::LocalInputStatus::InFlight => {
                return Ok(Some(Look::At(Some(after(now, RETRY)))));
            }
            runtime::LocalInputStatus::Unsettleable => {
                return Ok(Some(Look::At(None)));
            }
            runtime::LocalInputStatus::Clear => {}
        }
        let running = availability == Availability::Running && !handle.is_completed();
        if !running || !retained_reachable(&handle) {
            return Ok(Some(Look::At(None)));
        }
        wait.phase = WaitPhase::Waiting;
        wait.clear_asking();
        if !with_registry(host, |registry| registry.change_limit_wait(wait))? {
            return Ok(Some(Look::At(Some(after(now, RETRY)))));
        }
        courier.plan_changed(lineage_sessions);
        Ok(None)
    }

    /// Whether to see now if `wait` can go on, and then whether to read the
    /// usage of its accounts again for that. Otherwise when to. `lifted` says
    /// that the limit its provider named no longer holds.
    fn due(
        &self,
        host: &SharedHost,
        wait: &LimitWait,
        followed: &Followed,
        original: bool,
        lifted: bool,
        now: u64,
    ) -> Result<Result<bool, u64>, String> {
        if let Some(look) = followed.look.filter(|look| now < *look) {
            // A change of the account list before then is seen in time.
            return Ok(Err(look.min(after(now, RECHECK))));
        }
        if followed.pressed {
            return Ok(Ok(wait.waits_for.is_some()));
        }
        let Some(waits) = &wait.waits_for else {
            return Ok(Ok(false));
        };
        let again = match waits.until_ms {
            Some(until) => after(until, GRACE),
            None => after(waits.seen_ms, REREAD),
        };
        let again = wait
            .automation
            .map_or(again, |automation| automation.due(waits, again));
        if now >= again {
            return Ok(Ok(true));
        }
        // A reading newer than the stop can show room before the reset.
        let here = now >= self.state().not_before(wait.lineage);
        let lifted = lifted
            && wait.waits_for_usage()
            && here
            && waits.until_ms.is_none_or(|until| after(now, GRACE) < until);
        if lifted || sooner_than_known(host, wait, original, here)? {
            return Ok(Ok(false));
        }
        let look = after(now, RECHECK);
        if let Some(followed) = self.state().waits.get_mut(&wait.lineage) {
            followed.look = Some(look);
            // Its window has as long again once usage is back.
            followed.gave_way = None;
        }
        Ok(Err(look.min(again)))
    }

    /// Whether the last attempt at `lineage` was refused, so that it was asked
    /// nothing.
    fn has_failed(&self, lineage: Lineage) -> bool {
        self.state()
            .waits
            .get(&lineage)
            .is_some_and(|followed| followed.failures > 0)
    }

    /// Whether the conversation is still where the limit stopped it, in
    /// `turn` of the process `chat`. `None` until that has read its history.
    fn at_the_stop(
        &self,
        host: &SharedHost,
        wait: &mut LimitWait,
        chat: TerminalId,
        turn: Turn,
        availability: Availability,
        handle: &runtime::Handle,
    ) -> Result<Option<bool>, String> {
        let known = self
            .state()
            .waits
            .get(&wait.lineage)
            .and_then(|followed| followed.turn)
            .filter(|known| known.instance == turn.instance);
        if known == Some(turn) {
            return Ok(Some(true));
        }
        let running = availability == Availability::Running;
        if let Some(known) = known {
            // The provider can have begun this turn by itself, for what its
            // background work came to.
            let stop = Stop::new(known, wait.stopped_ms);
            if self.wrote_since(chat, &stop)
                || self.has_ended(chat, &known)
                || handle
                    .snapshot(None)
                    .and_then(|snapshot| went_on(wait, &wait.session.launch, Some(&snapshot)))
                    != Some(false)
            {
                return Ok(Some(false));
            }
            if running && !handle.takes_courier_for_limit_move() {
                return Ok(None);
            }
            let mut state = self.state();
            state.waits.entry(wait.lineage).or_default().turn = Some(turn);
            return Ok(Some(true));
        }
        let Some(snapshot) = handle
            .snapshot(None)
            .filter(|snapshot| !snapshot.history_loading && (snapshot.ready || !running))
        else {
            return Ok(None);
        };
        let session = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            match state.chats.get(&chat) {
                Some(record) => record.current_session(),
                None => return Ok(None),
            }
        };
        match went_on(wait, &session.launch, Some(&snapshot)) {
            Some(true) => return Ok(Some(false)),
            Some(false) => {}
            // Its owner waits for it, and learns from its answer.
            None if wait.run.is_some() => {}
            // An attempt that failed before it asked anything opened it again,
            // and nobody has begun a turn there since.
            None if turn.number == 0
                && (wait.unsaid.is_some() || self.has_failed(wait.lineage)) => {}
            // The person said to go on, and no attempt has opened it since.
            None if self.pressed(wait.lineage) && !self.has_failed(wait.lineage) => {}
            None if wait.phase == WaitPhase::Waiting => {
                wait.phase = WaitPhase::Asking;
                wait.clear_asking();
            }
            None => {}
        }
        if wait.phase == WaitPhase::Asking
            && handle.surviving_once_actor() != wait.current_asking_actor()
        {
            wait.clear_asking();
        }
        wait.on = account_in(wait, &session);
        wait.session = session;
        with_registry(host, |registry| registry.change_limit_wait(wait))?;
        let mut state = self.state();
        let followed = state.waits.entry(wait.lineage).or_default();
        followed.turn = Some(turn);
        followed.original = false;
        Ok(Some(true))
    }

    /// The conversation waits no more.
    pub(super) fn over(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        lineage: Lineage,
        stopped: Option<(TerminalId, Turn)>,
    ) -> Result<(), String> {
        let forgotten = with_registry(host, |registry| {
            let Some(wait) = registry.limit_wait(lineage)? else {
                return Ok(None);
            };
            Ok(self.forget(registry, host, &wait, stopped)?.then_some(wait))
        })?;
        forgotten.map_or(Ok(()), |wait| self.forgot(courier, host, &wait, stopped))
    }

    /// As [`Self::over`], going by `wait` as it was read. False where someone
    /// changed it since, such as the person who has it start after all.
    pub(super) fn over_as_judged(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        wait: &LimitWait,
        stopped: Option<(TerminalId, Turn)>,
    ) -> Result<bool, String> {
        let forgotten = with_registry(host, |registry| self.forget(registry, host, wait, stopped))?;
        if forgotten {
            self.forgot(courier, host, wait, stopped)?;
        }
        Ok(forgotten)
    }

    /// Forgets `wait` and what is known of it, unless it changed since it was
    /// read. The registry is held for both, so nobody can save another in
    /// between, which would lose what is known of that one.
    fn forget(
        &self,
        registry: &mut Registry,
        host: &SharedHost,
        wait: &LimitWait,
        stopped: Option<(TerminalId, Turn)>,
    ) -> Result<bool, String> {
        if !registry.forget_limit_wait(wait)? {
            return Ok(false);
        }
        self.state().waits.remove(&wait.lineage);
        if let Some((chat, turn)) = stopped {
            self.leave(host, chat, turn);
        }
        Ok(true)
    }

    /// Has those `wait` concerned know that it was forgotten.
    fn forgot(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        wait: &LimitWait,
        stopped: Option<(TerminalId, Turn)>,
    ) -> Result<(), String> {
        if let Some(run) = wait.run {
            let ended = stopped.map(|(chat, turn)| Ended::of(host, chat, turn).into_ended_turn());
            give_up(host, run, None, ended);
        }
        courier.plan_changed(sessions(host, wait)?);
        Ok(())
    }

    /// Settles what the attempt that `begin` was for left of its wait.
    pub(super) fn conclude(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        begin: &Begin,
        chat: TerminalId,
        outcome: &Outcome,
    ) {
        let now = now();
        let begun = &begin.wait;
        let lineage = begun.lineage;
        let turn = begin.live.as_ref().map(|(_, turn, _)| *turn);
        let (after_, stopped, trouble) = {
            let mut state = self.state();
            let followed = state.waits.entry(lineage).or_default();
            // What the person asked for outlasts what came in between, and so
            // does what they asked for while this looked, which it didn't know.
            let unheard = followed.pressed && !begin.pressed;
            let after_ = match outcome.after {
                After::WentOn if unheard => After::Look,
                after_ => after_,
            };
            followed.pressed &= matches!(after_, After::Look | After::Refused)
                || unheard
                    && matches!(
                        after_,
                        After::Waits | After::Holds | After::Closed | After::Slot
                    );
            followed.overdue = false;
            followed.failures = match after_ {
                // The person's word is worth as many attempts as at first.
                After::Refused if unheard => 0,
                After::Refused => followed.failures.saturating_add(1),
                // That was no failure to try again, and the accounts that are
                // left get their own attempts. One is on record all the same,
                // since the conversation has been asked nothing.
                After::Look if outcome.closed_to.is_some() => 1,
                After::Look | After::Closed => followed.failures,
                _ => 0,
            };
            match after_ {
                After::Look | After::Closed | After::Refused if outcome.why.is_none() => {}
                _ => followed.trouble.clone_from(&outcome.why),
            }
            let look = match after_ {
                After::Waits if followed.pressed => None,
                After::Waits => Some(RECHECK),
                After::Look => Some(SETTLING),
                After::Closed => Some(REOPEN),
                After::Refused => Some(pause(followed.failures)),
                After::Slot => Some(RETRY),
                _ => None,
            };
            followed.look = look.map(|look| after(now, look));
            match after_ {
                // None of the others had room, and what failed can have passed
                // by the time one does.
                After::Waits => followed.failed.clear(),
                _ => followed.failed.extend(outcome.failed.clone()),
            }
            if !unheard {
                followed.closed_to.extend(outcome.closed_to.clone());
            }
            followed.closed = match after_ {
                After::Closed => followed.closed + 1,
                After::Look => followed.closed,
                _ => 0,
            };
            let attempts = attempts(begun.run);
            let given_up = followed.failures >= attempts || followed.closed >= MOST_REOPENS;
            followed.pressed &= !given_up;
            // The person was told when it continues, which still holds.
            let promised = begun
                .until_ms()
                .filter(|until| followed.failures >= attempts && now < *until);
            if let Some(until) = promised {
                followed.look = Some(after(until, GRACE));
                // It gets more attempts then. One is still on record, since
                // the conversation has been asked nothing.
                followed.failures = 1;
                followed.failed.clear();
                followed.gave_way = None;
            }
            if outcome.successor.is_some() {
                followed.original = false;
                if after_ != After::Holds {
                    // The next look finds where it is.
                    followed.turn = None;
                }
            }
            if after_ == After::Waits {
                // The window waits for usage as well.
                followed.gave_way = None;
            }
            let trouble = followed
                .trouble
                .clone()
                .filter(|_| promised.is_none() && (given_up || after_ == After::Stays));
            if matches!(after_, After::Asked | After::Unsure) {
                state.next_start = after(now, SPACING);
            }
            (
                if promised.is_some() {
                    After::Waits
                } else if given_up {
                    After::Stays
                } else {
                    after_
                },
                turn.map(|turn| (chat, turn)),
                trouble,
            )
        };
        if let Some(run) = begun.run
            && let Some(why) = &trouble
        {
            let ended = stopped.map(|(chat, turn)| Ended::of(host, chat, turn).into_ended_turn());
            give_up(host, run, Some(why), ended);
        }
        let settled = match after_ {
            After::Asked => self.over(courier, host, lineage, None),
            After::Over | After::WentOn => {
                self.ended_or_over(courier, host, lineage, stopped, outcome.successor.as_ref())
            }
            After::Stays => {
                with_registry(host, |registry| registry.limit_wait(lineage)).and_then(|wait| {
                    match wait {
                        Some(wait)
                            if wait.run.is_none()
                                && (wait.waits_for.is_some() || wait.phase == WaitPhase::Ended) =>
                        {
                            let arrived = arrived_in(&wait, outcome.successor.as_ref());
                            self.change(courier, host, lineage, |wait| {
                                wait.phase = WaitPhase::Ended;
                                wait.clear_asking();
                                if let Some((session, on)) = arrived {
                                    wait.session = session;
                                    wait.on = on;
                                }
                            })
                            .map(drop)
                        }
                        // Nobody was told that it goes on.
                        _ => self.over(courier, host, lineage, stopped),
                    }
                })
            }
            After::Unsure => self
                .change(courier, host, lineage, |wait| {
                    if wait.phase != WaitPhase::Asking {
                        wait.clear_asking();
                    }
                    wait.phase = WaitPhase::Asking;
                })
                .map(drop),
            After::Waits | After::Holds => self.change(courier, host, lineage, |_| {}).map(drop),
            After::Look | After::Closed | After::Refused | After::Slot => Ok(()),
        };
        if let Err(error) = settled {
            tracing::warn!(%chat, %error, "cannot save how a limited conversation goes on");
        }
    }

    /// The person came first. One they stopped stays saved as stopped, so that
    /// no later daemon takes it for one that is to go on.
    fn ended_or_over(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        lineage: Lineage,
        stopped: Option<(TerminalId, Turn)>,
        successor: Option<&Session>,
    ) -> Result<(), String> {
        let wait = with_registry(host, |registry| registry.limit_wait(lineage))?;
        let Some(wait) = wait.filter(|wait| wait.phase == WaitPhase::Ended && wait.run.is_none())
        else {
            return self.over(courier, host, lineage, stopped);
        };
        let arrived = arrived_in(&wait, successor);
        self.change(courier, host, lineage, |wait| {
            if let Some((session, on)) = arrived {
                wait.session = session;
                wait.on = on;
            }
        })
        .map(drop)
    }

    /// When a conversation whose directory is missing is given up, counted
    /// from when that was first seen. None while it is there.
    fn missing(&self, wait: &LimitWait, now: u64) -> Option<u64> {
        let there = wait.session.launch.recipe.working_directory.is_dir();
        let mut state = self.state();
        let missing = &mut state.waits.entry(wait.lineage).or_default().missing;
        if there {
            *missing = None;
            return None;
        }
        Some(after(*missing.get_or_insert(now), MOUNTED))
    }

    /// Changes the row of `lineage`, if it still has one, and has the windows
    /// that show the conversation ask what it does next. False where it has
    /// none.
    fn change(
        &self,
        courier: &mailbox::Handle,
        host: &SharedHost,
        lineage: Lineage,
        change: impl FnOnce(&mut LimitWait),
    ) -> Result<bool, String> {
        let changed = with_registry(host, |registry| {
            let Some(mut wait) = registry.limit_wait(lineage)? else {
                return Ok(None);
            };
            change(&mut wait);
            registry.change_limit_wait(&mut wait)?;
            Ok(Some(wait))
        })?;
        let Some(wait) = changed else {
            return Ok(false);
        };
        if wait.phase != WaitPhase::Waiting {
            self.stops_giving_way(lineage);
        }
        courier.plan_changed(sessions(host, &wait)?);
        Ok(true)
    }
}

/// When to look again whether `chat` can be asked to go on, which waits since
/// `since` for what the person lined up for it. `None` where they lined up
/// nothing, or it has waited long enough.
fn person_first(host: &SharedHost, chat: TerminalId, since: u64, now: u64) -> Option<u64> {
    let until = after(since, FOLLOW_UP_FIRST);
    let at = match host.held_followups().lined_up(chat) {
        LinedUp::No => return None,
        LinedUp::Held | LinedUp::Away => until,
        LinedUp::Coming(left) => after(now, left).min(until),
    };
    (now < until).then_some(at)
}

impl Continuations {
    /// When to look again whether the conversation of `lineage`, in `chat` and
    /// otherwise able to go on, can be asked to. `None` where it can be now:
    /// the person lined up nothing for it, asked for it to go on now, or their
    /// window has had [`FOLLOW_UP_FIRST`] to send what it holds.
    pub(super) fn gives_way(
        &self,
        host: &SharedHost,
        lineage: Lineage,
        chat: TerminalId,
        now: u64,
    ) -> Option<u64> {
        let (pressed, gave_way) = self
            .state()
            .waits
            .get(&lineage)
            .map_or((false, None), |followed| {
                (followed.pressed, followed.gave_way)
            });
        if pressed {
            return None;
        }
        let at = person_first(host, chat, gave_way.unwrap_or(now), now)?;
        self.state()
            .waits
            .entry(lineage)
            .or_default()
            .gave_way
            .get_or_insert(now);
        Some(at)
    }

    /// Until when the conversation of `lineage` may give way to what the person
    /// lined up, where it does. It is asked to go on just before that, unless
    /// they came first.
    pub(in crate::host::agent_execution) fn giving_way(
        &self,
        lineage: Lineage,
        now: u64,
    ) -> Option<u64> {
        let since = self.state().waits.get(&lineage)?.gave_way?;
        Some(after(since, FOLLOW_UP_FIRST + SETTLING)).filter(|until| now < *until)
    }

    /// The conversation of `lineage` no longer goes on by itself, or can't yet,
    /// so nothing waits for what the person lined up.
    fn stops_giving_way(&self, lineage: Lineage) {
        if let Some(followed) = self.state().waits.get_mut(&lineage) {
            followed.gave_way = None;
        }
    }

    /// As [`Self::gives_way`] for a run held in `chat` since `stopped_ms` that no wait is
    /// saved for. What the person wrote since then goes first however long
    /// their window keeps it, until the run is given up.
    pub(super) fn run_gives_way(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        stopped_ms: u64,
        now: u64,
    ) -> Option<u64> {
        if self.wrote_to(&[chat], stopped_ms)
            && host.held_followups().lined_up(chat) == LinedUp::Held
        {
            return Some(u64::MAX);
        }
        person_first(host, chat, stopped_ms, now)
    }
}

impl Attempt<'_> {
    /// Leaves the request to go on for after what the person lined up, in the
    /// process the conversation has now, `started`, which is after `turn`. It
    /// is `here` as for [`Self::ask`].
    pub(super) fn give_way(
        &mut self,
        started: &Session,
        turn: u64,
        here: bool,
    ) -> Result<After, String> {
        let Some(turn) = Turn::of(self.host, started.id).filter(|now| now.number == turn) else {
            return Ok(After::Over);
        };
        if !here {
            // Nothing stops it under the account it moved to, whatever stopped
            // it under the last one, so it isn't given the time one just back
            // may take.
            let back = now().saturating_sub(GRACE.as_millis() as u64);
            self.wait.waits_for = Some(WaitsFor {
                own: true,
                account: self.wait.on.clone(),
                until_ms: Some(back),
                seen_ms: back,
                closed: Vec::new(),
            });
            if let Some(automation) = &mut self.wait.automation {
                *automation = AutomationWait {
                    cause: Cause::Usage,
                    again_ms: None,
                    // Work moves only to a plan by itself.
                    billed: Some(false),
                };
            }
        }
        if !self.save()? {
            return Ok(After::Look);
        }
        let mut state = self.continuations.state();
        state.waits.entry(self.wait.lineage).or_default().turn = Some(turn);
        Ok(After::Holds)
    }

    /// The conversation's process with the settings it had, and those: the one
    /// it has, or one opened for it. `kept` is what is saved of them.
    pub(super) fn open_as_it_was(
        &mut self,
        open: Option<(Session, runtime::Handle)>,
        kept: &Kept,
    ) -> Result<(Session, runtime::Handle, Kept), Box<Outcome>> {
        let from = self.chat;
        let source = open
            .as_ref()
            .map_or_else(|| self.wait.session.clone(), |(session, _)| session.clone());
        let runs = open.is_some()
            && self
                .host
                .chat_presentation()
                .availability_and_handle(from)
                .is_some_and(|(availability, _)| availability == Availability::Running);
        // One that runs goes on as it is, unless an attempt that asked it
        // nothing opened it. One that lacks the mode the conversation had can
        // be from such an attempt too, before a wait or a restart of the
        // daemon that forgot it. Neither gets more back than a new one would.
        let opened = self.wait.unsaid_on(self.wait.on.as_ref()).is_some()
            || self.continuations.has_failed(self.wait.lineage);
        let has_mode = || {
            let handle = open.as_ref().map(|(_, handle)| handle);
            handle.and_then(runtime::Handle::permission_mode) == kept.permission_mode
        };
        let given = (!runs || opened || !has_mode()).then(|| self.given_back(kept, &source));
        let kept = given.as_ref().unwrap_or(kept);
        if !runs {
            self.still_stopped(&source.launch)?;
        }
        // Someone can have chosen less for it outside cagents while it waited,
        // which holds from the next look on.
        if !runs && narrowed_meanwhile(self.host, &source, kept) {
            return Err(Outcome::after(After::Look).into());
        }
        // Neither the person nor mail begins a turn in the mode it was launched
        // with, from before it can be reached, and what the person chose since
        // the wait was read is not undone.
        let conversation = conversation_of(&source);
        self.hold_mode(&conversation)?;
        if runs {
            if let Some(moving) = &mut self.continuations.state().moving {
                moving.successor = Some(from);
            }
            self.hold_mail(from);
        }
        // A message that no longer waits for it was noted before.
        if self.ended() || self.wrote() {
            return Err(Outcome::after(After::Over).into());
        }
        let next = (!runs).then_some(&source);
        let owing = match self.owe(&conversation, kept, next) {
            Ok(owing) => owing,
            Err(error) => {
                tracing::warn!(chat = %from, %error, "a limited conversation stays stopped: its permission mode could not be saved");
                return Err(Outcome::refused().into());
            }
        };
        let (session, handle) = match open {
            Some(open) if runs => open,
            parked => {
                let parked = parked.map(|(_, handle)| handle);
                match mailbox::with_control(self.host, || self.reopen(parked)) {
                    Some(Ok(Some(opened))) => opened,
                    None | Some(Ok(None)) => {
                        self.owe_as_before(&conversation, owing);
                        return Err(Outcome::after(After::Look).into());
                    }
                    Some(Err(error)) => {
                        tracing::info!(chat = %from, %error, "a limited conversation could not be opened again yet");
                        self.owe_as_before(&conversation, owing);
                        // One that just moved here is worth a few more tries,
                        // not the day that usage is waited for.
                        let moved = self.wait.unsaid_on(self.wait.on.as_ref()).is_some();
                        let after = if moved { After::Refused } else { After::Closed };
                        return Err(Outcome::told(after, error).into());
                    }
                }
            }
        };
        if !runs {
            self.reopened = Some(session.clone());
            if let Some(moving) = &mut self.continuations.state().moving {
                moving.successor = Some(session.id);
            }
            self.host.held_followups().carry_over(from, session.id);
        }
        self.hold_mail(session.id);
        self.chat = session.id;
        let restored = self.restore(session.id, &handle, kept).and_then(|given| {
            let shown = handle.snapshot(None).ok_or("its provider ended")?;
            Ok(given.then_some(shown))
        });
        let shown = match restored {
            Ok(Some(shown)) => shown,
            Ok(None) => return Err(Outcome::after(After::Look).into()),
            Err(error) => {
                tracing::warn!(chat = %session.id, %error, "a limited conversation doesn't have the settings it had yet");
                let ended = handle.is_completed()
                    || handle.snapshot(None).is_none_or(|snapshot| snapshot.exited);
                if !runs && ended {
                    self.owe_as_before(&conversation, owing);
                }
                return Err(Outcome::told(After::Refused, error).into());
            }
        };
        let turn = Turn::of(self.host, session.id);
        self.turn = turn;
        if let Some(moving) = &mut self.continuations.state().moving {
            moving.turn = turn;
        }
        if went_on(&self.wait, &session.launch, Some(&shown)) == Some(true) {
            return Err(Outcome::after(After::Over).into());
        }
        self.wait.on = account_in(&self.wait, &session);
        self.wait.session = session.clone();
        match self.save() {
            Ok(true) => {
                let kept = Kept::carried(self.host, &session, &shown);
                Ok((session, handle, kept))
            }
            Ok(false) => Err(Outcome::after(After::Look).into()),
            Err(error) => {
                tracing::warn!(chat = %session.id, %error, "cannot save where a limited conversation was opened again");
                Err(Outcome::refused().into())
            }
        }
    }

    /// Whether the conversation, which has no process, is where the limit
    /// stopped it, so far as its history in `launch` tells. What comes of the
    /// attempt where it isn't.
    pub(super) fn still_stopped(&self, launch: &Launch) -> Result<(), Box<Outcome>> {
        if self.begin.pressed {
            return Ok(());
        }
        match went_on(&self.wait, launch, None) {
            Some(true) => Err(Outcome::after(After::WentOn).into()),
            None if self.wait.unsaid.is_some()
                || self.continuations.has_failed(self.wait.lineage) =>
            {
                Ok(())
            }
            None if self.wait.run.is_none() => Err(Outcome::after(After::Unsure).into()),
            _ => Ok(()),
        }
    }

    /// Whether nobody went on with the conversation, whose account was removed,
    /// under the account of `replacement`. That can have a copy from before,
    /// which opens as a conversation of its own, so this wait doesn't hear of
    /// it. What comes of the attempt where someone did: only the person sends
    /// more there.
    pub(super) fn still_stopped_elsewhere(
        &self,
        source: &Session,
        replacement: &Session,
    ) -> Result<(), Box<Outcome>> {
        if self.begin.pressed {
            return Ok(());
        }
        if went_on(&self.wait, &replacement.launch, None) == Some(true) {
            return Err(Outcome::after(After::WentOn).into());
        }
        // There is more, but not plainly a message after the limit.
        if handoff::went_on_elsewhere(source, replacement) {
            return Err(Outcome::refused().into());
        }
        Ok(())
    }

    /// Opens the conversation, last in `source`, as `replacement` under another
    /// account. Its own was removed, and nothing opens it there any more.
    /// `None` where something else is opening it.
    pub(super) fn open_elsewhere(
        &self,
        source: &Session,
        replacement: Session,
    ) -> Result<Option<Session>, String> {
        let host = self.host;
        let registry = super::registry(host)?;
        let agent = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .lineage_agent(self.wait.lineage)?
            .filter(|agent| !agent.closed)
            .map(|agent| agent.id);
        let gate = agent.map(|agent| super::super::start_gate(host, agent));
        let _start = match gate.as_deref().map(super::super::begin_start) {
            Some(None) => return Ok(None),
            start => start.flatten(),
        };
        // One that was paused leaves its helper until it opens again.
        crate::host::chat::retained_actor::finish_exited_attachment_for_start(host, source)
            .map_err(|failure| failure.to_string())?;
        // An account isn't removed while a process has it, so one still here
        // is one nobody can account for.
        if crate::host::chat::has_native_owner(source).map_err(|error| error.message)? {
            return Err("its last provider may still run".into());
        }
        let alone = consoles::drop_ended(host, &registry, source)?;
        let source = alone.unwrap_or_else(|| source.clone());
        let response = crate::host::chat::recover_account(
            host,
            EXECUTION_CLIENT,
            source,
            replacement,
            None,
            Default::default(),
        )
        .map_err(|error| error.message)?;
        let ServerResponse::ChatAttached { session, .. } = response else {
            return Err("the daemon did not attach the moved conversation".into());
        };
        let follows = match agent {
            Some(agent) => with_registry(host, |registry| registry.agent(agent))?
                .session
                .is_some_and(|bound| bound.id() == session.id),
            None => true,
        };
        if !follows {
            // Nothing else asked for this process; leave nothing running.
            let _ = crate::host::chat::process(
                host,
                EXECUTION_CLIENT,
                ClientRequest::ChatClose {
                    chat_id: session.id,
                },
            );
            return Err("the moved conversation did not take over its agent".into());
        }
        Ok(Some(session))
    }

    /// Opens the conversation again, as its next message would. `None` where
    /// something else is doing so.
    fn reopen(
        &self,
        parked: Option<runtime::Handle>,
    ) -> Result<Option<(Session, runtime::Handle)>, String> {
        let host = self.host;
        let opened = if let Some(handle) = parked {
            super::super::reopen_parked(host, self.chat, &handle)?.map(|(chat, _)| chat)
        } else {
            let registry = super::registry(host)?;
            let agent = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .lineage_agent(self.wait.lineage)?
                .filter(|agent| !agent.closed);
            if let Some(agent) = agent {
                let gate = super::super::start_gate(host, agent.id);
                let Some(_start) = super::super::begin_start(&gate) else {
                    return Ok(None);
                };
                let Some(HostedSession::Chat(source)) = &agent.session else {
                    return Err("its agent has no conversation".into());
                };
                // The agent's record can lack the ID its provider confirmed,
                // as a Claude agent's does, and no pane may show it.
                let source = if source.launch.session_id.is_none()
                    && same_chat_process(source, &self.wait.session)
                {
                    &self.wait.session
                } else {
                    source
                };
                Some(resume(host, &registry, &agent, source)?.id)
            } else {
                Some(
                    resume::reopen(host, &self.wait.session, resume::Basis::Prompt)?
                        .session
                        .id,
                )
            }
        };
        let Some(chat) = opened else {
            return Ok(None);
        };
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let record = state
            .chats
            .get(&chat)
            .ok_or("its provider ended as it was opened")?;
        Ok(Some((record.current_session(), record.handle())))
    }
}

/// Whether a surviving retained helper can still answer `taken_and_pending`
/// authoritatively. Separated from `is_completed()` so a reachable helper whose
/// provider exited can still settle `taken`, while never resetting
/// `Asking -> Waiting` to re-ask a completed helper.
fn retained_reachable(handle: &runtime::Handle) -> bool {
    !handle.is_close_only()
        && !handle.is_read_only_history()
        && !handle.lost_helper()
        && !handle.is_out_of_reach()
        && handle.continuity_loss().is_none()
}

/// Whether startup adoption or an in-flight chat transition may still bring a
/// surviving retained helper for one of `sessions` into `host.chats`.
fn asking_actor_may_still_arrive(host: &SharedHost, sessions: &[TerminalId]) -> bool {
    // Sample `taking_up` before locking `host`: if `taking_up::again` finishes
    // adopting a helper in between, we safely defer rather than treating it as
    // absent.
    let taking_up = host.lifecycle().taking_up();
    if !taking_up.is_open()
        || (!taking_up.has_everything()
            && taking_up.still_returning(host).iter().any(|(kind, id)| {
                *kind == crate::daemon::holder_registry::Kind::Native && sessions.contains(id)
            }))
    {
        return true;
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    #[cfg(target_os = "linux")]
    let linux_starting = state.workspace_reopening
        || sessions
            .iter()
            .any(|chat| state.workspace_deferred_native.contains_key(chat));
    #[cfg(not(target_os = "linux"))]
    let linux_starting = false;
    linux_starting
        || state.startup_recovery().is_some()
        || sessions.iter().any(|chat| {
            state.held_agent(*chat).is_some()
                || state.chat_spawning.contains_key(chat)
                || state.native_actor_startups.contains_key(chat)
                || state.chat_handoffs.contains_key(chat)
        })
}

/// The latest process that has the conversation.
fn hosted(
    host: &SharedHost,
    wait: &LimitWait,
) -> Result<Option<(TerminalId, Availability, runtime::Handle)>, String> {
    let presentation = host.chat_presentation();
    let mut candidates: Vec<(usize, TerminalId, Availability, runtime::Handle)> =
        sessions(host, wait)?
            .into_iter()
            .enumerate()
            .filter_map(|(rank, chat)| {
                let (availability, handle) = presentation.availability_and_handle(chat)?;
                (availability != Availability::Exited && !handle.is_read_only_history())
                    .then_some((rank, chat, availability, handle))
            })
            .collect();
    if candidates.len() <= 1 {
        return Ok(candidates
            .pop()
            .map(|(_, chat, availability, handle)| (chat, availability, handle)));
    }
    let has_pane: std::collections::HashSet<TerminalId> = with_registry(host, |registry| {
        let mut paned = std::collections::HashSet::new();
        for &(_, chat, _, _) in &candidates {
            if registry.chat_pane_descriptor(chat)?.is_some() {
                paned.insert(chat);
            }
        }
        Ok(paned)
    })?;
    let availability_rank = |availability| match availability {
        Availability::Running => 0u8,
        Availability::Retiring => 1,
        Availability::Parked => 2,
        Availability::Exited => 3,
    };
    candidates.sort_by_key(|(rank, chat, availability, handle)| {
        let needs_pane = *availability != Availability::Running && !has_pane.contains(chat);
        (
            availability_rank(*availability),
            needs_pane,
            *rank,
            std::cmp::Reverse(super::super::chat_activity_at(handle)),
            *chat,
        )
    });
    Ok(candidates
        .into_iter()
        .next()
        .map(|(_, chat, availability, handle)| (chat, availability, handle)))
}

/// Every process the conversation has had, the latest first.
fn sessions(host: &SharedHost, wait: &LimitWait) -> Result<Vec<TerminalId>, String> {
    with_registry(host, |registry| sessions_in(registry, wait))
}

fn sessions_in(registry: &Registry, wait: &LimitWait) -> Result<Vec<TerminalId>, String> {
    let mut sessions = registry.lineage_succession(wait.lineage)?;
    for id in [wait.session.id, wait.lineage.0] {
        if !sessions.contains(&id) {
            sessions.push(id);
        }
    }
    Ok(sessions)
}

/// Whether the conversation was put away, or nothing shows one that is no
/// agent's, so that it is not to start again.
fn gone(host: &SharedHost, wait: &LimitWait) -> Result<bool, String> {
    let sessions = sessions(host, wait)?;
    with_registry(host, |registry| {
        if let Some(agent) = registry.lineage_agent(wait.lineage)? {
            return registry.was_put_away(&agent);
        }
        for session in sessions {
            if !registry.chat_placement(session)?.panes.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// Goes by the process the conversation's pane or agent names, once none runs:
/// a daemon can end after it moved the conversation there and before it saved
/// that here.
fn adopt_shown(host: &SharedHost, wait: &mut LimitWait) -> Result<(), String> {
    let sessions = sessions(host, wait)?;
    let shown = with_registry(host, |registry| {
        if let Some(agent) = registry.lineage_agent(wait.lineage)? {
            return Ok(match agent.session {
                Some(HostedSession::Chat(session)) => Some(session),
                _ => None,
            });
        }
        for session in sessions {
            if let Some(shown) = registry.chat_pane_descriptor(session)? {
                return Ok(Some(shown));
            }
        }
        Ok(None)
    })?;
    let Some(shown) = shown.filter(|shown| shown.id != wait.session.id) else {
        return Ok(());
    };
    wait.on = account_in(wait, &shown);
    wait.session = shown;
    with_registry(host, |registry| registry.change_limit_wait(wait)).map(drop)
}

/// The account the conversation of `wait` has in `session`, a process of it.
/// `None` where cagents can't tell, and then only what it waits for says when
/// it goes on.
pub(super) fn account_in(wait: &LimitWait, session: &Session) -> Option<AccountId> {
    let accounts = match AccountSelection::installation() {
        Ok(accounts) => accounts,
        Err(error) => {
            tracing::warn!(chat = %session.id, %error, "cannot read which account a limited conversation has");
            return None;
        }
    };
    let on = |session: &Session| accounts.bound(&session.launch).map(|account| account.id());
    let here = on(session);
    if here.is_none() && on(&wait.session).is_none() {
        // Neither launch names one, so it has the account it had.
        return wait.on.clone();
    }
    here
}

/// Where a move took the conversation of `wait`, and the account it has there.
fn arrived_in(
    wait: &LimitWait,
    successor: Option<&Session>,
) -> Option<(Session, Option<AccountId>)> {
    successor.map(|session| (session.clone(), account_in(wait, session)))
}

/// Whether someone went on with the conversation since the limit stopped it.
/// `None` where its history doesn't tell.
fn went_on(wait: &LimitWait, launch: &Launch, snapshot: Option<&Snapshot>) -> Option<bool> {
    let point = wait.point.as_ref()?;
    let live = snapshot.and_then(|snapshot| point.followed_in(launch.provider, snapshot));
    if live == Some(true)
        && snapshot.is_some_and(|snapshot| point.advanced_in(launch.provider, snapshot))
        || point.advanced_on_disk(launch)
    {
        return Some(true);
    }
    let from_disk = live.is_none();
    if !live.or_else(|| ResumePoint::saved(launch).map(|last| last != *point))? {
        return Some(false);
    }
    // Another turn is the last. That is a later one, unless the history lacks
    // the turn the limit stopped: the provider may have refused its message
    // before saving it, and then the last turn is an older one.
    match point.is_saved(launch) {
        Some(false) => None,
        // It began no turn of its own, or it was found above: it was taken
        // into one under way, and nothing tells whether that is the last.
        Some(true) if from_disk => None,
        _ => Some(true),
    }
}

impl LimitWait {
    /// The accounts the conversation left that can't take it back yet. One
    /// that shows room since this stop can, before the reset it gave, where
    /// one that refused the conversation may be asked `again`.
    pub(super) fn still_out(
        &self,
        host: &SharedHost,
        accounts: &AccountSelection,
        again: bool,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<BTreeSet<AccountId>, String> {
        let mut left = with_registry(host, |registry| {
            registry.accounts_left(self.lineage, accounts.now())
        })?;
        // Its usage doesn't tell whether another cause has passed.
        if again && self.waits_for_usage() {
            let provider = self.session.launch.provider;
            left.retain(|id| {
                !accounts.account(provider, id).is_some_and(|account| {
                    accounts.has_room(&account, self.stopped_ms, model, effort)
                })
            });
        }
        Ok(left)
    }
}

/// Whether what is known of the accounts now lets `wait` go on before what it
/// waits for, on its own one and on those it left only where one that refused
/// it is `here` to be asked, or says when its own is back where that wasn't
/// known. `original` is whether the process that was stopped still runs.
fn sooner_than_known(
    host: &SharedHost,
    wait: &LimitWait,
    original: bool,
    here: bool,
) -> Result<bool, String> {
    let Some(waits) = &wait.waits_for else {
        return Ok(true);
    };
    let provider = wait.session.launch.provider;
    let accounts = AccountSelection::current(host)?.unattended(wait.run.is_some());
    let model = super::super::settings::normalize_recorded_model(provider, wait.kept.model.clone());
    let (model, effort) = (model.as_deref(), wait.kept.reasoning.as_deref());
    if !original
        && let Some(on) = &wait.on
        && accounts.is_gone(provider, on)
    {
        // Nothing is left of it to wait for.
        return Ok(true);
    }
    if let Some(chosen) = wait.chosen_by_project(host, &accounts)?
        && chosen != wait.project_chose
    {
        // Saved with what it waits for.
        return Ok(true);
    }
    let own = wait.own(&accounts);
    let closed_off = own.as_ref().is_some_and(|own| {
        accounts.is_removed(own) || !original && wait.is_stranded(&accounts, own, model, effort)
    });
    // Its connection comes back whatever account it is on.
    if wait.stays_on_account() && (own.is_none() || closed_off) {
        return Ok(wait.is_connected(&accounts));
    }
    let kept = own
        .as_ref()
        .filter(|_| !original)
        .and_then(|own| accounts.kept_for(own));
    let own = kept.or(own);
    if closed_off && (waits.own || waits.account == wait.on) {
        // It was to go on there, and now goes elsewhere or ends.
        return Ok(true);
    }
    if let Some(own) = own.as_ref().filter(|_| !closed_off)
        && (wait.unsaid_on(Some(&own.id())).is_some() && accounts.may_take(own, model, effort)
            || wait
                .passed(&accounts, Some(own), model, effort)
                .unwrap_or_else(|| here && accounts.has_room(own, wait.stopped_ms, model, effort))
            || waits.until_ms.is_none()
                && accounts
                    .back(own, model, effort)
                    .is_some_and(|back| back > accounts.now()))
    {
        return Ok(true);
    }
    if wait.stays_on_account() {
        return Ok(false);
    }
    let Some(on) = own.map(|own| own.id()).or_else(|| wait.on.clone()) else {
        return Ok(false);
    };
    // Close to the reset, an agent isn't moved by an old reading alone.
    let near = waits
        .until_ms
        .is_some_and(|until| until <= after(accounts.now(), NEAR_RESET));
    let accounts = accounts.unattended(wait.run.is_some() && !near);
    // Asked again also where it waited for its own alone: the person may
    // have chosen another account for its project since.
    super::others_have_room(
        host,
        &accounts,
        wait.still_out(host, &accounts, here, model, effort)?,
        &wait.session,
        &on,
        (model, effort),
        |other| waits.closed.contains(&other.id()),
    )
}

/// After when the usage `wait` is for has been back so long that starting the
/// old work again would surprise the person. An automation starts work by
/// itself as it is.
fn overdue_after(wait: &LimitWait) -> Option<u64> {
    if wait.automation.is_some() {
        return None;
    }
    let back = wait.waits_for.as_ref().map_or(wait.stopped_ms, |waits| {
        waits.until_ms.unwrap_or(waits.seen_ms)
    });
    Some(after(back, OVERDUE))
}

pub(super) fn overdue(wait: &LimitWait, now: u64) -> bool {
    overdue_after(wait).is_some_and(|at| now > at)
}

/// Whether a conversation goes on by itself once it has usage.
fn goes_on_with_usage(wait: &LimitWait, now: u64) -> bool {
    wait.phase == WaitPhase::Waiting && wait.waits_for_usage() && !overdue(wait, now)
}

/// Until when messages wait at most for the conversation of `lineage`, where it
/// goes on by itself once it has usage. A process opened for it since the limit
/// reports none. Where nobody knows when usage is back, the conversation is
/// looked at for as long as that takes, but messages wait no longer than a day
/// from the stop.
pub(in crate::host) fn waits_for_usage_until(
    registry: &Registry,
    lineage: Lineage,
    now: u64,
) -> Option<u64> {
    let wait = registry.limit_wait(lineage).unwrap_or_else(|error| {
        tracing::warn!(%lineage, %error, "cannot read whether a conversation waits for usage");
        None
    })?;
    holds_messages_until(&wait, now)
}

fn holds_messages_until(wait: &LimitWait, now: u64) -> Option<u64> {
    let at_most = held_for_until(wait);
    (goes_on_with_usage(wait, now) && now <= at_most).then_some(at_most)
}

/// What a listing says of a conversation that is out of usage until it goes on
/// by itself. Its process may be one opened since, which reports no limit.
#[derive(Clone, Copy)]
pub(in crate::host::agent_execution) struct OutOfUsage {
    /// When the limit stopped it.
    pub(in crate::host::agent_execution) stopped_ms: u64,
    /// When it can go on, where that is known.
    pub(in crate::host::agent_execution) until_ms: Option<u64>,
}

impl OutOfUsage {
    /// None for one whose usage is due back, or that only waits for its turn
    /// under an account it moved to, which has usage.
    fn of(wait: &LimitWait, now: u64) -> Option<Self> {
        let waits_for = wait.waits_for.as_ref()?;
        let has_usage = waits_for.until_ms.is_some_and(|until| until <= now);
        (goes_on_with_usage(wait, now) && !has_usage).then_some(Self {
            stopped_ms: wait.stopped_ms,
            until_ms: waits_for.until_ms,
        })
    }

    /// Whether that still stops the conversation in the process `handle` runs.
    /// Once it took another turn it went on, which the courier has yet to see.
    pub(in crate::host::agent_execution) fn stops(&self, handle: &runtime::Handle) -> bool {
        !handle.turn_accepted()
            && handle
                .finished_at()
                .is_none_or(|finished| finished <= self.stopped_ms)
    }
}

/// Every conversation that is out of usage and goes on by itself.
pub(in crate::host::agent_execution) fn out_of_usage(
    registry: &Registry,
    now: u64,
) -> Result<BTreeMap<Lineage, OutOfUsage>, String> {
    Ok(registry
        .limit_waits()?
        .iter()
        .filter_map(|wait| Some((wait.lineage, OutOfUsage::of(wait, now)?)))
        .collect())
}

/// Those of [`out_of_usage`] by every process each has had. Reads no more than
/// the waits where nothing waits.
pub(in crate::host::agent_execution) fn chats_out_of_usage(
    host: &SharedHost,
    now: u64,
) -> BTreeMap<TerminalId, OutOfUsage> {
    with_registry(host, |registry| {
        let mut chats = BTreeMap::new();
        for wait in registry.limit_waits()? {
            if let Some(out) = OutOfUsage::of(&wait, now) {
                let sessions = sessions_in(registry, &wait)?;
                chats.extend(sessions.into_iter().map(|chat| (chat, out)));
            }
        }
        Ok(chats)
    })
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot read which conversations wait for usage");
        BTreeMap::new()
    })
}

/// Whether a conversation goes on by itself once an account has usage again,
/// rather than once someone signs in or its provider has capacity.
pub(in crate::host) fn waits_for_usage(host: &SharedHost) -> bool {
    let now = now();
    with_registry(host, |registry| registry.limit_waits())
        .is_ok_and(|waits| waits.iter().any(|wait| goes_on_with_usage(wait, now)))
}

/// Until when other work waits at most for `wait` to be over.
fn held_for_until(wait: &LimitWait) -> u64 {
    if wait.automation.is_none() && wait.until_ms().is_none() {
        after(wait.stopped_ms, OVERDUE)
    } else {
        overdue_after(wait).unwrap_or(u64::MAX)
    }
}

/// The folders of the stopped conversations that go on by themselves, whether
/// or not they have a process now, so that no other agent is started there in
/// the meantime. Like a message, that waits no longer than a day where nobody
/// knows when usage is back.
pub(in crate::host) fn folders_waited_in(
    registry: &Registry,
    now: u64,
) -> Result<Vec<PathBuf>, String> {
    Ok(registry
        .limit_waits()?
        .into_iter()
        .filter(|wait| {
            wait.phase == WaitPhase::Waiting && !overdue(wait, now) && now <= held_for_until(wait)
        })
        .map(|wait| wait.session.launch.recipe.working_directory)
        .collect())
}

/// The person interrupted `chat`, so it doesn't go on by itself. An agent's
/// run ends as its own interrupt has it.
pub(super) fn interrupted(courier: &mailbox::Handle, host: &SharedHost, chat: TerminalId) {
    let ended = lineage_of(host, chat).and_then(|lineage| {
        let wait = with_registry(host, |registry| registry.limit_wait(lineage))?;
        match wait {
            // An agent's runs are its owner's to follow.
            Some(wait) if wait.run.is_some() => return Ok(()),
            None if !courier.continuations().follow_stopped(host, chat)? => return Ok(()),
            _ => {}
        }
        courier
            .continuations()
            .change(courier, host, lineage, |wait| {
                wait.phase = WaitPhase::Ended;
                wait.clear_asking();
            })
            .map(drop)
    });
    if let Err(error) = ended {
        tracing::warn!(%chat, %error, "cannot save that a limited conversation stays stopped");
    }
}

/// The person closes `chat`, so it never goes on by itself.
pub(super) fn closed(host: &SharedHost, chat: TerminalId) {
    let forgotten = with_registry(host, |registry| match registry.limit_wait_of(chat)? {
        Some(wait) => registry.forget_limit_wait(&wait).map(drop),
        None => Ok(()),
    });
    if let Err(error) = forgotten {
        tracing::warn!(%chat, %error, "cannot forget that a closed conversation waits for usage");
    }
}

/// The permission mode the person gives a conversation. Nobody else changes it
/// until this is dropped, once the conversation's process was told.
pub(in crate::host) struct ChoosingMode {
    chat: TerminalId,
    mode: String,
    held: owed_modes::Held,
    /// Where the conversation runs. Unknown before it is opened again.
    place: Option<super::Place>,
    counts: Counts,
    /// The turn its process runs.
    turn: Option<u64>,
    /// What was noted of its mode before.
    owed: Option<owed_modes::Owed>,
    /// What the person chose before.
    chosen: Option<String>,
    /// The one of those that a process had, where this one counts instead.
    confirmed: Option<owed_modes::Confirmed>,
    /// That, where its process has yet to show it, which it still can.
    late: Option<String>,
    /// The mode its process has so far, where that is known.
    shown: Option<String>,
    /// What it takes the place of, where the conversation waits.
    kept: Option<(Option<String>, bool)>,
    /// The agent whose conversation it is, and what it takes the place of
    /// there.
    agent: Option<(AgentId, Option<String>)>,
    /// The conversation it is noted as picked for, and what was before.
    picked: Option<(String, Option<unfinished::Pick>)>,
}

/// From when a permission mode the person chose counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Counts {
    /// The process has it already.
    Has,
    /// From now on, since nothing says that it allows more than the last.
    Now,
    /// It allows more, so not before the process has it.
    OnceShown,
}

impl Counts {
    /// `last` is the mode the conversation is to have so far.
    fn from(provider: Provider, mode: &str, shown: Option<&str>, last: Option<&str>) -> Self {
        let same = |other: &str| super::same_mode(provider, mode, other);
        if permission_mode::draft_modes(provider).is_empty() {
            // It can't change its mode, and says so.
            Self::OnceShown
        } else if shown.is_some_and(same) {
            Self::Has
        } else if last.map_or_else(
            || permission_mode::skips_approvals(mode),
            |last| !same(last) && allows_no_more(provider, mode, last),
        ) {
            Self::OnceShown
        } else {
            Self::Now
        }
    }
}

/// The person chooses `mode` for `chat`. Saved before its process is told, so
/// that nothing gives it the one it had after that. Refused where it can't be
/// saved, and while the conversation is given the one it had.
pub(in crate::host) fn choosing_mode(
    host: &SharedHost,
    chat: TerminalId,
    mode: &str,
) -> Result<ChoosingMode, String> {
    let place = super::place(host, chat);
    let conversation = place
        .as_ref()
        .map_or_else(|| chat.to_string(), |place| place.name.clone());
    let modes = host.services().owed_modes();
    let held = modes
        .hold(&conversation, ANOTHER_CHOICE)
        .filter(|_| !super::arriving(host, chat))
        .ok_or(SETTINGS_ON_THE_WAY)?;
    let handle = host.chat_presentation().handle(chat);
    let turn = handle.as_ref().map(runtime::Handle::turn_state);
    // One still starting can show what it was launched with. One that ended is
    // compared with what it had, which its next process would have again.
    let (shown, next) = handle
        .filter(super::shows_modes)
        .map_or((None, None), |handle| handle.permission_modes());
    // Where another follows, a turn under way still has the one before.
    let shown = shown.filter(|_| next.is_none());
    let counts = place.as_ref().map_or(Counts::Now, |place| {
        // The one the process goes on without is still what its next one gets,
        // so theirs replaces that unless it allows more. What only the
        // provider's record names is nobody's choice, so theirs is compared
        // with what the process has.
        let owed = modes
            .get(&conversation)
            .or_else(|| modes.let_go(&conversation))
            .filter(|_| !modes.is_recorded(&conversation));
        let launched = match &place.launched {
            PermissionPreview::Known(launched) => launched.as_deref(),
            PermissionPreview::ReadConfig => None,
        };
        let last = owed
            .as_deref()
            .or(next.as_deref())
            .or(shown.as_deref())
            .or(launched);
        Counts::from(place.provider, mode, shown.as_deref(), last)
    });
    let chosen = held.note_choice(Some(mode.to_owned()));
    // A wider one takes its place only once the process has it.
    let confirmed = (counts != Counts::OnceShown)
        .then(|| held.overrules(mode))
        .flatten();
    let late = chosen.clone().filter(|chosen| {
        place.as_ref().is_some_and(|place| {
            let shows = |mode: &str| {
                shown
                    .as_deref()
                    .is_some_and(|shown| place.same(shown, mode))
            };
            !place.same(chosen, mode) && !shows(chosen)
        })
    });
    let mut choosing = ChoosingMode {
        chat,
        mode: mode.to_owned(),
        place,
        counts,
        turn: turn.filter(|turn| turn.running).map(|turn| turn.generation),
        owed: modes.row(&conversation),
        chosen,
        confirmed,
        late,
        shown,
        held,
        kept: None,
        agent: None,
        picked: None,
    };
    let saved = match host.services().execution_registry() {
        Some(registry) => choosing.save(&mut registry.lock().unwrap_or_else(|p| p.into_inner())),
        None => choosing.save_reopening(host),
    };
    if let Err(error) = saved {
        tracing::warn!(%chat, %error, "cannot save the permission mode the person chose");
        choosing.undone(host);
        return Err(MODE_NOT_SAVED.into());
    }
    if let Some(chats) = host.services().unfinished() {
        let before = chats.pick_mode(chat, &conversation, mode);
        choosing.picked = Some((conversation, before));
    }
    Ok(choosing)
}

impl ChoosingMode {
    fn note(&self) {
        let Some(place) = &self.place else {
            if self.owed.is_some() {
                self.held.owe(Some(&self.mode));
            }
            return;
        };
        let late = self.late.as_deref();
        match self.counts {
            Counts::Has => {
                let outlasts = place.outlasts(&self.mode);
                self.held.has(&self.mode, place.instance, outlasts, late);
            }
            Counts::Now => {
                let shown = self.shown.as_deref();
                self.held
                    .choose(&self.mode, place.instance, self.turn, late, shown);
            }
            Counts::OnceShown => self.held.choose_wider(&self.mode, place.instance),
        }
    }

    fn save(&mut self, registry: &mut Registry) -> Result<(), String> {
        self.note();
        self.held.save(registry)?;
        if self.counts == Counts::OnceShown {
            return Ok(());
        }
        if let Some(mut wait) = registry.limit_wait_of(self.chat)? {
            let mode = wait.kept.permission_mode.replace(self.mode.clone());
            let chosen = std::mem::replace(&mut wait.mode_chosen, true);
            if !registry.change_limit_wait(&mut wait)? {
                return Err("the wait changed meanwhile".into());
            }
            self.kept = Some((mode, chosen));
        }
        if let Some(agent) = registry.agent_for_session(self.chat)? {
            // Whatever ends the process can leave nothing else that knows it.
            let before = registry.agent_chosen_mode(agent.id)?;
            registry.choose_agent_mode(agent.id, Some(&self.mode))?;
            self.agent = Some((agent.id, before));
        }
        Ok(())
    }

    /// A daemon that is still starting can't change what is saved, so a
    /// conversation that waits takes no other mode until it can.
    fn save_reopening(&self, host: &SharedHost) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        if host.chat_presentation().has_deferred_native()
            && Registry::read_reopening_workspace(|registry| registry.limit_wait_of(self.chat))?
                .is_some()
        {
            return Err("the daemon is still starting".into());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = host;
        self.note();
        Ok(())
    }

    /// Its process did not take the mode. One that counts already still does,
    /// so the process is told again before its next turn, unless its provider
    /// doesn't offer it.
    pub(in crate::host) fn refused(self, host: &SharedHost) {
        let offers = |place: &super::Place| {
            let handle = host.chat_presentation().handle(self.chat);
            handle
                .filter(runtime::Handle::is_ready)
                .and_then(|handle| handle.snapshot(None))
                .is_none_or(|snapshot| {
                    let offered = &snapshot.capabilities.permission_modes;
                    // Codex names none while a thread takes no input here.
                    (offered.is_empty() && place.provider == Provider::Codex)
                        || offered
                            .iter()
                            .any(|offered| place.same(offered, &self.mode))
                })
        };
        if self.counts == Counts::Now && self.place.as_ref().is_none_or(offers) {
            self.held.refused();
            super::mailbox::wake(host);
        } else {
            self.undone(host);
        }
    }

    /// Its process was never told, or never takes it.
    pub(in crate::host) fn undone(self, host: &SharedHost) {
        if let Some((conversation, before)) = self.picked
            && let Some(chats) = host.services().unfinished()
        {
            chats.unpick_mode(&conversation, before);
        }
        self.held.note_choice(self.chosen);
        if self.counts != Counts::OnceShown {
            self.held.confirms_again(self.confirmed);
        }
        self.held.put_back(self.owed);
        if host.services().execution_registry().is_some()
            && let Err(error) = owed_modes::save(host)
        {
            tracing::warn!(chat = %self.chat, %error, "cannot save the permission mode a conversation is still owed yet");
        }
        if let Some((agent, mode)) = self.agent
            && let Err(error) = with_registry(host, |registry| {
                registry.choose_agent_mode(agent, mode.as_deref())
            })
        {
            tracing::warn!(chat = %self.chat, %error, "cannot save that an agent keeps the permission mode it had");
        }
        if let Some((mode, chosen)) = self.kept {
            change_waiting(host, self.chat, |wait| {
                wait.kept.permission_mode = mode;
                wait.mode_chosen = chosen;
            });
        }
    }
}

/// Whether the person chose another mode for `chat` since `mode`.
pub(super) fn chose_another(host: &SharedHost, chat: TerminalId, mode: &str) -> bool {
    let modes = host.services().owed_modes();
    super::place(host, chat)
        .is_some_and(|place| modes.chose_another(&place.name, |chosen| place.same(chosen, mode)))
}

/// Whether the process of `chat` has the `mode` the person chose for it, which
/// then counts wherever the conversation goes on. False too while something
/// else decides its mode. It was chosen for `later` where the conversation
/// waited to go on by then.
pub(super) fn mode_arrived(
    host: &SharedHost,
    chat: TerminalId,
    handle: &runtime::Handle,
    mode: &str,
    later: bool,
) -> bool {
    let Some(place) = super::place(host, chat) else {
        return false;
    };
    let has = || {
        // A turn under way can still have it where another follows.
        let (shown, next) = handle.permission_modes();
        let shown = shown.filter(|_| handle.is_ready() && next.is_none());
        shown.is_some_and(|shown| place.same(&shown, mode))
    };
    if !has() {
        return false;
    }
    super::owed_mode(host, chat, handle);
    let modes = host.services().owed_modes();
    if modes.chose_another(&place.name, |chosen| place.same(chosen, mode)) {
        return true;
    }
    let Some(held) = modes.hold(&place.name, Duration::ZERO) else {
        return false;
    };
    // They can have chosen another since. And nothing was noted above while
    // someone still held the mode, as who chose it does at first.
    if modes.get(&place.name).is_some() || modes.awaits_wider(&place.name, place.instance) || !has()
    {
        return false;
    }
    // Where nothing was kept, there was none for this one to take the place of,
    // as where the agent only just began to plan.
    if modes.row(&place.name).is_none() && place.starts_in_more(mode) {
        held.has(mode, place.instance, true, None);
    }
    if place.provider == Provider::Codex {
        held.confirms(mode.to_owned());
    }
    let saved = with_registry(host, |registry| {
        held.save(registry)?;
        if let Some(mut wait) = registry.limit_wait_of(chat)?
            && (later || !wait.mode_chosen)
            && (wait.mode_chosen != later || wait.kept.permission_mode.as_deref() != Some(mode))
        {
            wait.kept.permission_mode = Some(mode.to_owned());
            wait.mode_chosen = later;
            registry.change_limit_wait(&mut wait)?;
        }
        if let Some(agent) = registry.agent_for_session(chat)?
            && registry.agent_chosen_mode(agent.id)?.as_deref() != Some(mode)
        {
            registry.choose_agent_mode(agent.id, Some(mode))?;
        }
        Ok(())
    });
    if let Err(error) = saved {
        tracing::warn!(%chat, %error, "cannot save the permission mode a conversation goes on with");
    }
    true
}

/// The person chose settings for `chat`, which it keeps when it goes on.
pub(in crate::host) fn settings_chosen(
    host: &SharedHost,
    chat: TerminalId,
    choose: impl FnOnce(&mut Kept),
) {
    change_waiting(host, chat, |wait| choose(&mut wait.kept));
}

pub(super) fn change_waiting(
    host: &SharedHost,
    chat: TerminalId,
    change: impl FnOnce(&mut LimitWait),
) {
    let saved = with_registry(host, |registry| {
        if let Some(mut wait) = registry.limit_wait_of(chat)? {
            change(&mut wait);
            registry.change_limit_wait(&mut wait)?;
        }
        Ok(())
    });
    if let Err(error) = saved {
        tracing::warn!(%chat, %error, "cannot save the settings a limited conversation goes on with");
    }
}

fn refused(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message.into(), false)
}

/// Makes `request`'s change, if it asks for one, and says what the
/// conversations it names wait for.
pub(in crate::host) fn plan(
    host: &SharedHost,
    request: &LimitWaits,
) -> Result<LimitWaitsReply, ProtocolError> {
    if let Some(change) = request.change {
        let mut remaining = Vec::new();
        for &chat in &request.chats {
            // One that was cut off waits for no usage, and can be stopped
            // before the mailbox courier is running.
            if change == LimitWaitChange::Stop
                && ownership::stop_cut_run(host, chat).map_err(refused)?
            {
                continue;
            }
            remaining.push(chat);
        }
        if !remaining.is_empty() {
            let courier = host.services().mailbox().ok_or_else(|| {
                if host.lifecycle().taking_up().is_open() {
                    refused("The daemon is not ready to carry conversations on")
                } else {
                    crate::host::taking_up::ask_again()
                }
            })?;
            for chat in remaining {
                decide(&courier, host, chat, change).map_err(refused)?;
            }
            courier.wake();
        }
    }
    views(host, &request.chats).map_err(refused)
}

fn decide(
    courier: &mailbox::Handle,
    host: &SharedHost,
    chat: TerminalId,
    change: LimitWaitChange,
) -> Result<(), String> {
    let stops = unfinished::stops(host);
    let lineage = lineage_of(host, chat)?;
    let continuations = courier.continuations();
    // Also where the person asked for it to go on elsewhere, which can have
    // ended the wait already.
    let withdrew = change == LimitWaitChange::Stop && continuations.state().withdraw(chat);
    let wait = with_registry(host, |registry| registry.limit_wait(lineage))?;
    if change == LimitWaitChange::Stop {
        return match wait {
            Some(wait) if wait.run.is_some() => continuations.over(courier, host, lineage, None),
            Some(_) => {
                super::interrupted(host, chat);
                Ok(())
            }
            None if withdrew => Ok(()),
            None => Err(WAITS_NO_MORE.into()),
        };
    }
    wait_again(courier, host, chat, lineage, change, wait)?;
    unfinished::wrote(host, chat, Who::Person, stops);
    Ok(())
}

/// The person has the conversation of `lineage` go on by itself again, or
/// start now. `wait` is what was saved of it when they did.
pub(super) fn wait_again(
    courier: &mailbox::Handle,
    host: &SharedHost,
    chat: TerminalId,
    lineage: Lineage,
    change: LimitWaitChange,
    mut wait: Option<LimitWait>,
) -> Result<(), String> {
    let continuations = courier.continuations();
    let starts = change == LimitWaitChange::Start;
    let since = now();
    // A look that began before can still end the wait for what they wrote. None
    // ends the one saved after that for it, so a second time is enough.
    for _ in 0..2 {
        if wait.is_none() && starts && continuations.stopped_unasked(host, chat, lineage)? {
            // What they wrote since the stop had ended the wait. This is their
            // later word.
            wait = with_registry(host, |registry| registry.limit_wait(lineage))?;
        }
        let Some(wait) = wait.take() else {
            break;
        };
        if with_registry(host, |registry| waits_for_newer(registry, &wait))? {
            return Err(NEEDS_NEWER.into());
        }
        if continuations.moving_lineage(host, lineage)? {
            // cagents can also be finding out by itself whether it can go on,
            // as it does just after the stop, and tries it for the person next.
            if starts && continuations.press_meanwhile(lineage) {
                return Ok(());
            }
            return Err("This conversation is going on already.".into());
        }
        let sessions = sessions(host, &wait)?;
        {
            let mut state = continuations.state();
            for id in &sessions {
                // Asking for this outweighs having stopped it, or having
                // written, before.
                state.ended.remove(id);
                state.written.remove(id);
            }
            let followed = state.waits.entry(lineage).or_default();
            followed.look = None;
            followed.failures = 0;
            followed.failed.clear();
            // One where someone else went on is open to the person's word.
            followed.closed_to.clear();
            followed.pressed = starts;
            followed.gave_way = None;
        }
        let waits = continuations.change(courier, host, lineage, |wait| {
            wait.phase = WaitPhase::Waiting;
            wait.clear_asking();
        })?;
        if waits {
            return Ok(());
        }
    }
    let asked = continuations.state().asked.get(&lineage).copied();
    if asked.is_some_and(|asked| asked.at >= since) {
        // It went on meanwhile.
        return Ok(());
    }
    Err(WAITS_NO_MORE.into())
}

fn views(host: &SharedHost, chats: &[TerminalId]) -> Result<LimitWaitsReply, String> {
    let now = now();
    let waits = with_registry(host, |registry| {
        if chats.is_empty() {
            let mut waits = Vec::new();
            for wait in registry.limit_waits()? {
                let newer = waits_for_newer(registry, &wait)?;
                waits.push((wait.session.id, wait, newer));
            }
            return Ok(waits);
        }
        let mut waits = Vec::new();
        for chat in chats {
            if let Some(wait) = registry.limit_wait_of(*chat)? {
                let newer = waits_for_newer(registry, &wait)?;
                waits.push((*chat, wait, newer));
            }
        }
        Ok(waits)
    })?;
    if waits.is_empty() {
        return Ok(LimitWaitsReply::default());
    }
    let accounts = AccountSelection::installation()?;
    let courier = host.services().mailbox();
    let mut views = Vec::new();
    for (chat, wait, newer) in waits {
        // Until it waits for something, it is about to go on, or the person
        // stopped it before it did. One that may have been asked needs them,
        // and one left for a later version goes on with nothing.
        let waits_for = wait.waits_for.as_ref();
        let about_to = waits_for.is_none() && wait.phase != WaitPhase::Asking && !newer;
        if about_to || !wait.waits_for_usage() {
            continue;
        }
        let going = match &courier {
            Some(courier) => {
                let continuations = courier.continuations();
                continuations.moving_lineage(host, wait.lineage)?
                    || wait.phase == WaitPhase::Waiting && continuations.pressed(wait.lineage)
            }
            None => false,
        };
        views.push(LimitWaitView {
            chat,
            state: match wait.phase {
                // Why is said once the person has it go on.
                _ if newer => LimitWaitState::Ended,
                _ if going || goes_on_with_usage(&wait, now) => LimitWaitState::Waiting,
                WaitPhase::Waiting => LimitWaitState::Overdue,
                WaitPhase::Asking => LimitWaitState::Unsure,
                WaitPhase::Ended => LimitWaitState::Ended,
            },
            until_ms: wait.until_ms(),
            back: wait.until_ms().is_some_and(|until| now >= until),
            own: waits_for.map_or(newer, |waits| waits.own),
            account: waits_for
                .and_then(|waits| waits.account.as_ref())
                .and_then(|account| {
                    accounts
                        .label_of(wait.session.launch.provider, account)
                        .map(str::to_owned)
                }),
        });
    }
    Ok(LimitWaitsReply { waits: views })
}

impl Continuations {
    /// Saves that a limit stopped the conversation in `chat`, where the
    /// courier hasn't yet. False where none did.
    fn follow_stopped(&self, host: &SharedHost, chat: TerminalId) -> Result<bool, String> {
        let presentation = host.chat_presentation();
        let Some((provider, handle)) = presentation.provider_and_handle(chat) else {
            return Ok(false);
        };
        let (Some(turn), Some(at)) = (Turn::of(host, chat), handle.finished_at()) else {
            return Ok(false);
        };
        if !matches!(provider, Provider::Claude | Provider::Codex)
            || super::super::current_chat_limit(host, provider, &handle).is_none()
            || with_registry(host, |registry| {
                Ok(match registry.agent_for_session(chat)? {
                    Some(agent) => !agent.closed && !registry.agent_is_interactive(agent.id)?,
                    None => false,
                })
            })?
        {
            // An agent's owner learns of its stop.
            return Ok(false);
        }
        self.follow_stop(host, chat, Stop::new(turn, at), None, now())?;
        Ok(true)
    }

    /// Whether a limit stopped the conversation in `chat`, which wasn't asked to
    /// go on since. Saves that it is to, as [`Self::follow_stopped`] does.
    fn stopped_unasked(
        &self,
        host: &SharedHost,
        chat: TerminalId,
        lineage: Lineage,
    ) -> Result<bool, String> {
        let stopped = host
            .chat_presentation()
            .handle(chat)
            .and_then(|handle| handle.finished_at());
        let asked = self.state().asked.get(&lineage).map(|asked| asked.at);
        // One asked after it stopped may have yet to begin its turn.
        if stopped.is_none_or(|stopped| asked.is_some_and(|asked| asked >= stopped)) {
            return Ok(false);
        }
        {
            // Before the wait is saved, or a look in between would end it for
            // what they wrote.
            let mut state = self.state();
            state.ended.remove(&chat);
            state.written.remove(&chat);
        }
        self.follow_stopped(host, chat)
    }

    /// Whether the person asked for the conversation of `lineage` to go on
    /// and it is yet to, which can be after others.
    pub(super) fn pressed(&self, lineage: Lineage) -> bool {
        let state = self.state();
        state
            .waits
            .get(&lineage)
            .is_some_and(|followed| followed.pressed)
    }

    /// Notes that the person asks for the conversation of `lineage`, which
    /// cagents is looking at, to go on. False where they chose something else
    /// about it since that began.
    fn press_meanwhile(&self, lineage: Lineage) -> bool {
        let mut state = self.state();
        if state
            .moving
            .as_ref()
            .is_some_and(|moving| moving.picked || moving.wrote || moving.stopped || moving.closed)
        {
            return false;
        }
        let followed = state.waits.entry(lineage).or_default();
        followed.pressed = true;
        followed.closed_to.clear();
        followed.look = None;
        followed.gave_way = None;
        true
    }

    /// Whether the conversation of `lineage` is being carried on now.
    fn moving_lineage(&self, host: &SharedHost, lineage: Lineage) -> Result<bool, String> {
        let source = self.state().moving.as_ref().map(|moving| moving.source);
        source.map_or(Ok(false), |source| Ok(lineage_of(host, source)? == lineage))
    }
}

#[cfg(test)]
impl Continuations {
    /// The directories found missing have been so for `wait`.
    pub(super) fn missing_for(&self, wait: Duration) {
        for followed in self.state().waits.values_mut() {
            followed.missing = Some(now() - wait.as_millis() as u64);
        }
    }

    /// What the person lined up has been given way to for `wait`.
    pub(super) fn gave_way_for(&self, wait: Duration) {
        for followed in self.state().waits.values_mut() {
            let since = &mut followed.gave_way;
            *since = since.map(|_| now() - wait.as_millis() as u64);
        }
    }

    /// The next attempt that leaves a conversation closed is its last.
    pub(in crate::host) fn nearly_closed_for_good(&self) {
        for followed in self.state().waits.values_mut() {
            followed.closed = MOST_REOPENS - 1;
        }
    }

    /// Has the next pass look at every wait, as the one a minute later does.
    pub(in crate::host) fn look_now(&self) {
        for followed in self.state().waits.values_mut() {
            followed.look = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::Place, *};
    use crate::model::LaunchRecipe;

    /// A mode of each provider that has them, and one that allows less.
    const MODES: [(Provider, &str, &str); 4] = [
        (Provider::Claude, "acceptEdits", "plan"),
        (Provider::Codex, "workspaceWrite", "readOnly"),
        (Provider::Antigravity, "auto", "plan"),
        (Provider::Muse, "auto", "manual"),
    ];

    #[test]
    fn a_narrower_mode_counts_at_once_and_a_wider_one_once_it_shows() {
        for (provider, wide, narrow) in MODES {
            let from = |mode, shown, last| Counts::from(provider, mode, shown, last);
            assert_eq!(from(narrow, Some(wide), Some(wide)), Counts::Now);
            assert_eq!(from(narrow, None, None), Counts::Now, "{provider:?}");
            assert_eq!(from(wide, Some(narrow), Some(narrow)), Counts::OnceShown);
            assert_eq!(from(wide, None, Some(narrow)), Counts::OnceShown);
            // The process still has the mode it had before the narrower one.
            assert_eq!(from(wide, Some(wide), Some(narrow)), Counts::Has);
        }
        // Its mode can't be changed, so nothing waits for one.
        let fixed = Counts::from(Provider::Omp, "plan", None, None);
        assert_eq!(fixed, Counts::OnceShown);
    }

    #[test]
    fn a_mode_is_kept_where_the_launch_would_allow_more() {
        for (provider, wide, narrow) in MODES {
            let place = |launched: Option<&str>| Place {
                name: String::new(),
                instance: uuid::Uuid::new_v4(),
                provider,
                recipe: LaunchRecipe {
                    program: String::new(),
                    arguments: Vec::new(),
                    working_directory: Default::default(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                launched: PermissionPreview::Known(launched.map(str::to_owned)),
            };
            assert!(place(Some(wide)).outlasts(narrow), "{provider:?}");
            assert!(!place(Some(wide)).outlasts(wide), "{provider:?}");
            assert!(place(None).outlasts(narrow), "{provider:?}");
        }
    }
}
