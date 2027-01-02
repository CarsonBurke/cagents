//! Moments as a person names them on their own calendar: `Today at 08:30`,
//! `Tomorrow at 08:30`, `Fri at 16:00`, `Fri Dec 4 at 16:00`.
//!
//! A machine timestamp makes the reader work out which day it is; the day's
//! name relative to today answers that directly. A [`Calendar`] holds one
//! reading of the clock and the reader's zone, so a view reads both once and
//! formats every row against them.

use jiff::{Timestamp, civil::Date, tz::TimeZone};

/// How long a thread caches [`TimeZone::system`] before re-checking for an
/// OS timezone change. Short enough to pick up travel promptly while avoiding
/// repeated `TZ` env lookups and global lock acquisitions across a view frame.
const SYSTEM_ZONE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// The computer's local time zone, cached briefly per thread.
pub fn system_time_zone() -> TimeZone {
    thread_local! {
        static CACHED: std::cell::RefCell<Option<(std::time::Instant, TimeZone)>> =
            const { std::cell::RefCell::new(None) };
    }
    let now = std::time::Instant::now();
    CACHED.with(|cell| {
        if let Some((at, zone)) = cell.borrow().as_ref()
            && now.saturating_duration_since(*at) < SYSTEM_ZONE_TTL
        {
            return zone.clone();
        }
        let zone = TimeZone::system();
        *cell.borrow_mut() = Some((now, zone.clone()));
        zone
    })
}

/// The reader's calendar at one moment: what "today" is and in which zone.
#[derive(Debug, Clone)]
pub struct Calendar {
    now: Timestamp,
    zone: TimeZone,
    today: Date,
}

impl Calendar {
    /// The computer's clock and zone, read once.
    pub fn now() -> Self {
        Self::new(Timestamp::now(), system_time_zone())
    }

    pub fn new(now: Timestamp, zone: TimeZone) -> Self {
        let today = now.to_zoned(zone.clone()).date();
        Self { now, zone, today }
    }

    /// The computer's zone, with now as a view last read the clock in Unix
    /// milliseconds, so every row it draws reads against the same instant.
    pub fn at_unix_ms(now_unix_ms: u64) -> Self {
        Self::new(
            timestamp_ms(now_unix_ms).unwrap_or_else(Timestamp::now),
            system_time_zone(),
        )
    }

    /// The moment this calendar reads as now.
    pub fn at(&self) -> Timestamp {
        self.now
    }

    /// The zone this calendar reads times in.
    pub fn zone(&self) -> &TimeZone {
        &self.zone
    }

    /// `at` on this calendar: today, tomorrow and yesterday by name, a day in
    /// the coming week by its weekday, and any other day by its date, with the
    /// year only when it is not the current one.
    pub fn moment(&self, at: Timestamp) -> String {
        let at = at.to_zoned(self.zone.clone());
        format!("{} at {}", self.day(at.date()), at.strftime("%H:%M"))
    }

    /// `at` for a text that is read on any later day, as `15:03 on 24 December`.
    pub fn dated(&self, at: Timestamp) -> String {
        at.to_zoned(self.zone.clone())
            .strftime("%H:%M on %-d %B")
            .to_string()
    }

    /// `at` as the end of something still going on, to follow "until": its
    /// time within the next hours, then `tomorrow`, a day in the coming week
    /// by its name, and any other by its date. None once it has passed.
    pub fn until(&self, at: Timestamp) -> Option<String> {
        let seconds = at.as_second() - self.now.as_second();
        if seconds <= 0 {
            return None;
        }
        let at = at.to_zoned(self.zone.clone());
        let today = self.today();
        let days = today
            .until(at.date())
            .map_or(i32::MAX, |span| span.get_days());
        Some(match days {
            // Within hours it can only be the next one, so it needs no day.
            _ if seconds < RECENT_HOURS => at.strftime("%H:%M").to_string(),
            0 => at.strftime("%H:%M").to_string(),
            1 => "tomorrow".to_owned(),
            2..=6 => at.strftime("%A").to_string(),
            _ if at.year() == today.year() => at.strftime("%b %-d").to_string(),
            _ => at.strftime("%b %-d, %Y").to_string(),
        })
    }

