//! What routing expected of the accounts it compared, and how that turned
//! out.
//!
//! When the daemon routes a conversation among several measured accounts
//! and the conversation starts, it records, for each window of each of
//! them, the consumption the capacity model forecast until the window
//! resets: for the account the conversation went to, its work with the
//! conversation; for the others, the work already on them. Once the window
//! has reset, the usage history says what was spent and whether the
//! allowance ran out, which scores the forecasts.
//!
//! Forecasts are filed by what they predict: one account's window in one
//! reset period, a [`Target`]. Routing often makes many forecasts of one
//! period, each from the reading and the work of its moment, and they all
//! share one outcome; so each period counts once, its forecasts weighing
//! equally within it, and a busy hour of routing doesn't outweigh a quiet
//! week. A period keeps one forecast for each of [`SLOTS`] stretches of its
//! span, for the account routed to and for those passed over, each kept one
//! standing for every forecast of its stretch; so what is kept stays spread
//! over the period as routing made it, rather than crowding toward the
//! reset, where forecasts are easiest.
//!
//! Two scores matter. Whether periods forecast at a given risk of running
//! out did so about that often ([`Calibration::bins`] and the Brier score);
//! and whether the consumption that followed fell below the forecast's
//! 10th, 50th and 90th percentiles about 10%, 50% and 90% of the time
//! ([`Calibration::below`]). Readings are rounded and a window that ran out
//! hides how much more would have been spent, so an outcome is the range
//! it could have been, and counts toward a percentile by how much of that
//! range lies below it. What was spent between the last reading and the
//! reset is unknown, so the range also extends by what the forecast
//! expected of that stretch. A forecast of under [`SMALL_FORECAST`] says
//! less about the percentiles than the rounding of the readings blurs, so
//! it counts toward the risk and the means but not toward the percentiles.
//! Conversations routed to the account after a
//! forecast spend from the same window without having been part of it, so
//! consumption above the forecast is expected where work keeps arriving.
//!
//! The file is bounded like the usage history: periods that reset longer
//! than [`RETENTION_MS`] ago are dropped, at most [`MAX_TARGETS`] periods
//! of at most [`MAX_FORECASTS`] kept forecasts each are kept, and a file larger
//! than [`MAX_BYTES`] is not read. Only the daemon writes it, from the
//! thread that also records the workload, never while routing.

#[cfg(any(feature = "host", test))]
use std::io::{self, Write};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    WindowKind,
    capacity::{self, Demand},
    history::{self, Point, UsageHistory},
    routing::ScoredWindow,
    workload,
};

pub const FILE_NAME: &str = "account-routing-forecasts.bin";
const VERSION: u32 = 1;
/// How long a period is kept after its reset, matching the usage history
/// it is scored against.
pub const RETENTION_MS: u64 = super::history::RETENTION * 1_000;
/// The most periods kept; past this, those that reset earliest go. A dozen
/// accounts each with a five-hour and a weekly window need under a
/// thousand over [`RETENTION_MS`].
pub const MAX_TARGETS: usize = 2_048;
/// The stretches a period is divided into, each keeping one forecast for
/// the account routed to and one for those passed over.
pub const SLOTS: u64 = 24;
/// The most forecasts kept of one period.
pub const MAX_FORECASTS: usize = 2 * SLOTS as usize;
/// Larger than any file this writes at its bounds (about 3 MB), so a larger
/// file is not one cagents wrote.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// A period is scored only where its window was read within this long
/// before its reset, in milliseconds, or within its span divided by
/// [`LAST_READING_SHARE`] where that is longer: what was spent after the
/// last reading is unknown. The same rule holds for a window that ran out,
/// so that running out doesn't make a period likelier to be scored.
const LAST_READING_MS: u64 = 30 * 60_000;
const LAST_READING_SHARE: u64 = 20;
/// How far a consumption taken from two readings may be from the truth,
/// as a fraction of the window: providers round each to a percent.
const READING_ERROR: f64 = 0.01;
/// The expected consumption, as a fraction of the window, below which a
/// forecast is left out of the percentiles: within twice the rounding of
/// the readings, any forecast would look calibrated.
pub const SMALL_FORECAST: f64 = 2.0 * READING_ERROR;
const PPM: f64 = 1_000_000.0;
/// Shares of the window, in ten-thousandths, as the usage history files
/// them.
const FULL: u32 = 10_000;

/// The first two moments of a forecast consumption, in millionths of the
/// window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moments {
    pub mean_ppm: u32,
    pub sd_ppm: u32,
}

