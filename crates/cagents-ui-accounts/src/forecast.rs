//! How fast each account's allowance drains, and when it runs out or resets.
//!
//! The pace comes from the usage history the shared cache keeps
//! ([`cagents::account::history`]): the use a window gained over a trailing
//! span, divided by the time that span covers. Usage is bursty, since people
//! sleep and agents idle, so the central estimate uses a middle span (a day
//! for a weekly window, an hour for a session) rather than the latest burst,
//! and the spread across a short, middle and long span is kept as the range a
//! forecast states. A span counts only when the history covers at least half
//! of it with at least three readings, and the shortest span only ever
//! widens the range: a few busy hours projected across a week would be
//! alarmist. Without the middle or longest span, there is no forecast at all
//! rather than a confident one from a burst.
//!
//! Everything here is pure arithmetic over readings, computed when the
//! readings change, never while drawing.

use cagents::account::{
    RESET_TOLERANCE, UsageWindow, WindowKind,
    history::{GAP, Point, WindowHistory},
};

const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;
/// The fewest readings a span needs before its pace counts.
const MIN_READINGS: usize = 3;
/// Below this, in fraction per second, an allowance is not being drawn on
/// at all: under a hundredth of a percent a day.
const IDLE_PACE: f64 = 1e-4 / DAY as f64;

/// The trailing spans a window's pace is measured over, shortest first.
pub fn spans(kind: WindowKind) -> [u64; 3] {
    match kind {
        WindowKind::Session => [HOUR / 2, HOUR, 2 * HOUR],
        _ => [6 * HOUR, DAY, 3 * DAY],
    }
}

/// How long a window is, where the provider did not say.
pub fn default_span(kind: WindowKind) -> u64 {
    match kind {
        WindowKind::Session => 5 * HOUR,
        _ => WEEK,
    }
}

/// The shortest period a window is drawn with. The provider names the length,
/// and a chart marks every reset it spans: a one-second window would ask for
/// millions of them, holding the window until they were all placed.
const SHORTEST_PERIOD: u64 = HOUR;

/// How fast a window's use grows, in fraction of the window per second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pace {
    /// The history covers too little for any span: `covered` of the
    /// `needed` seconds of the middle span.
    Unknown { covered: u64, needed: u64 },
    /// Only the middle or longest span qualified: a central figure with no
    /// range.
    Rough(f64),
    /// The middle or longest span qualified, and another with it: the
    /// middle (or longest) one's figure, and the slowest and fastest of
    /// them.
    Estimated { central: f64, slow: f64, fast: f64 },
}

impl Pace {
    pub fn central(&self) -> Option<f64> {
        match *self {
            Self::Unknown { .. } => None,
            Self::Rough(pace) => Some(pace),
            Self::Estimated { central, .. } => Some(central),
        }
    }

    /// The fastest plausible pace, the central one when there is no range.
    pub fn fast(&self) -> Option<f64> {
        match *self {
            Self::Estimated { fast, .. } => Some(fast),
            _ => self.central(),
        }
    }

    /// The slowest plausible pace, the central one when there is no range.
    pub fn slow(&self) -> Option<f64> {
        match *self {
            Self::Estimated { slow, .. } => Some(slow),
            _ => self.central(),
        }
    }

    /// The slowest, central and fastest pace, or for an unknown pace, how
    /// much of the history it needs it has.
    fn range(&self) -> Result<(f64, f64, f64), (u64, u64)> {
        match *self {
            Self::Unknown { covered, needed } => Err((covered, needed)),
            Self::Rough(pace) => Ok((pace, pace, pace)),
            Self::Estimated {
                central,
                slow,
                fast,
            } => Ok((slow, central, fast)),
        }
    }
}

/// One reading: when, the fraction used, and the reset it was due at.
#[derive(Debug, Clone, Copy)]
struct Reading {
    at: u64,
    used: f64,
    resets_at: Option<i64>,
}

fn readings(points: &[Point]) -> Vec<Reading> {
    let mut readings = Vec::with_capacity(points.len() * 2);
    for point in points {
        let reading = |at| Reading {
            at,
            used: f64::from(point.used()),
            resets_at: point.resets_at,
        };
        // A run held its figure through readings at most a gap apart, so
        // it stands for one at least every gap between its ends: a flat
        // stretch is as well observed as a busy one.
        readings.extend((point.from..point.until).step_by(GAP as usize).map(reading));
        readings.push(reading(point.until));
    }
    readings
}