    /// When [`Calendar::until`] next says something else of `at`: as `at`
    /// passes, and until it is hours away, also at each midnight, which moves
    /// `tomorrow` and the day names on. None once it has passed.
    pub fn until_changes(&self, at: Timestamp) -> Option<Timestamp> {
        let seconds = at.as_second() - self.now.as_second();
        if seconds <= 0 {
            return None;
        }
        if seconds < RECENT_HOURS {
            return Some(at);
        }
        let midnight = self
            .now
            .to_zoned(self.zone.clone())
            .tomorrow()
            .and_then(|day| day.start_of_day())
            .ok()
            .map(|midnight| midnight.timestamp());
        // The first second in which it is hours away.
        let soon = at
            .checked_sub(jiff::SignedDuration::from_secs(RECENT_HOURS - 1))
            .ok();
        midnight.into_iter().chain(soon).min()
    }

    /// [`Calendar::moment`], followed by the same instant in `other`'s zone
    /// when that zone's clock differs then, as `Today at 14:30 (08:30
    /// America/New_York)`. A schedule saved in another zone is still read in
    /// the reader's time first, and its own time confirms the hour it was set
    /// for.
    pub fn moment_beside(&self, at: Timestamp, other: &TimeZone) -> String {
        let mut text = self.moment(at);
        if !self.differs(other, at) {
            return text;
        }
        let here = at.to_zoned(self.zone.clone());
        let there = at.to_zoned(other.clone());
        let clock = if there.date() == here.date() {
            there.strftime("%H:%M")
        } else {
            there.strftime("%a %H:%M")
        };
        let name = other
            .iana_name()
            .map_or_else(|| there.strftime("UTC%:z").to_string(), str::to_owned);
        text.push_str(&format!(" ({clock} {name})"));
        text
    }

    /// Whether `other` keeps a different clock from this calendar's at `at`.
    /// Zones with different names but the same offset then, such as Toronto
    /// and New York, read the same.
    pub fn differs(&self, other: &TimeZone, at: Timestamp) -> bool {
        self.zone.to_offset(at) != other.to_offset(at)
    }

    /// Whether `other` keeps a different clock from this calendar's now.
    pub fn differs_now(&self, other: &TimeZone) -> bool {
        self.differs(other, self.now)
    }

    /// The moments from `first` to `last`, naming their day once when they
    /// share it: `Today, 08:00 – 10:00`.
    pub fn span(&self, first: Timestamp, last: Timestamp) -> String {
        let start = first.to_zoned(self.zone.clone());
        let end = last.to_zoned(self.zone.clone());
        // Within a repeated fall-back hour the second clock can read earlier
        // than the first; both are what the reader's clock showed.
        if start.date() == end.date() {
            format!(
                "{}, {} – {}",
                self.day(start.date()),
                start.strftime("%H:%M"),
                end.strftime("%H:%M")
            )
        } else {
            format!("{} – {}", self.moment(first), self.moment(last))
        }
    }

    fn day(&self, date: Date) -> String {
        day(date, self.today())
    }

    /// The date of `at` within a sentence: `Dec 4`, and `Dec 4, 2025` once it
    /// is not this year's.
    pub fn date(&self, at: Timestamp) -> String {
        let date = at.to_zoned(self.zone.clone()).date();
        if date.year() == self.today().year() {
            date.strftime("%b %-d").to_string()
        } else {
            date.strftime("%b %-d, %Y").to_string()
        }
    }

    /// When `at` happened, as a reader glancing back at it wants it: how long
    /// ago while that is minutes or hours, then the day by name and the time,
    /// then the date. `Just now`, `5 min ago`, `3 hours ago`, `Yesterday at
    /// 23:42`, `Monday at 14:05`, `Dec 7 at 23:42`, and `Dec 7, 2025` once
    /// the year is no longer plain. A moment still to come is named as
    /// [`Calendar::moment`] names it.
    pub fn recent(&self, at: Timestamp) -> Recent {
        let (ago, changes) = self.ago(at);
        let text = match ago {
            Ago::Ahead => self.moment(at),
            Ago::Now => "Just now".to_owned(),
            Ago::Minutes(minutes) => format!("{minutes} min ago"),
            Ago::Hours(1) => "1 hour ago".to_owned(),
            Ago::Hours(hours) => format!("{hours} hours ago"),
            Ago::Day {
                at,
                days,
                year_implied,
            } => {
                let clock = at.strftime("%H:%M");
                match days {
                    0 => format!("Today at {clock}"),
                    1 => format!("Yesterday at {clock}"),
                    2..=6 => format!("{} at {clock}", at.strftime("%A")),
                    _ if year_implied => format!("{} at {clock}", at.strftime("%b %-d")),
                    _ => at.strftime("%b %-d, %Y").to_string(),
                }
            }
        };
        Recent { text, changes }
    }

