//! Account capacity as a probabilistic reservation against future allowance.
//!
//! Choosing an account for a new conversation is a bet that the account can
//! sustain the work already pinned to it *and* the new conversation until
//! its allowance resets. A provider reading says how much was left when it
//! was taken; it says nothing about what running conversations will spend
//! next. So for every allowance window that binds an account this module
//! estimates three consumptions, each a distribution rather than a figure:
//!
//! - **Unobserved**: what the account's conversations spent since the
//!   reading, from how long each has worked since then. A fresh reading
//!   removes it; it does nothing to the other two.
//! - **Committed**: what the conversations already on the account are likely
//!   to spend before the window resets. A working conversation keeps
//!   working for a while; an idle one may resume, less likely the longer it
//!   has been idle, so its reservation fades rather than ending at a cliff.
//! - **Marginal**: what the proposed conversation is likely to spend before
//!   the reset. It is reserved the moment the account is chosen.
//!
//! From these, an account's **exhaustion risk** is the probability that the
//! total exceeds what is left before the reset. Part of it no choice can
//! avoid: one long conversation may outlast even an untouched allowance.
//! An account is judged by the rest, its **avoidable risk**, which comes
//! from what it has already spent and the work already on it. There is no
//! fixed reserve: the margin an account needs grows with its load, the
//! uncertainty in the rates and the time to its reset, and shrinks as the
//! reset approaches. An account with little left minutes before its reset
//! can be the safest choice; one with most of its allowance left and six
//! agents on it may not.
//!
//! Among accounts whose risk is acceptable, the conversation goes where it
//! prevents the most allowance from expiring unused: the reduction in the
//! expected leftover at reset, weighted by how perishable that leftover is.
//! When every account is risky, it goes where it adds the least expected
//! disruption, counting the conversations already on each account that an
//! exhaustion would stall.
//!
//! Beside the forecast, [`Window::used_up_at`] says when the work on an
//! account uses it up if it simply goes on as it does now, which work that
//! runs unattended is kept from adding to.
//!
//! Rates come from the caller as a [`Rate`] per window: the priors, updated
//! by what [`learning`] finds in the account's own history. Everything here is pure
//! arithmetic over the supplied evidence and Unix milliseconds.

mod gamma;
pub mod learning;

use std::ops::Add;

const HOUR_MS: f64 = 3_600_000.0;
/// Points sampled across a horizon when integrating time spent exhausted.
const BLOCKED_SAMPLES: usize = 16;

/// The highest avoidable probability of exhausting an allowance before its
/// reset at which an account still counts as safe for new work.
pub const RISK_TOLERANCE: f64 = 0.10;
/// How much allowance saved from expiring in a window that only paces the
/// budget counts, relative to the budget's own.
pub const PACING_WEIGHT: f64 = 0.25;

/// A nonnegative random consumption, as a fraction of one window's
/// allowance, summarized by its first two moments. It is evaluated as the
/// Gamma distribution with those moments, which is nonnegative and skewed
/// toward overspending like the sums of bursty work it stands for.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Demand {
    pub mean: f64,
    pub variance: f64,
}

impl Add for Demand {
    type Output = Self;

    /// The sum of two independent demands.
    fn add(self, other: Self) -> Self {
        Self {
            mean: self.mean + other.mean,
            variance: self.variance + other.variance,
        }
    }
}

impl Demand {
    pub const NONE: Self = Self {
        mean: 0.0,
        variance: 0.0,
    };

    fn shape_scale(&self) -> Option<(f64, f64)> {
        (self.mean > 0.0 && self.variance > 0.0).then(|| {
            let scale = self.variance / self.mean;
            (self.mean / scale, scale)
        })
    }

    /// The probability that this demand exceeds `budget`.
    pub fn exceeds(&self, budget: f64) -> f64 {
        if budget <= 0.0 {
            return if self.mean > 0.0 || budget < 0.0 {
                1.0
            } else {
                0.0
            };
        }
        match self.shape_scale() {
            Some((shape, scale)) => 1.0 - gamma::lower_regularized(shape, budget / scale),
            None => f64::from(u8::from(self.mean > budget)),
        }
    }