/// The use gained from `earlier` to `later`. A reset between them started
/// the window again from nothing, so all of `later`'s use is new; a drop
/// with no reset passed is a provider correcting itself, and gains nothing.
fn gained(earlier: &Reading, later: &Reading) -> f64 {
    let reset_passed = earlier.resets_at.is_some_and(|reset| {
        reset <= later.at as i64 + RESET_TOLERANCE as i64
            && later
                .resets_at
                .is_none_or(|next| next.abs_diff(reset) > RESET_TOLERANCE)
    });
    if reset_passed {
        later.used
    } else {
        (later.used - earlier.used).max(0.0)
    }
}

/// The pace over the `span` seconds before the latest reading, and how many
/// of those seconds the readings cover.
fn span_pace(readings: &[Reading], span: u64) -> (Option<f64>, u64) {
    let Some(latest) = readings.last() else {
        return (None, 0);
    };
    let start = latest.at.saturating_sub(span);
    let first = readings.partition_point(|reading| reading.at < start);
    let inside = &readings[first..];
    let covered = latest.at - inside.first().map_or(latest.at, |reading| reading.at);
    if inside.len() < MIN_READINGS || covered < span / 2 || covered == 0 {
        return (None, covered);
    }
    let gained: f64 = inside
        .windows(2)
        .map(|pair| gained(&pair[0], &pair[1]))
        .sum();
    (Some(gained / covered as f64), covered)
}

/// How fast the window `series` records is drawn on.
pub fn pace(series: &WindowHistory) -> Pace {
    let readings = readings(&series.points);
    let spans = spans(series.kind);
    let measured = spans.map(|span| span_pace(&readings, span));
    let qualified: Vec<f64> = measured.iter().filter_map(|(pace, _)| *pace).collect();
    // The shortest span alone is a burst, not a pace.
    let central = measured[1].0.or(measured[2].0);
    match (central, qualified.len()) {
        (None, _) => Pace::Unknown {
            covered: measured
                .iter()
                .map(|(_, covered)| *covered)
                .max()
                .unwrap_or(0),
            needed: spans[1] / 2,
        },
        (Some(pace), 1) => Pace::Rough(pace),
        (Some(central), _) => Pace::Estimated {
            central,
            slow: qualified.iter().copied().fold(f64::INFINITY, f64::min),
            fast: qualified.iter().copied().fold(0.0, f64::max),
        },
    }
}

/// What a window's reading and pace say about the rest of its period.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    /// The reading is too old to project from.
    Stale,
    /// Too little history for a pace.
    Unknown { covered: u64, needed: u64 },
    /// Nothing is left; it comes back at the reset, where known.
    Exhausted { resets_at: Option<u64> },
    /// Even the fastest plausible pace leaves some at the reset, at
    /// `resets_at` where known and within one period otherwise.
    LastsUntilReset { resets_at: Option<u64> },
    /// Not being drawn on even at the fastest plausible pace, and no reset
    /// is known.
    Idle,
    /// The central pace runs it out before the reset: at about `at`, from
    /// `earliest` at the fastest pace to `latest` at the slowest, or `None`
    /// when the slowest lasts until the reset.
    RunsOut {
        at: u64,
        earliest: u64,
        latest: Option<u64>,
        resets_at: Option<u64>,
    },
    /// The central pace lasts until the reset, but the fastest does not:
    /// that runs it out at `earliest`.
    MayRunOut {
        earliest: u64,
        resets_at: Option<u64>,
    },
}

/// A window's reading, pace and verdict, with what projecting it needs.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowForecast {
    pub kind: WindowKind,
    /// The fraction left at the reading.
    pub left: f64,
    /// Unix seconds of the reading.
    pub observed_at: u64,
    /// Unix seconds of the next reset, where known.
    pub resets_at: Option<u64>,
    /// How long one period of the window is, in seconds.
    pub period: u64,
    pub pace: Pace,
    pub verdict: Verdict,
}

/// When something with `left` at `from` runs out at `pace`, if it does.
fn runs_out(left: f64, from: u64, pace: f64) -> Option<u64> {
    (pace > IDLE_PACE).then(|| from.saturating_add((left / pace).ceil() as u64))
}