impl Moments {
    pub fn new(demand: Demand) -> Self {
        Self {
            mean_ppm: ppm(demand.mean),
            sd_ppm: ppm(demand.variance.max(0.0).sqrt()),
        }
    }

    pub fn demand(&self) -> Demand {
        let sd = f64::from(self.sd_ppm) / PPM;
        Demand {
            mean: f64::from(self.mean_ppm) / PPM,
            variance: sd * sd,
        }
    }
}

/// `value`, a fraction of the window, in millionths.
pub fn ppm(value: f64) -> u32 {
    (value.max(0.0) * PPM).round().min(f64::from(u32::MAX)) as u32
}

/// What the capacity model expected of one window of an account it
/// compared, until the window resets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowForecast {
    /// The provider's key for the window, as the usage history files it.
    pub key: String,
    pub window: ScoredWindow,
    /// How long one period of the window lasts, in milliseconds.
    pub span_ms: u64,
    /// What the reading forecast from said was left, in millionths.
    pub remaining_ppm: u32,
    /// Unix milliseconds of that reading.
    pub observed_at: u64,
    pub reset_ms: Option<u64>,
    /// What was expected to be spent from the reading to the reset by the
    /// work already on the account.
    pub committed: Moments,
    /// The same with the proposed conversation.
    pub with_proposed: Moments,
}

/// One routing decision, until the conversation it placed starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Unix milliseconds.
    pub at: u64,
    /// The conversation runs without someone replying between turns.
    pub autonomous: bool,
    pub accounts: Vec<Prediction>,
}

/// What a decision expected of one account it compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prediction {
    /// The account's cache key, as the usage history files it.
    pub key: String,
    /// Whether the conversation went to it.
    pub chosen: bool,
    pub windows: Vec<WindowForecast>,
}

/// One account's window in one reset period, and what was forecast of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// The account's cache key.
    pub account: String,
    /// The provider's key for the window.
    pub window_key: String,
    pub window: ScoredWindow,
    pub span_ms: u64,
    /// Unix milliseconds of the reset that ends the period.
    pub reset_ms: u64,
    /// Oldest first.
    pub forecasts: Vec<Forecast>,
}

/// One forecast of a period.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forecast {
    /// Unix milliseconds of the decision.
    pub at: u64,
    /// Unix milliseconds of the reading it forecast from, and what that
    /// said was left, in millionths.
    pub observed_at: u64,
    pub remaining_ppm: u32,
    /// What was expected to be spent from the reading to the reset: with
    /// the conversation where it was routed here, without it otherwise.
    pub expected: Moments,
    /// Whether the conversation was routed to this account.
    pub routed: bool,
    pub autonomous: bool,
    /// How many forecasts of its stretch of the period this one stands
    /// for: it was chosen among them evenly.
    pub stands_for: u32,
}

impl Forecast {
    pub fn remaining(&self) -> f64 {
        f64::from(self.remaining_ppm) / PPM
    }
}

/// Every recorded period.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Forecasts {
    version: u32,
    pub targets: Vec<Target>,
}

impl Forecasts {
    /// Files the forecasts of `decisions` by period and forgets what is
    /// past the bounds as of `now`, Unix milliseconds. A window with no
    /// known reset can't be scored and isn't kept.
    pub fn record(&mut self, decisions: impl IntoIterator<Item = Decision>, now: u64) {
        for decision in decisions {
            for prediction in decision.accounts {
                for window in prediction.windows {
                    let Some(reset_ms) = window.reset_ms else {
                        continue;
                    };
                    let forecast = Forecast {
                        at: decision.at,
                        observed_at: window.observed_at,
                        remaining_ppm: window.remaining_ppm,
                        expected: if prediction.chosen {
                            window.with_proposed
                        } else {
                            window.committed
                        },
                        routed: prediction.chosen,
                        autonomous: decision.autonomous,
                        stands_for: 1,
                    };
                    let tolerance = super::RESET_TOLERANCE * 1_000;
                    let index = self.targets.iter().position(|target| {
                        target.account == prediction.key
                            && target.window_key == window.key
                            && target.reset_ms.abs_diff(reset_ms) <= tolerance
                    });
                    let target = match index {
                        Some(index) => &mut self.targets[index],
                        None => {
                            self.targets.push(Target {
                                account: prediction.key.clone(),
                                window_key: window.key,
                                window: window.window,
                                span_ms: window.span_ms,
                                reset_ms,
                                forecasts: Vec::new(),
                            });
                            self.targets.last_mut().expect("just pushed")
                        }
                    };
                    target.add(forecast);
                }
            }
        }
        self.prune(now);
    }

