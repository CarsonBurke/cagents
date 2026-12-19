//! How fast each account's work actually draws on its windows, learned from
//! the usage history and the workload the daemon measured beside it.
//!
//! Between two readings of a window in one reset period, the figure rose by
//! some fraction while the account's conversations worked some hours. Those
//! pairs are the evidence. Where nothing in cagents worked, the rise is
//! *background*: use of the account outside cagents, such as its CLI run in a
//! terminal. Where something worked, the rise beyond the background is what
//! the work cost. Summed over the history, these give a rate per working
//! hour for each window, and a background rate.
//!
//! Neither replaces the prior outright. The rate is the posterior mean of a
//! Gamma prior on how much faster or slower the account is than the prior
//! assumes, updated as if the cost of [`UNIT_HOURS`] of work at the prior
//! rate were one count. A conversation's rate persists across its turns, so
//! an hour of it is not an independent observation; the unit is about one
//! conversation's working stretch. The prior weighs as much as
//! `UNIT_HOURS / shared_cv²` hours of work, so a few hours move it partway
//! and a few working days mostly replace it. Its uncertainty narrows the same
//! way, but never below [`MIN_SHARED_CV`], since how someone works changes.
//!
//! Only windows every conversation on the account draws on are learned. A
//! window scoped to some models, such as a weekly Opus allowance, moves only
//! with the work of those models, which the workload does not separate; it
//! keeps the prior.
//!
//! Once a window's history passes its bound, its oldest runs are merged, and
//! a merged run hides a rise inside what reads as a held figure. Such runs
//! are old and count for little by then; the error they leave goes either
//! way. The background shrinks toward none, which is what
//! the model assumed before anything was learned. Older evidence counts less,
//! halving every [`HALF_LIFE_MS`], so the rates follow a change of plan or of
//! habits.
//!
//! Every figure here is pure arithmetic over the records passed in.

use std::collections::BTreeMap;

use super::{HOUR_MS, Rate};
use crate::account::{
    WindowKind,
    history::{UsageHistory, WindowHistory},
    workload::{Series, Workload},
};

/// How long it takes evidence to count half as much, in milliseconds.
pub const HALF_LIFE_MS: f64 = 7.0 * 24.0 * HOUR_MS;
/// Hours of work whose cost at the prior rate counts as one observation:
/// about one conversation's working stretch.
pub const UNIT_HOURS: f64 = 2.0;
/// How many idle hours the prior of no background weighs.
pub const BACKGROUND_PRIOR_HOURS: f64 = 6.0;
/// The least uncertainty a learned rate keeps.
pub const MIN_SHARED_CV: f64 = 0.25;
/// How long, in milliseconds, a provider may take to show work in its
/// figures. A stretch is idle only if nothing worked this long before it
/// either, so a late report of earlier work does not pass for background.
const SETTLE_MS: u64 = 10 * 60_000;
/// Less work than this, in hours, in a stretch counts as none.
const IDLE_WORK_HOURS: f64 = 1.0 / 60.0;

/// What one window's readings say about its account, with older stretches
/// weighed down by age.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Evidence {
    /// Effective conversation-hours worked in stretches where anything
    /// worked.
    pub work_hours: f64,
    /// How long those stretches lasted, in hours.
    pub busy_hours: f64,
    /// The fraction of the window used over them.
    pub busy_used: f64,
    /// How long stretches where nothing in cagents worked lasted, in hours.
    pub idle_hours: f64,
    /// The fraction of the window used over them.
    pub idle_used: f64,
    /// How many stretches the evidence comes from, unweighted.
    pub stretches: u32,
}

impl Evidence {
    /// What use outside cagents spends per hour, in fractions of the window.
    pub fn background_per_hour(&self) -> f64 {
        self.idle_used / (BACKGROUND_PRIOR_HOURS + self.idle_hours)
    }