    /// [`Calendar::recent`] in a word or two, for a column of times beside
    /// other rows': `now`, `5m`, `3h`, and `14h` for all of today, then
    /// `Yesterday`, `Mon`, `Dec 2`, `Dec 2025`. A column of ages stays one
    /// of ages: no clock time reads as a duration beside them. A tooltip
    /// with [`Calendar::full`] gives the rest.
    pub fn compact(&self, at: Timestamp) -> Recent {
        let (ago, mut changes) = self.ago(at);
        let text = match ago {
            Ago::Ahead => {
                let here = at.to_zoned(self.zone.clone());
                let ahead = self
                    .today()
                    .until(here.date())
                    .map_or(i32::MAX, |span| span.get_days());
                match ahead {
                    0 => here.strftime("%H:%M").to_string(),
                    1 => "Tomorrow".to_owned(),
                    2..=6 => here.strftime("%a").to_string(),
                    _ => here.strftime("%b %-d").to_string(),
                }
            }
            Ago::Now => "now".to_owned(),
            Ago::Minutes(minutes) => format!("{minutes}m"),
            Ago::Hours(hours) => format!("{hours}h"),
            Ago::Day {
                at: day,
                days,
                year_implied,
            } => match days {
                0 => {
                    // Hours on, until midnight names the day.
                    let hours = (self.now.as_second() - at.as_second()) / 3_600;
                    let next = at
                        .checked_add(jiff::SignedDuration::from_hours(hours + 1))
                        .ok();
                    changes = match (next, changes) {
                        (Some(next), Some(midnight)) => Some(next.min(midnight)),
                        (next, midnight) => next.or(midnight),
                    };
                    format!("{hours}h")
                }
                1 => "Yesterday".to_owned(),
                2..=6 => day.strftime("%a").to_string(),
                _ if year_implied => day.strftime("%b %-d").to_string(),
                _ => day.strftime("%b %Y").to_string(),
            },
        };
        Recent { text, changes }
    }

    /// When `at` was, for rows that are told apart by the time of day: `today
    /// 14:20`, `yesterday 18:07`, `Mon 09:15`, `Dec 2 09:15`, and `Dec 2,
    /// 2025` once the year is not this one.
    pub fn clock(&self, at: Timestamp) -> String {
        let here = at.to_zoned(self.zone.clone());
        let today = self.today();
        let days = here
            .date()
            .until(today)
            .map_or(i32::MAX, |span| span.get_days());
        let format = match days {
            0 => "today %H:%M",
            1 => "yesterday %H:%M",
            2..=6 => "%a %H:%M",
            _ if here.year() == today.year() => "%b %-d %H:%M",
            _ => "%b %-d, %Y",
        };
        here.strftime(format).to_string()
    }

    fn today(&self) -> Date {
        self.today
    }

    /// How long before now `at` was, in the steps [`Calendar::recent`] and
    /// [`Calendar::compact`] both read it by, and when it next moves to
    /// another step.
    fn ago(&self, at: Timestamp) -> (Ago, Option<Timestamp>) {
        let mut seconds = self.now.as_second() - at.as_second();
        // Another device's clock may run a little ahead of this one's.
        if (-CLOCK_SKEW..0).contains(&seconds) {
            seconds = 0;
        }
        let after = |seconds: i64| {
            at.checked_add(jiff::SignedDuration::from_secs(seconds))
                .ok()
        };
        match seconds {
            i64::MIN..0 => (Ago::Ahead, Some(at)),
            0..60 => (Ago::Now, after(60)),
            60..3_600 => {
                let minutes = seconds / 60;
                (Ago::Minutes(minutes), after((minutes + 1) * 60))
            }
            3_600..RECENT_HOURS => {
                let hours = seconds / 3_600;
                (Ago::Hours(hours), after((hours + 1) * 3_600))
            }
            _ => {
                let here = at.to_zoned(self.zone.clone());
                let now = self.now.to_zoned(self.zone.clone());
                let days = here
                    .date()
                    .until(now.date())
                    .map_or(i32::MAX, |span| span.get_days());
                // A date leaves its year out while it is this year's, or
                // recent enough that last year's is the only one it can be:
                // last December's dates read plainly in January.
                let next_year = (here.year() == now.year())
                    .then(|| {
                        now.first_of_year()
                            .ok()?
                            .checked_add(jiff::Span::new().years(1))
                            .ok()?
                            .start_of_day()
                            .ok()
                    })
                    .flatten();
                let plain_until = here
                    .date()
                    .checked_add(jiff::Span::new().days(YEAR_IMPLIED_DAYS))
                    .ok()
                    .and_then(|date| date.to_zoned(self.zone.clone()).ok())
                    .filter(|until| *until > now);
                let year_implied = next_year.is_some() || plain_until.is_some();
                // Day names move on at the reader's midnight, and a date
                // gains its year once neither keeps it plain.
                let changes = if days <= 6 {
                    now.tomorrow().ok().and_then(|day| day.start_of_day().ok())
                } else {
                    next_year.max(plain_until)
                }
                .map(|midnight| midnight.timestamp());
                (
                    Ago::Day {
                        at: here,
                        days,
                        year_implied,
                    },
                    changes,
                )
            }
        }
    }

