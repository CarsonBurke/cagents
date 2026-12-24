//! How long each account's conversations worked, so that the usage history's
//! readings can be turned into how fast work draws on an allowance.
//!
//! The daemon hosts every native conversation, so it alone measures this: it
//! samples which conversations are working and adds their working time to a
//! cumulative count per account, the account's *workload*. A reading in the
//! usage history says how much of a window was used at some moment; the
//! workload says how much conversation-time had been worked by then. Between
//! two readings, the change in one over the change in the other is a
//! consumption rate, which [`super::capacity::learning`] learns from.
//!
//! A series stores knots of a piecewise-linear count rather than samples. A
//! stretch at constant load costs one knot, which later samples move along
//! the same line; only a change of load adds a knot. Past its last knot a
//! series is extended at the load then measured for at most [`HOLD_MS`]: the
//! daemon refreshes the knot sooner while anything works, so a longer silence
//! means it stopped, and so did the conversations it hosted.
//!
//! When nothing measured, the count says nothing: no work is not the same as
//! no record. [`Workload::coverage`] records the spans during which a daemon
//! was measuring; time outside them is unknown, and readers must not take it
//! for idle time.
//!
//! The file is bounded like the usage history beside it: knots and spans
//! that ended more than [`RETENTION_MS`] ago are dropped, a series keeps at
//! most [`MAX_KNOTS`] knots by dropping every other one of its oldest half,
//! and a file larger than [`MAX_BYTES`] is not read. Only the daemon writes
//! it, at most every few seconds while work changes and every
//! [`IDLE_HEARTBEAT_MS`] while nothing works.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(feature = "ui", feature = "host"))]
use std::io::{self, Write};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "account-workload.bin";
const VERSION: u32 = 1;
/// How long a knot or a span of coverage is kept after it ended, matching
/// the usage history's [`super::history::RETENTION`].
pub const RETENTION_MS: u64 = super::history::RETENTION * 1_000;
/// The most knots one series keeps: at most one a minute, about three days
/// of many agents starting and stopping; past this, the oldest half is
/// thinned, so older work is known more coarsely.
pub const MAX_KNOTS: usize = 4_096;
/// The least time between two knots, in milliseconds. A change of load
/// sooner than this moves the last knot instead: the readings learned from
/// are minutes apart, so finer detail teaches nothing.
pub const KNOT_SPACING_MS: u64 = 60_000;
/// The most spans of coverage kept. Each daemon start, suspend or long
/// pause begins one.
pub const MAX_SPANS: usize = 512;
/// Larger than any file this writes at its bounds (30 accounts of full
/// series are under 1.5 MB), so a larger file is not one cagents wrote.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// How long past its last knot a series' load is taken to hold, in
/// milliseconds. The daemon moves the knot well within it while anything
/// works.
pub const HOLD_MS: u64 = 5 * 60_000;
/// How often the daemon records that it is still measuring while nothing
/// works, in milliseconds.
pub const IDLE_HEARTBEAT_MS: u64 = 15 * 60_000;
/// A stamp this far past the clock, in milliseconds, is from a clock since
/// set back.
const CLOCK_SLACK: u64 = super::schedule::CLOCK_SLACK;
const HOUR_MS: f64 = 3_600_000.0;

/// Every account's workload, by the account's cache key, and when it was
/// measured.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Workload {
    version: u32,
    pub accounts: BTreeMap<String, Series>,
    /// When a daemon was measuring, oldest first and disjoint.
    pub coverage: Vec<Span>,
}

/// A stretch of time, in Unix milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub from: u64,
    pub until: u64,
}

/// How many of an account's conversations are working, and how many
/// subagents they run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Load {
    pub working: u16,
    pub subagents: u16,
}

impl Load {
    pub fn is_idle(&self) -> bool {
        self.working == 0 && self.subagents == 0
    }
}

/// One account's cumulative workload.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Series {
    /// Oldest first, strictly later and never smaller.
    pub knots: Vec<Knot>,
    /// The load measured at the last knot, which holds past it for at most
    /// [`HOLD_MS`].
    pub load: Load,
    /// The load that held throughout the stretch ending at the last knot,
    /// if one did: a later stretch at the same load moves the knot along
    /// the same line instead of adding one.
    steady: Option<Load>,
}

/// The cumulative workload at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Knot {
    /// Unix milliseconds.
    pub at: u64,
    /// Conversation-milliseconds worked by the account's conversations.
    pub worked: u64,
    /// Subagent-milliseconds their subagents ran.
    pub delegated: u64,
}

