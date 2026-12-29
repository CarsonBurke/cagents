//! Cron matches civil time; cagents owns the explicit gap/fold policy.

// Its readers in the daemon and the window name it here.
pub use super::cadence::cadence;

use croner::{
    Cron,
    parser::{CronParser, Seconds},
};
use jiff::{
    Timestamp,
    tz::{AmbiguousOffset, TimeZone},
};

#[cfg(feature = "host")]
use crate::automations::MISFIRE_GRACE_MS;
use crate::automations::{Occurrence, Schedule};

pub struct Compiled {
    cron: Cron,
    timezone: TimeZone,
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub fire: Option<Occurrence>,
    pub next: Occurrence,
    /// At least one older due occurrence was omitted. A single history entry
    /// reports the missed interval rather than allocating a row per minute.
    pub missed: bool,
}

#[cfg(feature = "host")]
impl Due {
    /// What is due of two schedules of one bot. Both starting it, one run
    /// takes the later time, as it does for two times of one schedule.
    pub fn with(self, other: Self) -> Self {
        let both = self.fire.is_some() && other.fire.is_some();
        let (earlier, later) = if self.fire_ms() <= other.fire_ms() {
            (self, other)
        } else {
            (other, self)
        };
        Self {
            missed: earlier.missed || later.missed || both && earlier.fire_ms() != later.fire_ms(),
            next: if earlier.next.due_ms < later.next.due_ms {
                earlier.next
            } else {
                later.next
            },
            fire: later.fire,
        }
    }

    fn fire_ms(&self) -> Option<u64> {
        self.fire.as_ref().map(|fire| fire.due_ms)
    }
}

impl Compiled {
    pub fn new(schedule: &Schedule) -> Result<Self, String> {
        let cron = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .build()
            .parse(&schedule.pattern.expression()?)
            .map_err(|error| format!("Invalid cron schedule: {error}"))?;
        let timezone = jiff::tz::db().get(&schedule.timezone).map_err(|error| {
            format!(
                "Unknown or unavailable timezone {}: {error}",
                schedule.timezone
            )
        })?;
        Ok(Self { cron, timezone })
    }

    #[cfg(feature = "host")]
    /// A five-field cron expression read in the system's local time, as a
    /// provider reads one it was given.
    pub fn local(expression: &str) -> Result<Self, String> {
        let cron = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .build()
            .parse(expression)
            .map_err(|error| format!("Invalid cron expression {expression:?}: {error}"))?;
        Ok(Self {
            cron,
            timezone: TimeZone::system(),
        })
    }

    #[cfg(feature = "ui")]
    /// The zone the schedule's civil times are read in.
    pub fn timezone(&self) -> &TimeZone {
        &self.timezone
    }

    /// Strictly after `after_ms`. Nonexistent civil minutes are skipped;
    /// repeated minutes use only their first instant for every pattern.
    pub fn next_after(&self, after_ms: u64) -> Result<Occurrence, String> {
        let after = timestamp(after_ms)?;
        let mut civil = after.to_zoned(self.timezone.clone()).datetime();
        // Modern timezone gaps/folds can span an entire calendar day. Bound
        // exceptional candidate work, while allowing more than two such days.
        for _ in 0..4096 {
            civil = self
                .cron
                .find_next_occurrence(&civil, false)
                .map_err(|error| format!("Schedule has no next occurrence: {error}"))?;
            let ambiguous = self.timezone.to_ambiguous_zoned(civil);
            if matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. }) {
                continue;
            }
            let instant = ambiguous
                .earlier()
                .map_err(|error| error.to_string())?
                .timestamp();
            if instant <= after {
                // During the second pass through a fold, its first pass is
                // already past. Advance the civil cursor instead of repeating.
                continue;
            }
            return Ok(Occurrence {
                due_ms: u64::try_from(instant.as_millisecond())
                    .map_err(|_| "Schedule predates the supported clock")?,
                local: civil.strftime("%Y-%m-%dT%H:%M").to_string(),
            });
        }
        Err("Schedule exceeded the bounded timezone-transition search".into())
    }

    #[cfg(feature = "host")]
    /// Whether `occurrence` is one of its own times.
    pub fn has(&self, occurrence: &Occurrence) -> bool {
        self.next_after(occurrence.due_ms.saturating_sub(1))
            .is_ok_and(|next| next == *occurrence)
    }

    #[cfg(feature = "host")]
    /// At most one catch-up firing: the latest due minute inside the grace
    /// window. Looking only inside that window bounds work after long downtime.
    pub fn due(&self, persisted: &Occurrence, now_ms: u64) -> Result<Due, String> {
        if persisted.due_ms > now_ms {
            return Ok(Due {
                fire: None,
                next: persisted.clone(),
                missed: false,
            });
        }
        let lower = now_ms
            .saturating_sub(MISFIRE_GRACE_MS)
            .max(persisted.due_ms);
        let mut cursor = lower.saturating_sub(1);
        let mut latest = None;
        let mut missed = persisted.due_ms < lower;
        for _ in 0..=MISFIRE_GRACE_MS / 60_000 + 1 {
            let next = self.next_after(cursor)?;
            if next.due_ms > now_ms {
                return Ok(Due {
                    fire: latest,
                    next,
                    missed,
                });
            }
            missed |= latest.is_some();
            cursor = next.due_ms;
            latest = Some(next);
        }
        Err("Schedule produced more than one occurrence per civil minute".into())
    }
}

