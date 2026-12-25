//! When to look for a new version: every hour, a moment after the computer
//! woke up or joined another network, and at once when somebody asks.
//!
//! All times are read from a clock that goes on while the computer sleeps.

use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The service has better things to do while it starts.
const AFTER_START: Duration = Duration::from_secs(2 * 60);
/// A network needs a moment before it carries anything.
const SETTLE: Duration = Duration::from_secs(15);
/// Whoever looked this recently knows enough, whatever has changed since.
const RECENT: Duration = Duration::from_secs(10 * 60);
const WHILE_BUSY: Duration = Duration::from_secs(2 * 60);
const WHILE_OFFLINE: Duration = Duration::from_secs(60);
/// Nobody has to wait longer because of what a server says.
const LONGEST: Duration = Duration::from_secs(24 * 60 * 60);

/// What came of a look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Looked {
    Done,
    /// Somebody else is at it.
    Busy,
    Offline,
    /// The server wants to be left alone for this long.
    Refused(Duration),
}

#[derive(Debug)]
pub struct Schedule {
    due: Duration,
    asked: bool,
    /// The last look that got an answer.
    answered: Option<Duration>,
    /// Looks in a row that got none.
    offline: u32,
    /// The server wants to be left alone until then.
    refused: Duration,
}

impl Schedule {
    pub fn new(now: Duration) -> Self {
        Self {
            due: now + AFTER_START,
            asked: false,
            answered: None,
            offline: 0,
            refused: Duration::ZERO,
        }
    }

    /// Somebody wants to know now.
    pub fn ask(&mut self) {
        self.asked = true;
    }

    /// The computer woke up, or is on another network.
    pub fn changed(&mut self, now: Duration) {
        let soon = now + SETTLE;
        let recent = self
            .answered
            .is_some_and(|answered| now.saturating_sub(answered) < RECENT);
        self.due = if recent { self.due.max(soon) } else { soon }.max(self.refused);
    }

    /// How long until the next look; nothing if it is time.
    pub fn wait(&self, now: Duration) -> Duration {
        if self.asked {
            Duration::ZERO
        } else {
            self.due.saturating_sub(now)
        }
    }

    /// A look ended. `spread` is a random number from 0 to 1, so that not
    /// everybody asks at the same moment.
    pub fn looked(&mut self, now: Duration, looked: Looked, spread: f64) {
        self.asked = false;
        let pause = match looked {
            Looked::Done => {
                self.answered = Some(now);
                self.offline = 0;
                self.refused = Duration::ZERO;
                INTERVAL
            }
            Looked::Busy => WHILE_BUSY,
            Looked::Offline => self.longer(),
            Looked::Refused(pause) => {
                let pause = pause.min(LONGEST);
                self.refused = now + pause;
                // No sooner than asked, whatever `spread` takes away.
                (pause * 6 / 5).max(self.longer())
            }
        };
        // From five sixths to seven sixths of it.
        self.due = now + pause.mul_f64((5.0 + 2.0 * spread.clamp(0.0, 1.0)) / 6.0);
    }

    /// One more look without an answer: twice the pause of the last one.
    fn longer(&mut self) -> Duration {
        self.offline += 1;
        (WHILE_OFFLINE * 2_u32.pow((self.offline - 1).min(8))).min(INTERVAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn it_looks_every_hour_and_sooner_when_asked() {
        let mut now = Duration::from_secs(1000);
        let mut schedule = Schedule::new(now);
        assert_eq!(schedule.wait(now), AFTER_START);
        now += AFTER_START;
        assert_eq!(schedule.wait(now), Duration::ZERO);
        schedule.looked(now, Looked::Done, 0.5);
        assert_eq!(schedule.wait(now), INTERVAL);
        schedule.looked(now, Looked::Done, 0.0);
        assert_eq!(schedule.wait(now), 50 * MINUTE);
        schedule.looked(now, Looked::Done, 1.0);
        assert_eq!(schedule.wait(now), 70 * MINUTE);
        schedule.ask();
        assert_eq!(schedule.wait(now), Duration::ZERO);
        schedule.looked(now, Looked::Busy, 0.5);
        assert_eq!(schedule.wait(now), WHILE_BUSY);
    }

    #[test]
    fn a_change_of_the_network_is_a_reason_to_look_but_not_every_time() {
        let mut now = Duration::from_secs(1000);
        let mut schedule = Schedule::new(now);
        schedule.changed(now);
        assert_eq!(schedule.wait(now), SETTLE);
        schedule.looked(now, Looked::Done, 0.5);
        now += MINUTE;
        schedule.changed(now);
        assert_eq!(schedule.wait(now), INTERVAL - MINUTE);
        now += RECENT;
        schedule.changed(now);
        assert_eq!(schedule.wait(now), SETTLE);
        // It slept through the hour, and the network is not back yet.
        schedule.looked(now, Looked::Done, 0.5);
        now += 8 * INTERVAL;
        schedule.changed(now);
        assert_eq!(schedule.wait(now), SETTLE);
    }

    #[test]
    fn without_a_network_it_tries_less_and_less_often_until_there_is_one() {
        let now = Duration::from_secs(1000);
        let mut schedule = Schedule::new(now);
        let mut wait = || {
            schedule.looked(now, Looked::Offline, 0.5);
            schedule.wait(now)
        };
        assert_eq!([wait(), wait(), wait()], [MINUTE, 2 * MINUTE, 4 * MINUTE]);
        for _ in 0..40 {
            wait();
        }
        assert_eq!(wait(), INTERVAL);
        schedule.changed(now);
        assert_eq!(schedule.wait(now), SETTLE);
        for spread in [0.0, 1.0] {
            schedule.looked(now, Looked::Refused(3 * INTERVAL), spread);
            assert!(schedule.wait(now) >= 3 * INTERVAL);
            // Another network does not make the server ready.
            schedule.changed(now);
            assert!(schedule.wait(now) >= 3 * INTERVAL);
            schedule.looked(now, Looked::Refused(Duration::MAX), spread);
            assert!(schedule.wait(now) < 2 * LONGEST);
        }
        // Until it gave an answer after all, to somebody who asked.
        schedule.looked(now, Looked::Done, 0.5);
        schedule.changed(now + RECENT);
        assert_eq!(schedule.wait(now + RECENT), SETTLE);
        // One that always wants only a moment is not asked every minute.
        let mut schedule = Schedule::new(now);
        let mut wait = || {
            schedule.looked(now, Looked::Refused(MINUTE / 2), 0.5);
            schedule.wait(now)
        };
        assert_eq!([wait(), wait(), wait()], [MINUTE, 2 * MINUTE, 4 * MINUTE]);
    }
}