    /// `at` in full, for a tooltip under a [`Calendar::recent`] label:
    /// `Monday, December 7, 2026 at 23:42`.
    pub fn full(&self, at: Timestamp) -> String {
        at.to_zoned(self.zone.clone())
            .strftime("%A, %B %-d, %Y at %H:%M")
            .to_string()
    }
}

/// How far ahead of this computer's clock a recorded time may be and still
/// read as "Just now", for a device whose clock runs a little fast.
const CLOCK_SKEW: i64 = 5 * 60;

/// Up to this many seconds ago, a moment reads as hours ago rather than by
/// its day; past half a day the time of day says more.
const RECENT_HOURS: i64 = 12 * 3_600;
/// How long a date from last year still reads without its year.
const YEAR_IMPLIED_DAYS: i64 = 180;

/// How long ago a moment was, before it is worded.
enum Ago {
    /// Later than now, past what clock skew explains.
    Ahead,
    Now,
    Minutes(i64),
    Hours(i64),
    /// Past [`RECENT_HOURS`], named by its day, `days` before today's.
    Day {
        at: jiff::Zoned,
        days: i32,
        /// The date reads plainly without its year.
        year_implied: bool,
    },
}

/// A [`Calendar::recent`] label and when it next reads differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent {
    pub text: String,
    /// When the label next changes; `None` once it names a fixed date.
    pub changes: Option<Timestamp>,
}

impl Recent {
    /// The label inside a sentence, as `Finished 5 min ago` or `Finished
    /// yesterday at 23:42`.
    pub fn in_sentence(&self) -> String {
        for (start, lower) in [
            ("Just now", "just now"),
            ("Today", "today"),
            ("Yesterday", "yesterday"),
            ("Tomorrow", "tomorrow"),
        ] {
            if let Some(rest) = self.text.strip_prefix(start) {
                return format!("{lower}{rest}");
            }
        }
        if self.text.starts_with(|c: char| c.is_ascii_digit()) {
            return self.text.clone();
        }
        // A weekday or a date reads as a time of its own.
        format!("on {}", self.text)
    }
}

/// A Unix millisecond time as a [`Timestamp`], or `None` beyond jiff's range.
pub fn timestamp_ms(milliseconds: u64) -> Option<Timestamp> {
    Timestamp::from_millisecond(i64::try_from(milliseconds).ok()?).ok()
}

/// A recorded Unix millisecond time, where 0 means none was recorded.
pub fn recorded_ms(milliseconds: u64) -> Option<Timestamp> {
    timestamp_ms(milliseconds).filter(|_| milliseconds != 0)
}

