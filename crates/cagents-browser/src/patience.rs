//! How long the host waits for its message loop before it takes it to hang.

use std::time::{Duration, Instant};

/// The most that one look counts for.
const STEP: Duration = Duration::from_secs(1);

/// A wait that counts only time in which this process ran. One that was stopped,
/// or got no memory or processor, had no chance to act: however long that took,
/// it counts for one step, and the message loop gets the rest to catch up.
///
/// `Instant` stands still while the computer sleeps, so that doesn't count.
pub struct Patience {
    left: Duration,
    looked: Instant,
}

impl Patience {
    pub fn new(time: Duration, now: Instant) -> Self {
        Self {
            left: time,
            looked: now,
        }
    }

    /// When to look next, or `None` once it is over.
    pub fn next_look(&self) -> Option<Duration> {
        (!self.left.is_zero()).then(|| self.left.min(STEP))
    }

    pub fn look(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.looked);
        self.left = self.left.saturating_sub(passed.min(STEP));
        self.looked = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many seconds after its start a wait of 20 seconds is over, for a
    /// process that slept `late` too long in the step from each given second.
    fn over_after(late: &[(u64, u64)]) -> u64 {
        let start = Instant::now();
        let mut now = 0;
        let mut patience = Patience::new(Duration::from_secs(20), start);
        while let Some(step) = patience.next_look() {
            let stopped = late.iter().find(|(from, _)| *from == now);
            now += step.as_secs() + stopped.map_or(0, |(_, late)| *late);
            patience.look(start + Duration::from_secs(now));
        }
        now
    }

    #[test]
    fn a_host_that_was_stopped_gets_its_time_once_it_goes_on() {
        assert_eq!(over_after(&[]), 20);
        // Stopped just after the window left, for ten minutes.
        assert_eq!(over_after(&[(0, 600)]), 620);
        assert_eq!(over_after(&[(5, 600)]), 620);
        // Each step is late, as when memory is short.
        let late: Vec<_> = (0..20).map(|step| (step * 4, 3)).collect();
        assert_eq!(over_after(&late), 80);
    }

    #[test]
    fn looking_early_counts_only_what_passed() {
        let start = Instant::now();
        let mut patience = Patience::new(Duration::from_millis(1500), start);
        patience.look(start + Duration::from_millis(200));
        assert_eq!(patience.next_look(), Some(STEP));
        patience.look(start + Duration::from_millis(1200));
        assert_eq!(patience.next_look(), Some(Duration::from_millis(300)));
        patience.look(start + Duration::from_millis(1500));
        assert_eq!(patience.next_look(), None);
    }
}