impl Knot {
    fn effective_hours(&self, subagent_load: f64) -> f64 {
        (self.worked as f64 + subagent_load * self.delegated as f64) / HOUR_MS
    }
}

/// How many subagents a conversation at work has run on average.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Delegation {
    /// By the account's cache key.
    accounts: BTreeMap<String, f64>,
    /// Over all of them. `None` where none worked.
    pub overall: Option<f64>,
}

impl Delegation {
    /// On the account at `key`. `None` where nothing worked there.
    pub fn on(&self, key: &str) -> Option<f64> {
        self.accounts.get(key).copied()
    }
}

impl Series {
    /// Adds `worked` and `delegated` milliseconds measured from `since` to
    /// `at`, after which `load` is working. `steady` is the load that held
    /// throughout since the last knot, if one did. Returns whether anything
    /// changed.
    pub fn advance(
        &mut self,
        since: u64,
        at: u64,
        worked: u64,
        delegated: u64,
        steady: Option<Load>,
        load: Load,
    ) -> bool {
        let Some(last) = self.knots.last().copied() else {
            if worked == 0 && delegated == 0 && load.is_idle() {
                return false;
            }
            // The account worked nothing before this stretch.
            if since < at {
                self.knots.push(Knot {
                    at: since,
                    worked: 0,
                    delegated: 0,
                });
            }
            self.knots.push(Knot {
                at,
                worked,
                delegated,
            });
            self.steady = None;
            self.load = load;
            return true;
        };
        if at <= last.at {
            return false;
        }
        if worked == 0 && delegated == 0 && load == self.load && self.load.is_idle() {
            // Nothing worked before or since: the count stays where it was,
            // which its last knot already says.
            return false;
        }
        if self.load.is_idle() && since > last.at && since < at {
            // Idle until this stretch: what it worked started after `since`,
            // not back at the last knot.
            self.knots.push(Knot { at: since, ..last });
            self.steady = None;
        }
        let last = *self.knots.last().expect("checked");
        let knot = Knot {
            at,
            worked: last.worked.saturating_add(worked),
            delegated: last.delegated.saturating_add(delegated),
        };
        let steady_line = steady.is_some() && steady == self.steady;
        let crowded = self.knots.len() >= 3
            && at.saturating_sub(self.knots[self.knots.len() - 2].at) < KNOT_SPACING_MS;
        if self.knots.len() >= 2 && (steady_line || crowded) {
            *self.knots.last_mut().expect("checked") = knot;
        } else {
            self.knots.push(knot);
            self.bound();
        }
        self.steady = if crowded && !steady_line {
            None
        } else {
            steady
        };
        self.load = load;
        true
    }

    /// Thins the oldest half by dropping every other interior knot until at
    /// most [`MAX_KNOTS`] remain. Every kept knot stays exact; only how the
    /// count rose between two of them is lost.
    fn bound(&mut self) {
        while self.knots.len() > MAX_KNOTS {
            let half = self.knots.len() / 2;
            let mut index = 0;
            self.knots.retain(|_| {
                let keep = index == 0 || index >= half || index % 2 == 0;
                index += 1;
                keep
            });
        }
    }

    /// Effective conversation-hours worked by `at`, Unix milliseconds,
    /// counting each subagent as `subagent_load` of a conversation. Before
    /// the first knot it is the first knot's count; past the last, the last
    /// load holds for at most [`HOLD_MS`].
    pub fn hours_at(&self, at: u64, subagent_load: f64) -> f64 {
        let (Some(first), Some(last)) = (self.knots.first(), self.knots.last()) else {
            return 0.0;
        };
        if at <= first.at {
            return first.effective_hours(subagent_load);
        }
        if at >= last.at {
            let held = (at - last.at).min(HOLD_MS) as f64 / HOUR_MS;
            let load =
                f64::from(self.load.working) + subagent_load * f64::from(self.load.subagents);
            return last.effective_hours(subagent_load) + load * held;
        }
        let after = self.knots.partition_point(|knot| knot.at <= at);
        let (before, after) = (self.knots[after - 1], self.knots[after]);
        let share = (at - before.at) as f64 / (after.at - before.at) as f64;
        let low = before.effective_hours(subagent_load);
        low + share * (after.effective_hours(subagent_load) - low)
    }

