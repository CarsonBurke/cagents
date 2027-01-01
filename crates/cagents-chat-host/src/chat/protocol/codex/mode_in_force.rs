//! When a narrower permission mode that Codex reports is in force.
//!
//! Codex reports a mode as soon as its next turn is to have it. A turn under
//! way keeps the mode it began in until it ends, and one that begins by itself
//! right then, for a goal or from Codex's queue, can still have the earlier one:
//! its start has been seen up to some milliseconds after the report. The chat
//! shows a mode only once no turn is left that allows more.
//!
//! So every turn that wasn't sent from here since counts as one in the earlier
//! mode. Where something could begin a turn by itself, the mode also waits for
//! a moment in which none does. A turn that begins later still takes it back.
//!
//! Once an earlier turn has ended that ran on for as long after Codex had both
//! answered and reported the mode, what follows is in the new one. Where it
//! ended sooner, Codex may have begun the next before it took the mode.
use super::mode_switch::{Switch, gives_full_access};
use super::{Codex, Event, MODE_REPORT_WAIT, Pending, Step};
use crate::agent::Provider;
use crate::agent_execution::permission::allows_no_more;
use std::time::{Duration, Instant};

/// Many times what a turn's start was seen to come late.
pub(super) const QUIET: Duration = Duration::from_millis(500);

/// A narrower mode on its way to being in force.
#[derive(Default)]
pub(super) struct Settling {
    /// The mode asked for last, where that was from here.
    asked: Option<String>,
    /// The mode Codex reported, until it is shown.
    reported: Option<String>,
    /// Codex has answered for the mode.
    answered: bool,
    /// A turn runs in an earlier mode.
    old_turn: bool,
    /// That one began only after the mode was chosen.
    began_since: bool,
    /// Something could begin a turn by itself.
    guarded: bool,
    /// When Codex reported it.
    reported_at: Option<Instant>,
    /// Since when no such turn runs, with the mode answered.
    quiet_from: Option<Instant>,
    /// That has lasted long enough.
    quiet: bool,
    /// Since when a turn in an earlier mode runs with the mode both answered and
    /// reported.
    runs_on_from: Option<Instant>,
    /// One ended that ran on for long enough, so whichever is next has the mode.
    next_has_it: bool,
    /// What begins from here on has the mode.
    follows: bool,
    /// When the mode was shown, and the one shown before it.
    shown: Option<(Instant, Option<String>)>,
}

impl Settling {
    fn in_force(&self) -> bool {
        !self.old_turn && (self.follows || self.quiet || !self.guarded)
    }

    fn quiet_deadline(&self) -> Option<Instant> {
        if self.old_turn || self.in_force() {
            return None;
        }
        self.quiet_from.map(|from| from + QUIET).or_else(|| {
            // The report says as much as the answer that never came.
            self.reported_at
                .filter(|_| {
                    !self.answered && self.reported.is_some() && self.asked == self.reported
                })
                .map(|at| at + MODE_REPORT_WAIT)
        })
    }

    fn an_old_turn_runs(&mut self) {
        // One sent before the mode was asked for was awaited already.
        self.began_since |= !self.old_turn;
        self.old_turn = true;
        self.quiet = false;
        self.quiet_from = None;
        self.runs_on_from = None;
        self.runs_on();
    }

    fn runs_on(&mut self) {
        if self.old_turn && self.answered && self.reported.is_some() {
            self.runs_on_from.get_or_insert_with(Instant::now);
        }
    }
}

impl Codex {
    /// Whether a turn runs, or is still to start for a message that Codex has.
    pub(super) fn turn_is_due(&self) -> bool {
        self.activity.turn_is_busy()
            || self.named_turn.is_some()
            || self.starting_turn() && !self.holds_a_message()
    }

    /// Whether Codex could begin a turn that nobody sends from here.
    pub(super) fn begins_by_itself(&self) -> bool {
        self.goal_goes_on(self.holds_a_goal()) || self.goals.just_rested() || self.queue_goes_on()
    }

    /// Whether Codex could begin a turn for a message in its own queue.
    pub(super) fn queue_goes_on(&self) -> bool {
        self.submissions.next_queued().is_some()
            || self.queue_stale
            || self.pending.values().any(|pending| {
                matches!(
                    pending,
                    Pending::QueueAdd(_) | Pending::QueueStart { .. } | Pending::QueueList(_)
                )
            })
    }