    /// The expected part of `budget` this demand leaves unspent:
    /// `E[max(budget - X, 0)]`.
    pub fn expected_leftover(&self, budget: f64) -> f64 {
        if budget <= 0.0 {
            return 0.0;
        }
        match self.shape_scale() {
            // For X ~ Gamma(k, θ): E[(b - X)⁺] = b·P(k, b/θ) - kθ·P(k + 1, b/θ).
            Some((shape, scale)) => {
                let x = budget / scale;
                (budget * gamma::lower_regularized(shape, x)
                    - self.mean * gamma::lower_regularized(shape + 1.0, x))
                .max(0.0)
            }
            None => (budget - self.mean).max(0.0),
        }
    }

    /// This demand multiplied by an independent factor of mean one and
    /// coefficient of variation `cv`: uncertainty every term shares, such
    /// as how fast this account is drawn on at all.
    fn with_shared_uncertainty(self, cv: f64) -> Self {
        let second_moment = self.variance + self.mean * self.mean;
        Self {
            mean: self.mean,
            variance: ((1.0 + cv * cv) * second_moment - self.mean * self.mean).max(0.0),
        }
    }
}

/// How fast one working conversation draws on a window, in fractions of
/// the window per hour of work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub per_hour: f64,
    /// How much one conversation's rate varies around `per_hour`, from a
    /// light chat to a heavy agent: its coefficient of variation.
    pub session_cv: f64,
    /// How uncertain `per_hour` itself is for this account. Unlike
    /// `session_cv` it does not average out across conversations: if the
    /// account is drawn on faster than believed, it is for all of them.
    pub shared_cv: f64,
}

impl Rate {
    /// A conservative starting rate for a window lasting `span_ms`, before
    /// anything is known of the account's plan: one busy agent exhausts a
    /// five-hour window in about four hours of work and a week in about
    /// forty, with periods between interpolated on a log scale. Both its
    /// spread and its own uncertainty are wide, since plans differ by an
    /// order of magnitude.
    pub fn prior(span_ms: u64) -> Self {
        const SESSION_HOURS: f64 = 5.0;
        const SESSION_WORK: f64 = 4.0;
        const WEEK_HOURS: f64 = 168.0;
        const WEEK_WORK: f64 = 40.0;
        let span = (span_ms as f64 / HOUR_MS).max(1.0 / 60.0);
        let exponent = (WEEK_WORK / SESSION_WORK).ln() / (WEEK_HOURS / SESSION_HOURS).ln();
        let work = SESSION_WORK * (span / SESSION_HOURS).powf(exponent);
        Self {
            per_hour: 1.0 / work,
            session_cv: 1.0,
            shared_cv: 0.6,
        }
    }
}

/// How conversations work and rest, which turns their states into expected
/// working time. A working conversation keeps working for an exponentially
/// distributed time with the mean for its kind; an idle one resumes with a
/// probability that halves every `resume_half_life_ms`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Behavior {
    pub interactive_work_ms: f64,
    pub autonomous_work_ms: f64,
    /// The probability that a conversation that has just gone idle works
    /// again.
    pub resume_probability: f64,
    pub resume_half_life_ms: f64,
    /// How much each running subagent adds to its conversation's rate, as a
    /// fraction of the conversation's own.
    pub subagent_load: f64,
}

impl Default for Behavior {
    /// Conservative starting values until conversations' own behavior is
    /// learned: work outlasts a typical turn, an idle chat is usually
    /// resumed soon after its last reply, and a subagent costs most of a
    /// conversation.
    fn default() -> Self {
        Self {
            interactive_work_ms: 0.75 * HOUR_MS,
            autonomous_work_ms: 2.0 * HOUR_MS,
            resume_probability: 0.7,
            resume_half_life_ms: 0.5 * HOUR_MS,
            subagent_load: 0.6,
        }
    }
}

/// How many subagents the agents among `sessions` that are at work run on
/// average. `None` where none is.
pub fn subagents_per_agent<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> Option<f64> {
    let (agents, subagents) = sessions
        .into_iter()
        .filter(|session| session.working && session.autonomous)
        .fold((0_u32, 0_u64), |(agents, subagents), session| {
            (agents + 1, subagents + u64::from(session.subagents))
        });
    (agents > 0).then(|| subagents as f64 / f64::from(agents))
}

/// One conversation's work, as far as its account's allowance is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    /// A turn or its delegated work is under way.
    pub working: bool,
    /// When it started, if known: it did no work before then.
    pub began_at: Option<u64>,
    /// When it last finished working, in Unix milliseconds.
    pub finished_at: Option<u64>,
    /// Runs without someone replying between turns.
    pub autonomous: bool,
    pub subagents: u32,
}