    fn prune(&mut self, oldest: u64) -> bool {
        // The last knot before `oldest` stays, so the count is still known
        // across it.
        let first_kept = self
            .knots
            .partition_point(|knot| knot.at < oldest)
            .saturating_sub(1);
        if first_kept == 0 {
            return false;
        }
        self.knots.drain(..first_kept);
        true
    }
}

impl Workload {
    /// How many subagents the conversations measured here ran.
    pub fn delegation(&self) -> Delegation {
        let ratio =
            |worked: u64, delegated: u64| (worked > 0).then(|| delegated as f64 / worked as f64);
        let mut total = (0_u64, 0_u64);
        let accounts = self
            .accounts
            .iter()
            .filter_map(|(key, series)| {
                let (first, last) = (series.knots.first()?, series.knots.last()?);
                let worked = last.worked.saturating_sub(first.worked);
                let delegated = last.delegated.saturating_sub(first.delegated);
                total.0 = total.0.saturating_add(worked);
                total.1 = total.1.saturating_add(delegated);
                Some((key.clone(), ratio(worked, delegated)?))
            })
            .collect();
        Delegation {
            accounts,
            overall: ratio(total.0, total.1),
        }
    }

    /// Records that a daemon measured throughout `from` to `at`, Unix
    /// milliseconds. A stretch that begins where the last span ends extends
    /// it. Returns whether anything changed.
    pub fn cover(&mut self, from: u64, at: u64) -> bool {
        let from = from.min(at);
        match self.coverage.last_mut() {
            Some(last) if at <= last.until => false,
            Some(last) if from <= last.until => {
                last.until = at;
                true
            }
            _ => {
                self.coverage.push(Span { from, until: at });
                if self.coverage.len() > MAX_SPANS {
                    self.coverage.remove(0);
                }
                true
            }
        }
    }

    /// Whether a daemon was measuring throughout `from` to `until`, Unix
    /// milliseconds.
    pub fn covers(&self, from: u64, until: u64) -> bool {
        let index = self.coverage.partition_point(|span| span.until < from);
        self.coverage
            .get(index)
            .is_some_and(|span| span.from <= from && until <= span.until)
    }

    /// Forgets what ended more than [`RETENTION_MS`] before `now`, Unix
    /// milliseconds. With `keep`, also forgets accounts it does not name.
    /// Returns whether anything changed. As in the usage history, what is
    /// stamped past the clock is kept.
    pub fn prune(&mut self, keep: Option<&BTreeSet<String>>, now: u64) -> bool {
        let oldest = now.saturating_sub(RETENTION_MS);
        let mut changed = false;
        self.accounts.retain(|key, series| {
            if keep.is_some_and(|keep| !keep.contains(key))
                // Past its hold, a load says nothing.
                || series.knots.last().is_none_or(|last| last.at < oldest)
            {
                changed = true;
                return false;
            }
            changed |= series.prune(oldest);
            true
        });
        let before = self.coverage.len();
        self.coverage.retain(|span| span.until >= oldest);
        changed | (self.coverage.len() != before)
    }

    /// Leaves out what a read as of `now`, Unix milliseconds, must not use:
    /// knots and coverage stamped past it, as a clock since set back leaves
    /// them.
    pub fn hide_future(&mut self, now: u64) {
        let latest = now.saturating_add(CLOCK_SLACK);
        for series in self.accounts.values_mut() {
            series.knots.retain(|knot| knot.at <= latest);
        }
        self.accounts.retain(|_, series| !series.knots.is_empty());
        self.coverage.retain(|span| span.from <= latest);
        if let Some(last) = self.coverage.last_mut() {
            last.until = last.until.min(latest);
        }
    }
}

/// The workload file beside the usage cache in `directory`.
pub(super) fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

/// Reads the workload file. A missing, oversized, damaged or other-version
/// file reads as empty, which learns nothing and leaves the priors.
pub(super) fn read(path: &Path) -> Workload {
    let read = || -> Option<Workload> {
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
        let workload: Workload = postcard::from_bytes(&bytes).ok()?;
        (workload.version == VERSION).then_some(workload)
    };
    read().unwrap_or_default()
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Replaces the workload file whole, through a private temporary sibling,
/// unsynced like the usage history: a crash at the wrong moment costs only
/// what the rates are learned from.
pub(super) fn write(directory: &Path, workload: &mut Workload) -> io::Result<()> {
    workload.version = VERSION;
    let bytes = postcard::to_allocvec(workload).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the account workload is too large; the existing workload was preserved",
        ));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".account-workload.")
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