fn timestamp(milliseconds: u64) -> Result<Timestamp, String> {
    Timestamp::from_millisecond(
        i64::try_from(milliseconds).map_err(|_| "Clock is outside the supported range")?,
    )
    .map_err(|error| error.to_string())
}

#[cfg(feature = "ui")]
/// The system's IANA timezone, which a new schedule starts in. A system
/// configured without one, or with only a fixed offset, has no name to save.
pub fn system_timezone() -> Option<String> {
    TimeZone::system().iana_name().map(str::to_owned)
}

#[cfg(feature = "ui")]
/// Every IANA timezone name the database knows, in its own order.
pub fn timezones() -> Vec<String> {
    jiff::tz::db()
        .available()
        .map(|name| name.as_str().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::SchedulePattern;

    fn ms(value: &str) -> u64 {
        value.parse::<Timestamp>().unwrap().as_millisecond() as u64
    }
    fn cron(expression: &str, timezone: &str) -> Compiled {
        Compiled::new(&Schedule {
            pattern: SchedulePattern::Cron {
                expression: expression.into(),
            },
            timezone: timezone.into(),
        })
        .unwrap()
    }

    #[test]
    fn spring_gap_is_skipped_instead_of_moving_a_fixed_job() {
        let schedule = cron("30 2 * * *", "America/Vancouver");
        let next = schedule.next_after(ms("2026-03-08T09:59:00Z")).unwrap();
        assert_eq!(next.local, "2026-03-09T02:30");
        assert_eq!(next.due_ms, ms("2026-03-09T09:30:00Z"));
    }

    #[test]
    fn repeated_minutes_fire_once_including_wildcard_patterns() {
        let fixed = cron("30 1 * * *", "America/Vancouver");
        let first = fixed.next_after(ms("2025-11-02T07:00:00Z")).unwrap();
        assert_eq!(first.due_ms, ms("2025-11-02T08:30:00Z"));
        assert_eq!(
            fixed.next_after(first.due_ms).unwrap().local,
            "2025-11-03T01:30"
        );
        assert_eq!(
            fixed.next_after(ms("2025-11-02T09:10:00Z")).unwrap().local,
            "2025-11-03T01:30"
        );
        let wildcard = cron("* * * * *", "America/Vancouver");
        assert_eq!(
            wildcard
                .next_after(ms("2025-11-02T08:59:00Z"))
                .unwrap()
                .due_ms,
            ms("2025-11-02T10:00:00Z")
        );
        assert_eq!(
            wildcard
                .next_after(ms("2025-11-02T09:10:00Z"))
                .unwrap()
                .due_ms,
            ms("2025-11-02T10:00:00Z")
        );
    }

    #[cfg(feature = "host")]
    #[test]
    fn two_schedules_of_a_bot_start_one_run_and_then_the_sooner_is_due() {
        let nine = cron("0 9 * * *", "UTC");
        let half_past = cron("30 9 * * *", "UTC");
        let previous = nine.next_after(ms("2026-12-01T08:00:00Z")).unwrap();
        let due = |now: &str| {
            let now = ms(now);
            let (one, other) = (
                nine.due(&previous, now).unwrap(),
                half_past.due(&previous, now).unwrap(),
            );
            let both = one.clone().with(other.clone());
            let turned = other.with(one);
            assert_eq!(both, turned, "whichever comes first");
            both
        };
        // Only the one that is due starts it, and the other is next.
        let at_nine = due("2026-12-01T09:00:01Z");
        assert_eq!(at_nine.fire.unwrap().local, "2026-12-01T09:00");
        assert_eq!(at_nine.next.local, "2026-12-01T09:30");
        assert!(!at_nine.missed);
        // Both passed while nothing ran: one run, for the later.
        let late = due("2026-12-01T09:31:00Z");
        assert_eq!(late.fire.unwrap().local, "2026-12-01T09:30");
        assert_eq!(late.next.local, "2026-12-02T09:00");
        assert!(late.missed);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn the_editor_offers_every_zone_the_database_names() {
        assert!(timezones().iter().any(|name| name == "America/Vancouver"));
    }

    #[test]
    fn an_unknown_zone_is_named_in_the_refusal() {
        let unknown = Schedule {
            pattern: SchedulePattern::Weekdays { hour: 9, minute: 0 },
            timezone: "Mars/Olympus".into(),
        };
        let Err(error) = Compiled::new(&unknown) else {
            panic!("an unknown zone compiled");
        };
        assert!(error.contains("Mars/Olympus"), "{error}");
    }

    #[cfg(feature = "host")]
    #[test]
    fn long_downtime_catches_up_only_latest_due_minute() {
        let schedule = cron("* * * * *", "UTC");
        let old = schedule.next_after(ms("2020-01-01T00:00:00Z")).unwrap();
        let due = schedule.due(&old, ms("2026-09-26T12:34:42Z")).unwrap();
        assert!(due.missed);
        assert_eq!(due.fire.unwrap().local, "2026-09-26T12:34");
        assert_eq!(due.next.local, "2026-09-26T12:35");
    }

    #[cfg(feature = "host")]
    #[test]
    fn clock_rollback_does_not_reopen_persisted_future_occurrence() {
        let schedule = cron("0 * * * *", "UTC");
        let next = schedule.next_after(ms("2026-09-26T12:00:00Z")).unwrap();
        assert_eq!(
            schedule.due(&next, ms("2026-09-26T11:00:00Z")).unwrap(),
            Due {
                fire: None,
                next,
                missed: false
            }
        );
    }
}
