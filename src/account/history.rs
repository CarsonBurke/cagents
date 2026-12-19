//! How each account's usage windows moved over the last two weeks.
//!
//! Every reading cagents accepts into the shared usage cache, whether a
//! window's probe, a running conversation's live report or a device's report
//! through the daemon, passes through [`super::cache::Cache`]'s publish under
//! its lock. The cache keeps only the latest reading; this keeps the readings
//! before it, so the accounts pane can show how fast an allowance is draining
//! and when it will run out. Nothing here asks a provider anything.
//!
//! A series stores runs rather than samples: a reading equal to the last one
//! extends that run's `until` instead of adding a point. Within one reset
//! period an allowance's use only grows, so two equal readings mean it held
//! between them, and a flat afternoon costs one point. A stretch with no
//! reading at all stays visible as the time between one run's `until` and the
//! next run's `from`, because nothing observed the account then; readers must
//! not draw it as observed.
//!
//! The file is bounded three ways: runs older than [`RETENTION`] are dropped,
//! each series keeps at most [`MAX_POINTS`] runs by merging its oldest ones,
//! and a file larger than [`MAX_BYTES`] is not read.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(feature = "ui", feature = "host"))]
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{Identity, RESET_TOLERANCE, UsageSnapshot, WindowKind, observations::Entry};

pub const FILE_NAME: &str = "account-usage-history.bin";
#[cfg(any(feature = "ui", feature = "host", test))]
const VERSION: u32 = 1;
/// How long a run is kept after it ended, in seconds: two weeks, enough to
/// see this week beside the last.
pub const RETENTION: u64 = 14 * 86_400;
/// The most runs one window keeps. A busy account changes its figure every
/// few minutes while it works; past this, the oldest runs are merged.
pub const MAX_POINTS: usize = 1_024;
/// Larger than any file this writes at its bounds (30 windows of full
/// series are about 0.4 MB), so a larger file is not one cagents wrote.
#[cfg(any(feature = "ui", feature = "host"))]
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Readings further apart than this, in seconds, leave a gap: more than
/// four of the periodic refreshes a visible window makes were missed, so
/// nothing was watching the account in between.
pub const GAP: u64 = 45 * 60;
/// How far apart two readings of `used`, in ten-thousandths, may be and
/// still count as the same figure: providers round to a percent or finer.
const SAME_USED: u32 = 5;

/// The largest figure kept, in ten-thousandths: ten whole windows.
const MAX_USED: u32 = 100_000;
/// A stamp this far past the clock, in seconds, is from a clock since set
/// back, matching [`super::schedule::CLOCK_SLACK`].
const CLOCK_SLACK: u64 = super::schedule::CLOCK_SLACK / 1_000;

/// Every account's recorded windows, by the account's cache key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageHistory {
    version: u32,
    pub accounts: BTreeMap<String, AccountHistory>,
}

/// One account's windows, by the provider's window key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AccountHistory {
    /// Who the account was signed in as, so a home signed in again as
    /// someone else starts a new history rather than continuing another
    /// login's allowance.
    login: Option<String>,
    pub windows: BTreeMap<String, WindowHistory>,
}

/// The runs of one window, oldest first, with how the window was last
/// described.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowHistory {
    pub kind: WindowKind,
    pub label: String,
    pub span_secs: Option<u64>,
    pub points: Vec<Point>,
}

/// A stretch over which every reading of a window gave the same figure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    /// Unix seconds of the first reading of this figure.
    pub from: u64,
    /// Unix seconds of the last reading of this figure.
    pub until: u64,
    /// The fraction used, in ten-thousandths. Like
    /// [`super::UsageWindow::used`], may exceed a whole.
    pub used: u32,
    /// Unix seconds at which the window was to reset, where the provider
    /// said.
    pub resets_at: Option<i64>,
}

impl Point {
    /// The fraction used.
    pub fn used(&self) -> f32 {
        self.used as f32 / 10_000.0
    }