impl WindowForecast {
    /// Forecasts `window`, read at `observed_at` (Unix seconds), from its
    /// recorded `series`, as of `now`. A reading older than `stale_after`
    /// seconds is not projected, and neither is one whose reset has since
    /// passed: it describes a period that is over.
    pub fn new(
        window: &UsageWindow,
        observed_at: u64,
        series: Option<&WindowHistory>,
        now: u64,
        stale_after: u64,
    ) -> Self {
        let left = f64::from(window.left());
        let period = window
            .span_secs
            .filter(|span| *span > 0)
            .unwrap_or_else(|| default_span(window.kind))
            .max(SHORTEST_PERIOD);
        let reported_reset = window.resets_at.and_then(|reset| u64::try_from(reset).ok());
        let resets_at = reported_reset.filter(|reset| *reset > observed_at);
        let pace = series.map_or(
            Pace::Unknown {
                covered: 0,
                needed: spans(window.kind)[1] / 2,
            },
            pace,
        );
        let verdict = if now.saturating_sub(observed_at) > stale_after
            || reported_reset.is_some_and(|reset| reset <= now)
        {
            Verdict::Stale
        } else if left <= 0.0 {
            Verdict::Exhausted { resets_at }
        } else {
            match pace.range() {
                Err((covered, needed)) => Verdict::Unknown { covered, needed },
                Ok((slow, central, fast)) => {
                    // The window resets within a period even where the
                    // provider did not say when.
                    let bound = resets_at.unwrap_or(observed_at.saturating_add(period));
                    let before_reset =
                        |pace| runs_out(left, observed_at, pace).filter(|at| *at < bound);
                    match (before_reset(central), before_reset(fast)) {
                        (Some(at), earliest) => Verdict::RunsOut {
                            at,
                            earliest: earliest.unwrap_or(at).min(at),
                            latest: before_reset(slow).map(|latest| latest.max(at)),
                            resets_at,
                        },
                        (None, Some(earliest)) => Verdict::MayRunOut {
                            earliest,
                            resets_at,
                        },
                        (None, None) if resets_at.is_none() && fast <= IDLE_PACE => Verdict::Idle,
                        (None, None) => Verdict::LastsUntilReset { resets_at },
                    }
                }
            }
        };
        Self {
            kind: window.kind,
            left,
            observed_at,
            resets_at,
            period,
            pace,
            verdict,
        }
    }

    /// Whether this forecast projects into the future at all.
    pub fn projects(&self) -> bool {
        !matches!(self.verdict, Verdict::Stale | Verdict::Unknown { .. })
    }

    /// The fraction left at `at`, at `pace`, after the reading: falling
    /// from the reading, held at nothing once spent, and full again at each
    /// reset, from which it falls at the same pace.
    pub fn left_at(&self, at: u64, pace: f64) -> f64 {
        if at <= self.observed_at {
            return self.left;
        }
        match self.resets_at {
            Some(reset) if at >= reset => {
                let since = (at - reset) % self.period;
                (1.0 - pace * since as f64).max(0.0)
            }
            _ => (self.left - pace * (at - self.observed_at) as f64).max(0.0),
        }
    }
}

/// What a provider's accounts have left together.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolForecast {
    /// The mean fraction left across measured accounts.
    pub left: f64,
    /// How many accounts the pool measures, and how many it could not.
    pub measured: usize,
    pub unmeasured: usize,
    pub verdict: PoolVerdict,
}

/// What a pool's projection says. Accounts are named by their index among
/// those given.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PoolVerdict {
    /// Too few accounts can be projected to say.
    Unknown,
    /// Every measured account is spent now, until the first resets.
    Spent { until: Option<u64> },
    /// Every measured account is spent at once at about `at`.
    RunsOut { at: u64 },
    /// One account is spent now, until it resets, while others have some.
    NextSpent { account: usize, until: Option<u64> },
    /// One account runs out at about `at` while others still have some.
    NextRunsOut { account: usize, at: u64 },
    /// No account runs out at the central pace, but one may at the fastest,
    /// at `earliest`.
    NextMayRunOut { account: usize, earliest: u64 },
    /// Every measured account lasts until its reset.
    Lasts,
}