    /// Whether `mode` allows all that the mode shown does, so that no turn
    /// can be under way or begin that allows more. Full access always does,
    /// also where the chat shows none. Until the thread's mode is confirmed, the
    /// one shown isn't one that Codex reported, and tells nothing.
    pub(super) fn widens_to(&self, mode: &str) -> bool {
        gives_full_access(mode)
            || self.unconfirmed.is_none()
                && self
                    .permission_mode
                    .as_deref()
                    .is_some_and(|shown| allows_no_more(Provider::Codex, mode, shown))
    }

    /// Whether `mode` is known to allow no more than the mode Codex reported
    /// last, so that it can be told before Codex has it.
    fn is_within_reported(&self, mode: &str) -> bool {
        self.reported_mode()
            .is_some_and(|reported| allows_no_more(Provider::Codex, reported, mode))
    }

    /// The mode chosen last, where a turn runs in one that allows more and
    /// Codex has yet to report it.
    fn mode_on_the_way(&self) -> Option<&str> {
        let chosen = match &self.switch {
            Some(switch) => Some(switch.mode()),
            None => self
                .settling
                .as_ref()
                .filter(|_| self.earlier_mode_pending())
                .and_then(|settling| settling.asked.as_deref()),
        };
        chosen.filter(|mode| {
            self.activity.turn_is_busy() && !self.widens_to(mode) && self.is_within_reported(mode)
        })
    }

    /// The mode Codex last reported, whether or not it is in force.
    pub(super) fn reported_mode(&self) -> Option<&str> {
        self.settling
            .as_ref()
            .and_then(|settling| settling.reported.as_deref())
            .or(self.permission_mode.as_deref())
    }

    /// Whether Codex has reported a mode that isn't in force yet.
    pub(super) fn mode_settles(&self) -> bool {
        self.settling
            .as_ref()
            .is_some_and(|settling| settling.reported.is_some())
    }

    /// Whether what is sent now begins in the mode last asked for, once Codex
    /// has answered for that.
    pub(super) fn mode_in_force(&self) -> bool {
        self.settling.as_ref().is_none_or(Settling::in_force)
    }

    /// The mode Codex reported, where a turn could still begin by itself in an
    /// earlier one or for a message Codex has, though none runs.
    pub(super) fn mode_awaits_quiet(&self) -> Option<&str> {
        let named = self.named_turn.is_some() && !self.activity.turn_is_busy();
        self.settling
            .as_ref()
            .filter(|settling| (!settling.old_turn || named) && !settling.in_force())?
            .reported
            .as_deref()
    }

    /// Whether the turn that runs began in an earlier mode after another was
    /// chosen.
    pub(super) fn turn_missed_the_mode(&self) -> bool {
        let before_it_was_asked_for = self.switch.as_ref().is_some_and(|switch| {
            switch.turn_began() && self.activity.turn_is_busy() && !self.widens_to(switch.mode())
        });
        before_it_was_asked_for
            || self
                .settling
                .as_ref()
                .is_some_and(|settling| settling.old_turn && settling.began_since)
    }

    /// `mode` is asked for.
    pub(super) fn settle_asked(&mut self, mode: &str) {
        let earlier = self
            .settling
            .take()
            .filter(|settling| settling.shown.is_none());
        if self.widens_to(mode) {
            // One reported but not in force stays so until Codex reports this.
            self.settling = earlier.filter(|settling| settling.reported.is_some());
            return;
        }
        let guarded = earlier.as_ref().is_some_and(|earlier| earlier.guarded);
        let old_turn = self.turn_is_due();
        // It can have waited to be asked for since it was chosen.
        let began_since = old_turn
            && (self.switch.as_ref().is_some_and(Switch::turn_began)
                || earlier
                    .as_ref()
                    .is_some_and(|earlier| earlier.old_turn && earlier.began_since));
        let reported = earlier.and_then(|earlier| earlier.reported);
        self.settling = Some(Settling {
            asked: Some(mode.to_owned()),
            old_turn,
            began_since,
            guarded: guarded || self.begins_by_itself(),
            // This one has all the time an answer takes.
            reported_at: reported.is_some().then(Instant::now),
            reported,
            ..Settling::default()
        });
    }