    /// Whether `next`, the run after this one, is in the same reset period:
    /// it names the same reset and its figure has not fallen.
    pub fn same_period(&self, next: &Self) -> bool {
        same_reset(self.resets_at, next.resets_at)
            && next.used.saturating_add(SAME_USED) >= self.used
    }

    fn same_figure(&self, used: u32, resets_at: Option<i64>) -> bool {
        self.used.abs_diff(used) <= SAME_USED && same_reset(self.resets_at, resets_at)
    }
}

fn same_reset(left: Option<i64>, right: Option<i64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.abs_diff(right) <= RESET_TOLERANCE,
        (None, None) => true,
        _ => false,
    }
}

fn login(identity: Option<&Identity>) -> Option<String> {
    let identity = identity.filter(|identity| identity.disputed_by.is_none())?;
    let email = identity.email.as_deref()?.trim();
    if email.is_empty() {
        return None;
    }
    let organization = identity.organization.as_deref().unwrap_or_default().trim();
    Some(format!(
        "{}\n{}",
        email.to_lowercase(),
        organization.to_lowercase()
    ))
}

impl WindowHistory {
    /// Records one reading at `at`, Unix seconds. Returns whether the
    /// series changed. A reading no later than the last one is already
    /// accounted for. An equal figure extends the last run only across no
    /// more than [`GAP`]: time nobody observed stays a gap even when the
    /// figure did not move across it.
    fn record(&mut self, at: u64, used: u32, resets_at: Option<i64>) -> bool {
        match self.points.last_mut() {
            Some(last) if at <= last.until => false,
            Some(last) if at - last.until <= GAP && last.same_figure(used, resets_at) => {
                last.until = at;
                true
            }
            _ => {
                self.points.push(Point {
                    from: at,
                    until: at,
                    used,
                    resets_at,
                });
                self.bound();
                true
            }
        }
    }

    /// Merges the oldest runs until at most [`MAX_POINTS`] remain. Two runs
    /// merge only within one reset period and without a gap between them,
    /// keeping the later figure, so the shape still only falls between
    /// resets and a gap stays a gap. Where no such pair is left among the
    /// oldest half, the oldest run goes.
    fn bound(&mut self) {
        while self.points.len() > MAX_POINTS {
            let half = self.points.len() / 2;
            let mut merged = Vec::with_capacity(self.points.len());
            let mut points = std::mem::take(&mut self.points)
                .into_iter()
                .enumerate()
                .peekable();
            let mut excess = 0usize;
            while let Some((index, point)) = points.next() {
                // A falling figure is a reset whether or not the window
                // said when one was due.
                if index < half
                    && let Some((_, next)) = points.peek()
                    && point.same_period(next)
                    && next.from.saturating_sub(point.until) <= GAP
                {
                    let (_, next) = points.next().expect("peeked");
                    merged.push(Point {
                        from: point.from,
                        ..next
                    });
                    excess += 1;
                } else {
                    merged.push(point);
                }
            }
            self.points = merged;
            if excess == 0 {
                self.points.remove(0);
            }
        }
    }
}

impl UsageHistory {
    /// Records every window of `entry`'s snapshot, read at `now`, Unix
    /// milliseconds. Returns whether anything changed.
    pub fn record(&mut self, key: &str, entry: &Entry, now: u64) -> bool {
        let snapshot: &UsageSnapshot = &entry.snapshot;
        let now_secs = now / 1_000;
        let readings: Vec<_> = snapshot
            .windows
            .iter()
            .filter(|window| window.used.is_finite() && window.used >= 0.0)
            .map(|window| (window, snapshot.window_observed_at(window) / 1_000))
            .filter(|&(_, at)| at != 0 && at <= now_secs.saturating_add(CLOCK_SLACK))
            .collect();
        if readings.is_empty() {
            return false;
        }
        let login = login(entry.identity.as_ref());
        let account = self.accounts.entry(key.to_owned()).or_default();
        let mut changed = false;
        if login.is_some() && account.login != login {
            // Another login's allowance is not this one's past. A login
            // named for the first time continues the unnamed history.
            if account.login.is_some() {
                account.windows.clear();
            }
            account.login = login;
            changed = true;
        }
        for (window, at) in readings {
            // Past ten whole windows a figure says nothing more; capping it
            // keeps the arithmetic on runs far from overflow.
            let used = (window.used * 10_000.0).round().min(MAX_USED as f32) as u32;
            let series = account
                .windows
                .entry(window.key.clone())
                .or_insert_with(|| WindowHistory {
                    kind: window.kind,
                    label: window.label.clone(),
                    span_secs: window.span_secs,
                    points: Vec::new(),
                });
            if series.label != window.label
                || series.kind != window.kind
                || series.span_secs != window.span_secs
            {
                series.kind = window.kind;
                series.label = window.label.clone();
                series.span_secs = window.span_secs;
                changed = true;
            }
            changed |= series.record(at, used, window.resets_at);
        }
        changed
    }

