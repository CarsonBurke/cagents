//! What each routing decision expected of the accounts it compared, and how
//! that turned out.
//!
//! When the daemon routes a conversation among several measured accounts, it
//! records, for each window of each of them, the consumption the capacity
//! model forecast until the window resets: for the chosen account, its work
//! with the new conversation; for the others, the work already on them. Once
//! the window has reset, the usage history says what was actually spent and
//! whether the allowance ran out, which scores the forecast.
//!
//! Two scores matter. Whether accounts said to be at a given risk of running
//! out did so about that often ([`Calibration::bins`], and its Brier score);
//! and whether the consumption that followed fell below the forecast's 10th,
//! 50th and 90th percentiles about 10%, 50% and 90% of the time
//! ([`Calibration::below`]). Conversations routed to the account after the
//! decision spend from the same window but were not part of the forecast, so
//! consumption above it is expected where work keeps arriving; the scores
//! say how much.
//!
//! The file is bounded like the usage history: decisions older than
//! [`RETENTION_MS`] are dropped, at most [`MAX_DECISIONS`] are kept, and a
//! file larger than [`MAX_BYTES`] is not read. Only the daemon writes it,
//! from the thread that also records the workload, never while routing.

#[cfg(any(feature = "host", test))]
use std::io::{self, Write};
use std::{
    collections::{BTreeMap, BTreeSet},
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
/// How long a decision is kept, matching the usage history it is scored
/// against: a weekly window decided on today resolves within a week.
pub const RETENTION_MS: u64 = super::history::RETENTION * 1_000;
/// The most decisions kept; past this, the oldest go.
pub const MAX_DECISIONS: usize = 4_096;
/// Larger than any file this writes at its bounds, so a larger file is not
/// one cagents wrote.
const MAX_BYTES: u64 = 8 * 1024 * 1024;
/// A forecast whose window did not run out is scored only where it was
/// last read within this long of its reset, in milliseconds, or within
/// the forecast's horizon divided by [`LAST_READING_SHARE`] where that is
/// longer: what was spent after the last reading is unknown.
const LAST_READING_MS: u64 = 30 * 60_000;
const LAST_READING_SHARE: u64 = 20;
const PPM: f64 = 1_000_000.0;

/// The first two moments of a forecast consumption, in millionths of the
/// window.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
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

fn ppm(value: f64) -> u32 {
    (value.max(0.0) * PPM).round().min(f64::from(u32::MAX)) as u32
}

/// What the capacity model expected of one window, until it resets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowForecast {
    /// The provider's key for the window, as the usage history files it.
    pub key: String,
    pub window: ScoredWindow,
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
    /// The rate of one working conversation it assumed, in millionths of the
    /// window per hour: learned, or the prior.
    pub rate_ppm_per_hour: u32,
}

impl WindowForecast {
    pub fn remaining(&self) -> f64 {
        f64::from(self.remaining_ppm) / PPM
    }

    /// `value`, a fraction of the window, in millionths.
    pub fn ppm(value: f64) -> u32 {
        ppm(value)
    }
}

/// One routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Unix milliseconds.
    pub at: u64,
    /// The conversation runs without someone replying between turns.
    pub autonomous: bool,
    pub accounts: Vec<Prediction>,
}

/// What a decision expected of one account it compared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prediction {
    /// The account's cache key, as the usage history files it.
    pub key: String,
    /// Whether the conversation went to it.
    pub chosen: bool,
    pub windows: Vec<WindowForecast>,
}

impl Prediction {
    /// The forecast that what followed tests: with the conversation where it
    /// went, without it elsewhere.
    fn tested(&self, window: &WindowForecast) -> Demand {
        if self.chosen {
            window.with_proposed.demand()
        } else {
            window.committed.demand()
        }
    }
}

/// Every recorded decision, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Forecasts {
    version: u32,
    pub decisions: Vec<Decision>,
}

impl Forecasts {
    /// Adds `decisions` and forgets what is past the bounds as of `now`,
    /// Unix milliseconds.
    pub fn record(&mut self, decisions: impl IntoIterator<Item = Decision>, now: u64) {
        self.decisions.extend(decisions);
        self.prune(now);
    }