    /// Codex answered for the mode last asked for.
    pub(super) fn settle_answered(&mut self) {
        if let Some(settling) = &mut self.settling
            && !std::mem::replace(&mut settling.answered, true)
        {
            if !settling.old_turn {
                settling.quiet_from = Some(Instant::now());
            }
            settling.runs_on();
        }
    }

    /// Codex refused a mode it was asked for.
    pub(super) fn settle_refused(&mut self) {
        // One asked for since still has its own answer to come.
        if self.mode_unanswered() {
            return;
        }
        if self
            .settling
            .as_ref()
            .is_some_and(|settling| settling.reported.is_none() && settling.shown.is_none())
        {
            self.settling = None;
        }
        // One it reported before stands.
        self.settle_answered();
    }

    /// Takes the mode a thread has as cagents joins it. The chat may still be
    /// owed that one. A turn under way began before, and nothing tells which
    /// mode it has.
    pub(super) fn mode_attached(&mut self, mode: Option<String>, step: &mut Step) {
        self.opened_in(mode.as_deref());
        // One shown until the person has chosen isn't the thread's.
        let doubtful = self.unconfirmed.is_none()
            && self.awaited_mode.is_some()
            && self.activity.turn_is_busy()
            && mode
                .as_deref()
                .is_some_and(|mode| !allows_no_more(Provider::Codex, mode, "yolo"));
        if !doubtful {
            self.report_permission_mode(mode, step);
            return;
        }
        self.mode_reported(mode, step);
        if let Some(settling) = &mut self.settling {
            settling.began_since = true;
        }
    }

    /// Takes the mode Codex reports, and shows it once it is in force.
    pub(super) fn mode_reported(&mut self, mode: Option<String>, step: &mut Step) {
        let narrower = mode
            .as_deref()
            .is_some_and(|mode| !self.is_child && !self.widens_to(mode));
        if !narrower {
            if mode != self.permission_mode {
                self.settling = None;
            } else if let Some(settling) = &mut self.settling {
                // Other settings changed before Codex came to the mode.
                settling.reported = None;
                settling.runs_on_from = None;
            }
            self.report_permission_mode(mode, step);
            return;
        }
        if self
            .mode_unreported
            .as_ref()
            .is_some_and(|(taken, _)| Some(taken) == mode.as_ref())
        {
            self.mode_unreported = None;
        }
        if self
            .settling
            .as_ref()
            .is_some_and(|settling| settling.shown.is_some())
        {
            self.settling = None;
        }
        let guarded = self.begins_by_itself();
        let old_turn = self.turn_is_due();
        let settling = self.settling.get_or_insert_with(|| Settling {
            // Someone else asked for it, so there is no answer to wait for.
            answered: true,
            old_turn,
            quiet_from: (!old_turn).then(Instant::now),
            ..Settling::default()
        });
        settling.guarded |= guarded;
        if settling.reported != mode {
            settling.reported = mode;
            settling.reported_at = Some(Instant::now());
            settling.runs_on_from = None;
        }
        settling.runs_on();
        self.settle_mode(step);
    }

    /// Shows the mode Codex reported once nothing runs in an earlier one.
    pub(super) fn settle_mode(&mut self, step: &mut Step) {
        if self.settling.is_none() {
            return;
        }
        let busy = self.turn_is_due();
        let guarded = self.begins_by_itself();
        let Some(settling) = &mut self.settling else {
            return;
        };
        if settling.old_turn && !busy {
            settling.old_turn = false;
            settling.began_since = false;
            settling.guarded |= guarded;
            settling.next_has_it = settling
                .runs_on_from
                .take()
                .is_some_and(|from| from.elapsed() >= QUIET);
            settling.quiet_from = settling.answered.then(Instant::now);
        }
        if !settling.in_force() {
            return;
        }
        if let Some(mode) = settling.reported.take() {
            settling.shown = Some((Instant::now(), self.permission_mode.clone()));
            self.report_permission_mode(Some(mode), step);
        }
    }