    /// Forgets runs that ended more than [`RETENTION`] before `now`, Unix
    /// milliseconds. With `keep`, also forgets accounts it does not name.
    /// Returns whether anything changed.
    ///
    /// Runs stamped past the clock are kept, so a clock set back, as at a
    /// boot before the time is synchronized, loses nothing; a read leaves
    /// them out ([`Self::hide_future`]). Nothing here can tell that from a
    /// clock that had run ahead and was corrected, after which a window
    /// records nothing new until the clock passes its last reading. A clock
    /// set more than [`RETENTION`] ahead forgets everything before it.
    pub fn prune(&mut self, keep: Option<&BTreeSet<String>>, now: u64) -> bool {
        let oldest = (now / 1_000).saturating_sub(RETENTION);
        let mut changed = false;
        self.accounts.retain(|key, account| {
            if keep.is_some_and(|keep| !keep.contains(key)) {
                changed = true;
                return false;
            }
            account.windows.retain(|_, series| {
                let before = series.points.len();
                series.points.retain(|point| point.until >= oldest);
                changed |= series.points.len() != before;
                !series.points.is_empty()
            });
            let kept = !account.windows.is_empty();
            changed |= !kept;
            kept
        });
        changed
    }

    /// Leaves out what a read as of `now`, Unix milliseconds, has no use
    /// for: runs that ended more than [`RETENTION`] before it, and runs
    /// stamped past it, as a clock since set back leaves them.
    pub fn hide_future(&mut self, now: u64) {
        let now = now / 1_000;
        let oldest = now.saturating_sub(RETENTION);
        let latest = now.saturating_add(CLOCK_SLACK);
        self.accounts.retain(|_, account| {
            account.windows.retain(|_, series| {
                series
                    .points
                    .retain(|point| point.until >= oldest && point.from <= latest);
                if let Some(last) = series.points.last_mut() {
                    last.until = last.until.min(latest);
                }
                !series.points.is_empty()
            });
            !account.windows.is_empty()
        });
    }
}

#[cfg(any(feature = "ui", feature = "host"))]
/// The history file beside the usage cache in `directory`.
pub(super) fn path(directory: &Path) -> PathBuf {
    directory.join(FILE_NAME)
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Reads the history file. A missing, oversized, damaged or other-version
/// file reads as empty: history only ever adds context to a current reading.
pub(super) fn read(path: &Path) -> UsageHistory {
    let read = || -> Option<UsageHistory> {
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
        let history: UsageHistory = postcard::from_bytes(&bytes).ok()?;
        (history.version == VERSION).then_some(history)
    };
    read().unwrap_or_default()
}

#[cfg(any(feature = "ui", feature = "host"))]
/// Replaces the history file whole, through a private temporary sibling.
/// The caller holds the usage cache's lock. Unlike the cache, the file is
/// not synced before the rename, so the writer, which already waited on the
/// disk for the cache, does not wait again: a crash at the wrong moment can
/// cost the history, which only ever adds context to the current figures.
pub(super) fn write(directory: &Path, history: &mut UsageHistory) -> io::Result<()> {
    history.version = VERSION;
    let bytes = postcard::to_allocvec(history).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the account usage history is too large; the existing history was preserved",
        ));
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".account-usage-history.")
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