    /// Forgets decisions older than [`RETENTION_MS`] before `now`, and the
    /// oldest past [`MAX_DECISIONS`]. Returns whether anything changed.
    pub fn prune(&mut self, now: u64) -> bool {
        let before = self.decisions.len();
        let oldest = now.saturating_sub(RETENTION_MS);
        self.decisions.retain(|decision| decision.at >= oldest);
        let excess = self.decisions.len().saturating_sub(MAX_DECISIONS);
        self.decisions.drain(..excess);
        self.decisions.len() != before
    }
}

/// How one window's forecast turned out.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The decision's Unix milliseconds.
    pub at: u64,
    /// The account's cache key and the window's key.
    pub account: String,
    pub window_key: String,
    pub window: ScoredWindow,
    pub chosen: bool,
    pub forecast: Demand,
    pub remaining: f64,
    /// The forecast probability of running out before the reset.
    pub risk: f64,
    pub exhausted: bool,
    /// What was spent from the reading to the last reading before the
    /// reset.
    pub consumed: f64,
    /// Where `consumed` fell in the forecast distribution, from 0 to 1. A
    /// window that ran out stops counting at the allowance, so it stands
    /// halfway between the allowance's place in the distribution and the
    /// top.
    pub percentile: f64,
}

/// Forecasts scored against what followed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scores {
    pub outcomes: Vec<Outcome>,
    /// Forecasts whose window hasn't reset, has no known reset, or whose
    /// outcome no reading between the decision and the reset shows.
    pub unresolved: u32,
}

/// Scores every forecast in `forecasts` whose window has reset by `now`,
/// Unix milliseconds, against `history`.
///
/// An account passed over by several decisions from the same reading, with
/// the same work on it, carries the same forecast each time; it is scored
/// once, so that routing often doesn't count one forecast many times.
pub fn score(forecasts: &Forecasts, history: &UsageHistory, now: u64) -> Scores {
    let mut scores = Scores::default();
    let mut passed_over = BTreeSet::new();
    for decision in &forecasts.decisions {
        for prediction in &decision.accounts {
            for window in &prediction.windows {
                if !prediction.chosen
                    && !passed_over.insert((
                        &prediction.key,
                        &window.key,
                        window.observed_at,
                        window.committed,
                    ))
                {
                    continue;
                }
                let resolved = window
                    .reset_ms
                    .filter(|reset| *reset <= now)
                    .and_then(|reset| {
                        let series = history
                            .accounts
                            .get(&prediction.key)?
                            .windows
                            .get(&window.key)?;
                        resolve(&series.points, window, reset)
                    });
                let Some((exhausted, used)) = resolved else {
                    scores.unresolved += 1;
                    continue;
                };
                let forecast = prediction.tested(window);
                let remaining = window.remaining();
                let consumed = (used - (1.0 - remaining)).max(0.0);
                let below = |amount: f64| 1.0 - forecast.exceeds(amount);
                scores.outcomes.push(Outcome {
                    at: decision.at,
                    account: prediction.key.clone(),
                    window_key: window.key.clone(),
                    window: window.window,
                    chosen: prediction.chosen,
                    forecast,
                    remaining,
                    risk: forecast.exceeds(remaining),
                    exhausted,
                    consumed,
                    percentile: if exhausted {
                        (below(remaining) + 1.0) / 2.0
                    } else {
                        below(consumed)
                    },
                });
            }
        }
    }
    scores
}

/// Whether the window ran out between the reading `window` was forecast
/// from and `reset`, and the last figure read before the reset, from
/// `points`.
fn resolve(points: &[Point], window: &WindowForecast, reset: u64) -> Option<(bool, f64)> {
    let reset_secs = i64::try_from(reset / 1_000).ok()?;
    let period: Vec<&Point> = points
        .iter()
        .filter(|point| {
            point
                .resets_at
                .is_some_and(|resets_at| resets_at.abs_diff(reset_secs) <= super::RESET_TOLERANCE)
                && point.until.saturating_mul(1_000) >= window.observed_at
                && point.from.saturating_mul(1_000) <= reset
        })
        .collect();
    let last = period.last()?;
    let exhausted = period.iter().any(|point| point.used >= 10_000);
    let horizon = reset.saturating_sub(window.observed_at);
    let allowed = (horizon / LAST_READING_SHARE).max(LAST_READING_MS);
    if !exhausted && reset.saturating_sub(last.until.saturating_mul(1_000)) > allowed {
        return None;
    }
    Some((exhausted, f64::from(last.used) / 10_000.0))
}