    /// A turn begins. One sent from here in the mode follows it.
    pub(super) fn settle_turn_began(&mut self, step: &mut Step) {
        self.settle_mode(step);
        let awaited = self.starting_turn();
        if let Some(switch) = &mut self.switch
            && !awaited
        {
            switch.a_turn_begins();
        }
        let Some(settling) = &mut self.settling else {
            return;
        };
        if settling.follows {
            return;
        }
        if settling.next_has_it {
            settling.follows = true;
            self.settle_mode(step);
            return;
        }
        match settling.shown.take() {
            Some((at, _)) if at.elapsed() >= MODE_REPORT_WAIT => self.settling = None,
            Some((_, before)) => {
                settling.reported = self.permission_mode.clone();
                settling.an_old_turn_runs();
                self.report_permission_mode(before, step);
            }
            None => settling.an_old_turn_runs(),
        }
    }

    /// What was sent begins a turn, which has the mode where that is in force.
    pub(super) fn settle_sent(&mut self) {
        if let Some(settling) = &mut self.settling
            && settling.in_force()
        {
            settling.follows = true;
        }
    }

    pub(super) fn quiet_deadline(&self) -> Option<Instant> {
        let quiet = self.settling.as_ref().and_then(Settling::quiet_deadline);
        quiet.into_iter().chain(self.named_turn_deadline()).min()
    }

    /// When a mode waits no longer for a turn that Codex named and never
    /// starts, though nothing else runs.
    fn named_turn_deadline(&self) -> Option<Instant> {
        let (_, since) = self.named_turn.as_ref()?;
        ((self.settling.is_some() || self.switch.is_some()) && !self.activity.turn_is_busy())
            .then(|| *since + MODE_REPORT_WAIT)
    }

    /// Shows the mode where nothing began by itself for long enough.
    pub(super) fn quiet_enough(&mut self, now: Instant) -> Option<Step> {
        let mut step = Step::default();
        if self.named_turn_deadline().is_some_and(|at| at <= now) {
            self.named_turn = None;
            self.settle_mode(&mut step);
            return Some(step);
        }
        self.quiet_deadline().filter(|at| *at <= now)?;
        let settling = self.settling.as_mut()?;
        if settling.answered {
            settling.quiet = true;
        } else {
            for pending in self.pending.values_mut() {
                if let Pending::PermissionMode {
                    mode,
                    beyond_limits,
                } = &*pending
                    && settling.reported.as_ref() == Some(mode)
                {
                    self.chose_permissions = *beyond_limits;
                    *pending = Pending::ReportedMode;
                }
            }
            self.settle_answered();
        }
        self.settle_mode(&mut step);
        Some(step)
    }

    /// Tells which mode follows the one in force, for as long as it does.
    pub(super) fn tell_next_mode(&mut self, step: &mut Step) {
        if self.is_child {
            return;
        }
        self.follow_ahead(step);
        let next = self
            .mode_on_the_way()
            .or_else(|| self.settling.as_ref()?.reported.as_deref())
            .or(self.permission_mode.as_deref())
            .filter(|mode| self.mode_shown() != Some(*mode))
            .map(str::to_owned);
        if next != self.next_mode_told {
            self.next_mode_told.clone_from(&next);
            // Whoever sees the earlier mode shown again sees that it isn't a
            // new choice.
            let at = if next.is_some() {
                step.events
                    .iter()
                    .position(|event| matches!(event, Event::PermissionMode(_)))
            } else {
                None
            };
            let at = at.unwrap_or(step.events.len());
            step.events.insert(at, Event::NextPermissionMode(next));
        }
        let access = self.granted_access();
        if self.access_told != access {
            self.access_told.clone_from(&access);
            step.events.push(Event::GrantedAccess(access));
        }
        self.tell_launch_counts(step);
        self.tell_left_to_do(step);
    }

    /// The process is gone, and with it every turn in an earlier mode.
    pub(super) fn settle_at_exit(&mut self) -> Vec<Event> {
        let mut step = Step::default();
        if let Some(mode) = self.settling.take().and_then(|settling| settling.reported) {
            self.report_permission_mode(Some(mode), &mut step);
        }
        let shown = self.mode_shown().map(str::to_owned);
        self.ahead = None;
        self.clear_given_at_exit(&mut step);
        if shown != self.permission_mode {
            step.events
                .push(Event::PermissionMode(self.permission_mode.clone()));
        }
        if self.access_told.take().is_some() {
            step.events.push(Event::GrantedAccess(None));
        }
        if self.next_mode_told.take().is_some() {
            step.events.push(Event::NextPermissionMode(None));
        }
        step.events
    }
}

#[cfg(test)]
mod tests;