impl Session {
    /// A conversation about to start at `now`: it will work at once.
    pub fn proposed(now: u64, autonomous: bool) -> Self {
        Self {
            working: true,
            began_at: Some(now),
            finished_at: None,
            autonomous,
            subagents: 0,
        }
    }

    /// The probability it is working now or will work again.
    fn activity(&self, behavior: &Behavior, now: u64) -> f64 {
        if self.working {
            return 1.0;
        }
        let Some(finished_at) = self.finished_at else {
            // Opened but never sent anything: whoever opened it is likely
            // about to.
            return behavior.resume_probability;
        };
        let idle = now.saturating_sub(finished_at) as f64;
        behavior.resume_probability
            * (-std::f64::consts::LN_2 * idle / behavior.resume_half_life_ms).exp()
    }

    /// At most how long it worked between `since` and `now`, in hours.
    /// Without a record of its turns, it is taken to have worked throughout
    /// from `since` or its start, whichever is later.
    fn worked_since(&self, since: u64, now: u64) -> f64 {
        let until = if self.working {
            now
        } else {
            self.finished_at.unwrap_or(0).min(now)
        };
        let from = self.began_at.map_or(since, |began| began.max(since));
        until.saturating_sub(from) as f64 / HOUR_MS
    }

    fn load(&self, behavior: &Behavior) -> f64 {
        1.0 + behavior.subagent_load * f64::from(self.subagents)
    }

    /// What it spends on a window between now and `horizon_ms` from now,
    /// before the shared rate uncertainty is applied.
    fn future(&self, rate: &Rate, behavior: &Behavior, now: u64, horizon_ms: f64) -> Demand {
        let activity = self.activity(behavior, now);
        if activity <= 0.0 || horizon_ms <= 0.0 {
            return Demand::NONE;
        }
        let work = if self.autonomous {
            behavior.autonomous_work_ms
        } else {
            behavior.interactive_work_ms
        } / HOUR_MS;
        let horizon = horizon_ms / HOUR_MS;
        // Working time is min(D, h) for D ~ Exp(mean `work`) when active.
        let ratio = horizon / work;
        let decay = (-ratio).exp();
        let first = activity * work * (1.0 - decay);
        let second = activity * 2.0 * work * work * (1.0 - decay * (1.0 + ratio));
        let per_hour = rate.per_hour * self.load(behavior);
        let rate_second = per_hour * per_hour * (1.0 + rate.session_cv * rate.session_cv);
        let mean = per_hour * first;
        Demand {
            mean,
            variance: (rate_second * second - mean * mean).max(0.0),
        }
    }

    /// What it spent since `since` that no reading has shown yet.
    fn unobserved(&self, rate: &Rate, behavior: &Behavior, since: u64, now: u64) -> Demand {
        // Its working time is known; only how fast it spent is not.
        let spent = rate.per_hour * self.load(behavior) * self.worked_since(since, now);
        Demand {
            mean: spent,
            variance: (spent * rate.session_cv).powi(2),
        }
    }
}

/// One allowance window that binds an account for the requested work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// The fraction the provider reported left.
    pub remaining: f64,
    /// Unix milliseconds of the reading `remaining` comes from.
    pub observed_at: u64,
    /// Unix milliseconds of the next reset, where the provider said.
    pub reset_ms: Option<u64>,
    /// How long one period of the window lasts, in milliseconds.
    pub span_ms: u64,
    pub rate: Rate,
    /// What other use of the account spends per hour, such as the CLI run
    /// outside cagents, in fractions of the window.
    pub background_per_hour: f64,
    /// How much allowance saved from expiring here counts: one for the
    /// budget, at most [`PACING_WEIGHT`] for a shorter window that paces it,
    /// and nothing for a limit that can only stop work.
    pub weight: f64,
}

impl Window {
    fn horizon_ms(&self, now: u64) -> f64 {
        let span = self.span_ms as f64;
        self.reset_ms
            .map_or(span, |reset| (reset.saturating_sub(now) as f64).min(span))
    }

    /// Everything the account spends on this window from the reading to
    /// `horizon_ms` past `now`.
    fn demand(
        &self,
        sessions: &[Session],
        behavior: &Behavior,
        now: u64,
        horizon_ms: f64,
    ) -> Demand {
        let since = self.observed_at.min(now);
        let spent = sessions.iter().fold(Demand::NONE, |sum, session| {
            sum + session.unobserved(&self.rate, behavior, since, now)
                + session.future(&self.rate, behavior, now, horizon_ms)
        });
        let background_hours = (now - since) as f64 / HOUR_MS + horizon_ms / HOUR_MS;
        let background = self.background_per_hour * background_hours;
        spent.with_shared_uncertainty(self.rate.shared_cv)
            + Demand {
                mean: background,
                variance: background * background,
            }
    }

