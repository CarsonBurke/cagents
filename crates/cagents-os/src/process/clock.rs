//! The clocks that date processes and order events within one boot.
//!
//! The kernel dates a process start by a clock of its own. Linux states it
//! in `/proc/<pid>/stat` as `CLOCK_BOOTTIME` ticks of `_SC_CLK_TCK`. Darwin
//! records it as `ri_proc_start_abstime`, in `mach_absolute_time` units,
//! a clock that stops while the machine sleeps. Comparing a reading with a
//! start time is only sound on the clock that dated it, so [`start_ticks_now`]
//! reads that clock. [`since_boot`] is the clock for ordering events: it keeps
//! counting through sleep and no change of the wall clock moves it.

use std::{
    io,
    ops::{Add, Sub},
    time::{Duration, Instant},
};

/// The current time on the clock the kernel dates process starts by, in the
/// units process records and lineage launches carry start times in. It is
/// rounded down, so a process forked after this reading never reads as
/// starting earlier.
///
/// # Errors
///
/// Returns the underlying error when the clock cannot be read.
#[cfg(target_os = "linux")]
pub fn start_ticks_now() -> io::Result<u64> {
    let ticks = u128::from(clock_ticks_per_second()?);
    u64::try_from(since_boot()?.as_nanos() * ticks / 1_000_000_000).map_err(io::Error::other)
}

/// The current time on the clock the kernel dates process starts by, in the
/// units process records and lineage launches carry start times in. A
/// process forked after this reading never reads as starting earlier.
///
/// # Errors
///
/// Never fails on Darwin. The signature matches the Linux reading, which can.
#[cfg(target_os = "macos")]
pub fn start_ticks_now() -> io::Result<u64> {
    // libc deprecates its binding in favour of the mach2 crate; one function
    // from <mach/mach_time.h> doesn't warrant another dependency.
    unsafe extern "C" {
        safe fn mach_absolute_time() -> u64;
    }
    Ok(mach_absolute_time())
}

/// Time since boot, on a clock that keeps counting while the machine sleeps
/// and that no change of the wall clock moves. Linux names it
/// `CLOCK_BOOTTIME`. Darwin's `CLOCK_MONOTONIC` is the same clock: it reads
/// `mach_continuous_time`.
///
/// # Errors
///
/// Returns the underlying error when the clock cannot be read.
pub fn since_boot() -> io::Result<Duration> {
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: now is a valid writable timespec for the duration of the call.
    if unsafe { libc::clock_gettime(CLOCK, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let seconds = u64::try_from(now.tv_sec).map_err(io::Error::other)?;
    let nanos = u32::try_from(now.tv_nsec)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "clock nanoseconds out of range")
        })?;
    Ok(Duration::new(seconds, nanos))
}

/// Notices that the computer slept, by the time [`since_boot`] counted and
/// [`Instant`], which stops with the computer, did not. No service has to
/// say so, and a change of the wall clock is not a sleep.
pub struct SleepWatch {
    at_least: Duration,
    last: Option<(Instant, Duration)>,
}

impl SleepWatch {
    /// Notices sleeps of `at_least` this long, from now on.
    pub fn new(at_least: Duration) -> Self {
        Self {
            at_least,
            last: Self::read(),
        }
    }

    /// How long the computer slept since this was last asked, if it did.
    pub fn slept(&mut self) -> Option<Duration> {
        self.note(Self::read()?)
    }

    fn read() -> Option<(Instant, Duration)> {
        Some((Instant::now(), since_boot().ok()?))
    }

    fn note(&mut self, now: (Instant, Duration)) -> Option<Duration> {
        let then = self.last.replace(now)?;
        now.1
            .checked_sub(then.1)?
            .checked_sub(now.0.saturating_duration_since(then.0))
            .filter(|slept| *slept >= self.at_least)
    }
}

/// A moment on the clock of [`since_boot`]. [`Instant`]
/// stands still while a computer sleeps, so a request that waited here
/// overnight would look as if it had just been made. This one tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BootInstant(Duration);

impl BootInstant {
    /// # Panics
    ///
    /// Panics when the clock cannot be read, as
    /// [`Instant::now`] does.
    pub fn now() -> Self {
        Self(since_boot().expect("the boot clock can be read"))
    }

    /// How long until this moment, or nothing once it has passed.
    pub fn remaining(self) -> Duration {
        self.0.saturating_sub(Self::now().0)
    }
}

