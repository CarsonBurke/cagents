//! When to replace a graphics device that was lost.
//!
//! A driver reset, or running out of video memory, ends the device every
//! window draws with. [`Recovery`] has it replaced at once. While that fails,
//! or the replacement is soon lost too, it waits longer each time, and no
//! window asks for frames meanwhile.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

/// How long to wait before the second attempt. Each later one waits twice as
/// long as the one before it.
const FIRST_WAIT: Duration = Duration::from_secs(1);

/// The longest wait between two attempts.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// How long a device must have worked for its loss to be unrelated to the
/// one before.
const STEADY: Duration = Duration::from_secs(60);

/// Whether the windows' graphics device was lost, and when to replace it.
#[derive(Debug, Clone, Default)]
pub struct Recovery {
    /// When to replace the lost device. `None` while the device works.
    retry_at: Option<Instant>,
    /// How long the last attempt waited.
    wait: Duration,
    /// When the device was last replaced.
    restored_at: Option<Instant>,
}

impl Recovery {
    /// Notes that the device was lost, unless that is known.
    pub fn lost(&mut self, now: Instant) {
        if self.is_waiting() {
            return;
        }

        self.wait = match self.restored_at {
            Some(at) if now.saturating_duration_since(at) < STEADY => {
                self.longer()
            }
            _ => Duration::ZERO,
        };
        self.retry_at = Some(now + self.wait);
    }

    /// Notes that replacing the device failed.
    pub fn failed(&mut self, now: Instant) {
        self.wait = self.longer();
        self.retry_at = Some(now + self.wait);
    }

    /// Notes that the windows have a device again.
    pub fn restored(&mut self, now: Instant) {
        self.retry_at = None;
        self.restored_at = Some(now);
    }

    /// Whether the device was lost and not replaced yet.
    pub fn is_waiting(&self) -> bool {
        self.retry_at.is_some()
    }

    /// Whether it is time to replace the device.
    pub fn is_due(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| at <= now)
    }

    /// The sooner of `wake_at` and the next attempt.
    pub fn sooner(&self, wake_at: Option<Instant>) -> Option<Instant> {
        self.retry_at.into_iter().chain(wake_at).min()
    }

    fn longer(&self) -> Duration {
        (self.wait * 2).clamp(FIRST_WAIT, LONGEST_WAIT)
    }
}

/// Drops what belongs to a lost device. A driver that no longer answers makes
/// that panic, which is of no consequence: nothing uses it any more.
pub(crate) fn discard<T>(lost: T) {
    if catch_unwind(AssertUnwindSafe(move || drop(lost))).is_err() {
        log::warn!("Part of a lost graphics device could not be freed");
    }
}