    /// How long, in milliseconds, what is left at `now` lasts the
    /// conversations at work and other use of the account at their present
    /// pace, subagents included. `None` where nothing is at work.
    fn lasts_ms(&self, sessions: &[Session], behavior: &Behavior, now: u64) -> Option<f64> {
        let load: f64 = sessions
            .iter()
            .filter(|session| session.working)
            .map(|session| session.load(behavior))
            .sum();
        let per_hour = self.rate.per_hour * load;
        (per_hour > 0.0).then(|| {
            // A horizon of nothing leaves what was spent since the reading.
            let spent = self.demand(sessions, behavior, now, 0.0).mean;
            (self.remaining - spent).max(0.0) / (per_hour + self.background_per_hour) * HOUR_MS
        })
    }

    /// When the work on the account now, subagents included, uses this
    /// window up at its present pace, in Unix milliseconds. `None` where it
    /// lasts until its reset, or where that is unknown.
    pub fn used_up_at(&self, sessions: &[Session], behavior: &Behavior, now: u64) -> Option<u64> {
        let at = now.saturating_add(self.lasts_ms(sessions, behavior, now)? as u64);
        self.reset_ms.is_some_and(|reset| at < reset).then_some(at)
    }

    /// Whether what is left lasts `sessions` for `ms`, or until its reset
    /// where that is sooner, at their present pace.
    pub fn lasts(&self, sessions: &[Session], behavior: &Behavior, now: u64, ms: u64) -> bool {
        self.lasts_ms(sessions, behavior, now)
            .is_none_or(|lasts| lasts >= self.horizon_ms(now).min(ms as f64))
    }

    /// Expected hours spent exhausted before the reset.
    fn blocked_hours(&self, sessions: &[Session], behavior: &Behavior, now: u64) -> f64 {
        let horizon = self.horizon_ms(now);
        if horizon <= 0.0 {
            return 0.0;
        }
        let step = horizon / BLOCKED_SAMPLES as f64;
        (0..BLOCKED_SAMPLES)
            .map(|index| {
                let at = step * (index as f64 + 0.5);
                self.demand(sessions, behavior, now, at)
                    .exceeds(self.remaining)
            })
            .sum::<f64>()
            * step
            / HOUR_MS
    }
}

/// One window's prospects with and without the proposed conversation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowOutlook {
    pub remaining: f64,
    pub horizon_ms: f64,
    /// Everything already on the account, to the reset.
    pub committed: Demand,
    /// Committed plus the proposed conversation.
    pub with_proposed: Demand,
    pub risk_before: f64,
    pub risk_after: f64,
    /// The risk the proposed conversation would run alone on a full,
    /// freshly read allowance with the same time to its reset: the part no
    /// account could avoid.
    pub risk_inherent: f64,
    /// The allowance expected to expire unused, without and with it.
    pub leftover_before: f64,
    pub leftover_after: f64,
    /// Conversation-hours expected to be stalled by exhaustion, without
    /// and with it.
    pub disruption_before: f64,
    pub disruption_after: f64,
    pub rate_per_hour: f64,
    pub weight: f64,
}

impl WindowOutlook {
    /// The exhaustion risk this account adds beyond the inherent.
    pub fn avoidable_risk(&self) -> f64 {
        (self.risk_after - self.risk_inherent).max(0.0)
    }

    /// How much allowance the proposed conversation saves from expiring
    /// unused, weighted by how perishable the leftover is: leftover that
    /// must be spent faster than one conversation spends to avoid expiring
    /// is almost certainly lost without it.
    pub fn utilization(&self) -> f64 {
        let saved = (self.leftover_before - self.leftover_after).max(0.0);
        let hours = (self.horizon_ms / HOUR_MS).max(1.0 / 60.0);
        let pressure = self.leftover_before / hours;
        saved * pressure / (pressure + self.rate_per_hour.max(f64::EPSILON))
    }
}

/// An account's prospects for the proposed conversation across every
/// window that binds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Outlook {
    pub windows: Vec<WindowOutlook>,
}