impl PoolForecast {
    /// Pools the weekly forecasts of a provider's accounts: `None` for an
    /// account that is not measured. `horizon` is how far ahead, in seconds
    /// from `now`, a pool running out is looked for.
    pub fn new(accounts: &[Option<&WindowForecast>], now: u64, horizon: u64) -> Self {
        let measured: Vec<(usize, &WindowForecast)> = accounts
            .iter()
            .enumerate()
            .filter_map(|(index, forecast)| Some((index, (*forecast)?)))
            .collect();
        let unmeasured = accounts.len() - measured.len();
        let left = if measured.is_empty() {
            0.0
        } else {
            measured
                .iter()
                .map(|(_, forecast)| forecast.left)
                .sum::<f64>()
                / measured.len() as f64
        };
        let projected: Vec<_> = measured
            .iter()
            .filter(|(_, forecast)| forecast.projects())
            .collect();
        let all_projected = !projected.is_empty() && projected.len() == measured.len();
        let spent: Vec<(usize, Option<u64>)> = projected
            .iter()
            .filter_map(|(index, forecast)| match forecast.verdict {
                Verdict::Exhausted { resets_at } => Some((*index, resets_at)),
                _ => None,
            })
            .collect();
        let first = |verdict: fn(&Verdict) -> Option<u64>| {
            projected
                .iter()
                .filter_map(|(index, forecast)| Some((*index, verdict(&forecast.verdict)?)))
                .min_by_key(|(_, at)| *at)
        };
        let runs_out = first(|verdict| match *verdict {
            Verdict::RunsOut { at, .. } => Some(at),
            _ => None,
        });
        let may_run_out = first(|verdict| match *verdict {
            Verdict::MayRunOut { earliest, .. } => Some(earliest),
            _ => None,
        });
        // The pool is known to run dry only when every measured account is
        // projected.
        let all_spent_at = all_projected
            .then(|| {
                let step = (horizon / 672).max(60);
                (0..=horizon / step).map(|k| now + k * step).find(|at| {
                    projected.iter().all(|(_, forecast)| {
                        forecast.left_at(*at, forecast.pace.central().unwrap_or(0.0)) <= 0.0
                    })
                })
            })
            .flatten();
        let verdict = if all_projected && spent.len() == measured.len() {
            PoolVerdict::Spent {
                until: spent.iter().filter_map(|(_, until)| *until).min(),
            }
        } else if let Some(at) = all_spent_at {
            PoolVerdict::RunsOut { at }
        } else if let Some(&(account, until)) = spent.first() {
            PoolVerdict::NextSpent { account, until }
        } else if let Some((account, at)) = runs_out {
            PoolVerdict::NextRunsOut { account, at }
        } else if let Some((account, earliest)) = may_run_out {
            PoolVerdict::NextMayRunOut { account, earliest }
        } else if all_projected {
            PoolVerdict::Lasts
        } else {
            PoolVerdict::Unknown
        };
        Self {
            left,
            measured: measured.len(),
            unmeasured,
            verdict,
        }
    }
}

/// A pace in the reader's terms: `≈ 9% of the weekly usage limit a day`,
/// `≈ 30% of the session usage limit an hour`.
pub fn describe_pace(kind: WindowKind, pace: f64) -> String {
    let (unit, per) = match kind {
        WindowKind::Session => ("an hour", HOUR),
        _ => ("a day", DAY),
    };
    let percent = pace * per as f64 * 100.0;
    let whole = match kind {
        WindowKind::Weekly => "of the weekly usage limit",
        WindowKind::Session => "of the session usage limit",
        _ => "of the usage limit",
    };
    if percent < 0.5 {
        format!("under 1% {whole} {unit}")
    } else {
        format!("≈\u{a0}{:.0}% {whole} {unit}", percent.round())
    }
}

/// `pace` in as few words as a line beside its window's figures needs:
/// `≈ 9% a day`, or `≈ 12% an hour` for a session.
pub fn pace_rate(kind: WindowKind, pace: f64) -> String {
    let (unit, per) = match kind {
        WindowKind::Session => ("an hour", HOUR),
        _ => ("a day", DAY),
    };
    let percent = pace * per as f64 * 100.0;
    if percent < 0.5 {
        format!("under 1% {unit}")
    } else {
        format!("≈\u{a0}{:.0}% {unit}", percent.round())
    }
}

/// A moment a forecast names, as precisely as a pace can place it: `in ≈ 3
/// h` or `in ≈ 40 min` within a day, a day and its part beyond: `Mon
/// evening`.
pub fn approximate_moment(at: u64, now: u64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let ahead = at.saturating_sub(now);
    if ahead < HOUR {
        return format!("in ≈\u{a0}{}\u{a0}min", (ahead / 60).max(1));
    }
    if ahead < DAY {
        return format!("in ≈\u{a0}{}\u{a0}h", (ahead + HOUR / 2) / HOUR);
    }
    let Some(moment) = cagents::chat::local_time(at as i64) else {
        return format!("in ≈\u{a0}{}\u{a0}days", (ahead + DAY / 2) / DAY);
    };
    let part = match moment.hour {
        5..=11 => "morning",
        12..=16 => "afternoon",
        17..=21 => "evening",
        _ => "night",
    };
    // The small hours belong to the night before: Tue 01:00 is Mon night.
    let weekday = if moment.hour < 5 {
        (moment.weekday + 6) % 7
    } else {
        moment.weekday
    };
    format!("{} {part}", WEEKDAYS[weekday])
}

pub mod chart;

#[cfg(test)]
mod tests;