    /// Forgets periods that reset longer than [`RETENTION_MS`] before
    /// `now`, and those that reset earliest past [`MAX_TARGETS`]. Returns
    /// whether anything changed.
    pub fn prune(&mut self, now: u64) -> bool {
        let before = self.targets.len();
        let oldest = now.saturating_sub(RETENTION_MS);
        self.targets.retain(|target| target.reset_ms >= oldest);
        if self.targets.len() > MAX_TARGETS {
            self.targets.sort_by_key(|target| target.reset_ms);
            let excess = self.targets.len() - MAX_TARGETS;
            self.targets.drain(..excess);
        }
        self.targets.len() != before
    }
}

impl Target {
    /// Which of the period's [`SLOTS`] stretches `at` falls in; a moment
    /// before the period, as a clock set back may give, falls in the first.
    fn slot(&self, at: u64) -> u64 {
        let span = self.span_ms.max(1);
        let start = self.reset_ms.saturating_sub(span);
        let into = at.saturating_sub(start).min(span - 1);
        u64::try_from(u128::from(into) * u128::from(SLOTS) / u128::from(span)).unwrap_or(SLOTS - 1)
    }

    /// Keeps `forecast`, or counts it toward the one kept for its stretch
    /// and kind, which it replaces with a chance of one in the count: so
    /// each forecast of a stretch is equally likely to be the one kept.
    fn add(&mut self, forecast: Forecast) {
        let slot = self.slot(forecast.at);
        let kept = self
            .forecasts
            .iter()
            .position(|kept| kept.routed == forecast.routed && self.slot(kept.at) == slot);
        let Some(index) = kept else {
            let at = self
                .forecasts
                .partition_point(|kept| kept.at <= forecast.at);
            self.forecasts.insert(at, forecast);
            return;
        };
        let count = self.forecasts[index].stands_for.saturating_add(1);
        if draw(&forecast).is_multiple_of(u64::from(count)) {
            self.forecasts.remove(index);
            let at = self
                .forecasts
                .partition_point(|kept| kept.at <= forecast.at);
            self.forecasts.insert(
                at,
                Forecast {
                    stands_for: count,
                    ..forecast
                },
            );
        } else {
            self.forecasts[index].stands_for = count;
        }
    }
}

/// A number drawn from `forecast`, evenly spread and the same each time,
/// so that recording the same forecasts keeps the same ones.
fn draw(forecast: &Forecast) -> u64 {
    // SplitMix64's finalizer.
    let mut value = forecast
        .at
        .wrapping_add(forecast.observed_at.rotate_left(29))
        .wrapping_add(u64::from(forecast.expected.mean_ppm).rotate_left(47))
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// How one period turned out, and each of its forecasts.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The account's cache key, and the window's.
    pub account: String,
    pub window_key: String,
    pub window: ScoredWindow,
    pub reset_ms: u64,
    pub exhausted: bool,
    pub forecasts: Vec<Scored>,
}

/// One forecast of a period, beside what followed.
#[derive(Debug, Clone, PartialEq)]
pub struct Scored {
    pub forecast: Forecast,
    /// The forecast probability of running out before the reset.
    pub risk: f64,
    /// What was spent from the forecast's reading to the last reading
    /// before the reset; for a window that ran out, the allowance that
    /// was left.
    pub consumed: f64,
    /// Where the outcome fell in the forecast distribution: the range of
    /// cumulative probabilities that what was spent could have had, given
    /// the readings' rounding and, for a window that ran out, everything
    /// above what was left.
    pub percentiles: (f64, f64),
}

impl Scored {
    /// How much of this outcome lies below the forecast's percentile `p`.
    fn below(&self, p: f64) -> f64 {
        let (low, high) = self.percentiles;
        if high - low < 1e-12 {
            f64::from(u8::from(low < p))
        } else {
            ((p - low) / (high - low)).clamp(0.0, 1.0)
        }
    }
}

/// Forecasts scored against what followed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scores {
    pub outcomes: Vec<Outcome>,
    /// Periods whose window hasn't reset.
    pub pending: u32,
    /// Periods that reset without a reading close enough to the reset to
    /// tell what they came to.
    pub unscorable: u32,
}