impl Outlook {
    /// Evaluates `proposed` joining `sessions` on an account bound by
    /// `windows`.
    pub fn new(
        windows: &[Window],
        sessions: &[Session],
        proposed: Session,
        behavior: &Behavior,
        now: u64,
    ) -> Self {
        let mut with_proposed = Vec::with_capacity(sessions.len() + 1);
        with_proposed.extend_from_slice(sessions);
        with_proposed.push(proposed);
        // Each stalled conversation counts by how likely it is to be
        // working when the account runs out.
        let active: f64 = sessions
            .iter()
            .map(|session| session.activity(behavior, now))
            .sum();
        let windows = windows
            .iter()
            .map(|window| {
                let horizon_ms = window.horizon_ms(now);
                let committed = window.demand(sessions, behavior, now, horizon_ms);
                let after = window.demand(&with_proposed, behavior, now, horizon_ms);
                let untouched = Window {
                    remaining: 1.0,
                    observed_at: now,
                    background_per_hour: 0.0,
                    ..*window
                };
                let alone = untouched.demand(&[proposed], behavior, now, horizon_ms);
                WindowOutlook {
                    remaining: window.remaining,
                    horizon_ms,
                    committed,
                    with_proposed: after,
                    risk_before: committed.exceeds(window.remaining),
                    risk_after: after.exceeds(window.remaining),
                    risk_inherent: alone.exceeds(untouched.remaining),
                    leftover_before: committed.expected_leftover(window.remaining),
                    leftover_after: after.expected_leftover(window.remaining),
                    disruption_before: active * window.blocked_hours(sessions, behavior, now),
                    disruption_after: (active + 1.0)
                        * window.blocked_hours(&with_proposed, behavior, now),
                    rate_per_hour: window.rate.per_hour,
                    weight: window.weight,
                }
            })
            .collect();
        Self { windows }
    }

    /// The probability that some window runs out before its reset with the
    /// proposed conversation. Every window is drawn on by the same work, so
    /// their exhaustions move together and the likeliest stands for all.
    pub fn risk(&self) -> f64 {
        self.windows
            .iter()
            .map(|window| window.risk_after)
            .fold(0.0, f64::max)
    }

    /// The largest risk any window adds beyond what the conversation would
    /// run on an untouched account, which decides whether this one is safe.
    pub fn avoidable_risk(&self) -> f64 {
        self.windows
            .iter()
            .map(WindowOutlook::avoidable_risk)
            .fold(0.0, f64::max)
    }

    /// The conversation-hours the proposed conversation is expected to add
    /// to stalls on this account, its own included.
    pub fn added_disruption(&self) -> f64 {
        self.windows
            .iter()
            .map(|window| window.disruption_after - window.disruption_before)
            .fold(0.0, f64::max)
    }

    /// The utilization gained across windows by their weights: chiefly the
    /// budget. Allowance a shorter window loses at its reset still counts for
    /// something, which settles otherwise even choices toward a session
    /// window about to expire.
    pub fn utilization(&self) -> f64 {
        self.windows
            .iter()
            .map(|window| window.weight * window.utilization())
            .sum()
    }

    /// The window allowance counts most in: the budget, if any.
    pub fn budget(&self) -> Option<&WindowOutlook> {
        self.windows
            .iter()
            .filter(|window| window.weight > 0.0)
            .max_by(|left, right| left.weight.total_cmp(&right.weight))
    }

    /// The window whose state puts the conversation most at risk, which
    /// explains a risky account.
    pub fn binding(&self) -> Option<&WindowOutlook> {
        self.windows.iter().max_by(|left, right| {
            left.avoidable_risk()
                .total_cmp(&right.avoidable_risk())
                .then_with(|| left.risk_after.total_cmp(&right.risk_after))
        })
    }

    pub fn safe(&self) -> bool {
        self.avoidable_risk() <= RISK_TOLERANCE
    }
}

/// Orders two measured accounts for the proposed conversation: safe ones
/// first, by utilization, then risky ones by the disruption they add.
pub fn preference(left: &Outlook, right: &Outlook) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left.safe(), right.safe()) {
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (true, true) => left
            .utilization()
            .total_cmp(&right.utilization())
            .then_with(|| right.risk().total_cmp(&left.risk())),
        (false, false) => right
            .added_disruption()
            .total_cmp(&left.added_disruption())
            .then_with(|| right.risk().total_cmp(&left.risk())),
    }
}

#[cfg(test)]
mod tests;