/// How well a set of forecasts matched what followed.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Calibration {
    pub forecasts: u32,
    pub exhausted: u32,
    /// The mean squared difference between each forecast risk and whether
    /// the window ran out: 0 is perfect; always forecasting the observed
    /// frequency scores that frequency times its complement.
    pub brier: f64,
    pub bins: Vec<Bin>,
    pub mean_forecast: f64,
    pub mean_consumed: f64,
    /// The share of outcomes below the forecast's 10th, 50th and 90th
    /// percentiles, which a calibrated forecast puts near 0.1, 0.5 and 0.9.
    pub below: [f64; 3],
}

/// Forecasts whose risk fell in `from..to`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Bin {
    pub from: f64,
    pub to: f64,
    pub forecasts: u32,
    pub mean_risk: f64,
    pub exhausted: u32,
}

const BIN_EDGES: [f64; 6] = [0.0, 0.05, 0.10, 0.25, 0.50, 1.0];
const PERCENTILES: [f64; 3] = [0.1, 0.5, 0.9];

impl Calibration {
    pub fn new<'a>(outcomes: impl IntoIterator<Item = &'a Outcome>) -> Self {
        let mut calibration = Self {
            bins: BIN_EDGES
                .windows(2)
                .map(|edges| Bin {
                    from: edges[0],
                    to: edges[1],
                    ..Bin::default()
                })
                .collect(),
            ..Self::default()
        };
        let mut below = [0u32; 3];
        for outcome in outcomes {
            calibration.forecasts += 1;
            let happened = f64::from(u8::from(outcome.exhausted));
            calibration.exhausted += u32::from(outcome.exhausted);
            calibration.brier += (outcome.risk - happened).powi(2);
            calibration.mean_forecast += outcome.forecast.mean;
            calibration.mean_consumed += outcome.consumed;
            let bin = calibration
                .bins
                .iter_mut()
                .rev()
                .find(|bin| outcome.risk >= bin.from)
                .expect("the first bin starts at zero");
            bin.forecasts += 1;
            bin.mean_risk += outcome.risk;
            bin.exhausted += u32::from(outcome.exhausted);
            for (count, percentile) in below.iter_mut().zip(PERCENTILES) {
                *count += u32::from(outcome.percentile < percentile);
            }
        }
        let count = f64::from(calibration.forecasts.max(1));
        calibration.brier /= count;
        calibration.mean_forecast /= count;
        calibration.mean_consumed /= count;
        calibration.below = below.map(|below| f64::from(below) / count);
        for bin in &mut calibration.bins {
            bin.mean_risk /= f64::from(bin.forecasts.max(1));
        }
        calibration
    }
}

/// Calibration by account and window, as `(account key, window key)`.
pub fn by_window(outcomes: &[Outcome]) -> BTreeMap<(String, String), Calibration> {
    let mut groups: BTreeMap<(String, String), Vec<&Outcome>> = BTreeMap::new();
    for outcome in outcomes {
        groups
            .entry((outcome.account.clone(), outcome.window_key.clone()))
            .or_default()
            .push(outcome);
    }
    groups
        .into_iter()
        .map(|(key, outcomes)| (key, Calibration::new(outcomes)))
        .collect()
}

/// What the recorded forecasts and the learned rates say, for a person to
/// read.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    /// How many routing decisions are recorded, and when the oldest was
    /// made, in Unix milliseconds.
    pub decisions: u32,
    pub since: Option<u64>,
    /// Window forecasts whose window hasn't reset yet, or whose outcome no
    /// reading shows.
    pub unresolved: u32,
    /// Every scored forecast.
    pub overall: Calibration,
    /// Only the forecasts for accounts conversations were routed to,
    /// including those conversations.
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
            unresolved,
        } = score(forecasts, history, now);
        let label = |account: &str, window: &str| {
            history
                .accounts
                .get(account)
                .and_then(|account| account.windows.get(window))
                .map(|window| window.label.clone())
                .unwrap_or_else(|| window.to_owned())
        };
        let windows = by_window(&outcomes)
            .into_iter()
            .map(|((account, window_key), calibration)| WindowReport {
                label: label(&account, &window_key),
                account,
                window_key,
                calibration,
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
        Self {
            decisions: u32::try_from(forecasts.decisions.len()).unwrap_or(u32::MAX),
            since: forecasts.decisions.first().map(|decision| decision.at),
            unresolved,
            overall: Calibration::new(&outcomes),
            routed: Calibration::new(outcomes.iter().filter(|outcome| outcome.chosen)),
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
