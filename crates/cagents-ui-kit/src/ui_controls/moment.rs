//! Moments as a person names them on their own calendar: `Today at 08:30`,
//! `Tomorrow at 08:30`, `Fri at 16:00`, `Fri Dec 4 at 16:00`.
//!
//! A machine timestamp makes the reader work out which day it is; the day's
//! name relative to today answers that directly. Callers pass `now` and the
//! zone so a list formats every row against one clock reading.

use jiff::{
    Timestamp,
    civil::Date,
    tz::{Offset, TimeZone},
};

/// `at` on `zone`'s calendar, read from `now`: today, tomorrow and yesterday
/// by name, a day in the coming week by its weekday, and any other day by its
/// date, with the year only when it is not the current one.
pub fn display_moment(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let today = now.to_zoned(zone.clone()).date();
    let at = at.to_zoned(zone.clone());
    format!("{} at {}", day(at.date(), today), at.strftime("%H:%M"))
}

/// [`display_moment`] on the reader's calendar, followed by the same instant
/// in `other`'s zone when that zone keeps a different clock then, as
/// `Today at 14:30 (08:30 America/New_York)`. A schedule saved in another
/// zone is still read in the reader's time first, and its own time confirms
/// the hour it was set for.
pub fn display_moment_beside(
    at: Timestamp,
    now: Timestamp,
    reader: &TimeZone,
    other: &TimeZone,
) -> String {
    let mut text = display_moment(at, now, reader);
    let here = at.to_zoned(reader.clone());
    let there = at.to_zoned(other.clone());
    if same_clock(reader, other, here.offset(), there.offset()) {
        return text;
    }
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

/// The moments from `first` to `last`, naming their day once when they share
/// it: `Today, 08:00 – 10:00`.
pub fn display_span(first: Timestamp, last: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let start = first.to_zoned(zone.clone());
    let end = last.to_zoned(zone.clone());
    if start.date() == end.date() {
        let today = now.to_zoned(zone.clone()).date();
        format!(
            "{}, {} – {}",
            day(start.date(), today),
            start.strftime("%H:%M"),
            end.strftime("%H:%M")
        )
    } else {
        format!(
            "{} – {}",
            display_moment(first, now, zone),
            display_moment(last, now, zone)
        )
    }
}

/// A Unix millisecond time as a [`Timestamp`], or `None` beyond jiff's range.
pub fn timestamp_ms(milliseconds: u64) -> Option<Timestamp> {
    Timestamp::from_millisecond(i64::try_from(milliseconds).ok()?).ok()
}

fn same_clock(reader: &TimeZone, other: &TimeZone, here: Offset, there: Offset) -> bool {
    here == there || (reader.iana_name().is_some() && reader.iana_name() == other.iana_name())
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

    #[test]
    fn a_moment_is_named_by_its_day_relative_to_today() {
        let berlin = zone("Europe/Berlin");
        // Monday 30 November 2026, 10:00 in Berlin.
        let now = at("2026-11-30T09:00:00Z");
        let named = |text| display_moment(at(text), now, &berlin);
        assert_eq!(named("2026-11-30T07:30:00Z"), "Today at 08:30");
        assert_eq!(named("2026-12-01T07:30:00Z"), "Tomorrow at 08:30");
        assert_eq!(named("2026-11-29T07:30:00Z"), "Yesterday at 08:30");
        assert_eq!(named("2026-12-04T15:00:00Z"), "Fri at 16:00");
        assert_eq!(named("2026-12-06T15:00:00Z"), "Sun at 16:00");
        assert_eq!(named("2026-12-07T15:00:00Z"), "Mon Dec 7 at 16:00");
        assert_eq!(named("2026-11-26T15:00:00Z"), "Thu Nov 26 at 16:00");
        assert_eq!(named("2027-01-04T08:00:00Z"), "Mon Jan 4, 2027 at 09:00");
    }

    #[test]
    fn today_is_the_readers_day_not_utcs() {
        // 23:30 UTC on Monday is already Tuesday in Tokyo.
        let now = at("2026-11-30T23:30:00Z");
        let next = at("2026-12-01T00:30:00Z");
        assert_eq!(
            display_moment(next, now, &zone("Asia/Tokyo")),
            "Today at 09:30"
        );
        assert_eq!(
            display_moment(next, now, &zone("America/New_York")),
            "Today at 19:30"
        );
        assert_eq!(
            display_moment(next, now, &TimeZone::UTC),
            "Tomorrow at 00:30"
        );
    }

    #[test]
    fn another_zone_is_named_only_when_its_clock_differs() {
        let now = at("2026-11-30T09:00:00Z");
        let next = at("2026-12-01T13:30:00Z");
        let new_york = zone("America/New_York");
        assert_eq!(
            display_moment_beside(next, now, &new_york, &new_york),
            "Tomorrow at 08:30"
        );
        // Toronto keeps New York's clock, so its name adds nothing.
        assert_eq!(
            display_moment_beside(next, now, &zone("America/Toronto"), &new_york),
            "Tomorrow at 08:30"
        );
        assert_eq!(
            display_moment_beside(next, now, &zone("Europe/Berlin"), &new_york),
            "Tomorrow at 14:30 (08:30 America/New_York)"
        );
        // 20:00 on Tuesday in New York is already Wednesday in Tokyo.
        assert_eq!(
            display_moment_beside(
                at("2026-12-02T01:00:00Z"),
                now,
                &zone("Asia/Tokyo"),
                &new_york
            ),
            "Wed at 10:00 (Tue 20:00 America/New_York)"
        );
        // A zone without a name is told by its offset.
        assert_eq!(
            display_moment_beside(next, now, &new_york, &TimeZone::fixed(jiff::tz::offset(5))),
            "Tomorrow at 08:30 (18:30 UTC+05:00)"
        );
    }

    #[test]
    fn a_span_within_one_day_names_it_once() {
        let berlin = zone("Europe/Berlin");
        let now = at("2026-11-30T09:00:00Z");
        assert_eq!(
            display_span(
                at("2026-11-30T07:00:00Z"),
                at("2026-11-30T09:00:00Z"),
                now,
                &berlin
            ),
            "Today, 08:00 – 10:00"
        );
        assert_eq!(
            display_span(
                at("2026-11-29T22:00:00Z"),
                at("2026-11-30T07:00:00Z"),
                now,
                &berlin
            ),
            "Yesterday at 23:00 – Today at 08:00"
        );
    }

    #[test]
    fn a_time_outside_the_calendar_has_no_timestamp() {
        assert_eq!(timestamp_ms(60_000), Some(at("1970-01-01T00:01:00Z")));
        assert_eq!(timestamp_ms(u64::MAX), None);
    }
}