    /// `prior` updated by this evidence.
    pub fn rate(&self, prior: Rate) -> Rate {
        if prior.per_hour <= 0.0 || prior.shared_cv <= 0.0 {
            return prior;
        }
        let shape = 1.0 / (prior.shared_cv * prior.shared_cv);
        let prior_hours = shape * UNIT_HOURS;
        let spent = (self.busy_used - self.background_per_hour() * self.busy_hours).max(0.0);
        let per_hour = (prior.per_hour * prior_hours + spent) / (prior_hours + self.work_hours);
        let counts = spent / (prior.per_hour * UNIT_HOURS);
        Rate {
            per_hour,
            session_cv: prior.session_cv,
            shared_cv: (1.0 / (shape + counts).sqrt()).clamp(MIN_SHARED_CV, prior.shared_cv),
        }
    }

    fn add(&mut self, weight: f64, hours: f64, work: f64, used: f64, idle: bool) {
        if idle {
            self.idle_hours += weight * hours;
            self.idle_used += weight * used;
        } else {
            self.work_hours += weight * work;
            self.busy_hours += weight * hours;
            self.busy_used += weight * used;
        }
        self.stretches = self.stretches.saturating_add(1);
    }
}

/// What every window of one account says, by the window's key.
pub type AccountEvidence = BTreeMap<String, Evidence>;

/// What `history` says about each account, by its cache key, given the
/// `workload` measured beside it, as of `now`, Unix milliseconds. Each
/// subagent counts as `subagent_load` of a conversation. Windows scoped to
/// some models, and windows with no usable stretch, are left out.
pub fn evidence(
    history: &UsageHistory,
    workload: &Workload,
    subagent_load: f64,
    now: u64,
) -> BTreeMap<String, AccountEvidence> {
    history
        .accounts
        .iter()
        .filter_map(|(key, account)| {
            let series = workload.accounts.get(key);
            let windows: AccountEvidence = account
                .windows
                .iter()
                .filter(|(window_key, window)| whole_account(window_key, window))
                .filter_map(|(window_key, window)| {
                    let evidence = window_evidence(window, workload, series, subagent_load, now);
                    (evidence.stretches > 0).then(|| (window_key.clone(), evidence))
                })
                .collect();
            (!windows.is_empty()).then(|| (key.clone(), windows))
        })
        .collect()
}

/// Whether `window` may be one every conversation on its account draws on.
/// A key naming a scope (`limit:scope`), a model pool (`agy:…`) or a scoped
/// slot (`id:slot`) is one some models draw on, whatever its kind; routing
/// decides exactly, and this only spares learning what it would discard.
fn whole_account(key: &str, window: &WindowHistory) -> bool {
    window.kind != WindowKind::Scoped && !key.contains(':')
}

/// What one window's runs say. Its readings divide time into stretches:
/// across one run, the figure held; from a run's last reading to the next
/// run's first, it rose. A stretch counts only within one reset period,
/// where the workload was measured throughout and from just before, and if
/// it is shorter than the window's period, which a longer one must have
/// crossed a reset in.
pub fn window_evidence(
    window: &WindowHistory,
    workload: &Workload,
    series: Option<&Series>,
    subagent_load: f64,
    now: u64,
) -> Evidence {
    let worked = |at: u64| series.map_or(0.0, |series| series.hours_at(at, subagent_load));
    let span = window.span_secs.map(|span| span.saturating_mul(1_000));
    let mut evidence = Evidence::default();
    let mut stretch = |from: u64, until: u64, rise: u32| {
        let (from, until) = (from.saturating_mul(1_000), until.saturating_mul(1_000));
        if until <= from
            || until > now
            || span.is_some_and(|span| until - from >= span)
            || !workload.covers(from.saturating_sub(SETTLE_MS), until)
        {
            return;
        }
        let work = (worked(until) - worked(from)).max(0.0);
        let settling = (worked(from) - worked(from.saturating_sub(SETTLE_MS))).max(0.0);
        let idle = work < IDLE_WORK_HOURS && settling < IDLE_WORK_HOURS;
        let weight = 0.5_f64.powf((now - until) as f64 / HALF_LIFE_MS);
        evidence.add(
            weight,
            (until - from) as f64 / HOUR_MS,
            work,
            f64::from(rise) / 10_000.0,
            idle,
        );
    };
    for (index, run) in window.points.iter().enumerate() {
        stretch(run.from, run.until, 0);
        if let Some(next) = window.points.get(index + 1)
            && run.same_period(next)
        {
            stretch(run.until, next.from, next.used.saturating_sub(run.used));
        }
    }
    evidence
}

#[cfg(test)]
mod tests;
