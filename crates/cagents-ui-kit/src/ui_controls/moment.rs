//! Moments as a person names them on their own calendar: `Today at 08:30`,
//! `Tomorrow at 08:30`, `Fri at 16:00`, `Fri Dec 4 at 16:00`.
//!
//! A machine timestamp makes the reader work out which day it is; the day's
//! name relative to today answers that directly. A [`Calendar`] holds one
//! reading of the clock and the reader's zone, so a view reads both once and
//! formats every row against them.

use jiff::{Timestamp, civil::Date, tz::TimeZone};

/// The reader's calendar at one moment: what "today" is and in which zone.
#[derive(Debug, Clone)]
pub struct Calendar {
    now: Timestamp,
    zone: TimeZone,
}

impl Calendar {
    /// The computer's clock and zone, read once.
    pub fn now() -> Self {
        Self::new(Timestamp::now(), TimeZone::system())
    }

    pub fn new(now: Timestamp, zone: TimeZone) -> Self {
        Self { now, zone }
    }

    /// `at` on this calendar: today, tomorrow and yesterday by name, a day in
    /// the coming week by its weekday, and any other day by its date, with the
    /// year only when it is not the current one.
    pub fn moment(&self, at: Timestamp) -> String {
        let at = at.to_zoned(self.zone.clone());
        format!("{} at {}", self.day(at.date()), at.strftime("%H:%M"))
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
        day(date, self.now.to_zoned(self.zone.clone()).date())
    }
}

/// A Unix millisecond time as a [`Timestamp`], or `None` beyond jiff's range.
pub fn timestamp_ms(milliseconds: u64) -> Option<Timestamp> {
    Timestamp::from_millisecond(i64::try_from(milliseconds).ok()?).ok()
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
}