/// Scores every period in `forecasts` whose window has reset by `now`,
/// Unix milliseconds, against `history`.
pub fn score(forecasts: &Forecasts, history: &UsageHistory, now: u64) -> Scores {
    let mut scores = Scores::default();
    for target in &forecasts.targets {
        if target.reset_ms > now {
            scores.pending += 1;
            continue;
        }
        let points = history
            .accounts
            .get(&target.account)
            .and_then(|account| account.windows.get(&target.window_key))
            .map(|series| period(&series.points, target))
            .unwrap_or_default();
        let Some(last) = points.last() else {
            scores.unscorable += 1;
            continue;
        };
        let allowed = (target.span_ms / LAST_READING_SHARE).max(LAST_READING_MS);
        if target
            .reset_ms
            .saturating_sub(last.until.saturating_mul(1_000))
            > allowed
        {
            scores.unscorable += 1;
            continue;
        }
        let used = f64::from(last.used) / f64::from(FULL);
        let unread_ms = target
            .reset_ms
            .saturating_sub(last.until.saturating_mul(1_000));
        let exhausted = points.iter().any(|point| point.used >= FULL);
        let scored = target
            .forecasts
            .iter()
            .map(|forecast| {
                let expected = forecast.expected.demand();
                let remaining = forecast.remaining();
                // The probability of spending less than `amount`. Nothing
                // can be spent below zero.
                let below = |amount: f64| {
                    if amount <= 0.0 {
                        0.0
                    } else {
                        1.0 - expected.exceeds(amount)
                    }
                };
                let (consumed, percentiles) = if exhausted {
                    (remaining, (below(remaining), 1.0))
                } else {
                    let consumed = (used - (1.0 - remaining)).max(0.0);
                    // What the forecast expected of the stretch after the
                    // last reading, spread evenly to the reset.
                    let horizon = forecast_horizon(target.reset_ms, forecast.observed_at);
                    let unread = expected.mean * (unread_ms as f64 / horizon).min(1.0);
                    let high = (consumed + READING_ERROR + unread).min(remaining);
                    (consumed, (below(consumed - READING_ERROR), below(high)))
                };
                Scored {
                    forecast: *forecast,
                    risk: expected.exceeds(remaining),
                    consumed,
                    percentiles,
                }
            })
            .collect();
        scores.outcomes.push(Outcome {
            account: target.account.clone(),
            window_key: target.window_key.clone(),
            window: target.window,
            reset_ms: target.reset_ms,
            exhausted,
            forecasts: scored,
        });
    }
    scores
}

/// How long a forecast made from a reading at `observed_at` looked ahead,
/// in milliseconds; never zero.
fn forecast_horizon(reset_ms: u64, observed_at: u64) -> f64 {
    reset_ms.saturating_sub(observed_at).max(1) as f64
}

/// The readings of `target`'s period from its first forecast's reading on.
fn period<'a>(points: &'a [Point], target: &Target) -> Vec<&'a Point> {
    let Some(first) = target
        .forecasts
        .iter()
        .map(|forecast| forecast.observed_at)
        .min()
    else {
        return Vec::new();
    };
    let reset_secs = i64::try_from(target.reset_ms / 1_000).unwrap_or(i64::MAX);
    points
        .iter()
        .filter(|point| {
            point
                .resets_at
                .is_some_and(|resets_at| resets_at.abs_diff(reset_secs) <= super::RESET_TOLERANCE)
                && point.until >= first / 1_000
                && point.from.saturating_mul(1_000) <= target.reset_ms
        })
        .collect()
}

/// How well a set of forecasts matched what followed. Each period counts
/// once: its forecasts share its weight.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Calibration {
    /// Periods scored, and how many of them ran out.
    pub periods: u32,
    pub exhausted: u32,
    /// Forecasts scored.
    pub forecasts: u32,
    /// The mean squared difference between the forecast risk and whether
    /// the window ran out: 0 is perfect, and always forecasting the
    /// observed frequency scores that frequency times its complement.
    /// `None` with nothing scored.
    pub brier: Option<f64>,
    pub bins: Vec<Bin>,
    /// The mean forecast consumption and what was spent, in fractions of
    /// the window.
    pub mean_expected: Option<f64>,
    pub mean_consumed: Option<f64>,
    /// The share of outcomes below the forecast's 10th, 50th and 90th
    /// percentiles, which a calibrated forecast puts near 0.1, 0.5 and 0.9.
    pub below: Option<[f64; 3]>,
}

/// The forecasts whose risk fell in `from..to`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Bin {
    pub from: f64,
    pub to: f64,
    pub forecasts: u32,
    /// The periods' weight in the bin.
    pub weight: f64,
    /// The weighted mean forecast risk, and the weighted share that ran
    /// out.
    pub expected: f64,
    pub ran_out: f64,
}