fn day(date: Date, today: Date) -> String {
    let days = today.until(date).map_or(i32::MAX, |span| span.get_days());
    match days {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        -1 => "Yesterday".into(),
        // Past the coming week, a bare weekday could name either side of it.
        2..=6 => date.strftime("%a").to_string(),
        _ if date.year() == today.year() => date.strftime("%a %b %-d").to_string(),
        _ => date.strftime("%a %b %-d, %Y").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str) -> TimeZone {
        jiff::tz::db().get(name).unwrap()
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn calendar(now: &str, name: &str) -> Calendar {
        Calendar::new(at(now), zone(name))
    }

    #[test]
    fn a_dated_time_reads_the_same_on_any_later_day() {
        let berlin = calendar("2026-12-24T09:00:00Z", "Europe/Berlin");
        assert_eq!(
            berlin.dated(at("2026-12-04T07:05:00Z")),
            "08:05 on 4 December"
        );
    }

    #[test]
    fn a_moment_is_named_by_its_day_relative_to_today() {
        // Monday 30 November 2026, 10:00 in Berlin.
        let berlin = calendar("2026-11-30T09:00:00Z", "Europe/Berlin");
        let named = |text| berlin.moment(at(text));
        assert_eq!(named("2026-11-30T07:30:00Z"), "Today at 08:30");
        assert_eq!(named("2026-12-01T07:30:00Z"), "Tomorrow at 08:30");
        assert_eq!(named("2026-11-29T07:30:00Z"), "Yesterday at 08:30");
        assert_eq!(named("2026-12-04T15:00:00Z"), "Fri at 16:00");
        assert_eq!(named("2026-12-06T15:00:00Z"), "Sun at 16:00");
        assert_eq!(named("2026-12-07T15:00:00Z"), "Mon Dec 7 at 16:00");
        assert_eq!(named("2026-11-26T15:00:00Z"), "Thu Nov 26 at 16:00");
        assert_eq!(named("2027-01-04T08:00:00Z"), "Mon Jan 4, 2027 at 09:00");
        assert_eq!(named("2025-12-24T08:00:00Z"), "Wed Dec 24, 2025 at 09:00");
    }

    #[test]
    fn what_ends_later_is_named_by_its_time_then_by_its_day() {
        // Monday 30 November 2026, 20:00 in Berlin.
        let berlin = calendar("2026-11-30T19:00:00Z", "Europe/Berlin");
        let until = |text| berlin.until(at(text));
        let named = |text: &str| Some(text.to_owned());
        assert_eq!(until("2026-11-30T21:30:00Z"), named("22:30"));
        // Hours ahead, the next 01:00 is tonight's.
        assert_eq!(until("2026-12-01T00:00:00Z"), named("01:00"));
        assert_eq!(until("2026-12-01T08:30:00Z"), named("tomorrow"));
        assert_eq!(until("2026-12-04T15:00:00Z"), named("Friday"));
        assert_eq!(until("2026-12-07T15:00:00Z"), named("Dec 7"));
        assert_eq!(until("2027-01-04T08:00:00Z"), named("Jan 4, 2027"));
        assert_eq!(until("2026-11-30T19:00:00Z"), None);
        assert_eq!(until("2026-11-30T18:00:00Z"), None);
    }

    #[test]
    fn what_ends_later_is_named_anew_at_midnight_and_once_it_is_hours_away() {
        let changes = |now, end| calendar(now, "Europe/Berlin").until_changes(at(end));
        let end = "2026-12-02T15:00:00Z";
        // Monday evening's "Wednesday" is Tuesday's "tomorrow", and a time
        // from Wednesday 04:00 on.
        let midnight = Some(at("2026-11-30T23:00:00Z"));
        assert_eq!(changes("2026-11-30T19:00:00Z", end), midnight);
        let midnight = Some(at("2026-12-01T23:00:00Z"));
        assert_eq!(changes("2026-12-01T09:00:00Z", end), midnight);
        let soon = at("2026-12-02T03:00:01Z");
        assert_eq!(changes("2026-12-02T00:00:00Z", end), Some(soon));
        // A time stays what it is, over midnight too, until it has passed.
        let end = "2026-12-01T00:00:00Z";
        assert_eq!(changes("2026-11-30T19:00:00Z", end), Some(at(end)));
        assert_eq!(changes(end, end), None);
    }

    #[test]
    fn today_is_the_readers_day_not_utcs() {
        // 23:30 UTC on Monday is already Tuesday in Tokyo.
        let now = "2026-11-30T23:30:00Z";
        let next = at("2026-12-01T00:30:00Z");
        assert_eq!(calendar(now, "Asia/Tokyo").moment(next), "Today at 09:30");
        assert_eq!(
            calendar(now, "America/New_York").moment(next),
            "Today at 19:30"
        );
        assert_eq!(
            Calendar::new(at(now), TimeZone::UTC).moment(next),
            "Tomorrow at 00:30"
        );
    }

    #[test]
    fn a_date_names_its_year_only_when_it_is_another() {
        let calendar = calendar("2026-03-20T12:00:00Z", "UTC");
        assert_eq!(calendar.date(at("2026-03-14T08:00:00Z")), "Mar 14");
        assert_eq!(calendar.date(at("2025-12-04T08:00:00Z")), "Dec 4, 2025");
    }

    #[test]
    fn a_daylight_saving_change_moves_the_clock_but_not_the_day() {
        // Saturday 7 March 2026 in New York; clocks spring forward on Sunday.
        let new_york = calendar("2026-03-07T17:00:00Z", "America/New_York");
        // 08:30 on Sunday is 12:30 UTC, an hour earlier than on Saturday.
        assert_eq!(
            new_york.moment(at("2026-03-08T12:30:00Z")),
            "Tomorrow at 08:30"
        );
        // On 1 November 2026 01:30 happens twice; both read as that clock.
        let fall = calendar("2026-10-31T16:00:00Z", "America/New_York");
        assert_eq!(fall.moment(at("2026-11-01T05:30:00Z")), "Tomorrow at 01:30");
        assert_eq!(fall.moment(at("2026-11-01T06:30:00Z")), "Tomorrow at 01:30");
        assert_eq!(
            fall.span(at("2026-11-01T05:45:00Z"), at("2026-11-01T06:15:00Z")),
            "Tomorrow, 01:45 – 01:15"
        );
        // For the weeks Europe and the US change on different dates, London
        // is four hours from New York rather than five.
        let london = calendar("2026-03-10T12:00:00Z", "Europe/London");
        assert_eq!(
            london.moment_beside(at("2026-03-11T12:30:00Z"), &zone("America/New_York")),
            "Tomorrow at 12:30 (08:30 America/New_York)"
        );
    }

    #[test]
    fn another_zone_is_named_only_when_its_clock_differs() {
        let now = "2026-11-30T09:00:00Z";
        let next = at("2026-12-01T13:30:00Z");
        let new_york = zone("America/New_York");
        assert_eq!(
            calendar(now, "America/New_York").moment_beside(next, &new_york),
            "Tomorrow at 08:30"
        );
        // Toronto keeps New York's clock, so its name adds nothing.
        let toronto = calendar(now, "America/Toronto");
        assert!(!toronto.differs_now(&new_york));
        assert_eq!(toronto.moment_beside(next, &new_york), "Tomorrow at 08:30");
        let berlin = calendar(now, "Europe/Berlin");
        assert!(berlin.differs_now(&new_york));
        assert_eq!(
            berlin.moment_beside(next, &new_york),
            "Tomorrow at 14:30 (08:30 America/New_York)"
        );
        // 20:00 on Tuesday in New York is already Wednesday in Tokyo.
        assert_eq!(
            calendar(now, "Asia/Tokyo").moment_beside(at("2026-12-02T01:00:00Z"), &new_york),
            "Wed at 10:00 (Tue 20:00 America/New_York)"
        );
        // A zone without a name is told by its offset.
        assert_eq!(
            calendar(now, "America/New_York")
                .moment_beside(next, &TimeZone::fixed(jiff::tz::offset(5))),
            "Tomorrow at 08:30 (18:30 UTC+05:00)"
        );
    }

    #[test]
    fn a_span_names_its_day_once_when_it_keeps_to_one() {
        let berlin = calendar("2026-11-30T09:00:00Z", "Europe/Berlin");
        assert_eq!(
            berlin.span(at("2026-11-30T07:00:00Z"), at("2026-11-30T09:00:00Z")),
            "Today, 08:00 – 10:00"
        );
        assert_eq!(
            berlin.span(at("2026-11-29T22:00:00Z"), at("2026-11-30T07:00:00Z")),
            "Yesterday at 23:00 – Today at 08:00"
        );
        let new_year = calendar("2027-01-01T12:00:00Z", "Europe/Berlin");
        assert_eq!(
            new_year.span(at("2026-12-28T08:00:00Z"), at("2027-01-01T08:00:00Z")),
            "Mon Dec 28, 2026 at 09:00 – Today at 09:00"
        );
    }

    #[test]
    fn a_time_outside_the_calendar_has_no_timestamp() {
        assert_eq!(timestamp_ms(60_000), Some(at("1970-01-01T00:01:00Z")));
        assert_eq!(timestamp_ms(u64::MAX), None);
    }

    #[test]
    fn a_recent_moment_reads_as_time_ago_then_by_day() {
        // Wednesday 9 December 2026, 15:00 in Berlin.
        let berlin = calendar("2026-12-09T14:00:00Z", "Europe/Berlin");
        let read = |text| berlin.recent(at(text)).text;
        assert_eq!(read("2026-12-09T13:59:30Z"), "Just now");
        assert_eq!(read("2026-12-09T13:55:00Z"), "5 min ago");
        assert_eq!(read("2026-12-09T13:00:00Z"), "1 hour ago");
        assert_eq!(read("2026-12-09T10:59:00Z"), "3 hours ago");
        assert_eq!(read("2026-12-09T01:30:00Z"), "Today at 02:30");
        assert_eq!(read("2026-12-08T22:42:00Z"), "Yesterday at 23:42");
        assert_eq!(read("2026-12-07T13:05:00Z"), "Monday at 14:05");
        assert_eq!(read("2026-12-02T13:05:00Z"), "Dec 2 at 14:05");
        assert_eq!(read("2025-12-07T13:05:00Z"), "Dec 7, 2025");
        assert_eq!(read("2026-12-10T07:30:00Z"), "Tomorrow at 08:30");
    }

    #[test]
    fn a_recent_label_says_when_it_next_reads_differently() {
        let berlin = calendar("2026-12-09T14:00:00Z", "Europe/Berlin");
        let changes = |text| berlin.recent(at(text)).changes;
        assert_eq!(
            changes("2026-12-09T13:55:00Z"),
            Some(at("2026-12-09T14:01:00Z"))
        );
        assert_eq!(
            changes("2026-12-09T10:59:00Z"),
            Some(at("2026-12-09T14:59:00Z"))
        );
        // A day name changes at the reader's midnight.
        assert_eq!(
            changes("2026-12-08T22:42:00Z"),
            Some(at("2026-12-09T23:00:00Z"))
        );
        // A date in this year gains its year at the next new year, or a
        // recent one half a year after it.
        assert_eq!(
            changes("2026-03-02T13:05:00Z"),
            Some(at("2026-12-31T23:00:00Z"))
        );
        assert_eq!(
            changes("2026-12-02T13:05:00Z"),
            Some(at("2027-05-30T22:00:00Z"))
        );
        assert_eq!(changes("2025-12-02T13:05:00Z"), None);
        assert_eq!(
            changes("2026-12-09T13:59:30Z"),
            Some(at("2026-12-09T14:00:30Z"))
        );
        // "Today at" becomes "Yesterday at" at midnight.
        assert_eq!(
            changes("2026-12-09T01:30:00Z"),
            Some(at("2026-12-09T23:00:00Z"))
        );
    }

    #[test]
    fn a_compact_label_reads_the_same_steps_in_a_word_or_two() {
        // Wednesday 9 December 2026, 15:00 in Berlin.
        let berlin = calendar("2026-12-09T14:00:00Z", "Europe/Berlin");
        let read = |text| berlin.compact(at(text)).text;
        assert_eq!(read("2026-12-09T13:59:30Z"), "now");
        assert_eq!(read("2026-12-09T13:55:00Z"), "5m");
        assert_eq!(read("2026-12-09T10:59:00Z"), "3h");
        // Past the long form's hours, still hours until midnight.
        assert_eq!(read("2026-12-09T01:30:00Z"), "12h");
        assert_eq!(read("2026-12-08T23:30:00Z"), "14h");
        assert_eq!(read("2026-12-08T22:42:00Z"), "Yesterday");
        assert_eq!(read("2026-12-07T13:05:00Z"), "Mon");
        assert_eq!(read("2026-12-02T13:05:00Z"), "Dec 2");
        assert_eq!(read("2025-12-07T13:05:00Z"), "Dec 2025");
        assert_eq!(read("2026-12-09T15:30:00Z"), "16:30");
        assert_eq!(read("2026-12-10T07:30:00Z"), "Tomorrow");
        assert_eq!(read("2026-12-11T07:30:00Z"), "Fri");
        assert_eq!(read("2027-01-11T07:30:00Z"), "Jan 11");
        // Each hour of today, then midnight, moves it on.
        assert_eq!(
            berlin.compact(at("2026-12-09T01:30:00Z")).changes,
            Some(at("2026-12-09T14:30:00Z"))
        );
        let late = calendar("2026-12-09T22:30:00Z", "Europe/Berlin");
        assert_eq!(late.compact(at("2026-12-09T08:10:00Z")).text, "14h");
        assert_eq!(
            late.compact(at("2026-12-09T08:10:00Z")).changes,
            Some(at("2026-12-09T23:00:00Z"))
        );
        // Otherwise it changes when the full reading does.
        for text in [
            "2026-12-09T13:55:00Z",
            "2026-12-08T22:42:00Z",
            "2025-12-07T13:05:00Z",
        ] {
            assert_eq!(
                berlin.compact(at(text)).changes,
                berlin.recent(at(text)).changes
            );
        }
    }

    #[test]
    fn last_years_recent_dates_read_without_their_year() {
        // Tuesday 5 January 2027, 10:00 in Berlin.
        let berlin = calendar("2027-01-05T09:00:00Z", "Europe/Berlin");
        let december = at("2026-12-24T13:00:00Z");
        assert_eq!(berlin.recent(december).text, "Dec 24 at 14:00");
        assert_eq!(berlin.compact(december).text, "Dec 24");
        // It gains its year once it is half a year back.
        assert_eq!(
            berlin.recent(december).changes,
            Some(at("2027-06-21T22:00:00Z"))
        );
        let june = at("2026-06-01T13:00:00Z");
        assert_eq!(berlin.recent(june).text, "Jun 1, 2026");
        assert_eq!(berlin.compact(june).text, "Jun 2026");
        assert_eq!(berlin.recent(june).changes, None);
        // This year's dates keep it out until the year turns, however old.
        let later = calendar("2027-11-30T09:00:00Z", "Europe/Berlin");
        assert_eq!(
            later.recent(at("2027-01-02T13:00:00Z")).text,
            "Jan 2 at 14:00"
        );
        assert_eq!(
            later.recent(at("2027-01-02T13:00:00Z")).changes,
            Some(at("2027-12-31T23:00:00Z"))
        );
    }

    #[test]
    fn a_clock_label_names_the_day_as_near_as_it_is() {
        let berlin = calendar("2026-12-09T14:00:00Z", "Europe/Berlin");
        let clock = |text| berlin.clock(at(text));
        assert_eq!(clock("2026-12-09T13:20:00Z"), "today 14:20");
        assert_eq!(clock("2026-12-08T17:07:00Z"), "yesterday 18:07");
        // Midnight is Berlin's, not UTC's.
        assert_eq!(clock("2026-12-08T23:05:00Z"), "today 00:05");
        assert_eq!(clock("2026-12-07T08:15:00Z"), "Mon 09:15");
        assert_eq!(clock("2026-12-02T08:15:00Z"), "Dec 2 09:15");
        assert_eq!(clock("2025-12-02T08:15:00Z"), "Dec 2, 2025");
    }

    #[test]
    fn a_recent_label_reads_inside_a_sentence() {
        let berlin = calendar("2026-12-09T14:00:00Z", "Europe/Berlin");
        let phrase = |text| berlin.recent(at(text)).in_sentence();
        assert_eq!(phrase("2026-12-09T13:59:30Z"), "just now");
        assert_eq!(phrase("2026-12-09T13:55:00Z"), "5 min ago");
        assert_eq!(phrase("2026-12-08T22:42:00Z"), "yesterday at 23:42");
        assert_eq!(phrase("2026-12-07T13:05:00Z"), "on Monday at 14:05");
        assert_eq!(phrase("2026-12-02T13:05:00Z"), "on Dec 2 at 14:05");
        assert_eq!(phrase("2025-12-07T13:05:00Z"), "on Dec 7, 2025");
        // A device clock a minute fast still reads as now.
        assert_eq!(phrase("2026-12-09T14:01:00Z"), "just now");
        assert_eq!(
            berlin.full(at("2026-12-08T22:42:00Z")),
            "Tuesday, December 8, 2026 at 23:42"
        );
    }

    #[test]
    fn cached_system_zone_matches_jiff_and_calendar_now_reuses_it() {
        let system = TimeZone::system();
        let cached_first = system_time_zone();
        let cached_second = system_time_zone();
        let calendar = Calendar::now();
        let now = calendar.at();
        assert_eq!(cached_first.to_offset(now), system.to_offset(now));
        assert_eq!(cached_second.to_offset(now), system.to_offset(now));
        assert_eq!(calendar.zone().to_offset(now), system.to_offset(now));
        assert_eq!(calendar.today(), now.to_zoned(system).date());
    }
}