impl Add<Duration> for BootInstant {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }
}

impl Sub<Duration> for BootInstant {
    type Output = Self;

    /// No earlier than the boot.
    fn sub(self, duration: Duration) -> Self {
        Self(self.0.saturating_sub(duration))
    }
}

/// When, by the wall clock, the process `pid` began, given the start time
/// the kernel dated it by. Linux keeps no per-process wall-clock start, so
/// the process's age on the boot clock is subtracted from the wall clock now,
/// and a change of the wall clock since the process started skews it. Darwin
/// reads the time the kernel recorded at fork, and answers only while that
/// process still runs as `pid`: a zombie has no record of it.
#[cfg(any(feature = "host", test))]
pub fn started_at(pid: u32, start: u64) -> Option<std::time::SystemTime> {
    #[cfg(target_os = "linux")]
    {
        let _ = pid;
        let started =
            Duration::from_secs_f64(start as f64 / f64::from(clock_ticks_per_second().ok()?));
        std::time::SystemTime::now().checked_sub(since_boot().ok()?.checked_sub(started)?)
    }
    #[cfg(target_os = "macos")]
    {
        crate::pinned_process::wall_clock_start_of(pid, start).ok()
    }
}

#[cfg(target_os = "linux")]
fn clock_ticks_per_second() -> io::Result<u32> {
    // SAFETY: sysconf takes a scalar and reads no memory of ours.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u32::try_from(ticks)
        .ok()
        .filter(|ticks| *ticks > 0)
        .ok_or_else(io::Error::last_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child forked between two readings starts between them, by the clock
    /// the kernel dates it with, and its wall-clock start falls in the wall
    /// time those readings span.
    #[test]
    fn a_new_process_starts_between_readings_taken_around_its_spawn() {
        let wall_before = std::time::SystemTime::now();
        let before = start_ticks_now().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let after = start_ticks_now().unwrap();
        let wall_after = std::time::SystemTime::now();
        let start = started_ticks(child.id());
        let started = started_at(child.id(), start);
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(
            before <= start && start <= after,
            "{before} <= {start} <= {after}"
        );
        let started = started.expect("a running child has a wall-clock start");
        // Linux estimates from ticks of 10ms; allow one tick each side.
        let slack = Duration::from_millis(20);
        assert!(started + slack >= wall_before && started <= wall_after + slack);
    }

    #[test]
    fn since_boot_never_goes_backwards() {
        let first = since_boot().unwrap();
        assert!(since_boot().unwrap() >= first);
    }

    #[test]
    fn a_sleep_is_time_since_boot_that_the_monotonic_clock_did_not_count() {
        let seconds = Duration::from_secs;
        let (begun, boot) = (Instant::now(), seconds(1_000));
        let mut watch = SleepWatch {
            at_least: seconds(5),
            last: Some((begun, boot)),
        };
        // A look on time, and one a busy computer took a while over.
        assert_eq!(watch.note((begun + seconds(10), boot + seconds(10))), None);
        assert_eq!(watch.note((begun + seconds(90), boot + seconds(91))), None);
        // A night between two looks counts once.
        let night = seconds(8 * 3600);
        let woke = (begun + seconds(92), boot + seconds(93) + night);
        assert_eq!(watch.note(woke), Some(night));
        assert_eq!(watch.note((woke.0 + seconds(1), woke.1 + seconds(1))), None);
        // Looking now, nobody slept.
        assert_eq!(SleepWatch::new(seconds(5)).slept(), None);
    }

    #[test]
    fn what_remains_until_a_moment_ends_with_it() {
        let hour = Duration::from_secs(3600);
        let now = BootInstant::now();
        let remaining = (now + hour).remaining();
        assert!(remaining <= hour && remaining > hour / 2, "{remaining:?}");
        assert_eq!(now.remaining(), Duration::ZERO);
        assert_eq!((now - hour).remaining(), Duration::ZERO);
        assert!(now - hour < now && now < now + hour);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_reaped_process_has_no_wall_clock_start() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let start = started_ticks(child.id());
        child.wait().unwrap();
        assert_eq!(started_at(child.id(), start), None);
    }

    fn started_ticks(pid: u32) -> u64 {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
            crate::process::stat::process_identity(&stat).unwrap().1
        }
        #[cfg(target_os = "macos")]
        {
            crate::pinned_process::started_ticks_of(pid).unwrap()
        }
    }
}