const BIN_EDGES: [f64; 6] = [0.0, 0.05, 0.10, 0.25, 0.50, 1.0];
const PERCENTILES: [f64; 3] = [0.1, 0.5, 0.9];

impl Calibration {
    /// Calibration of the forecasts of `outcomes` that `include` accepts.
    pub fn new<'a>(
        outcomes: impl IntoIterator<Item = &'a Outcome>,
        include: impl Fn(&Scored) -> bool,
    ) -> Self {
        let mut bins: Vec<Bin> = BIN_EDGES
            .windows(2)
            .map(|edges| Bin {
                from: edges[0],
                to: edges[1],
                ..Bin::default()
            })
            .collect();
        let (mut periods, mut exhausted, mut forecasts) = (0u32, 0u32, 0u32);
        let (mut brier, mut expected, mut consumed) = (0.0, 0.0, 0.0);
        let (mut below, mut below_weight) = ([0.0; 3], 0.0);
        for outcome in outcomes {
            let included: Vec<&Scored> = outcome
                .forecasts
                .iter()
                .filter(|scored| include(scored))
                .collect();
            if included.is_empty() {
                continue;
            }
            periods += 1;
            exhausted += u32::from(outcome.exhausted);
            let total: f64 = included
                .iter()
                .map(|scored| f64::from(scored.forecast.stands_for.max(1)))
                .sum();
            let happened = f64::from(u8::from(outcome.exhausted));
            for scored in included {
                let stands_for = scored.forecast.stands_for.max(1);
                let weight = f64::from(stands_for) / total;
                forecasts = forecasts.saturating_add(stands_for);
                brier += weight * (scored.risk - happened).powi(2);
                expected += weight * f64::from(scored.forecast.expected.mean_ppm) / PPM;
                consumed += weight * scored.consumed;
                let bin = bins
                    .iter_mut()
                    .rev()
                    .find(|bin| scored.risk >= bin.from)
                    .expect("the first bin starts at zero");
                bin.forecasts = bin.forecasts.saturating_add(stands_for);
                bin.weight += weight;
                bin.expected += weight * scored.risk;
                bin.ran_out += weight * happened;
                if f64::from(scored.forecast.expected.mean_ppm) / PPM >= SMALL_FORECAST {
                    below_weight += weight;
                    for (share, p) in below.iter_mut().zip(PERCENTILES) {
                        *share += weight * scored.below(p);
                    }
                }
            }
        }
        for bin in &mut bins {
            if bin.weight > 0.0 {
                bin.expected /= bin.weight;
                bin.ran_out /= bin.weight;
            }
        }
        let count = f64::from(periods);
        let mean = |total: f64| (periods != 0).then(|| total / count);
        Self {
            periods,
            exhausted,
            forecasts,
            brier: mean(brier),
            bins,
            mean_expected: mean(expected),
            mean_consumed: mean(consumed),
            below: (below_weight > 0.0).then(|| below.map(|share| share / below_weight)),
        }
    }
}

/// What the recorded forecasts and the learned rates say, for a person to
/// read.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    /// When the earliest kept forecast was made, in Unix milliseconds.
    pub since: Option<u64>,
    /// Forecasts kept.
    pub forecasts: u32,
    /// Periods whose window hasn't reset yet.
    pub pending: u32,
    /// Periods that reset without a reading close enough to the reset.
    pub unscorable: u32,
    /// Every scored forecast.
    pub overall: Calibration,
    /// Only forecasts for accounts conversations were routed to, which
    /// include those conversations.
    pub routed: Calibration,
    pub windows: Vec<WindowReport>,
    pub rates: Vec<LearnedRate>,
}

/// How one account's window was forecast.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowReport {
    /// The account's cache key.
    pub account: String,
    pub window_key: String,
    /// What the provider calls the window.
    pub label: String,
    pub calibration: Calibration,
}

/// The rate routing assumes for one account's window: the prior, updated
/// by what was measured.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LearnedRate {
    /// The account's cache key.
    pub account: String,
    pub window_key: String,
    pub label: String,
    /// What one working conversation spends per hour, in fractions of the
    /// window, before and after learning.
    pub prior_per_hour: f64,
    pub learned_per_hour: f64,
    /// The conversation-hours of work measured against it.
    pub work_hours: f64,
    /// What use outside cagents spends per hour.
    pub background_per_hour: f64,
}

impl Report {
    /// [`Self::read`] for the running installation's usage cache, or `None`
    /// where the platform offers no cache directory.
    pub fn installation(now: u64) -> Option<Self> {
        let dirs = crate::instance::project_dirs()?;
        Some(Self::read(dirs.cache_dir(), now))
    }

    /// Reads the files beside the usage cache in `directory` and scores
    /// them as of `now`, Unix milliseconds.
    pub fn read(directory: &Path, now: u64) -> Self {
        let forecasts = read(&path(directory));
        let mut usage = history::read(&history::path(directory));
        usage.hide_future(now);
        let mut measured = workload::read(&workload::path(directory));
        measured.hide_future(now);
        let evidence = capacity::learning::evidence(
            &usage,
            &measured,
            capacity::Behavior::default().subagent_load,
            now,
        );
        Self::new(&forecasts, &usage, &evidence, now)
    }

    pub fn new(
        forecasts: &Forecasts,
        history: &UsageHistory,
        evidence: &BTreeMap<String, capacity::learning::AccountEvidence>,
        now: u64,
    ) -> Self {
        let Scores {
            outcomes,
            pending,
            unscorable,
        } = score(forecasts, history, now);
        let label = |account: &str, window: &str| {
            history
                .accounts
                .get(account)
                .and_then(|account| account.windows.get(window))
                .map(|window| window.label.clone())
                .unwrap_or_else(|| window.to_owned())
        };
        let mut by_window: BTreeMap<(&str, &str), Vec<&Outcome>> = BTreeMap::new();
        for outcome in &outcomes {
            by_window
                .entry((&outcome.account, &outcome.window_key))
                .or_default()
                .push(outcome);
        }
        let windows = by_window
            .into_iter()
            .map(|((account, window_key), outcomes)| WindowReport {
                account: account.to_owned(),
                window_key: window_key.to_owned(),
                label: label(account, window_key),
                calibration: Calibration::new(outcomes, |_| true),
            })
            .collect();
        let rates = evidence
            .iter()
            .flat_map(|(account, windows)| {
                windows.iter().filter_map(|(window_key, evidence)| {
                    let described = history.accounts.get(account)?.windows.get(window_key)?;
                    let span = described.span_secs.or(match described.kind {
                        WindowKind::Session => Some(5 * 3_600),
                        WindowKind::Weekly => Some(7 * 86_400),
                        WindowKind::Scoped | WindowKind::Other => None,
                    })?;
                    let prior = capacity::Rate::prior(span.saturating_mul(1_000));
                    Some(LearnedRate {
                        account: account.clone(),
                        window_key: window_key.clone(),
                        label: described.label.clone(),
                        prior_per_hour: prior.per_hour,
                        learned_per_hour: evidence.rate(prior).per_hour,
                        work_hours: evidence.work_hours,
                        background_per_hour: evidence.background_per_hour(),
                    })
                })
            })
            .collect();
        let kept = forecasts
            .targets
            .iter()
            .flat_map(|target| &target.forecasts);
        Self {
            since: kept.clone().map(|forecast| forecast.at).min(),
            forecasts: kept.fold(0u32, |count, forecast| {
                count.saturating_add(forecast.stands_for.max(1))
            }),
            pending,
            unscorable,
            overall: Calibration::new(&outcomes, |_| true),
            routed: Calibration::new(&outcomes, |scored| scored.forecast.routed),
            windows,
            rates,
        }
    }
}

/// The forecasts file beside the usage cache in `directory`.
pub fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

/// Reads the forecasts file. A missing, oversized, damaged or other-version
/// file reads as empty.
pub fn read(path: &Path) -> Forecasts {
    let read = || -> Option<Forecasts> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_BYTES).read_to_end(&mut bytes).ok()?;
        let forecasts: Forecasts = postcard::from_bytes(&bytes).ok()?;
        (forecasts.version == VERSION).then_some(forecasts)
    };
    read().unwrap_or_default()
}

#[cfg(any(feature = "host", test))]
/// Replaces the forecasts file whole, through a private temporary sibling,
/// unsynced like the usage history.
pub(super) fn write(directory: &Path, forecasts: &mut Forecasts) -> io::Result<()> {
    forecasts.version = VERSION;
    let bytes = postcard::to_allocvec(forecasts).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the routing forecasts are too large; the existing ones were preserved",
        ));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".account-routing-forecasts.")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .tempfile_in(directory)?;
    temporary.write_all(&bytes)?;
    temporary
        .persist(path(directory))
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests;
